use rusqlite::{params, OptionalExtension};

use super::{Run, Start};
use crate::platform::store::sqlite::{Migration, SqliteStore};

pub(crate) const MIGRATION: Migration = Migration {
    namespace: "orchestration",
    steps: &[
        "CREATE TABLE orchestration_runs (
        id TEXT PRIMARY KEY, owner TEXT NOT NULL, client_ref TEXT NOT NULL,
        request TEXT NOT NULL, created_ms INTEGER NOT NULL, task_id TEXT,
        UNIQUE(owner, client_ref));",
        "ALTER TABLE orchestration_runs ADD COLUMN state_json TEXT;",
        "CREATE TABLE IF NOT EXISTS session_parent_links (
        child_asid TEXT PRIMARY KEY,
        parent_asid TEXT NOT NULL,
        task_id TEXT,
        updated_ms INTEGER NOT NULL);",
        "ALTER TABLE orchestration_runs ADD COLUMN rev INTEGER NOT NULL DEFAULT 0;",
        "CREATE TABLE run_events(run_id TEXT NOT NULL, rev INTEGER NOT NULL, at_ms INTEGER NOT NULL, cause TEXT NOT NULL, PRIMARY KEY(run_id, rev));",
        "CREATE TABLE orchestration_settings(id INTEGER PRIMARY KEY CHECK(id = 1), rev INTEGER NOT NULL, enabled INTEGER NOT NULL, shepherd_pool TEXT NOT NULL, agent_pool TEXT NOT NULL, updated_ms INTEGER NOT NULL, updated_by TEXT NOT NULL);",
        // The Lead sessions of paused runs, which hold their wake-ups
        // (`kernel::holds_wakes`, read on every notice delivery).
        "CREATE INDEX orchestration_runs_paused_lead ON orchestration_runs(json_extract(state_json, '$.coder_asid')) WHERE json_extract(state_json, '$.hold.kind') = 'paused';",
    ],
};

/// The columns `row` reads, in its order.
const COLUMNS: &str = "id,owner,request,created_ms,task_id,state_json,rev";

fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Run> {
    let request_str: String = row.get(2)?;
    let request: Start = serde_json::from_str(&request_str).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let state_json: Option<String> = row.get(5)?;
    let state = match state_json {
        Some(raw) if !raw.trim().is_empty() => serde_json::from_str(&raw).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                5,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        _ => super::RunState::for_request(&request, super::Base::default()),
    };
    Ok(Run {
        id: row.get(0)?,
        owner: row.get(1)?,
        request,
        created_ms: row.get::<_, i64>(3)? as u64,
        task_id: row.get(4)?,
        state,
        rev: row.get::<_, i64>(6)? as u64,
    })
}

/// Reserve before launching anything. Only the caller that inserted may dispatch.
/// Repeated requests return the same run, even after a crash during dispatch.
pub(crate) async fn reserve(
    db: &SqliteStore,
    owner: String,
    request: Start,
) -> anyhow::Result<(Run, bool)> {
    // Read before the write: the store's one thread never waits on a
    // workspace.
    let base = super::base_of(&request.cwd, &request.goal).await;
    db.call(move |db| {
        let id = format!("o_{}", uuid::Uuid::new_v4());
        let now = crate::tasks::domain::now_ms() as i64;
        let initial_state = super::RunState::for_request(&request, base);
        let state_json = serde_json::to_string(&initial_state)?;
        let fresh = db.execute(
            "INSERT INTO orchestration_runs(id,owner,client_ref,request,created_ms,state_json)
             VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(owner,client_ref) DO NOTHING",
            params![
                id,
                owner,
                request.client_ref,
                serde_json::to_string(&request)?,
                now,
                state_json
            ],
        )? == 1;
        let run = db.query_row(
            &format!("SELECT {COLUMNS} FROM orchestration_runs WHERE owner=?1 AND client_ref=?2"),
            params![owner, request.client_ref],
            row,
        )?;
        Ok((run, fresh))
    })
    .await
}

/// Assign the run's next revision and record why. Call inside the transaction
/// that makes the change.
fn next_revision(db: &rusqlite::Transaction<'_>, id: &str, cause: &str) -> rusqlite::Result<u64> {
    let rev: i64 = db.query_row(
        "UPDATE orchestration_runs SET rev=rev+1 WHERE id=?1 RETURNING rev",
        [id],
        |row| row.get(0),
    )?;
    db.execute(
        "INSERT INTO run_events(run_id,rev,at_ms,cause) VALUES(?1,?2,?3,?4)",
        params![id, rev, crate::tasks::domain::now_ms() as i64, cause],
    )?;
    Ok(rev as u64)
}

