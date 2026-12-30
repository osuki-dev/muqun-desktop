//! `muqun-gateway bots`: inspect and rebind Named Bots directly against the
//! Gateway's SQLite WAL store without restarting a live running daemon or
//! advancing `muqun_schema`.

use std::sync::Arc;

use anyhow::{bail, Context as _};
use clap::Subcommand;
use rusqlite::{params, OptionalExtension};
use serde::Serialize;

use crate::orchestration::bots::{name_key, normalize_patch, BotPatch};
use crate::orchestration::ReviewerSpec;
use crate::platform::store::sqlite::SqliteStore;

#[derive(Subcommand)]
pub(crate) enum BotsCommand {
    /// List configured Named Bots and their active resident sessions.
    List {
        /// Print the Bots list as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Atomically rebind an existing Named Bot to a specific agent session.
    Bind {
        /// Bot id (`b_...`) or current Bot name (case-insensitive).
        bot: String,
        /// Target agent session id (`asid`) to bind as the Bot's active home.
        #[arg(long)]
        asid: String,
        /// Agent id that owns `asid` (for example `pi`, `codex`, `opencode`).
        #[arg(long)]
        agent: String,
        /// Optional new display name for the Bot.
        #[arg(long)]
        name: Option<String>,
        /// Optional new role text for the Bot.
        #[arg(long)]
        role: Option<String>,
        /// Optional model id override (`provider/model` or `model`).
        #[arg(long)]
        model: Option<String>,
        /// Optional reasoning/effort variant override.
        #[arg(long)]
        variant: Option<String>,
        /// Optional working directory (`cwd`) for `bot_homes`.
        #[arg(long)]
        cwd: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct BotSummary {
    pub id: String,
    pub name: String,
    pub role: String,
    pub spec: ReviewerSpec,
    pub active_agent: Option<String>,
    pub active_asid: Option<String>,
    pub cwd: Option<String>,
    pub rev: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct BindArgs {
    pub bot: String,
    pub asid: String,
    pub agent: String,
    pub name: Option<String>,
    pub role: Option<String>,
    pub model: Option<String>,
    pub variant: Option<String>,
    pub cwd: Option<String>,
}

/// Open the Gateway SQLite store WITHOUT applying any migrations (`&[]`) so
/// running `muqun-gateway bots` against a live older daemon never advances
/// `muqun_schema` ahead of the running process.
fn open_store_no_migrate() -> anyhow::Result<Arc<SqliteStore>> {
    let config = crate::load_config(None)?;
    let state = crate::state_dir()?;
    let key = crate::platform::store::db_key::key_for(&config.store, &state)?;
    SqliteStore::open(&crate::platform::store::store_db_path(&state), key, &[])
}

fn table_exists(db: &rusqlite::Connection, table: &str) -> rusqlite::Result<bool> {
    Ok(db
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1 LIMIT 1",
            [table],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn json_col<T: serde::de::DeserializeOwned>(at: usize, raw: String) -> rusqlite::Result<T> {
    serde_json::from_str(&raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(at, rusqlite::types::Type::Text, Box::new(error))
    })
}

pub(crate) async fn list_bots(db: &SqliteStore) -> anyhow::Result<Vec<BotSummary>> {
    db.call(|db| {
        if !table_exists(db, "bots")? {
            return Ok(Vec::new());
        }
        let has_homes = table_exists(db, "bot_homes")?;
        let mut stmt =
            db.prepare("SELECT id, name, role, spec, rev FROM bots ORDER BY name_key")?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    json_col::<ReviewerSpec>(3, r.get(3)?)?,
                    r.get::<_, i64>(4)? as u64,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut out = Vec::with_capacity(rows.len());
        for (id, name, role, spec, rev) in rows {
            let (active_agent, active_asid, cwd) = if has_homes {
                match db
                    .query_row(
                        "SELECT agent_id, asid, cwd FROM bot_homes WHERE bot_id=?1",
                        [&id],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                            ))
                        },
                    )
                    .optional()?
                {
                    Some((agent_id, asid, cwd)) => (
                        Some(agent_id),
                        Some(asid),
                        (!cwd.trim().is_empty()).then_some(cwd),
                    ),
                    None => (None, None, None),
                }
            } else {
                (None, None, None)
            };
            out.push(BotSummary {
                id,
                name,
                role,
                spec,
                active_agent,
                active_asid,
                cwd,
                rev,
            });
        }
        Ok(out)
    })
    .await
}

pub(crate) async fn bind_bot(db: &SqliteStore, args: BindArgs) -> anyhow::Result<BotSummary> {
    let asid = args.asid.trim().to_owned();
    if asid.is_empty() || asid.chars().any(char::is_control) {
        bail!("--asid must be a non-empty session id");
    }
    let agent = args.agent.trim().to_owned();
    if !crate::tasks::service::valid_name(&agent) {
        bail!("--agent must be a valid agent identifier");
    }
    let cwd_override = args
        .cwd
        .as_deref()
        .and_then(|raw| crate::agents::directories::expand_directory_param(Some(raw)))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let bot_query = args.bot.clone();
    let req_name = args.name.clone();
    let req_role = args.role.clone();
    let req_model = args.model.clone();
    let req_variant = args.variant.clone();

    db.call(move |db| {
        let tx = db.transaction()?;
        if !table_exists(&tx, "bots")? {
            bail!("Bot not found: {bot_query}");
        }
        let lookup_key = name_key(&bot_query);
        let found: Option<(String, String, String, String, String, i64)> = tx
            .query_row(
                "SELECT id, name, name_key, role, spec, rev FROM bots WHERE id=?1",
                [bot_query.trim()],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .optional()?
            .or(tx
                .query_row(
                    "SELECT id, name, name_key, role, spec, rev FROM bots WHERE name_key=?1",
                    [&lookup_key],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                        ))
                    },
                )
                .optional()?);

        let Some((bot_id, stored_name, stored_name_key, stored_role, raw_spec, stored_rev)) = found
        else {
            bail!("Bot not found: {bot_query}");
        };
        let stored_spec: ReviewerSpec =
            serde_json::from_str(&raw_spec).context("stored Bot spec is invalid JSON")?;

        let same_agent = stored_spec.agent.eq_ignore_ascii_case(&agent);
        let final_model = match req_model {
            Some(m) => {
                let t = m.trim();
                (!t.is_empty()).then(|| t.to_owned())
            }
            None if same_agent => stored_spec.model.clone(),
            None => None,
        };
        let final_variant = match req_variant {
            Some(v) => {
                let t = v.trim();
                (!t.is_empty()).then(|| t.to_owned())
            }
            None => stored_spec.variant.clone(),
        };
        let candidate_spec = ReviewerSpec {
            agent: agent.clone(),
            model: final_model,
            variant: final_variant,
            machine: stored_spec.machine.clone(),
        };

        let validated = normalize_patch(BotPatch {
            name: req_name,
            role: req_role,
            spec: Some(candidate_spec),
            fallback: None,
            default_shepherd: None,
            base_rev: None,
        })
        .map_err(|invalid| anyhow::anyhow!("{}", invalid.message()))?;

        let final_name = validated.name.unwrap_or(stored_name);
        let final_name_key = name_key(&final_name);
        let final_role = validated.role.unwrap_or(stored_role);
        let final_spec = validated.spec.expect("spec set above");

        if final_name_key != stored_name_key {
            let conflict: Option<String> = tx
                .query_row(
                    "SELECT id FROM bots WHERE name_key=?1 AND id != ?2",
                    params![final_name_key, bot_id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(other_id) = conflict {
                bail!("Bot name `{final_name}` is already held by `{other_id}`");
            }
        }

        let new_rev = (stored_rev as u64).saturating_add(1);
        let now = crate::tasks::domain::now_ms() as i64;

        tx.execute(
            "UPDATE bots
             SET name=?1, name_key=?2, role=?3, spec=?4, rev=?5, updated_ms=?6, updated_by=?7
             WHERE id=?8",
            params![
                final_name,
                final_name_key,
                final_role,
                serde_json::to_string(&final_spec)?,
                new_rev as i64,
                now,
                "cli:bots-bind",
                bot_id,
            ],
        )?;

        let has_homes = table_exists(&tx, "bot_homes")?;
        let has_sessions = table_exists(&tx, "bot_sessions")?;
        let has_agent_homes = table_exists(&tx, "bot_agent_homes")?;
        let has_aliases = table_exists(&tx, "bot_name_aliases")?;
        let has_handoffs = table_exists(&tx, "bot_pending_handoffs")?;

        let old_home: Option<(String, String, String, i64, i64)> = if has_homes {
            tx.query_row(
                "SELECT agent_id, asid, cwd, role_rev, updated_ms FROM bot_homes WHERE bot_id=?1",
                [&bot_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                    ))
                },
            )
            .optional()?
        } else {
            None
        };

        let final_cwd = cwd_override
            .or_else(|| {
                old_home
                    .as_ref()
                    .map(|(_, _, cwd, _, _)| cwd.clone())
                    .filter(|c| !c.trim().is_empty())
            })
            .unwrap_or_default();

        if has_sessions {
            if let Some((old_agent, old_asid, _, old_role_rev, old_updated)) = &old_home {
                tx.execute(
                    "INSERT OR IGNORE INTO bot_sessions(agent_id, asid, bot_id, bot_name, role_rev, updated_ms)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                    params![old_agent, old_asid, bot_id, final_name, old_role_rev, old_updated],
                )?;
            }
            tx.execute(
                "UPDATE bot_sessions SET bot_name=?1 WHERE bot_id=?2",
                params![final_name, bot_id],
            )?;
            tx.execute(
                "INSERT INTO bot_sessions(agent_id, asid, bot_id, bot_name, role_rev, updated_ms)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(agent_id, asid) DO UPDATE SET
                   bot_id=excluded.bot_id,
                   bot_name=excluded.bot_name,
                   role_rev=excluded.role_rev,
                   updated_ms=excluded.updated_ms",
                params![agent, asid, bot_id, final_name, new_rev as i64, now],
            )?;
        }

        let effective_ms = if has_agent_homes {
            let max_other: Option<i64> = tx
                .query_row(
                    "SELECT MAX(updated_ms) FROM bot_agent_homes WHERE bot_id=?1 AND asid != ?2",
                    params![bot_id, asid],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            max_other.map_or(now, |m| now.max(m.saturating_add(1)))
        } else {
            now
        };

        if has_homes {
            tx.execute(
                "INSERT INTO bot_homes(bot_id, agent_id, asid, cwd, role_rev, updated_ms)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(bot_id) DO UPDATE SET
                   agent_id=excluded.agent_id,
                   asid=excluded.asid,
                   cwd=excluded.cwd,
                   role_rev=excluded.role_rev,
                   updated_ms=excluded.updated_ms",
                params![bot_id, agent, asid, final_cwd, new_rev as i64, effective_ms],
            )?;
        }

        if has_agent_homes {
            if let Some((old_agent, old_asid, old_cwd, old_role_rev, old_updated)) = &old_home {
                tx.execute(
                    "INSERT OR IGNORE INTO bot_agent_homes(
                         bot_id, agent_id_key, agent_id, asid, cwd, role_rev, updated_ms
                     ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        bot_id,
                        old_agent.to_ascii_lowercase(),
                        old_agent,
                        old_asid,
                        old_cwd,
                        old_role_rev,
                        old_updated,
                    ],
                )?;
            }
            tx.execute(
                "INSERT INTO bot_agent_homes(
                     bot_id, agent_id_key, agent_id, asid, cwd, role_rev, updated_ms
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(bot_id, agent_id_key) DO UPDATE SET
                   agent_id=excluded.agent_id,
                   asid=excluded.asid,
                   cwd=excluded.cwd,
                   role_rev=excluded.role_rev,
                   updated_ms=excluded.updated_ms",
                params![
                    bot_id,
                    agent.to_ascii_lowercase(),
                    agent,
                    asid,
                    final_cwd,
                    new_rev as i64,
                    effective_ms,
                ],
            )?;
        }

        if has_aliases {
            tx.execute(
                "INSERT OR IGNORE INTO bot_name_aliases(bot_id, name_key) VALUES(?1, ?2)",
                params![bot_id, stored_name_key],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO bot_name_aliases(bot_id, name_key) VALUES(?1, ?2)",
                params![bot_id, final_name_key],
            )?;
        }

        if has_handoffs {
            tx.execute("DELETE FROM bot_pending_handoffs WHERE asid=?1", [&asid])?;
        }

        for route_table in ["agent_session_routes", "session_routes"] {
            if table_exists(&tx, route_table)? {
                tx.execute(
                    &format!(
                        "INSERT OR REPLACE INTO {route_table}(asid, agent_id, updated_ms) \
                         VALUES(?1, ?2, ?3)"
                    ),
                    params![asid, agent, now],
                )?;
            }
        }

        tx.commit()?;

        Ok(BotSummary {
            id: bot_id,
            name: final_name,
            role: final_role,
            spec: final_spec,
            active_agent: Some(agent),
            active_asid: Some(asid),
            cwd: (!final_cwd.trim().is_empty()).then_some(final_cwd),
            rev: new_rev,
        })
    })
    .await
}

pub(crate) async fn run(command: BotsCommand) -> anyhow::Result<()> {
    let db = open_store_no_migrate()?;
    match command {
        BotsCommand::List { json } => {
            let bots = list_bots(&db).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&bots)?);
            } else if bots.is_empty() {
                println!("No Named Bots configured.");
            } else {
                for b in &bots {
                    let model = b.spec.model.as_deref().unwrap_or("-");
                    let variant = b.spec.variant.as_deref().unwrap_or("-");
                    let active_agent = b.active_agent.as_deref().unwrap_or("-");
                    let active_asid = b.active_asid.as_deref().unwrap_or("-");
                    let cwd = b.cwd.as_deref().unwrap_or("-");
                    let role = b
                        .role
                        .lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty())
                        .unwrap_or("-");
                    println!(
                        "{}  name={}  rev={}  spec={}/{}/{}  active={}:{}  cwd={}  role={}",
                        b.id,
                        b.name,
                        b.rev,
                        b.spec.agent,
                        model,
                        variant,
                        active_agent,
                        active_asid,
                        cwd,
                        role
                    );
                }
            }
        }
        BotsCommand::Bind {
            bot,
            asid,
            agent,
            name,
            role,
            model,
            variant,
            cwd,
        } => {
            let summary = bind_bot(
                &db,
                BindArgs {
                    bot,
                    asid,
                    agent,
                    name,
                    role,
                    model,
                    variant,
                    cwd,
                },
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::store::sqlite::{Migration, ALL_MIGRATIONS};

    #[tokio::test]
    async fn bind_on_v2_schema_preserves_schema_version_and_prior_session() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("gateway.sqlite3");

        // Create a v2-only orchestration_bots schema (no bot_agent_homes,
        // bot_name_aliases, or bot_pending_handoffs) + agent_session_routes.
        let v2_bots = Migration {
            namespace: crate::orchestration::bots::store::MIGRATION.namespace,
            steps: &crate::orchestration::bots::store::MIGRATION.steps[..2],
        };
        let setup = SqliteStore::open(
            &db_path,
            None,
            &[v2_bots, crate::agents::runtime::SESSION_ROUTES_MIGRATION],
        )
        .unwrap();

        setup
            .call(|db| {
                db.execute(
                    "INSERT INTO bots(id,name,name_key,role,spec,fallback,rev,updated_ms,updated_by)
                     VALUES('b_00000000000000000000000000000001','woolen','woolen','Old role',
                            '{\"agent\":\"opencode\",\"model\":\"anthropic/claude\",\"variant\":\"high\"}','[]',2,100,'dev')",
                    [],
                )?;
                db.execute(
                    "INSERT INTO bot_homes(bot_id,agent_id,asid,cwd,role_rev,updated_ms)
                     VALUES('b_00000000000000000000000000000001','opencode','old-ses-1','/old/dir',2,100)",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        drop(setup);

        // Open with empty migrations slice, exactly as the CLI does.
        let cli_db = SqliteStore::open(&db_path, None, &[]).unwrap();
        let listed = list_bots(&cli_db).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "woolen");
        assert_eq!(listed[0].active_asid.as_deref(), Some("old-ses-1"));

        let rebound = bind_bot(
            &cli_db,
            BindArgs {
                bot: "woolen".into(),
                asid: "a44feb0f-97fc-48c8-8ee4-8ae34537f1f3".into(),
                agent: "pi".into(),
                name: Some("My pi".into()),
                role: None,
                model: None,
                variant: None,
                cwd: Some("/home/test".into()),
            },
        )
        .await
        .unwrap();

        assert_eq!(rebound.id, "b_00000000000000000000000000000001");
        assert_eq!(rebound.name, "My pi");
        assert_eq!(rebound.spec.agent, "pi");
        assert_eq!(rebound.spec.model, None);
        assert_eq!(rebound.spec.variant.as_deref(), Some("high"));
        assert_eq!(rebound.active_agent.as_deref(), Some("pi"));
        assert_eq!(
            rebound.active_asid.as_deref(),
            Some("a44feb0f-97fc-48c8-8ee4-8ae34537f1f3")
        );
        assert_eq!(rebound.cwd.as_deref(), Some("/home/test"));
        assert_eq!(rebound.rev, 3);

        // Verify schema version stayed at 2 (never advanced!) and old session was preserved.
        cli_db
            .call(|db| {
                let ver: i64 = db.query_row(
                    "SELECT version FROM muqun_schema WHERE namespace='orchestration_bots'",
                    [],
                    |r| r.get(0),
                )?;
                assert_eq!(ver, 2, "CLI bind must never advance muqun_schema");

                let old_preserved: i64 = db.query_row(
                    "SELECT COUNT(*) FROM bot_sessions WHERE agent_id='opencode' AND asid='old-ses-1'",
                    [],
                    |r| r.get(0),
                )?;
                assert_eq!(old_preserved, 1, "replaced session must stay in bot_sessions");

                let new_recorded: i64 = db.query_row(
                    "SELECT COUNT(*) FROM bot_sessions WHERE agent_id='pi' AND asid='a44feb0f-97fc-48c8-8ee4-8ae34537f1f3' AND bot_name='My pi'",
                    [],
                    |r| r.get(0),
                )?;
                assert_eq!(new_recorded, 1);

                let routed_agent: String = db.query_row(
                    "SELECT agent_id FROM agent_session_routes WHERE asid='a44feb0f-97fc-48c8-8ee4-8ae34537f1f3'",
                    [],
                    |r| r.get(0),
                )?;
                assert_eq!(routed_agent, "pi");
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn bind_on_full_v3_schema_updates_all_tables_and_clears_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("gateway.sqlite3");

        let setup = SqliteStore::open(&db_path, None, ALL_MIGRATIONS).unwrap();
        let created = crate::orchestration::bots::store::create(
            &setup,
            crate::orchestration::bots::normalize_new(crate::orchestration::bots::NewBot {
                name: "woolen".into(),
                role: "Helper".into(),
                spec: ReviewerSpec {
                    agent: "codex".into(),
                    model: Some("openai/gpt-5".into()),
                    variant: Some("medium".into()),
                    machine: None,
                },
                fallback: vec![],
                default_shepherd: false,
            })
            .unwrap(),
            "dev-1",
        )
        .await
        .unwrap();
        let bot = match created {
            crate::orchestration::bots::store::Wrote::Created(b) => b,
            other => panic!("unexpected: {other:?}"),
        };
        crate::orchestration::bots::store::set_bot_home(
            &setup,
            &bot.id,
            "codex",
            "codex-old-1",
            "/work/a",
            1,
        )
        .await
        .unwrap();
        crate::orchestration::bots::store::set_pending_handoff(
            &setup,
            "pi-target-1",
            &bot.id,
            "codex",
            "codex-old-1",
            "<handoff_context>stale</handoff_context>",
        )
        .await
        .unwrap();
        drop(setup);

        let cli_db = SqliteStore::open(&db_path, None, &[]).unwrap();
        let rebound = bind_bot(
            &cli_db,
            BindArgs {
                bot: "woolen".into(),
                asid: "pi-target-1".into(),
                agent: "pi".into(),
                name: Some("My pi".into()),
                role: Some("Personal assistant".into()),
                model: Some("anthropic/claude-opus".into()),
                variant: None,
                cwd: None,
            },
        )
        .await
        .unwrap();

        assert_eq!(rebound.name, "My pi");
        assert_eq!(rebound.role, "Personal assistant");
        assert_eq!(rebound.spec.agent, "pi");
        assert_eq!(rebound.spec.model.as_deref(), Some("anthropic/claude-opus"));
        assert_eq!(rebound.cwd.as_deref(), Some("/work/a"));
        assert_eq!(rebound.rev, 2);

        let bot_id = bot.id.clone();
        cli_db
            .call(move |db| {
                let agent_home: String = db.query_row(
                    "SELECT asid FROM bot_agent_homes WHERE bot_id=?1 AND agent_id_key='pi'",
                    [&bot_id],
                    |r| r.get(0),
                )?;
                assert_eq!(agent_home, "pi-target-1");

                let old_alias: i64 = db.query_row(
                    "SELECT COUNT(*) FROM bot_name_aliases WHERE bot_id=?1 AND name_key='woolen'",
                    [&bot_id],
                    |r| r.get(0),
                )?;
                let new_alias: i64 = db.query_row(
                    "SELECT COUNT(*) FROM bot_name_aliases WHERE bot_id=?1 AND name_key='my pi'",
                    [&bot_id],
                    |r| r.get(0),
                )?;
                assert_eq!(old_alias, 1);
                assert_eq!(new_alias, 1);

                let handoff_left: i64 = db.query_row(
                    "SELECT COUNT(*) FROM bot_pending_handoffs WHERE asid='pi-target-1'",
                    [],
                    |r| r.get(0),
                )?;
                assert_eq!(handoff_left, 0);
                Ok(())
            })
            .await
            .unwrap();
    }
}