/// Store `state` as the run's next revision. Writes nothing and returns `None`
/// when it equals what is stored.
pub(super) async fn commit(
    db: &SqliteStore,
    id: String,
    state: super::RunState,
    cause: &'static str,
) -> anyhow::Result<Option<u64>> {
    db.call(move |db| {
        let json = serde_json::to_string(&state)?;
        let tx = db.transaction()?;
        let stored: Option<String> = tx.query_row(
            "SELECT state_json FROM orchestration_runs WHERE id=?1",
            [&id],
            |row| row.get(0),
        )?;
        if stored.as_deref() == Some(json.as_str()) {
            return Ok(None);
        }
        tx.execute(
            "UPDATE orchestration_runs SET state_json=?2 WHERE id=?1",
            params![id, json],
        )?;
        let rev = next_revision(&tx, &id, cause)?;
        tx.commit()?;
        Ok(Some(rev))
    })
    .await
}

/// Store a new Lead as the run's next revision: the request that names it
/// and the state that runs it, in one transaction.
pub(super) async fn commit_lead(
    db: &SqliteStore,
    id: String,
    request: super::Start,
    state: super::RunState,
    cause: &'static str,
) -> anyhow::Result<u64> {
    db.call(move |db| {
        let tx = db.transaction()?;
        tx.execute(
            "UPDATE orchestration_runs SET request=?2, state_json=?3 WHERE id=?1",
            params![
                id,
                serde_json::to_string(&request)?,
                serde_json::to_string(&state)?
            ],
        )?;
        let rev = next_revision(&tx, &id, cause)?;
        tx.commit()?;
        Ok(rev)
    })
    .await
}

/// File the root task and every task already under it (delegated before the
/// bind) under the run. A task filed under another run keeps it, and the
/// tasks under it are not entered, the root included. Tasks inserted later inherit the run from
/// their parent.
fn bind_root(tx: &rusqlite::Transaction<'_>, run_id: &str, task_id: &str) -> rusqlite::Result<()> {
    tx.execute(
        "WITH RECURSIVE tree(id) AS \
           (SELECT id FROM tasks WHERE id = ?2 AND (run_id IS NULL OR run_id = ?1) \
           UNION SELECT t.id FROM tasks t JOIN tree ON t.parent_task_id = tree.id \
           WHERE t.run_id IS NULL OR t.run_id = ?1) \
         UPDATE tasks SET run_id=?1 WHERE id IN (SELECT id FROM tree) AND run_id IS NULL",
        params![run_id, task_id],
    )?;
    Ok(())
}

/// File run `id`'s root task `task_id`, and the tasks under it, under it.
pub(super) async fn file_root(db: &SqliteStore, id: String, task_id: String) -> anyhow::Result<()> {
    db.call(move |db| {
        let tx = db.transaction()?;
        bind_root(&tx, &id, &task_id)?;
        tx.commit()?;
        Ok(())
    })
    .await
}

/// Bind the run to its root task. Returns the revision this assigned.
pub(crate) async fn set_task_id(
    db: &SqliteStore,
    id: String,
    task_id: String,
) -> anyhow::Result<u64> {
    db.call(move |db| {
        let tx = db.transaction()?;
        tx.execute(
            "UPDATE orchestration_runs SET task_id=?2 WHERE id=?1",
            params![id, task_id],
        )?;
        bind_root(&tx, &id, &task_id)?;
        let rev = next_revision(&tx, &id, "task_bound")?;
        tx.commit()?;
        Ok(rev)
    })
    .await
}

pub(crate) async fn read(db: &SqliteStore, id: String) -> anyhow::Result<Option<Run>> {
    db.call(move |db| {
        Ok(db
            .query_row(
                &format!("SELECT {COLUMNS} FROM orchestration_runs WHERE id=?1"),
                [id],
                row,
            )
            .optional()?)
    })
    .await
}

pub(super) async fn session_has_run(db: &SqliteStore, asid: &str) -> anyhow::Result<bool> {
    let asid = asid.to_owned();
    db.call(move |db| {
        let count: i64 = db.query_row(
            "SELECT COUNT(1) FROM orchestration_runs
             WHERE json_extract(state_json, '$.coder_asid') = ?1
                OR json_extract(request, '$.session_id') = ?1
                OR json_extract(request, '$.asid') = ?1",
            params![asid],
            |r| r.get(0),
        )?;
        Ok(count > 0)
    })
    .await
}

pub(crate) async fn latest_for_caller(
    db: &SqliteStore,
    asid: Option<&str>,
    parent_task_id: Option<&str>,
) -> anyhow::Result<Option<Run>> {
    let asid = asid
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let task_id = parent_task_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if asid.is_none() && task_id.is_none() {
        return Ok(None);
    }
    db.call(move |db| {
        Ok(db
            .query_row(
                &format!(
                    "SELECT {COLUMNS}
                     FROM orchestration_runs
                     WHERE (?1 IS NOT NULL AND task_id = ?1)
                        OR (?2 IS NOT NULL AND (
                            json_extract(state_json, '$.coder_asid') = ?2
                            OR json_extract(request, '$.session_id') = ?2
                            OR json_extract(request, '$.asid') = ?2
                        ))
                     ORDER BY created_ms DESC, id DESC
                     LIMIT 1"
                ),
                params![task_id, asid],
                row,
            )
            .optional()?)
    })
    .await
}

pub(crate) async fn list(db: &SqliteStore) -> anyhow::Result<Vec<Run>> {
    db.call(move |db| {
        let mut query = db.prepare(&format!(
            "SELECT {COLUMNS} FROM orchestration_runs ORDER BY created_ms DESC,id LIMIT 100"
        ))?;
        let rows = query
            .query_map([], row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    })
    .await
}

/// Whether `asid` is bound to a non-Lead task inside any Shepherd orchestration
/// run (such as an independent `Review`, `Verification`, `Advisor`, or delegated
/// `Bot` attempt, even when `parent_task_id` is empty).
pub(crate) async fn is_non_lead_run_session(db: &SqliteStore, asid: &str) -> bool {
    let asid = asid.trim();
    if asid.is_empty() {
        return false;
    }
    let asid = asid.to_owned();
    db.call(move |db| {
        if !has_sqlite_table(db, "tasks") || !has_sqlite_table(db, "orchestration_runs") {
            return Ok(false);
        }
        let has_attempts = has_sqlite_table(db, "task_attempts");
        let found: i64 = if has_attempts {
            db.query_row(
                "SELECT EXISTS( \
                   SELECT 1 FROM tasks t \
                   JOIN orchestration_runs r ON r.id = t.run_id \
                   LEFT JOIN task_attempts a ON a.task_id = t.id \
                   WHERE (a.asid = ?1 \
                          OR (json_extract(t.binding, '$.kind') = 'agent_session' \
                              AND json_extract(t.binding, '$.asid') = ?1)) \
                     AND t.id != COALESCE( \
                           NULLIF(json_extract(r.state_json, '$.lead_task_id'), ''), \
                           NULLIF(r.task_id, ''), \
                           '' \
                         ) \
                 )",
                params![asid],
                |r| r.get(0),
            )?
        } else {
            db.query_row(
                "SELECT EXISTS( \
                   SELECT 1 FROM tasks t \
                   JOIN orchestration_runs r ON r.id = t.run_id \
                   WHERE json_extract(t.binding, '$.kind') = 'agent_session' \
                     AND json_extract(t.binding, '$.asid') = ?1 \
                     AND t.id != COALESCE( \
                           NULLIF(json_extract(r.state_json, '$.lead_task_id'), ''), \
                           NULLIF(r.task_id, ''), \
                           '' \
                         ) \
                 )",
                params![asid],
                |r| r.get(0),
            )?
        };
        Ok(found != 0)
    })
    .await
    .unwrap_or(false)
}

pub(super) async fn by_ref(
    db: &SqliteStore,
    owner: String,
    reference: String,
) -> anyhow::Result<Option<Run>> {
    db.call(move |db| {
        Ok(db
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM orchestration_runs WHERE owner=?1 AND client_ref=?2"
                ),
                params![owner, reference],
                row,
            )
            .optional()?)
    })
    .await
}

/// Recover the binding from the task's durable client reference. Never launch a
/// replacement when a dispatch acknowledgement was lost.
pub(super) async fn recover(db: &SqliteStore, run: Run) -> anyhow::Result<Run> {
    db.call(move |db| {
        let mut run = run;
        if run.task_id.is_none() {
            let owner = serde_json::to_string(&crate::tasks::domain::TaskPrincipal {
                kind: crate::tasks::domain::PrincipalKind::Device,
                id: run.owner.clone(),
            })?;
            let exact_ref = run.task_ref();
            let failover_like = format!("{exact_ref}:failover:%");
            run.task_id = db
                .query_row(
                    "SELECT id FROM tasks WHERE (client_ref=?1 OR client_ref LIKE ?2) AND created_by=?3 AND parent_task_id IS NULL ORDER BY created_ms DESC LIMIT 1",
                    params![exact_ref, failover_like, owner],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(task) = &run.task_id {
                let tx = db.transaction()?;
                if tx.execute(
                    "UPDATE orchestration_runs SET task_id=?2 WHERE id=?1 AND task_id IS NULL",
                    params![run.id, task],
                )? == 1
                {
                    bind_root(&tx, &run.id, task)?;
                    run.rev = next_revision(&tx, &run.id, "task_bound")?;
                }
                tx.commit()?;
            }
        }
        Ok(run)
    })
    .await
}

pub(crate) async fn record_session_parent(
    db: &SqliteStore,
    child_asid: String,
    parent_asid: String,
    task_id: Option<String>,
    updated_ms: u64,
) -> anyhow::Result<()> {
    let child = child_asid.trim().to_string();
    let parent = parent_asid.trim().to_string();
    if child.is_empty() || parent.is_empty() || child == parent {
        return Ok(());
    }
    db.call(move |db| {
        db.execute(
            "INSERT INTO session_parent_links(child_asid, parent_asid, task_id, updated_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(child_asid) DO UPDATE SET
               parent_asid = excluded.parent_asid,
               task_id = COALESCE(excluded.task_id, session_parent_links.task_id),
               updated_ms = excluded.updated_ms",
            params![child, parent, task_id, updated_ms as i64],
        )?;
        Ok(())
    })
    .await
}

fn has_sqlite_table(db: &rusqlite::Connection, name: &str) -> bool {
    db.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        [name],
        |_| Ok(()),
    )
    .optional()
    .ok()
    .flatten()
    .is_some()
}

fn would_create_parent_cycle(
    parents: &std::collections::HashMap<String, String>,
    child: &str,
    candidate_parent: &str,
) -> bool {
    if child == candidate_parent {
        return true;
    }
    let mut cursor = candidate_parent;
    let mut hops = 0usize;
    while let Some(next) = parents.get(cursor) {
        if next == child {
            return true;
        }
        cursor = next;
        hops += 1;
        if hops > 64 {
            return true;
        }
    }
    false
}

#[derive(Default)]
struct AttemptTopology {
    parents: std::collections::HashMap<String, String>,
    /// Dead/superseded empty takeover attempt sessions `(agent_lower, dead_asid) -> canonical_asid`
    /// that failed or were replaced without delegating any children of their own.
    superseded_dead: std::collections::HashMap<(String, String), String>,
}

fn resolve_attempt_topology(db: &rusqlite::Connection) -> rusqlite::Result<AttemptTopology> {
    let mut out = AttemptTopology::default();
    let mut task_to_parent: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut parents_with_children: std::collections::HashSet<String> =
        std::collections::HashSet::new();

    if has_sqlite_table(db, "session_parent_links") {
        let mut stmt = db.prepare(
            "SELECT child_asid, parent_asid, task_id FROM session_parent_links LIMIT 4000",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        for item in rows {
            let (child, parent, task_id) = item?;
            if !child.is_empty() && !parent.is_empty() && child != parent {
                out.parents.insert(child, parent.clone());
                parents_with_children.insert(parent.clone());
                if let Some(tid) = task_id.filter(|s| !s.is_empty()) {
                    task_to_parent.entry(tid).or_insert(parent);
                }
            }
        }
    }

    if !has_sqlite_table(db, "task_attempts") {
        return Ok(out);
    }

    #[derive(Clone)]
    struct Row {
        agent: String,
        asid: String,
        ended_ms: Option<i64>,
        end_reason: Option<String>,
    }

    let mut by_task: Vec<(String, Vec<Row>)> = Vec::new();
    {
        let mut stmt = db.prepare(
            "SELECT task_id, agent, asid, ended_ms, end_reason \
             FROM task_attempts \
             WHERE asid IS NOT NULL AND asid != '' \
             ORDER BY task_id ASC, n ASC \
             LIMIT 8000",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                Row {
                    agent: r.get::<_, String>(1)?,
                    asid: r.get::<_, String>(2)?,
                    ended_ms: r.get::<_, Option<i64>>(3)?,
                    end_reason: r.get::<_, Option<String>>(4)?,
                },
            ))
        })?;
        for item in rows {
            let (task_id, row) = item?;
            if let Some(last) = by_task.last_mut().filter(|(tid, _)| *tid == task_id) {
                if !last.1.iter().any(|existing| existing.asid == row.asid) {
                    last.1.push(row);
                }
            } else {
                by_task.push((task_id, vec![row]));
            }
        }
    }

    let has_tasks = has_sqlite_table(db, "tasks");
    for (task_id, attempts) in by_task {
        if attempts.is_empty() {
            continue;
        }
        let own_asids: std::collections::HashSet<&str> =
            attempts.iter().map(|r| r.asid.as_str()).collect();
        let mut external_parent = task_to_parent
            .get(&task_id)
            .filter(|p| !own_asids.contains(p.as_str()))
            .cloned()
            .or_else(|| {
                attempts.iter().find_map(|r| {
                    out.parents
                        .get(&r.asid)
                        .filter(|p| !own_asids.contains(p.as_str()))
                        .cloned()
                })
            });
        if external_parent.is_none() && has_tasks {
            external_parent = db
                .query_row(
                    "SELECT json_extract(p.binding, '$.asid') \
                     FROM tasks t \
                     JOIN tasks p ON p.id = t.parent_task_id \
                     WHERE t.id = ?1 AND json_extract(p.binding, '$.kind') = 'agent_session'",
                    [&task_id],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()
                .ok()
                .flatten()
                .flatten()
                .filter(|p| !p.is_empty() && !own_asids.contains(p.as_str()));
            if external_parent.is_none() && has_sqlite_table(db, "orchestration_runs") {
                external_parent = db
                    .query_row(
                        "SELECT COALESCE( \
                           NULLIF(json_extract(r.state_json, '$.coder_asid'), ''), \
                           NULLIF(json_extract(r.request, '$.asid'), ''), \
                           NULLIF(json_extract(r.request, '$.session_id'), ''), \
                           (SELECT json_extract(p.binding, '$.asid') FROM tasks p \
                            WHERE p.id = COALESCE(json_extract(r.state_json, '$.lead_task_id'), r.task_id) \
                              AND json_extract(p.binding, '$.kind') = 'agent_session') \
                         ) \
                         FROM tasks t \
                         JOIN orchestration_runs r ON r.id = t.run_id \
                         WHERE t.id = ?1",
                        [&task_id],
                        |r| r.get::<_, Option<String>>(0),
                    )
                    .optional()
                    .ok()
                    .flatten()
                    .flatten()
                    .filter(|p| !p.is_empty() && !own_asids.contains(p.as_str()));
            }
        }

        // Canonical session of `task_id`: latest live -> latest completed ->
        // latest owning children -> first attempt (`n = 1`).
        let canonical_idx = attempts
            .iter()
            .rposition(|r| r.ended_ms.is_none())
            .or_else(|| {
                attempts
                    .iter()
                    .rposition(|r| r.end_reason.as_deref() == Some("completed"))
            })
            .or_else(|| {
                attempts
                    .iter()
                    .rposition(|r| parents_with_children.contains(&r.asid))
            })
            .unwrap_or(0);
        let canonical_asid = attempts[canonical_idx].asid.clone();

        if let Some(ext_parent) = external_parent {
            for (idx, row) in attempts.iter().enumerate() {
                if idx != canonical_idx
                    && row.asid != canonical_asid
                    && row.ended_ms.is_some()
                    && row.end_reason.as_deref() != Some("completed")
                    && !parents_with_children.contains(&row.asid)
                {
                    out.parents.remove(&row.asid);
                    out.superseded_dead.insert(
                        (row.agent.to_ascii_lowercase(), row.asid.clone()),
                        canonical_asid.clone(),
                    );
                } else if !would_create_parent_cycle(&out.parents, &row.asid, &ext_parent) {
                    out.parents
                        .entry(row.asid.clone())
                        .or_insert_with(|| ext_parent.clone());
                }
            }
            continue;
        }

        if attempts.len() < 2 {
            continue;
        }
        for (idx, row) in attempts.iter().enumerate() {
            if idx == canonical_idx || row.asid == canonical_asid {
                continue;
            }
            let dead_empty = row.ended_ms.is_some()
                && row.end_reason.as_deref() != Some("completed")
                && !parents_with_children.contains(&row.asid);
            if dead_empty {
                out.parents.remove(&row.asid);
                out.superseded_dead.insert(
                    (row.agent.to_ascii_lowercase(), row.asid.clone()),
                    canonical_asid.clone(),
                );
            } else if !would_create_parent_cycle(&out.parents, &row.asid, &canonical_asid) {
                out.parents
                    .entry(row.asid.clone())
                    .or_insert_with(|| canonical_asid.clone());
            }
        }
    }

    // Collapse completed historical Shepherd quality-gate sessions (`action:<run>:review%`
    // and `action:<run>:verify%`/`reverify%`/`recheck%`) so multi-round reviews on the
    // same Lead conversation keep only the single newest review/verify session visible
    // and hide older superseded rounds from root/child session listings.
    if has_tasks && has_sqlite_table(db, "orchestration_runs") {
        let mut gate_stmt = db.prepare(
            "SELECT t.id, t.state, COALESCE(t.client_ref, ''), \
                    COALESCE( \
                      NULLIF(json_extract(r.state_json, '$.coder_asid'), ''), \
                      NULLIF(json_extract(r.request, '$.asid'), ''), \
                      NULLIF(json_extract(r.request, '$.session_id'), '') \
                    ) AS lead_asid, \
                    a.agent, a.asid \
             FROM tasks t \
             JOIN orchestration_runs r ON r.id = t.run_id \
             JOIN task_attempts a ON a.task_id = t.id \
             WHERE t.origin = 'device' \
               AND ( \
                 t.client_ref LIKE 'action:%:review%' \
                 OR t.client_ref LIKE 'action:%:verify%' \
                 OR t.client_ref LIKE 'action:%:reverify%' \
                 OR t.client_ref LIKE 'action:%:recheck%' \
               ) \
               AND a.asid IS NOT NULL AND a.asid != '' \
             ORDER BY t.updated_ms DESC, t.rowid DESC, a.n DESC \
             LIMIT 2000",
        )?;
        let gate_rows = gate_stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        let mut newest_gate_session: std::collections::HashMap<(String, &'static str), String> =
            std::collections::HashMap::new();
        for item in gate_rows {
            let (_tid, state, cref, lead_asid, agent, asid) = item?;
            if lead_asid.is_empty() || asid == lead_asid {
                continue;
            }
            let kind = if cref.contains(":review") {
                "review"
            } else {
                "verify"
            };
            let key = (lead_asid.clone(), kind);
            match newest_gate_session.get(&key) {
                None => {
                    newest_gate_session.insert(key, asid);
                }
                Some(canonical_gate_asid)
                    if canonical_gate_asid != &asid
                        && matches!(state.as_str(), "done" | "cancelled")
                        && !parents_with_children.contains(&asid) =>
                {
                    out.parents.remove(&asid);
                    out.superseded_dead.insert(
                        (agent.to_ascii_lowercase(), asid),
                        canonical_gate_asid.clone(),
                    );
                }
                _ => {}
            }
        }
    }

    Ok(out)
}

pub(crate) async fn all_session_parents(
    db: &SqliteStore,
) -> anyhow::Result<std::collections::HashMap<String, String>> {
    db.call(|db| Ok(resolve_attempt_topology(db)?.parents))
        .await
}

/// Empty failed/superseded takeover attempt sessions `(agent_lower, dead_asid) -> canonical_asid`
/// that must not appear as duplicate root rows in App, Desktop, or MCP listings.
pub(crate) async fn superseded_attempt_sessions(
    db: &SqliteStore,
) -> anyhow::Result<std::collections::HashMap<(String, String), String>> {
    db.call(|db| Ok(resolve_attempt_topology(db)?.superseded_dead))
        .await
}

#[cfg(test)]
mod tests {
    use crate::tasks::domain::{
        PrincipalKind, Task, TaskBinding, TaskId, TaskKind, TaskOrigin, TaskPrincipal, TaskState,
    };
    use crate::{test_device, test_state, AppState};

    async fn insert(state: &AppState, parent: Option<TaskId>) -> TaskId {
        state
            .tasks
            .insert_for_test(&Task {
                id: TaskId::new(),
                kind: TaskKind::Delegation,
                goal: "bounded work".into(),
                cwd: None,
                binding: TaskBinding::None,
                state: TaskState::Working,
                summary: None,
                exit_code: None,
                created_by: TaskPrincipal {
                    kind: PrincipalKind::Device,
                    id: "owner".into(),
                },
                created_ms: 1,
                updated_ms: 1,
                seq: 0,
                parent,
                origin: TaskOrigin::Device,
                label: None,
                requester_name: None,
                session_title: None,
                mentions: vec![],
                client_ref: None,
                requester_server_id: None,
                reopened_ms: None,
                reopen_count: 0,
            })
            .await
    }

    /// Children delegated before the run bound its root (a recovered
    /// binding) join the run with it; one already filed elsewhere stays.
    #[tokio::test]
    async fn binding_a_root_files_the_tasks_already_under_it() {
        let state = test_state("admin", vec![test_device("owner", "token")]);
        let start = serde_json::from_value(serde_json::json!({
            "client_ref": "request-1",
            "goal": "bounded work",
            "cwd": "/work",
            "coordinator": "opencode",
        }))
        .unwrap();
        let (run, _) = super::reserve(&state.db, "owner".into(), start)
            .await
            .unwrap();
        let root = insert(&state, None).await;
        let child = insert(&state, Some(root.clone())).await;
        let grandchild = insert(&state, Some(child.clone())).await;
        let filed = insert(&state, Some(root.clone())).await;
        let under_filed = insert(&state, Some(filed.clone())).await;
        state.tasks.assign_run(&filed, "run-other").await.unwrap();

        super::set_task_id(&state.db, run.id.clone(), root.0.clone())
            .await
            .unwrap();

        for task in [&root, &child, &grandchild] {
            assert_eq!(
                state.tasks.run_of(task).await.unwrap().as_deref(),
                Some(run.id.as_str())
            );
        }
        assert_eq!(
            state.tasks.run_of(&filed).await.unwrap().as_deref(),
            Some("run-other")
        );
        // Another run's subtree is not entered.
        assert_eq!(state.tasks.run_of(&under_filed).await.unwrap(), None);

        // Nor through a root that is another run's.
        let start = serde_json::from_value(serde_json::json!({
            "client_ref": "request-2",
            "goal": "bounded work",
            "cwd": "/work",
            "coordinator": "opencode",
        }))
        .unwrap();
        let (second, _) = super::reserve(&state.db, "owner".into(), start)
            .await
            .unwrap();
        super::set_task_id(&state.db, second.id.clone(), filed.0.clone())
            .await
            .unwrap();
        assert_eq!(state.tasks.run_of(&under_filed).await.unwrap(), None);
    }

    #[tokio::test]
    async fn multi_attempt_topology_hides_dead_quota_attempts_folds_prior_lead_and_keeps_bot_parent(
    ) {
        let state = test_state("admin", vec![test_device("owner", "token")]);
        // Lead task `t_lead` has attempt 1 (`d242d764`, owning 1 child Bot `bot_a1`)
        // plus 3 dead 3-second quota/failed takeover attempts (`ee37dda4`, `d16db9b7`, `e2c84419`).
        super::record_session_parent(
            &state.db,
            "bot_a1".into(),
            "d242d764".into(),
            Some("t_bot_failover".into()),
            10,
        )
        .await
        .unwrap();
        state
            .db
            .call(|c| {
                for (n, asid, reason) in [
                    (1, "d242d764", "quota"),
                    (2, "ee37dda4", "quota"),
                    (3, "d16db9b7", "failed"),
                    (4, "e2c84419", "quota"),
                ] {
                    c.execute(
                        "INSERT INTO task_attempts(task_id, n, agent, asid, started_ms, ended_ms, end_reason) \
                         VALUES('t_lead', ?1, 'claude', ?2, ?3, ?4, ?5)",
                        rusqlite::params![n, asid, n * 10, n * 10 + 3, reason],
                    )?;
                }
                // Child Bot `t_bot_failover` failed over from `bot_a1` (ended) to live `bot_a2`.
                c.execute(
                    "INSERT INTO task_attempts(task_id, n, agent, asid, started_ms, ended_ms, end_reason) \
                     VALUES('t_bot_failover', 1, 'claude', 'bot_a1', 10, 15, 'quota')",
                    [],
                )?;
                c.execute(
                    "INSERT INTO task_attempts(task_id, n, agent, asid, started_ms, ended_ms, end_reason) \
                     VALUES('t_bot_failover', 2, 'opencode', 'bot_a2', 16, NULL, NULL)",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let dead = super::superseded_attempt_sessions(&state.db).await.unwrap();
        let parents = super::all_session_parents(&state.db).await.unwrap();

        // All 3 dead quota-failed takeover attempts of `t_lead` are hidden and mapped to `d242d764`,
        // while `d242d764` itself remains the sole root session!
        for dead_asid in ["ee37dda4", "d16db9b7", "e2c84419"] {
            assert_eq!(
                dead.get(&("claude".into(), dead_asid.into()))
                    .map(String::as_str),
                Some("d242d764"),
                "expected {dead_asid} in superseded_attempt_sessions: {dead:?}"
            );
        }
        assert!(!dead.contains_key(&("claude".into(), "d242d764".into())));
        assert!(!parents.contains_key("d242d764"));

        // Child Bot failover: `bot_a2` inherits `parent_asid = d242d764` (never leaks to root!),
        // and dead `bot_a1` is marked superseded and excluded from `all_session_parents`.
        assert_eq!(parents.get("bot_a2").map(String::as_str), Some("d242d764"));
        assert!(!parents.contains_key("bot_a1"));
        assert_eq!(
            dead.get(&("claude".into(), "bot_a1".into()))
                .map(String::as_str),
            Some("bot_a2")
        );

        // Same-session resumed child Bot (`bot_resume` cancelled in attempt 1, then resumed live
        // in attempt 2 on the exact same `asid`) stays visible under `d242d764` and is never
        // marked superseded by itself.
        super::record_session_parent(
            &state.db,
            "bot_resume".into(),
            "d242d764".into(),
            Some("t_bot_resume".into()),
            18,
        )
        .await
        .unwrap();
        state
            .db
            .call(|c| {
                c.execute(
                    "INSERT INTO task_attempts(task_id, n, agent, asid, started_ms, ended_ms, end_reason) \
                     VALUES('t_bot_resume', 1, 'grok', 'bot_resume', 18, 25, 'cancelled')",
                    [],
                )?;
                c.execute(
                    "INSERT INTO task_attempts(task_id, n, agent, asid, started_ms, ended_ms, end_reason) \
                     VALUES('t_bot_resume', 2, 'grok', 'bot_resume', 26, NULL, NULL)",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let resumed_dead = super::superseded_attempt_sessions(&state.db).await.unwrap();
        let resumed_parents = super::all_session_parents(&state.db).await.unwrap();
        assert!(!resumed_dead.contains_key(&("grok".into(), "bot_resume".into())));
        assert_eq!(
            resumed_parents.get("bot_resume").map(String::as_str),
            Some("d242d764")
        );

        // Now `attempt 5` (`codex_live`) takes over `t_lead` live:
        // `d242d764` (which owns child Bots) folds under `codex_live` (`parent_id = codex_live`),
        // and `codex_live` becomes the single root session!
        state
            .db
            .call(|c| {
                c.execute(
                    "INSERT INTO task_attempts(task_id, n, agent, asid, started_ms, ended_ms, end_reason) \
                     VALUES('t_lead', 5, 'codex', 'codex_live', 60, NULL, NULL)",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let dead_after = super::superseded_attempt_sessions(&state.db).await.unwrap();
        let parents_after = super::all_session_parents(&state.db).await.unwrap();
        assert!(!parents_after.contains_key("codex_live"));
        assert_eq!(
            parents_after.get("d242d764").map(String::as_str),
            Some("codex_live")
        );
        for dead_asid in ["ee37dda4", "d16db9b7", "e2c84419"] {
            assert_eq!(
                dead_after
                    .get(&("claude".into(), dead_asid.into()))
                    .map(String::as_str),
                Some("codex_live")
            );
        }
    }
}
