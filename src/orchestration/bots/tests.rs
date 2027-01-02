use std::sync::Arc;

use super::store::{self, Wrote};
use super::*;
use crate::platform::store::sqlite::SqliteStore;

fn db() -> Arc<SqliteStore> {
    let path = crate::test_state_dir().join(format!("bots-{}.sqlite3", uuid::Uuid::new_v4()));
    SqliteStore::open(&path, None, &[store::MIGRATION]).unwrap()
}

fn spec(agent: &str, model: Option<&str>) -> ReviewerSpec {
    ReviewerSpec {
        agent: agent.into(),
        model: model.map(Into::into),
        variant: None,
        machine: None,
    }
}

fn new(name: &str, agent: &str) -> NewBot {
    NewBot {
        name: name.into(),
        role: String::new(),
        spec: spec(agent, None),
        fallback: Vec::new(),
        default_shepherd: false,
    }
}

fn with_role(mut bot: NewBot, role: &str) -> NewBot {
    bot.role = role.into();
    bot
}

fn with_fallback(mut bot: NewBot, count: usize) -> NewBot {
    bot.fallback = (0..count)
        .map(|n| spec(&format!("agent{n}"), None))
        .collect();
    bot
}

fn patch_name(name: &str) -> BotPatch {
    BotPatch {
        name: Some(name.into()),
        ..BotPatch::default()
    }
}

fn patch_role(role: &str, base_rev: Option<u64>) -> BotPatch {
    BotPatch {
        role: Some(role.into()),
        base_rev,
        ..BotPatch::default()
    }
}

fn created(wrote: Wrote) -> Bot {
    match wrote {
        Wrote::Created(bot) => bot,
        other => panic!("expected Created, got {other:?}"),
    }
}

#[tokio::test]
async fn names_are_unique_ignoring_case_and_spaces() {
    let db = db();
    let a = created(
        store::create(&db, new("Émile", "claude"), "dev")
            .await
            .unwrap(),
    );
    let Wrote::NameTaken(holder) = store::create(&db, new("  émile ", "codex"), "dev")
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(holder.id, a.id);
    let b = created(
        store::create(&db, new("Rex", "codex"), "dev")
            .await
            .unwrap(),
    );
    let Wrote::NameTaken(_) = store::update(&db, &b.id, patch_name("ÉMILE"), "dev")
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(store::get(&db, &b.id).await.unwrap().unwrap().name, "Rex");
    assert_eq!(
        store::resolve(&db, "émile").await.unwrap().unwrap().id,
        a.id
    );
    assert_eq!(
        store::resolve(&db, &b.id).await.unwrap().unwrap().name,
        "Rex"
    );
}

#[test]
fn each_rule_refuses_what_it_names() {
    assert_eq!(normalize_new(new("", "claude")).unwrap_err(), Invalid::Name);
    assert_eq!(
        normalize_new(new(&"x".repeat(41), "claude")).unwrap_err(),
        Invalid::Name
    );
    assert_eq!(
        normalize_new(new("BOT", "claude")).unwrap_err(),
        Invalid::NameReserved
    );
    assert_eq!(
        normalize_new(new(&format!("b_{}", "a".repeat(32)), "claude")).unwrap_err(),
        Invalid::Name
    );
    assert_eq!(
        normalize_new(with_role(new("Ada", "claude"), &"r".repeat(2001))).unwrap_err(),
        Invalid::Role
    );
    assert_eq!(normalize_new(new("Ada", "")).unwrap_err(), Invalid::Spec);
    assert_eq!(
        normalize_new(with_fallback(new("Ada", "claude"), 5)).unwrap_err(),
        Invalid::Fallback
    );
}

#[test]
fn fallback_drops_the_bots_own_model_and_repeats() {
    let bot = NewBot {
        spec: spec("claude", Some("opus")),
        fallback: vec![
            spec("claude", Some("opus")),
            spec("codex", Some("gpt")),
            spec("CODEX", Some("GPT")),
        ],
        ..new("Ada", "claude")
    };
    assert_eq!(
        normalize_new(bot).unwrap().fallback,
        vec![spec("codex", Some("gpt"))]
    );
}

#[tokio::test]
async fn an_unchanged_update_adds_no_revision_and_a_stale_one_changes_nothing() {
    let db = db();
    let ada = created(
        store::create(&db, new("Ada", "claude"), "dev")
            .await
            .unwrap(),
    );
    assert_eq!(ada.rev, 1);
    let Wrote::Changed(changed) = store::update(&db, &ada.id, patch_role("x", Some(1)), "dev")
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!((changed.rev, changed.role.as_str()), (2, "x"));
    let Wrote::Unchanged(same) = store::update(&db, &ada.id, patch_role("x", None), "dev")
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(same.rev, 2);
    let Wrote::Conflict(stored) = store::update(&db, &ada.id, patch_role("y", Some(1)), "dev")
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!((stored.rev, stored.role.as_str()), (2, "x"));
    assert_eq!(store::get(&db, &ada.id).await.unwrap().unwrap(), stored);
}

#[tokio::test]
async fn the_thirty_third_bot_is_refused() {
    let db = db();
    for n in 0..32 {
        created(
            store::create(&db, new(&format!("Bot {n}"), "claude"), "dev")
                .await
                .unwrap(),
        );
    }
    assert_eq!(
        store::create(&db, new("Late", "claude"), "dev")
            .await
            .unwrap(),
        Wrote::TooMany
    );
    assert_eq!(store::list(&db).await.unwrap().len(), 32);
}

const BOTS: &str = "/api/orchestrations/bots";

fn state() -> crate::AppState {
    crate::test_state(
        "admin",
        vec![
            crate::test_device("owner", "token"),
            crate::test_device("other", "other-token"),
            crate::test_support::test_peer_device("peer", "peer-token"),
        ],
    )
}

async fn call(
    state: &crate::AppState,
    token: &str,
    method: &str,
    path: &str,
    body: serde_json::Value,
) -> (axum::http::StatusCode, serde_json::Value) {
    use tower::ServiceExt;
    let request = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    let response = super::super::routes::mount(crate::agents::routes::mount(axum::Router::new()))
        .with_state(state.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

mod routes {
    use axum::http::StatusCode;
    use serde_json::{json, Value};

    use super::super::{orchestration_bots_frame, BotsChange};
    use super::{call, state, BOTS};
    use crate::orchestration::events::OrchestrationEvent;

    #[tokio::test]
    async fn bots_round_trip_through_the_routes() {
        let s = state();
        let (st, ada) = call(
            &s,
            "token",
            "POST",
            BOTS,
            json!({"name":"Ada","role":"Reviews Rust.","spec":{"agent":"claude","model":"opus"}}),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        assert_eq!(ada["rev"], 1);
        assert!(ada["id"].as_str().unwrap().starts_with("b_"));
        let (_, listed) = call(&s, "token", "GET", BOTS, Value::Null).await;
        assert_eq!(listed["bots"], json!([ada.clone()]));
        let path = format!("{BOTS}/{}", ada["id"].as_str().unwrap());
        let (st, edited) = call(
            &s,
            "other-token",
            "PUT",
            &path,
            json!({"role":"Reviews Go.","base_rev":1}),
        )
        .await;
        assert_eq!(
            (st, edited["rev"].clone(), edited["role"].clone()),
            (StatusCode::OK, json!(2), json!("Reviews Go."))
        );
        let (st, del) = call(
            &s,
            "token",
            "POST",
            &format!("{path}/delete"),
            json!({"base_rev":2}),
        )
        .await;
        assert_eq!(
            (st, del),
            (StatusCode::OK, json!({"deleted": ada["id"], "rev": 3}))
        );
        assert_eq!(
            call(&s, "token", "GET", BOTS, Value::Null).await.1,
            json!({"bots": []})
        );
    }

    #[tokio::test]
    async fn a_stale_edit_or_a_name_taken_in_another_case_changes_nothing() {
        let s = state();
        let (_, ada) = call(
            &s,
            "token",
            "POST",
            BOTS,
            json!({"name":"Ada","spec":{"agent":"claude"}}),
        )
        .await;
        let ada_path = format!("{BOTS}/{}", ada["id"].as_str().unwrap());
        let (st, _) = call(
            &s,
            "token",
            "PUT",
            &ada_path,
            json!({"role":"Reviews Rust."}),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (_, rex) = call(
            &s,
            "token",
            "POST",
            BOTS,
            json!({"name":"Rex","spec":{"agent":"codex"}}),
        )
        .await;
        let rex_path = format!("{BOTS}/{}", rex["id"].as_str().unwrap());
        let snapshot = call(&s, "token", "GET", BOTS, Value::Null).await.1;
        let (st, body) = call(
            &s,
            "other-token",
            "PUT",
            &ada_path,
            json!({"role":"x","base_rev":1}),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(body["rev"], 2);
        assert_eq!(body["id"], ada["id"]);
        let (st, body) = call(&s, "token", "PUT", &rex_path, json!({"name":"ADA"})).await;
        assert_eq!(
            (st, body["error"]["code"].clone(), body["bot"]["id"].clone()),
            (StatusCode::CONFLICT, json!("name_taken"), ada["id"].clone())
        );
        let (st, body) = call(
            &s,
            "token",
            "POST",
            BOTS,
            json!({"name":"ada ","spec":{"agent":"codex"}}),
        )
        .await;
        assert_eq!(
            (st, body["error"]["code"].clone()),
            (StatusCode::CONFLICT, json!("name_taken"))
        );
        assert_eq!(
            call(&s, "token", "GET", BOTS, Value::Null).await.1,
            snapshot
        );
    }

    #[tokio::test]
    async fn invalid_bodies_and_peers_are_refused() {
        let s = state();
        let (st, _) = call(
            &s,
            "token",
            "POST",
            BOTS,
            json!({"name":"Ada","spec":{"agent":"claude","effort":"high"}}),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        let (st, _) = call(
            &s,
            "token",
            "POST",
            BOTS,
            json!({"name":"Ada","spec":{"agent":"claude"},"colour":1}),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        let (st, body) = call(
            &s,
            "token",
            "POST",
            BOTS,
            json!({"name":"bot","spec":{"agent":"claude"}}),
        )
        .await;
        assert_eq!(
            (st, body["error"]["code"].clone()),
            (StatusCode::BAD_REQUEST, json!("name_reserved"))
        );
        let (st, body) = call(
            &s,
            "token",
            "PUT",
            &format!("{BOTS}/b_{}", "0".repeat(32)),
            json!({"role":"x"}),
        )
        .await;
        assert_eq!(
            (st, body["error"]["code"].clone()),
            (StatusCode::NOT_FOUND, json!("bot_not_found"))
        );
        // A peer gateway may neither read nor change the Bots.
        for (method, path, body) in [
            ("GET", BOTS.to_owned(), Value::Null),
            (
                "POST",
                BOTS.to_owned(),
                json!({"name":"Ada","spec":{"agent":"claude"}}),
            ),
        ] {
            let (st, body) = call(&s, "peer-token", method, &path, body).await;
            assert_eq!(
                (st, body["error"]["code"].clone()),
                (StatusCode::FORBIDDEN, json!("peer_forbidden")),
                "{method}"
            );
        }
        assert_eq!(
            call(&s, "token", "GET", BOTS, Value::Null).await.1,
            json!({"bots": []})
        );
    }

    #[tokio::test]
    async fn each_change_is_announced_once_in_order() {
        let s = state();
        let mut rx = s.orchestration_events.subscribe();
        let (_, ada) = call(
            &s,
            "token",
            "POST",
            BOTS,
            json!({"name":"Ada","role":"Reviews Rust.","spec":{"agent":"claude"}}),
        )
        .await;
        let path = format!("{BOTS}/{}", ada["id"].as_str().unwrap());
        call(&s, "token", "PUT", &path, json!({"role":"Reviews Rust."})).await;
        call(&s, "token", "PUT", &path, json!({"role":"Reviews Go."})).await;
        call(&s, "token", "POST", &format!("{path}/delete"), json!({})).await;
        let mut kinds = Vec::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                OrchestrationEvent::Bots(BotsChange::Upsert(bot)) => {
                    kinds.push(("upsert", bot.rev))
                }
                OrchestrationEvent::Bots(BotsChange::Deleted { id, rev }) => {
                    assert_eq!(json!(id), ada["id"]);
                    kinds.push(("deleted", rev))
                }
                other => panic!("unexpected event {other:?}"),
            }
        }
        assert_eq!(kinds, [("upsert", 1), ("upsert", 2), ("deleted", 3)]);
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn the_bots_frame_carries_the_change_with_its_revision() {
        let frame: Value = serde_json::from_str(&orchestration_bots_frame(&BotsChange::Deleted {
            id: "b_1".into(),
            rev: 4,
        }))
        .unwrap();
        assert_eq!(
            frame,
            json!({"t":"orchestration","seq":4,"event":"orchestration.bots","data":{"change":"deleted","id":"b_1","rev":4}})
        );
    }
}

fn bot(name: &str, spec: ReviewerSpec) -> Bot {
    Bot {
        spec,
        ..bot_for_test(name, "unused")
    }
}

fn status(spec: ReviewerSpec, health: &str, remaining_pct: Option<u8>) -> CandidateStatus {
    CandidateStatus {
        spec,
        health: health.into(),
        reason: None,
        remaining_pct,
        resets_at_ms: None,
    }
}

fn keys(list: &[ReviewerSpec]) -> Vec<String> {
    list.iter().map(candidate_key).collect()
}

#[test]
fn two_bots_on_one_model_keep_their_names_and_share_quota() {
    let (ada, rex) = (
        bot("Ada", spec("claude", Some("opus"))),
        bot("Rex", spec("claude", Some("opus"))),
    );
    let low = status(spec("claude", Some("opus")), "healthy", Some(40));
    let entries = bot_entries(&[ada.clone(), rex.clone()], &[low]);
    assert_eq!(
        entries
            .iter()
            .map(|e| (e.name.as_str(), e.health.as_str(), e.remaining_pct))
            .collect::<Vec<_>>(),
        [("Ada", "healthy", Some(40)), ("Rex", "healthy", Some(40))]
    );
    let gone = status(spec("claude", Some("opus")), "exhausted", None);
    assert!(bot_entries(&[ada.clone(), rex.clone()], &[gone])
        .iter()
        .all(|e| e.health == "exhausted"));
    assert_eq!(allowed_agents(&[ada, rex]), vec!["claude".to_string()]);
}

#[test]
fn takeover_pools_put_the_bots_own_models_first_and_keep_the_tier() {
    use crate::orchestration::handoff::Pools;
    use crate::orchestration::kernel::types::Tier;
    let own = [spec("a", None), spec("b", None), spec("c", None)];
    let run = Pools {
        strong: vec![spec("s1", None)],
        fast: vec![spec("f1", None), spec("b", None)],
    };
    let fast = takeover_pools(&own, &run, Tier::Fast);
    assert_eq!(keys(&fast.fast), ["a|||", "b|||", "c|||", "f1|||"]);
    assert_eq!(fast.strong, run.strong);
    let strong = takeover_pools(&own, &run, Tier::Strong);
    assert_eq!(keys(&strong.strong), ["a|||", "b|||", "c|||", "s1|||"]);
    assert_eq!(strong.fast, run.fast);
}

#[tokio::test]
async fn multiple_bots_keep_distinct_persistent_homes_migrate_across_agents_and_report_back() {
    use crate::agents::domain::AgentSessionId;
    use crate::tasks::domain::TaskId;
    use crate::tasks::service::Outcome;
    use crate::test_support::FakeAgent;
    use axum::http::StatusCode;
    use serde_json::json;

    let s = state();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();

    let claude = FakeAgent::new("claude").with_sessions(&[("caller-a", 1), ("caller-b", 2)]);
    let claude_prompts = claude.prompts.clone();
    let claude_mgr = claude.manager();
    s.agent_runtime.attach_for_test(claude_mgr.clone()).await;

    let codex = FakeAgent::new("codex").with_sessions(&[("codex_new", 1)]);
    let codex_prompts = codex.prompts.clone();
    s.agent_runtime.attach_for_test(codex.manager()).await;

    let pi = FakeAgent::new("pi").with_sessions(&[("pi_new", 1)]);
    let pi_prompts = pi.prompts.clone();
    s.agent_runtime.attach_for_test(pi.manager()).await;

    s.agent_runtime
        .record_session_route("caller-a", "claude")
        .await;
    s.agent_runtime
        .record_session_route("caller-b", "claude")
        .await;

    // Create TWO named Bots (`Ada` on pi, `Rex` on codex) to verify multi-Bot isolation.
    let (st, ada) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({"name":"Ada","role":"Checks tests.","spec":{"agent":"pi"}}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let ada_id = ada["id"].as_str().unwrap().to_owned();

    let (st, rex) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({"name":"Rex","role":"Checks docs.","spec":{"agent":"codex"}}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let rex_id = rex["id"].as_str().unwrap().to_owned();

    // Dispatch from `caller-a` to both `Ada` and `Rex` concurrently.
    let (st, ada_d1) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{ada_id}/dispatch"),
        json!({"goal":"run unit tests","source_asid":"caller-a","cwd":cwd}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{ada_d1}");
    assert_eq!(ada_d1["status"], "started");
    let ada_asid_1 = ada_d1["asid"].as_str().unwrap().to_owned();
    let ada_task_1 = TaskId(ada_d1["task_id"].as_str().unwrap().to_owned());

    let (st, rex_d1) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{rex_id}/dispatch"),
        json!({"goal":"audit README","source_asid":"caller-a","cwd":cwd}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{rex_d1}");
    assert_eq!(rex_d1["status"], "started");
    let rex_asid_1 = rex_d1["asid"].as_str().unwrap().to_owned();
    let rex_task_1 = TaskId(rex_d1["task_id"].as_str().unwrap().to_owned());
    assert_ne!(ada_asid_1, rex_asid_1);

    // While `Ada` is busy on `caller-a`'s task, `caller-b` dispatches to `Ada` -> queued (#1)!
    let (st, ada_queued) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{ada_id}/dispatch"),
        json!({"goal":"check lints for B","source_asid":"caller-b","cwd":cwd}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{ada_queued}");
    assert_eq!(ada_queued["status"], "queued");
    assert_eq!(ada_queued["queued_position"], 1);
    assert_eq!(ada_queued["asid"], ada_asid_1);

    // Meanwhile `caller-a` sends a follow-up to `Ada` -> steered into the running task!
    let (st, ada_steered) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{ada_id}/dispatch"),
        json!({"goal":"focus on adapter tests","source_asid":"caller-a","cwd":cwd}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{ada_steered}");
    assert_eq!(ada_steered["status"], "steered");
    assert_eq!(ada_steered["task_id"], ada_task_1.0);

    // Complete `Ada` task 1 and `Rex` task 1 -> `notices::deliver` reports BOTH back to `caller-a`!
    s.tasks
        .complete(&ada_task_1, "all 70 adapter tests passed", Outcome::Done)
        .await
        .unwrap();
    s.tasks
        .complete(&rex_task_1, "README looks clean", Outcome::Done)
        .await
        .unwrap();
    let told = crate::tasks::notices::deliver(&s).await;
    assert_eq!(told, 2);
    let caller_a_msgs = claude_prompts.lock().unwrap().clone();
    assert!(
        caller_a_msgs
            .iter()
            .any(|m| m.contains("@Ada") && m.contains("all 70 adapter tests passed")),
        "expected Ada completion notice in caller-a, got {caller_a_msgs:?}"
    );
    assert!(
        caller_a_msgs
            .iter()
            .any(|m| m.contains("@Rex") && m.contains("README looks clean")),
        "expected Rex completion notice in caller-a, got {caller_a_msgs:?}"
    );

    // `caller-a` timeline also recorded the outgoing Bot assignment notices.
    let snap_a = claude_mgr
        .sessions()
        .get_snapshot(&AgentSessionId("caller-a".into()))
        .await
        .unwrap();
    assert!(snap_a.timeline.iter().any(|item| {
        matches!(&item.part, crate::agents::domain::AgentPart::System { text, .. }
            if text.contains("@Ada") && text.contains(&ada_asid_1))
    }));

    // Wait briefly for `Ada`'s queue drainer to start `caller-b`'s queued task in `ada_asid_1`,
    // or verify a subsequent dispatch after settle reuses the exact same `ada_asid_1`.
    for _ in 0..30 {
        if pi_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("check lints for B"))
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        pi_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("check lints for B")),
        "queued task from caller-b should automatically run in Ada's resident session"
    );
    // Complete `caller-b`'s task on `Ada`.
    let open_ada = s
        .tasks
        .open_tasks(crate::tasks::domain::TaskFilter {
            states: Some(crate::tasks::service::OPEN_STATES.to_vec()),
            asid: Some(ada_asid_1.clone()),
            limit: 1,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(open_ada.len(), 1);
    s.tasks
        .complete(&open_ada[0].id, "lints clean for B", Outcome::Done)
        .await
        .unwrap();

    // Now switch `Ada`'s underlying agent from `pi` -> `codex`!
    // `Ada` must migrate to a single new `codex` resident session while retaining
    // both `ada_asid_1` and the new `codex` asid in `backing_asids`.
    let (st, updated_ada) = call(
        &s,
        "token",
        "PUT",
        &format!("{BOTS}/{ada_id}"),
        json!({"spec":{"agent":"codex","model":"gpt-5"}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{updated_ada}");

    let (st, ada_d3) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{ada_id}/dispatch"),
        json!({"goal":"continue after agent switch","source_asid":"caller-a","cwd":cwd}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{ada_d3}");
    let ada_asid_2 = ada_d3["asid"].as_str().unwrap().to_owned();
    assert_ne!(ada_asid_2, ada_asid_1);
    assert_eq!(ada_d3["agent_id"], "codex");
    let backing: Vec<String> = ada_d3["bot"]["backing_asids"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    assert!(backing.contains(&ada_asid_1));
    assert!(backing.contains(&ada_asid_2));
    assert!(codex_prompts
        .lock()
        .unwrap()
        .iter()
        .any(|p| p.contains("continue after agent switch")));

    // Gateway session listings (`/api/agent-sessions` and `/api/agent-sessions/page`)
    // must deduplicate retired/overflow Named Bot backing sessions so every client
    // (App, Desktop, CLI) sees at most one active session (`ada_asid_2`) for Ada.
    let (st, listed) = call(&s, "token", "GET", "/api/agent-sessions", json!(null)).await;
    assert_eq!(st, StatusCode::OK, "{listed}");
    let listed_asids: Vec<&str> = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["asid"].as_str())
        .collect();
    assert!(
        !listed_asids.contains(&ada_asid_1.as_str()),
        "retired Bot backing session must be hidden by Gateway: {listed_asids:?}"
    );
    assert!(
        listed_asids.contains(&ada_asid_2.as_str()),
        "current active Bot session remains addressable: {listed_asids:?}"
    );

    let (st, filtered_pi) = call(
        &s,
        "token",
        "GET",
        "/api/agent-sessions?agent_id=pi&limit=20",
        json!(null),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{filtered_pi}");
    let filtered_pi_asids: Vec<&str> = filtered_pi["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["asid"].as_str())
        .collect();
    assert!(
        !filtered_pi_asids.contains(&ada_asid_1.as_str()),
        "agent-scoped pi session list must also omit retired Bot session: {filtered_pi_asids:?}"
    );
}

#[test]
fn bot_capabilities_and_routes_are_announced_and_documented() {
    assert!(crate::API_CAPABILITIES.contains(&super::BOTS_CAPABILITY));
    assert!(crate::API_CAPABILITIES.contains(&super::BOT_SESSIONS_CAPABILITY));
    assert!(crate::API_CAPABILITIES.contains(&super::BOT_AVATARS_CAPABILITY));
    assert!(crate::API_CAPABILITIES.contains(&"task_source_session_v1"));
    let spec = crate::platform::openapi::openapi_spec();
    for path in [
        "/api/orchestrations/bots",
        "/api/orchestrations/bots/{id}",
        "/api/orchestrations/bots/{id}/delete",
        "/api/orchestrations/bots/{id}/open",
        "/api/orchestrations/bots/{id}/dispatch",
        "/api/orchestrations/bots/{id}/avatar",
        "/api/orchestrations/bots/{id}/avatar/crop",
        "/api/orchestrations/bots/{id}/avatar/delete",
        "/api/orchestrations/bots/{id}/avatar/data",
        "/api/orchestrations/bots/{id}/avatar/original",
    ] {
        assert!(
            spec["paths"][path].is_object(),
            "missing OpenAPI path {path}"
        );
    }
}

#[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
#[tokio::test]
async fn queued_dispatches_resume_on_startup_and_report_failures_to_caller_session() {
    use crate::agents::domain::{AgentPart, AgentSessionId};
    use crate::tasks::service::Outcome;
    use crate::test_support::FakeAgent;
    use axum::http::StatusCode;
    use serde_json::json;

    let mut s = state();
    s.generation = format!("gen-boot-{}", uuid::Uuid::new_v4()).into();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();

    let claude =
        FakeAgent::new("claude").with_sessions(&[("caller-resume", 1), ("caller-fail", 2)]);
    let claude_mgr = claude.manager();
    s.agent_runtime.attach_for_test(claude_mgr.clone()).await;
    s.agent_runtime
        .record_session_route("caller-resume", "claude")
        .await;
    s.agent_runtime
        .record_session_route("caller-fail", "claude")
        .await;

    let pi = FakeAgent::new("pi").with_sessions(&[("pi_new", 1)]);
    let pi_prompts = pi.prompts.clone();
    s.agent_runtime.attach_for_test(pi.manager()).await;

    let (st, ada) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({"name":"Ada","role":"Resumes queued tasks.","spec":{"agent":"pi"}}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let ada_id = ada["id"].as_str().unwrap().to_owned();

    // Persist a queued assignment directly in SQLite as if queued before a Gateway restart.
    let valid_payload = json!({
        "clean_goal": "resumed after gateway restart",
        "wire_goal": "resumed after gateway restart",
        "cwd": cwd,
        "attachments": [],
        "computer_ids": [],
        "mentions": [],
        "client_ref": null,
        "auto_approve": false,
        "caller_device_id": "phone",
        "caller_name": "Phone",
        "notice_target": {
            "kind": "session",
            "agent_id": "claude",
            "asid": "caller-resume"
        }
    })
    .to_string();
    store::enqueue_dispatch(&s.db, &ada_id, &valid_payload)
        .await
        .unwrap();

    // Also enqueue an assignment with an invalid non-existent directory so launch fails definitively,
    // plus an assignment for a deleted Bot id, verifying both report failure notices to `caller-fail`.
    let bad_dir_payload = json!({
        "clean_goal": "run in missing folder",
        "wire_goal": "run in missing folder",
        "cwd": "/nonexistent/bot/queue/folder/xyz",
        "attachments": [],
        "computer_ids": [],
        "mentions": [],
        "client_ref": null,
        "auto_approve": false,
        "caller_device_id": "phone",
        "caller_name": "Phone",
        "notice_target": {
            "kind": "session",
            "agent_id": "claude",
            "asid": "caller-fail"
        }
    })
    .to_string();
    let deleted_bot_payload = json!({
        "clean_goal": "assignment for deleted bot",
        "wire_goal": "assignment for deleted bot",
        "cwd": null,
        "attachments": [],
        "computer_ids": [],
        "mentions": [],
        "client_ref": null,
        "auto_approve": false,
        "caller_device_id": "phone",
        "caller_name": "Phone",
        "notice_target": {
            "kind": "session",
            "agent_id": "claude",
            "asid": "caller-fail"
        }
    })
    .to_string();
    store::enqueue_dispatch(&s.db, "b_deleted_before_boot", &deleted_bot_payload)
        .await
        .unwrap();

    // Trigger startup resumption!
    super::runtime::resume_queued_dispatches(s.clone());
    for _ in 0..200 {
        if pi_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("resumed after gateway restart"))
            && store::peek_dispatch(&s.db, "b_deleted_before_boot")
                .await
                .unwrap()
                .is_none()
            && store::peek_dispatch(&s.db, &ada_id)
                .await
                .unwrap()
                .is_none()
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        pi_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("resumed after gateway restart")),
        "startup drainer should launch persisted queued assignment"
    );
    assert!(
        store::peek_dispatch(&s.db, &ada_id)
            .await
            .unwrap()
            .is_none(),
        "launched queued item should be popped after launch"
    );

    // Complete Ada's resumed task so Ada becomes idle, then enqueue & drain `bad_dir_payload`.
    let ada_bot = store::get(&s.db, &ada_id).await.unwrap().unwrap();
    let open = s
        .tasks
        .open_tasks(crate::tasks::domain::TaskFilter {
            states: Some(crate::tasks::service::OPEN_STATES.to_vec()),
            asid: ada_bot.active_asid.clone(),
            limit: 1,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(open.len(), 1);
    s.tasks
        .complete(&open[0].id, "resumed task done", Outcome::Done)
        .await
        .unwrap();

    store::enqueue_dispatch(&s.db, &ada_id, &bad_dir_payload)
        .await
        .unwrap();
    let empty_after = super::runtime::drain_one(&s, &ada_id).await;
    assert!(!empty_after);
    assert!(
        store::peek_dispatch(&s.db, &ada_id)
            .await
            .unwrap()
            .is_none(),
        "definitively failed queued item should be popped after notifying caller"
    );

    // Verify `caller-fail` received system failure notices for BOTH the deleted Bot and bad cwd!
    let snap_fail = claude_mgr
        .sessions()
        .get_snapshot(&AgentSessionId("caller-fail".into()))
        .await
        .unwrap();
    let sys_notices: Vec<String> = snap_fail
        .timeline
        .iter()
        .filter_map(|item| match &item.part {
            AgentPart::System { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        sys_notices
            .iter()
            .any(|t| t.contains("deleted") && t.contains("assignment for deleted bot")),
        "expected deleted-Bot failure notice in caller-fail, got {sys_notices:?}"
    );
    assert!(
        sys_notices
            .iter()
            .any(|t| t.contains("failed") && t.contains("run in missing folder")),
        "expected bad-directory failure notice in caller-fail, got {sys_notices:?}"
    );
}

#[tokio::test]
async fn mutual_bot_mentions_deliver_each_report_once_without_ping_pong_loop() {
    use crate::agents::domain::{
        AgentDomainEvent, AgentPart, AgentSessionId, AgentSessionStatus, TimelineItem, TimelineRole,
    };
    use crate::tasks::domain::{now_ms, TaskId, TaskState};
    use crate::test_support::FakeAgent;
    use axum::http::StatusCode;
    use serde_json::json;

    let mut s = state();
    s.generation = format!("gen-loop-{}", uuid::Uuid::new_v4()).into();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();

    let pi = FakeAgent::new("pi").with_sessions(&[("pi_new", 1)]);
    let pi_prompts = pi.prompts.clone();
    s.agent_runtime.attach_for_test(pi.manager()).await;

    let codex = FakeAgent::new("codex").with_sessions(&[("codex_new", 1)]);
    let codex_prompts = codex.prompts.clone();
    s.agent_runtime.attach_for_test(codex.manager()).await;

    let (st, ada) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({"name":"Ada","role":"Frontend bot.","spec":{"agent":"pi"}}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let ada_id = ada["id"].as_str().unwrap().to_owned();
    let (_, ada_open) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{ada_id}/open"),
        json!({}),
    )
    .await;
    let ada_asid = ada_open["asid"].as_str().unwrap().to_owned();

    let (st, rex) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({"name":"Rex","role":"Backend bot.","spec":{"agent":"codex"}}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let rex_id = rex["id"].as_str().unwrap().to_owned();
    let (_, rex_open) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{rex_id}/open"),
        json!({}),
    )
    .await;
    let rex_asid = rex_open["asid"].as_str().unwrap().to_owned();

    // Inside Ada's session, dispatch `@Rex`; inside Rex's session, dispatch `@Ada` (mutual cycle!).
    let (st, d_rex) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{rex_id}/dispatch"),
        json!({"goal":"check API contract","source_asid":ada_asid,"cwd":cwd}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{d_rex}");
    let rex_task = TaskId(d_rex["task_id"].as_str().unwrap().to_owned());

    let (st, d_ada) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{ada_id}/dispatch"),
        json!({"goal":"check UI props","source_asid":rex_asid,"cwd":cwd}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{d_ada}");
    let ada_task = TaskId(d_ada["task_id"].as_str().unwrap().to_owned());

    // Both Bots finish naturally in `IdleUnconfirmed` (without calling `tasks.complete`).
    s.tasks
        .move_for_test(
            &rex_task,
            TaskState::IdleUnconfirmed,
            Some("API contract ok"),
        )
        .await;
    s.tasks
        .move_for_test(&ada_task, TaskState::IdleUnconfirmed, Some("UI props ok"))
        .await;

    let first_pass = crate::tasks::notices::deliver(&s).await;
    assert_eq!(
        first_pass, 2,
        "each Bot should receive the other's report once"
    );

    let ada_notice = pi_prompts
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("notice sent to Ada");
    let rex_notice = codex_prompts
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("notice sent to Rex");
    assert!(ada_notice.contains("API contract ok"), "{ada_notice}");
    assert!(rex_notice.contains("UI props ok"), "{rex_notice}");

    // Simulate the full agent turn triggered by `[Muqun task update]` in BOTH Ada and Rex:
    // User notice item arrives -> session goes Busy -> session goes Idle.
    for (asid, notice_text) in [
        (ada_asid.as_str(), ada_notice.as_str()),
        (rex_asid.as_str(), rex_notice.as_str()),
    ] {
        let sid = AgentSessionId(asid.to_owned());
        let notice_item = TimelineItem {
            id: format!("notice-{asid}"),
            message_id: format!("msg-notice-{asid}"),
            role: TimelineRole::User,
            part: AgentPart::Text {
                text: notice_text.to_owned(),
            },
            seq: 10,
            created_ms: None,
            updated_ms: now_ms() + 50,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        };
        s.tasks
            .follow(
                &s,
                &AgentDomainEvent::TimelineUpsert {
                    asid: sid.clone(),
                    items: vec![notice_item],
                    groups: Vec::new(),
                    seq: 10,
                },
            )
            .await;
        s.tasks
            .follow(
                &s,
                &AgentDomainEvent::StatusChanged {
                    asid: sid.clone(),
                    status: AgentSessionStatus::Busy,
                    error: None,
                    seq: 11,
                },
            )
            .await;
        s.tasks
            .follow(
                &s,
                &AgentDomainEvent::StatusChanged {
                    asid: sid,
                    status: AgentSessionStatus::Idle,
                    error: None,
                    seq: 12,
                },
            )
            .await;
    }

    // Neither task may reopen or bounce a second `[Muqun task update]` back!
    let second_pass = crate::tasks::notices::deliver(&s).await;
    assert_eq!(
        second_pass, 0,
        "mutual @Bot notices must terminate after 1 delivery each without ping-pong reopening"
    );
}

#[tokio::test]
async fn idle_unconfirmed_bot_drains_queued_caller_preserves_untold_report_and_detaches_direct_chats(
) {
    use crate::agents::domain::{
        AgentDomainEvent, AgentPart, AgentSessionId, AgentSessionStatus, TimelineItem, TimelineRole,
    };
    use crate::tasks::domain::{now_ms, TaskId, TaskState};
    use crate::tasks::service::Outcome;
    use crate::test_support::FakeAgent;
    use axum::http::StatusCode;
    use serde_json::json;

    let mut s = state();
    s.generation = format!("gen-idle-drain-{}", uuid::Uuid::new_v4()).into();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();

    let claude = FakeAgent::new("claude").with_sessions(&[
        ("caller-a", 1),
        ("caller-b", 2),
        ("caller-c", 3),
    ]);
    let claude_prompts = claude.prompts.clone();
    s.agent_runtime.attach_for_test(claude.manager()).await;
    for caller in ["caller-a", "caller-b", "caller-c"] {
        s.agent_runtime.record_session_route(caller, "claude").await;
    }

    let pi = FakeAgent::new("pi").with_sessions(&[("pi_new", 1)]);
    let pi_prompts = pi.prompts.clone();
    s.agent_runtime.attach_for_test(pi.manager()).await;

    let (st, ada) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({"name":"Ada","role":"Answers questions.","spec":{"agent":"pi"}}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let ada_id = ada["id"].as_str().unwrap().to_owned();

    // 1. `caller-a` dispatches `@Ada`, and `caller-b` queues behind it while `Ada` is `Working`.
    let (st, d_a) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{ada_id}/dispatch"),
        json!({"goal":"inspect auth logs","source_asid":"caller-a","cwd":cwd}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{d_a}");
    assert_eq!(d_a["status"], "started");
    let ada_asid = d_a["asid"].as_str().unwrap().to_owned();
    let task_a = TaskId(d_a["task_id"].as_str().unwrap().to_owned());

    let (st, d_b) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{ada_id}/dispatch"),
        json!({"goal":"inspect billing logs","source_asid":"caller-b","cwd":cwd}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{d_b}");
    assert_eq!(d_b["status"], "queued");

    // 2. `Ada` finishes `caller-a`'s turn naturally in `IdleUnconfirmed` (without `tasks.complete`),
    //    and BEFORE `notices::deliver` runs, `drain_one` launches `caller-b`'s queued assignment!
    s.tasks
        .move_for_test(
            &task_a,
            TaskState::IdleUnconfirmed,
            Some("auth logs clean: zero 401 errors"),
        )
        .await;
    super::runtime::drain_one(&s, &ada_id).await;

    assert!(
        pi_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("inspect billing logs")),
        "IdleUnconfirmed task must not deadlock queued @Bot dispatches from other sessions"
    );

    // 3. Even though `caller-b`'s task has already taken over `ada_asid`, `caller-a` must STILL
    //    receive `task_a`'s frozen report once when `notices::deliver` runs!
    let delivered_a = crate::tasks::notices::deliver(&s).await;
    assert_eq!(delivered_a, 1);
    assert!(
        claude_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|m| m.contains("auth logs clean: zero 401 errors")),
        "caller-a's untold IdleUnconfirmed report must be preserved across resident session reuse"
    );

    // Complete `caller-b`'s task and deliver its report.
    let active_b = s
        .tasks
        .open_tasks(crate::tasks::domain::TaskFilter {
            states: Some(vec![TaskState::Working]),
            asid: Some(ada_asid.clone()),
            limit: 1,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(active_b.len(), 1);
    s.tasks
        .complete(&active_b[0].id, "billing logs clean", Outcome::Done)
        .await
        .unwrap();
    assert_eq!(crate::tasks::notices::deliver(&s).await, 1);
    claude_prompts.lock().unwrap().clear();

    // 4. Now the user chats directly inside `Ada`'s room (`/prompt`) AND hands off from `caller-c`
    //    into `Ada` (`/handoff`). Neither turn may reopen `Ada`'s old callback task or spam `caller-b`!
    let (st, direct) = call(
        &s,
        "token",
        "POST",
        &format!("/api/agent-sessions/{ada_asid}/prompt"),
        json!({"text":"format that table nicely"}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{direct}");

    let (st, handoff) = call(
        &s,
        "token",
        "POST",
        "/api/agent-sessions/caller-c/handoff",
        json!({"target_asid": ada_asid, "text": "take over this draft"}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{handoff}");

    let sid = AgentSessionId(ada_asid.clone());
    s.tasks
        .follow(
            &s,
            &AgentDomainEvent::TimelineUpsert {
                asid: sid.clone(),
                items: vec![TimelineItem {
                    id: "direct-user-1".into(),
                    message_id: "msg-direct-user-1".into(),
                    role: TimelineRole::User,
                    part: AgentPart::Text {
                        text: "format that table nicely".into(),
                    },
                    seq: 20,
                    created_ms: None,
                    updated_ms: now_ms() + 100,
                    ordinal: 0,
                    attachments: None,
                    image_assets: None,
                    generation: None,
                    origin: None,
                }],
                groups: Vec::new(),
                seq: 20,
            },
        )
        .await;
    s.tasks
        .follow(
            &s,
            &AgentDomainEvent::StatusChanged {
                asid: sid.clone(),
                status: AgentSessionStatus::Busy,
                error: None,
                seq: 21,
            },
        )
        .await;
    s.tasks
        .follow(
            &s,
            &AgentDomainEvent::StatusChanged {
                asid: sid,
                status: AgentSessionStatus::Idle,
                error: None,
                seq: 22,
            },
        )
        .await;

    assert_eq!(
        crate::tasks::notices::deliver(&s).await,
        0,
        "direct prompt or @session handoff into a Bot room must not send stale notices to prior callers"
    );
    assert!(
        claude_prompts.lock().unwrap().is_empty(),
        "prior callers must receive zero unexpected prompts, got {:?}",
        claude_prompts.lock().unwrap()
    );
}

#[tokio::test]
async fn session_notice_chain_rejects_cyclic_and_overdeep_local_delegations() {
    use crate::tasks::domain::{
        ForwardingContext, NoticeTarget, PrincipalKind, Requested, TaskOrigin, TaskPrincipal,
    };
    use crate::tasks::service::{DelegateRequest, Delivery, MAX_LOCAL_DELEGATION_DEPTH};
    use crate::test_support::FakeAgent;

    let s = state();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();

    let session_specs: Vec<(String, u64)> = (0..=10).map(|i| (format!("ses-{i}"), 1)).collect();
    let borrowed: Vec<(&str, u64)> = session_specs
        .iter()
        .map(|(id, n)| (id.as_str(), *n))
        .collect();
    let claude = FakeAgent::new("claude").with_sessions(&borrowed);
    s.agent_runtime.attach_for_test(claude.manager()).await;
    for (id, _) in &session_specs {
        s.agent_runtime.record_session_route(id, "claude").await;
    }

    // Build chain `ses-0 <- ses-1 <- ... <- ses-8` (8 active hops).
    for hop in 0..MAX_LOCAL_DELEGATION_DEPTH {
        let parent_asid = format!("ses-{hop}");
        let child_asid = format!("ses-{}", hop + 1);
        let by = Requested {
            forwarding: ForwardingContext::Runtime,
            by: TaskPrincipal {
                kind: PrincipalKind::Device,
                id: "owner".into(),
            },
            origin: TaskOrigin::Agent,
            parent: None,
            name: None,
            server_id: None,
        };
        let req = DelegateRequest {
            delivery: Some(Delivery::Session),
            goal: format!("hop {hop}"),
            cwd: Some(cwd.clone()),
            agent_id: Some("claude".into()),
            ..Default::default()
        };
        let view = s
            .tasks
            .delegate_with(&s, by, req, Some(&child_asid), None, false, None, None)
            .await
            .unwrap();
        s.tasks
            .notify(
                &crate::tasks::domain::TaskId(view.task_id),
                &NoticeTarget::Session {
                    agent_id: "claude".into(),
                    asid: parent_asid,
                },
            )
            .await;
    }

    // `ses-2` trying to delegate back to `ses-0` (or a Bot backed by `ses-0`) forms a cycle.
    assert!(s
        .tasks
        .check_session_notice_chain("ses-2", Some("ses-0"), &[], MAX_LOCAL_DELEGATION_DEPTH)
        .await
        .is_err());
    assert!(s
        .tasks
        .check_session_notice_chain(
            "ses-2",
            None,
            &["ses-0".to_owned()],
            MAX_LOCAL_DELEGATION_DEPTH
        )
        .await
        .is_err());

    // `ses-7` (depth 7 < 8) can still delegate to fresh `ses-10`.
    assert!(s
        .tasks
        .check_session_notice_chain("ses-7", Some("ses-10"), &[], MAX_LOCAL_DELEGATION_DEPTH)
        .await
        .is_ok());

    // `ses-8` (depth 8 == MAX_LOCAL_DELEGATION_DEPTH) is refused from delegating deeper.
    assert!(s
        .tasks
        .check_session_notice_chain("ses-8", Some("ses-10"), &[], MAX_LOCAL_DELEGATION_DEPTH)
        .await
        .is_err());
}

#[tokio::test]
async fn renaming_bot_preserves_id_active_home_history_and_legacy_task_attribution() {
    use crate::agents::domain::{AgentPart, AgentSessionId, TimelineItem, TimelineRole};
    use crate::agents::ports::mirror::SessionMirrorPort;
    use crate::test_support::FakeAgent;
    use axum::http::StatusCode;
    use serde_json::json;

    let s = state();
    let mut pi = FakeAgent::new("pi").with_sessions(&[("pi_home", 1), ("pi_legacy", 1)]);
    pi.session_timelines.insert(
        "pi_home".into(),
        vec![
            TimelineItem {
                id: "u1".into(),
                message_id: "m-001".into(),
                role: TimelineRole::User,
                part: AgentPart::Text {
                    text: "Check migration safety".into(),
                },
                seq: 1,
                created_ms: None,
                updated_ms: 100,
                ordinal: 0,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            },
            TimelineItem {
                id: "a1".into(),
                message_id: "m-002".into(),
                role: TimelineRole::Assistant,
                part: AgentPart::Text {
                    text: "Migrations are additive and safe.".into(),
                },
                seq: 2,
                created_ms: None,
                updated_ms: 101,
                ordinal: 0,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            },
        ],
    );
    let pi_mgr = pi.manager();
    s.agent_runtime.attach_for_test(pi_mgr.clone()).await;
    s.agent_runtime.record_session_route("pi_home", "pi").await;

    let (st, ada) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({"name":"Ada","role":"Reviews SQL.","spec":{"agent":"pi"}}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let bot_id = ada["id"].as_str().unwrap().to_owned();

    // Bind `pi_home` as Ada's active resident session and insert a legacy
    // `@Ada:` task row bound to `pi_legacy` (not in `bot_sessions`).
    store::set_bot_home(&s.db, &bot_id, "pi", "pi_home", "", 1)
        .await
        .unwrap();
    s.db.call(|db| {
        db.execute(
            "INSERT INTO tasks(id, kind, goal, cwd, binding, state, summary, exit_code,
                created_by, created_ms, updated_ms, seq, origin, label)
             VALUES('t_legacy', 'session', 'audit', NULL,
                '{\"kind\":\"agent_session\",\"agent_id\":\"pi\",\"asid\":\"pi_legacy\"}',
                'done', 'ok', NULL, '{\"kind\":\"device\",\"id\":\"owner\"}', 10, 10, 1,
                'device', '@Ada: older audit')",
            [],
        )?;
        Ok(())
    })
    .await
    .unwrap();

    // Prime mirror snapshot so title sync & timeline checks work cleanly.
    pi_mgr
        .mirror()
        .upsert_timeline_items(
            &AgentSessionId("pi_home".into()),
            pi_mgr
                .sessions()
                .get_snapshot(&AgentSessionId("pi_home".into()))
                .await
                .unwrap()
                .timeline,
        )
        .await;

    // Rename `Ada` -> `Aria`.
    let (st, renamed) = call(
        &s,
        "token",
        "PUT",
        &format!("{BOTS}/{bot_id}"),
        json!({"name":"Aria"}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{renamed}");
    assert_eq!(renamed["id"], bot_id);
    assert_eq!(renamed["name"], "Aria");
    assert_eq!(renamed["active_asid"], "pi_home");
    let backing: Vec<&str> = renamed["backing_asids"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        backing.contains(&"pi_home") && backing.contains(&"pi_legacy"),
        "renaming must keep both active home and legacy @OldName: task sessions: {backing:?}"
    );

    // `superseded_bot_sessions` still hides `pi_legacy` after rename.
    let superseded = store::superseded_bot_sessions(&s.db).await.unwrap();
    assert!(superseded.contains(&("pi".into(), "pi_legacy".into())));
    assert!(!superseded.contains(&("pi".into(), "pi_home".into())));

    // Active timeline remains completely intact.
    let (st, snap) = call(
        &s,
        "token",
        "GET",
        "/api/agent-sessions/pi_home",
        json!(null),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{snap}");
    let timeline = snap["data"]["timeline"].as_array().unwrap();
    assert_eq!(timeline.len(), 2);
    assert_eq!(timeline[0]["part"]["text"], "Check migration safety");
    assert_eq!(
        timeline[1]["part"]["text"],
        "Migrations are additive and safe."
    );
}

#[tokio::test]
async fn switching_bot_agent_and_opening_stitches_snapshot_window_tool_groups_and_delivers_deferred_handoff(
) {
    use crate::agents::domain::{
        AgentPart, AgentSessionId, TimelineItem, TimelineRole, ToolCall, ToolCallStatus, ToolTime,
    };
    use crate::agents::ports::mirror::SessionMirrorPort;
    use crate::test_support::FakeAgent;
    use axum::http::StatusCode;
    use serde_json::json;
    use std::collections::HashSet;

    let s = state();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();

    // `pi` has an existing conversation with a user message, a 3-call tool run
    // (which folds into a ToolGroup under `grouped=true`), and an assistant reply,
    // plus an earlier turn so we can exercise cross-agent pagination too.
    let mut pi = FakeAgent::new("pi").with_sessions(&[("pi_primary", 1), ("pi_unrelated", 2)]);
    pi.session_timelines.insert(
        "pi_primary".into(),
        vec![
            TimelineItem {
                id: "p-u0".into(),
                message_id: "m-000".into(),
                role: TimelineRole::User,
                part: AgentPart::Text {
                    text: "First question in pi".into(),
                },
                seq: 1,
                created_ms: None,
                updated_ms: 100,
                ordinal: 0,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            },
            TimelineItem {
                id: "p-a0".into(),
                message_id: "m-001".into(),
                role: TimelineRole::Assistant,
                part: AgentPart::Text {
                    text: "First answer in pi".into(),
                },
                seq: 2,
                created_ms: None,
                updated_ms: 101,
                ordinal: 0,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            },
            TimelineItem {
                id: "p-u1".into(),
                message_id: "m-002".into(),
                role: TimelineRole::User,
                part: AgentPart::Text {
                    text: "Inspect Cargo.toml and main.rs".into(),
                },
                seq: 3,
                created_ms: None,
                updated_ms: 102,
                ordinal: 0,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            },
            TimelineItem {
                id: "p-t1".into(),
                message_id: "m-003".into(),
                role: TimelineRole::Assistant,
                part: AgentPart::Tool(ToolCall {
                    id: "call-1".into(),
                    name: "read_file".into(),
                    title: None,
                    input: json!({"path": "Cargo.toml"}),
                    output: Some(json!("package = \"demo\"")),
                    content: None,
                    metadata: None,
                    state: ToolCallStatus::Completed,
                    status: ToolCallStatus::Completed,
                    error: None,
                    child_session_id: None,
                    background: false,
                    input_partial: None,
                    truncated: false,
                    time: ToolTime::default(),
                }),
                seq: 4,
                created_ms: None,
                updated_ms: 103,
                ordinal: 0,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            },
            TimelineItem {
                id: "p-t2".into(),
                message_id: "m-003".into(),
                role: TimelineRole::Assistant,
                part: AgentPart::Tool(ToolCall {
                    id: "call-2".into(),
                    name: "read_file".into(),
                    title: None,
                    input: json!({"path": "src/main.rs"}),
                    output: Some(json!("fn main() {}")),
                    content: None,
                    metadata: None,
                    state: ToolCallStatus::Completed,
                    status: ToolCallStatus::Completed,
                    error: None,
                    child_session_id: None,
                    background: false,
                    input_partial: None,
                    truncated: false,
                    time: ToolTime::default(),
                }),
                seq: 5,
                created_ms: None,
                updated_ms: 104,
                ordinal: 1,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            },
            TimelineItem {
                id: "p-a1".into(),
                message_id: "m-004".into(),
                role: TimelineRole::Assistant,
                part: AgentPart::Text {
                    text: "Checked both Cargo.toml and src/main.rs.".into(),
                },
                seq: 6,
                created_ms: None,
                updated_ms: 105,
                ordinal: 0,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            },
        ],
    );
    pi.session_timelines.insert(
        "pi_unrelated".into(),
        vec![TimelineItem {
            id: "secret-tool".into(),
            message_id: "m-sec".into(),
            role: TimelineRole::Assistant,
            part: AgentPart::Tool(ToolCall {
                id: "call-sec".into(),
                name: "read_file".into(),
                title: None,
                input: json!({"path": "secret.txt"}),
                output: Some(json!("top-secret")),
                content: None,
                metadata: None,
                state: ToolCallStatus::Completed,
                status: ToolCallStatus::Completed,
                error: None,
                child_session_id: None,
                background: false,
                input_partial: None,
                truncated: false,
                time: ToolTime::default(),
            }),
            seq: 1,
            created_ms: None,
            updated_ms: 50,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        }],
    );
    let pi_mgr = pi.manager();
    s.agent_runtime.attach_for_test(pi_mgr.clone()).await;
    s.agent_runtime
        .record_session_route("pi_primary", "pi")
        .await;

    let codex = FakeAgent::new("codex").with_sessions(&[("codex_created", 1)]);
    let codex_prompts = codex.prompts.clone();
    let codex_mgr = codex.manager();
    s.agent_runtime.attach_for_test(codex_mgr.clone()).await;

    // 1. Create Named Bot `Ada` on `pi` and bind `pi_primary` as its active home.
    let (st, ada) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({"name":"Ada","role":"Audits Rust crates.","spec":{"agent":"pi"}}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let ada_id = ada["id"].as_str().unwrap().to_owned();
    store::set_bot_home(&s.db, &ada_id, "pi", "pi_primary", &cwd, 1)
        .await
        .unwrap();

    // 2. Switch `Ada`'s agent from `pi` -> `codex` and call `/open` (empty new codex session!).
    let (st, edited) = call(
        &s,
        "token",
        "PUT",
        &format!("{BOTS}/{ada_id}"),
        json!({"spec":{"agent":"codex"}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{edited}");

    let (st, opened) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{ada_id}/open"),
        json!({}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{opened}");
    let new_asid = opened["asid"].as_str().unwrap().to_owned();
    assert_eq!(opened["agent_id"], "codex");
    assert_ne!(new_asid, "pi_primary");

    // Pending handoff context from `pi_primary` must be persisted on `/open`.
    let pending = store::pending_handoff(&s.db, &new_asid)
        .await
        .unwrap()
        .expect("pending handoff saved on /open");
    assert_eq!(pending.from_agent_id, "pi");
    assert_eq!(pending.from_asid, "pi_primary");
    assert!(
        pending.context.contains("Inspect Cargo.toml and main.rs"),
        "expected pi conversation in pending handoff: {}",
        pending.context
    );

    // 3. Full snapshot (`GET /api/agent-sessions/{new_asid}`) IMMEDIATELY returns
    //    all 6 `pi_primary` items + the `"Agent switched"` system divider!
    let (st, snap) = call(
        &s,
        "token",
        "GET",
        &format!("/api/agent-sessions/{new_asid}"),
        json!(null),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{snap}");
    let snap_items = snap["data"]["timeline"].as_array().unwrap();
    assert_eq!(
        snap_items.len(),
        7,
        "6 pi items + 1 divider: {snap_items:?}"
    );
    assert_eq!(snap_items[0]["part"]["text"], "First question in pi");
    assert_eq!(snap_items[0]["seq"], 0);
    assert_eq!(snap_items[6]["role"], "system");
    assert_eq!(snap_items[6]["part"]["description"], "Agent switched");
    assert_eq!(
        snap_items[6]["part"]["text"],
        "Switched **Ada** from **pi** to **codex**"
    );

    // 4. Grouped history window (`GET /api/agent-sessions/{new_asid}/timeline/window?grouped=true`)
    //    IMMEDIATELY returns the 5 grouped `pi_primary` blocks (including collapsed ToolGroup!) + divider.
    let (st, win) = call(
        &s,
        "token",
        "GET",
        &format!("/api/agent-sessions/{new_asid}/timeline/window?grouped=true&limit=100"),
        json!(null),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{win}");
    let win_items = win["data"]["timeline"].as_array().unwrap();
    assert_eq!(
        win_items.len(),
        6,
        "4 text + 1 ToolGroup + 1 divider: {win_items:?}"
    );
    assert!(
        win["data"]["history_cursor"].is_null(),
        "all prior history fit in window so history_cursor must be null: {win}"
    );
    let tg = win_items
        .iter()
        .find(|item| item["part"]["type"] == "tool_group")
        .expect("collapsed ToolGroup from pi_primary must appear");
    assert_eq!(tg["part"]["calls"], 2);
    let group_id = tg["part"]["group_id"].as_str().unwrap().to_owned();
    assert!(
        group_id.starts_with("grp_botprev~"),
        "stitched ToolGroup id must be namespaced: {group_id}"
    );

    // 5. Expanding the stitched ToolGroup routes cleanly to `pi_primary` and returns matching `group_id`.
    let (st, expanded) = call(
        &s,
        "token",
        "GET",
        &format!("/api/agent-sessions/{new_asid}/timeline/groups/{group_id}"),
        json!(null),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{expanded}");
    assert_eq!(expanded["ok"], true);
    assert_eq!(expanded["data"]["group_id"], group_id);
    let inner_items = expanded["data"]["items"].as_array().unwrap();
    assert_eq!(inner_items.len(), 2);
    assert_eq!(inner_items[0]["part"]["name"], "read");
    assert_eq!(inner_items[1]["part"]["name"], "read");

    // `retained=true` window also stitches already-retained prior Bot history without waking agents.
    let (st, retained_win) = call(
        &s,
        "token",
        "GET",
        &format!(
            "/api/agent-sessions/{new_asid}/timeline/window?grouped=true&retained=true&limit=100"
        ),
        json!(null),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{retained_win}");
    let retained_items = retained_win["data"]["timeline"].as_array().unwrap();
    assert_eq!(
        retained_items.len(),
        6,
        "retained grouped window should also stitch prior Bot history: {retained_items:?}"
    );

    // Forged `botprev~` group_id pointing to an unrelated session must be rejected (404).
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    let forged_gid = format!(
        "grp_botprev~{}~secret-tool",
        URL_SAFE_NO_PAD.encode(b"pi_unrelated")
    );
    let (st, _) = call(
        &s,
        "token",
        "GET",
        &format!("/api/agent-sessions/{new_asid}/timeline/groups/{forged_gid}"),
        json!(null),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // 6. Small `limit=3` window returns newest 2 prior blocks + divider and a `botprev:` cursor,
    //    and paging retrieves the remaining older blocks with zero duplicates until exhausted!
    let (st, small_win) = call(
        &s,
        "token",
        "GET",
        &format!("/api/agent-sessions/{new_asid}/timeline/window?grouped=true&limit=3"),
        json!(null),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{small_win}");
    let small_items = small_win["data"]["timeline"].as_array().unwrap();
    assert_eq!(small_items.len(), 3, "{small_items:?}");
    let mut cursor = small_win["data"]["history_cursor"]
        .as_str()
        .expect("cursor expected when older prior blocks remain")
        .to_owned();
    assert!(cursor.starts_with("botprev:"), "{cursor}");
    let active_seq = small_win["data"]["seq"].as_u64().unwrap();

    // `if_seq` poll with the `botprev:` cursor returns `unchanged: true`.
    let (st, unchanged_win) = call(
        &s,
        "token",
        "GET",
        &format!(
            "/api/agent-sessions/{new_asid}/timeline/window?grouped=true&limit=3&cursor={cursor}&if_seq={active_seq}"
        ),
        json!(null),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{unchanged_win}");
    assert_eq!(unchanged_win["data"]["unchanged"], true);

    // Page backwards until exhausted.
    let mut collected_ids: HashSet<String> = small_items
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_owned())
        .collect();
    loop {
        let (st, page) = call(
            &s,
            "token",
            "POST",
            &format!("/api/agent-sessions/{new_asid}/timeline/page"),
            json!({"cursor": cursor, "grouped": true}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{page}");
        let items = page["data"]["items"].as_array().unwrap();
        if items.is_empty() {
            assert_eq!(page["data"]["exhausted"], true);
            break;
        }
        for item in items {
            assert!(
                collected_ids.insert(item["id"].as_str().unwrap().to_owned()),
                "duplicate item while paging stitched history"
            );
        }
        cursor = page["data"]["history_cursor"]
            .as_str()
            .expect("cursor before final exhaustion")
            .to_owned();
    }
    assert_eq!(
        collected_ids.len(),
        6,
        "all 5 prior grouped blocks + 1 divider accounted for"
    );

    // 7. Sending a regular user chat message (`POST /api/agent-sessions/{new_asid}/prompt`)
    //    delivers the deferred `<handoff_context>` + Bot role block on turn 1 while keeping
    //    the user-visible bubble clean, and clears the pending handoff afterwards.
    let (st, sent1) = call(
        &s,
        "token",
        "POST",
        &format!("/api/agent-sessions/{new_asid}/prompt"),
        json!({"text": "Now add unit tests for main.rs"}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{sent1}");
    let wire1 = codex_prompts.lock().unwrap().last().cloned().unwrap();
    assert!(wire1.starts_with("Now add unit tests for main.rs"));
    assert!(
        wire1.contains("<handoff_context>") && wire1.contains("Inspect Cargo.toml and main.rs"),
        "turn 1 wire prompt must carry deferred handoff context: {wire1}"
    );
    assert!(
        wire1.contains("Bot role — you are Ada. Audits Rust crates."),
        "turn 1 wire prompt must carry Bot role block: {wire1}"
    );
    assert!(
        store::pending_handoff(&s.db, &new_asid)
            .await
            .unwrap()
            .is_none(),
        "pending handoff must be cleared after successful turn 1"
    );

    // Even if the agent natively echoes the full wire prompt back into the mirror,
    // reading the session strips `<handoff_context>` and `Bot role — ` cleanly!
    codex_mgr
        .mirror()
        .upsert_timeline_items(
            &AgentSessionId(new_asid.clone()),
            vec![TimelineItem {
                id: "codex-u1".into(),
                message_id: "cm-001".into(),
                role: TimelineRole::User,
                part: AgentPart::Text { text: wire1 },
                seq: 10,
                created_ms: None,
                updated_ms: 200,
                ordinal: 0,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            }],
        )
        .await;
    let (st, after_echo) = call(
        &s,
        "token",
        "GET",
        &format!("/api/agent-sessions/{new_asid}/timeline/window?grouped=true&limit=100"),
        json!(null),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{after_echo}");
    let last_item = after_echo["data"]["timeline"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    assert_eq!(
        last_item["part"]["text"], "Now add unit tests for main.rs",
        "native echo must not leak <handoff_context> or Bot role block into user chat bubble"
    );

    // Turn 2 must NOT re-send `<handoff_context>` or `Bot role — `.
    let (st, sent2) = call(
        &s,
        "token",
        "POST",
        &format!("/api/agent-sessions/{new_asid}/prompt"),
        json!({"text": "Run cargo test next"}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{sent2}");
    let wire2 = codex_prompts.lock().unwrap().last().cloned().unwrap();
    assert_eq!(wire2, "Run cargo test next");
}

#[tokio::test]
async fn switching_bot_agent_back_readopts_prior_agent_home_and_carries_handoff_only_when_non_empty(
) {
    use crate::agents::domain::{AgentPart, AgentSessionId, TimelineItem, TimelineRole};
    use crate::agents::ports::mirror::SessionMirrorPort;
    use crate::test_support::FakeAgent;
    use axum::http::StatusCode;
    use serde_json::json;

    let s = state();
    let mut pi = FakeAgent::new("pi").with_sessions(&[("pi_home_1", 1), ("pi_overflow", 2)]);
    pi.session_timelines.insert(
        "pi_home_1".into(),
        vec![TimelineItem {
            id: "pi-u1".into(),
            message_id: "pm-001".into(),
            role: TimelineRole::User,
            part: AgentPart::Text {
                text: "Original pi conversation".into(),
            },
            seq: 1,
            created_ms: None,
            updated_ms: 100,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        }],
    );
    let pi_prompts = pi.prompts.clone();
    let pi_mgr = pi.manager();
    s.agent_runtime.attach_for_test(pi_mgr.clone()).await;
    s.agent_runtime
        .record_session_route("pi_home_1", "pi")
        .await;

    let codex = FakeAgent::new("codex").with_sessions(&[("codex_home_1", 1)]);
    let codex_mgr = codex.manager();
    s.agent_runtime.attach_for_test(codex_mgr.clone()).await;

    let (st, ada) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({"name":"Ada","role":"Helper.","spec":{"agent":"pi"}}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let ada_id = ada["id"].as_str().unwrap().to_owned();
    store::set_bot_home(&s.db, &ada_id, "pi", "pi_home_1", "", 1)
        .await
        .unwrap();
    // Secondary overflow session on `pi` must NEVER overwrite primary `bot_agent_homes`.
    store::record_bot_session(&s.db, &ada_id, "pi", "pi_overflow", "", 1)
        .await
        .unwrap();
    assert_eq!(
        store::bot_agent_home(&s.db, &ada_id, "pi")
            .await
            .unwrap()
            .unwrap()
            .asid,
        "pi_home_1"
    );

    // 1. Switch `pi` -> `codex` and open `codex` (leaving `codex` empty with 0 turns).
    let (st, _) = call(
        &s,
        "token",
        "PUT",
        &format!("{BOTS}/{ada_id}"),
        json!({"spec":{"agent":"codex"}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, codex_open) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{ada_id}/open"),
        json!({}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let codex_asid = codex_open["asid"].as_str().unwrap().to_owned();
    assert_ne!(codex_asid, "pi_home_1");

    // 2. Switch back to `pi` WITHOUT chatting in `codex` -> must re-adopt `pi_home_1`
    //    (not create a 3rd session!) and must NOT enqueue a bogus handoff from empty `codex`.
    let (st, _) = call(
        &s,
        "token",
        "PUT",
        &format!("{BOTS}/{ada_id}"),
        json!({"spec":{"agent":"pi"}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, pi_reopen_empty) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{ada_id}/open"),
        json!({}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        pi_reopen_empty["asid"], "pi_home_1",
        "switching pi -> codex -> pi must re-adopt pi_home_1"
    );
    assert!(
        store::pending_handoff(&s.db, "pi_home_1")
            .await
            .unwrap()
            .is_none(),
        "empty intermediate codex session must not produce a pending handoff"
    );

    // 3. Switch back to `codex` -> must re-adopt `codex_asid`!
    let (st, _) = call(
        &s,
        "token",
        "PUT",
        &format!("{BOTS}/{ada_id}"),
        json!({"spec":{"agent":"codex"}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, codex_reopen) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{ada_id}/open"),
        json!({}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        codex_reopen["asid"], codex_asid,
        "switching back to codex must re-adopt codex_asid"
    );

    // Now simulate real conversation turns in `codex_asid`!
    codex_mgr
        .mirror()
        .upsert_timeline_items(
            &AgentSessionId(codex_asid.clone()),
            vec![
                TimelineItem {
                    id: "c-u1".into(),
                    message_id: "cm-001".into(),
                    role: TimelineRole::User,
                    part: AgentPart::Text {
                        text: "Refactor the parser in codex".into(),
                    },
                    seq: 1,
                    created_ms: None,
                    updated_ms: 300,
                    ordinal: 0,
                    attachments: None,
                    image_assets: None,
                    generation: None,
                    origin: None,
                },
                TimelineItem {
                    id: "c-a1".into(),
                    message_id: "cm-002".into(),
                    role: TimelineRole::Assistant,
                    part: AgentPart::Text {
                        text: "Parser refactored cleanly in codex.".into(),
                    },
                    seq: 2,
                    created_ms: None,
                    updated_ms: 301,
                    ordinal: 0,
                    attachments: None,
                    image_assets: None,
                    generation: None,
                    origin: None,
                },
            ],
        )
        .await;

    // 4. Switch `codex` -> `pi` again: must STILL re-adopt `pi_home_1` AND carry
    //    `<handoff_context>` from `codex_asid` into `bot_pending_handoffs` for `pi_home_1`!
    let (st, _) = call(
        &s,
        "token",
        "PUT",
        &format!("{BOTS}/{ada_id}"),
        json!({"spec":{"agent":"pi"}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, pi_reopen_after_codex) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{ada_id}/open"),
        json!({}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(pi_reopen_after_codex["asid"], "pi_home_1");

    let pending_for_pi = store::pending_handoff(&s.db, "pi_home_1")
        .await
        .unwrap()
        .expect("codex turns must populate pending handoff for re-adopted pi home");
    assert_eq!(pending_for_pi.from_agent_id, "codex");
    assert_eq!(pending_for_pi.from_asid, codex_asid);
    assert!(pending_for_pi
        .context
        .contains("Parser refactored cleanly in codex."));

    // Next direct prompt to `pi_home_1` delivers `codex`'s handoff context!
    let (st, _) = call(
        &s,
        "token",
        "POST",
        "/api/agent-sessions/pi_home_1/prompt",
        json!({"text": "Continue from codex work"}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let pi_wire = pi_prompts.lock().unwrap().last().cloned().unwrap();
    assert!(
        pi_wire.contains("Parser refactored cleanly in codex."),
        "re-adopted pi session must receive codex handoff context on next turn: {pi_wire}"
    );
}

#[tokio::test]
async fn migration_step_two_backfills_bot_agent_homes_and_aliases_from_pre_upgrade_db() {
    use crate::platform::store::sqlite::{Migration, SqliteStore};

    let path =
        crate::test_state_dir().join(format!("bots-upgrade-{}.sqlite3", uuid::Uuid::new_v4()));

    // Step 1: Open DB at schema version 2 (steps 0 and 1 only), simulating an existing
    // installation where a Bot already switched from `pi` -> `opencode` prior to upgrade.
    let pre_upgrade = Migration {
        namespace: store::MIGRATION.namespace,
        steps: &store::MIGRATION.steps[..2],
    };
    let old_db = SqliteStore::open(&path, None, &[pre_upgrade]).unwrap();
    old_db
        .call(|db| {
            db.execute(
                "INSERT INTO bots(id, name, name_key, role, spec, fallback, rev, updated_ms, updated_by)
                 VALUES('b_00000000000000000000000000000001', 'Ada', 'ada', 'Helper',
                        '{\"agent\":\"opencode\"}', '[]', 2, 200, 'owner')",
                [],
            )?;
            db.execute(
                "INSERT INTO bot_sessions(agent_id, asid, bot_id, bot_name, role_rev, updated_ms)
                 VALUES('pi', 'pi_older_overflow', 'b_00000000000000000000000000000001', 'Ada', 1, 50),
                       ('pi', 'pi_primary_before_switch', 'b_00000000000000000000000000000001', 'Ada', 1, 100),
                       ('opencode', 'oc_active_after_switch', 'b_00000000000000000000000000000001', 'Ada', 2, 200)",
                [],
            )?;
            db.execute(
                "INSERT INTO bot_homes(bot_id, agent_id, asid, cwd, role_rev, updated_ms)
                 VALUES('b_00000000000000000000000000000001', 'opencode', 'oc_active_after_switch',
                        '/tmp/work', 2, 200)",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    drop(old_db);

    // Step 2: Re-open with full `store::MIGRATION` (runs step 2 backfill!).
    let upgraded = SqliteStore::open(&path, None, &[store::MIGRATION]).unwrap();
    let bot_id = "b_00000000000000000000000000000001";
    let pi_home = store::bot_agent_home(&upgraded, bot_id, "pi")
        .await
        .unwrap()
        .expect("pi home backfilled from bot_sessions");
    assert_eq!(pi_home.asid, "pi_primary_before_switch");
    assert_eq!(pi_home.updated_ms, 100);

    let oc_home = store::bot_agent_home(&upgraded, bot_id, "opencode")
        .await
        .unwrap()
        .expect("opencode home backfilled from bot_homes");
    assert_eq!(oc_home.asid, "oc_active_after_switch");
    assert_eq!(oc_home.cwd, "/tmp/work");

    let priors = store::prior_bot_agent_homes(&upgraded, bot_id, "oc_active_after_switch")
        .await
        .unwrap();
    assert_eq!(priors.len(), 1);
    assert_eq!(priors[0].asid, "pi_primary_before_switch");

    let (bot, home) = store::bot_for_home_asid(&upgraded, "oc_active_after_switch")
        .await
        .unwrap()
        .expect("active home lookup succeeds");
    assert_eq!(bot.id, bot_id);
    assert_eq!(home.agent_id, "opencode");

    let _ = std::fs::remove_file(&path);
}

fn sample_rect_png(width: u32, height: u32) -> Vec<u8> {
    let mut img = image::RgbaImage::new(width, height);
    for (x, y, px) in img.enumerate_pixels_mut() {
        // Distinct quadrants so non-destructive crop changes produce distinct hashes/pixels.
        let r = if x < width / 2 { 220 } else { 40 };
        let g = if y < height / 2 { 60 } else { 200 };
        let b = ((x + y) % 255) as u8;
        *px = image::Rgba([r, g, b, 255]);
    }
    let mut out = Vec::new();
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .unwrap();
    out
}

#[test]
fn bot_name_initial_handles_ascii_cjk_and_blank_names() {
    use super::avatar::bot_name_initial;
    assert_eq!(bot_name_initial("work"), "W");
    assert_eq!(bot_name_initial("  Home Assistant "), "H");
    assert_eq!(bot_name_initial("小助手"), "小");
    assert_eq!(bot_name_initial("   "), "?");
}

#[tokio::test]
async fn bot_avatar_upload_recrop_rename_etag_and_removal_preserve_original() {
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use base64::Engine as _;
    use serde_json::json;
    use tower::ServiceExt;

    let s = state();
    let app =
        crate::orchestration::routes::mount(crate::agents::routes::mount(axum::Router::new()))
            .with_state(s.clone());
    let mut events = s.orchestration_events.subscribe();

    // 1. Create a Named Bot: initially has no `avatar` key in JSON (initial fallback).
    let (status, created) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({"name": "Work", "role": "Build Bot", "spec": {"agent": "opencode"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = created["id"].as_str().unwrap().to_owned();
    assert!(
        created.get("avatar").is_none(),
        "new Bot omits avatar: {created}"
    );
    let _ = events.try_recv();

    // 2. Upload non-square 120x200 PNG via JSON base64 with top-aligned square crop.
    let raw_png = sample_rect_png(120, 200);
    let b64 = base64::engine::general_purpose::STANDARD.encode(&raw_png);
    let (status, with_avatar) = call(
        &s,
        "token",
        "PUT",
        &format!("{BOTS}/{id}/avatar"),
        json!({
            "data_base64": b64,
            "crop": { "x": 0.0, "y": 0.0, "size": 1.0 },
            "base_rev": 1
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{with_avatar}");
    assert_eq!(with_avatar["rev"], 2);
    let av1 = &with_avatar["avatar"];
    let sha1 = av1["sha256"].as_str().unwrap().to_owned();
    let orig_sha = av1["original_sha256"].as_str().unwrap().to_owned();
    assert_eq!(av1["original_width"], 120);
    assert_eq!(av1["original_height"], 200);
    assert_eq!(av1["mime"], "image/png");
    assert_eq!(av1["original_mime"], "image/png");
    assert!(av1["url"]
        .as_str()
        .unwrap()
        .starts_with(&format!("/api/orchestrations/bots/{id}/avatar?v=")));
    // Live WS upsert frame carries the avatar metadata for all paired devices.
    match events.try_recv().unwrap() {
        crate::orchestration::events::OrchestrationEvent::Bots(super::BotsChange::Upsert(b)) => {
            assert_eq!(b.id, id);
            assert_eq!(b.avatar.as_ref().unwrap().sha256, sha1);
        }
        other => panic!("expected Bots Upsert event, got {other:?}"),
    }

    // 3. Fetch binary square avatar, verify dimensions (120x120) and ETag -> 304 Not Modified.
    let get_req = Request::builder()
        .method("GET")
        .uri(av1["url"].as_str().unwrap())
        .header(header::AUTHORIZATION, "Bearer token")
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(get_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let etag = resp
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        resp.headers().get(header::CACHE_CONTROL).unwrap(),
        "private, max-age=31536000, immutable"
    );
    let served_bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let decoded_sq = image::load_from_memory(&served_bytes).unwrap();
    assert_eq!((decoded_sq.width(), decoded_sq.height()), (120, 120));

    let cached_req = Request::builder()
        .method("GET")
        .uri(av1["url"].as_str().unwrap())
        .header(header::AUTHORIZATION, "Bearer token")
        .header(header::IF_NONE_MATCH, &etag)
        .body(Body::empty())
        .unwrap();
    let cached_resp = app.clone().oneshot(cached_req).await.unwrap();
    assert_eq!(cached_resp.status(), StatusCode::NOT_MODIFIED);

    // 4. Non-destructive re-crop (`/avatar/crop`) adjusts square to bottom half without re-upload!
    let (status, recropped) = call(
        &s,
        "token",
        "PUT",
        &format!("{BOTS}/{id}/avatar/crop"),
        json!({
            "crop": { "x": 0.0, "y": 0.4, "size": 1.0 },
            "base_rev": 2
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{recropped}");
    assert_eq!(recropped["rev"], 3);
    let av2 = &recropped["avatar"];
    let sha2 = av2["sha256"].as_str().unwrap().to_owned();
    assert_ne!(
        sha1, sha2,
        "re-cropping different quadrant must update rendered sha256 & URL"
    );
    assert_eq!(
        av2["original_sha256"].as_str().unwrap(),
        orig_sha,
        "original image bytes must remain untouched across re-crops"
    );

    // Original variant still serves exact 120x200 source bytes!
    let orig_req = Request::builder()
        .method("GET")
        .uri(format!("{BOTS}/{id}/avatar?variant=original"))
        .header(header::AUTHORIZATION, "Bearer token")
        .body(Body::empty())
        .unwrap();
    let orig_resp = app.clone().oneshot(orig_req).await.unwrap();
    assert_eq!(orig_resp.status(), StatusCode::OK);
    let orig_served = axum::body::to_bytes(orig_resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    assert_eq!(orig_served.as_ref(), raw_png.as_slice());

    // 5. Peer gateway token is refused (`peer_forbidden`), while second paired device can read.
    let (peer_status, _) = call(
        &s,
        "peer-token",
        "GET",
        &format!("{BOTS}/{id}/avatar/data"),
        json!({}),
    )
    .await;
    assert_eq!(peer_status, StatusCode::FORBIDDEN);
    let (other_status, other_data) = call(
        &s,
        "other-token",
        "GET",
        &format!("{BOTS}/{id}/avatar/data"),
        json!({}),
    )
    .await;
    assert_eq!(other_status, StatusCode::OK);
    assert_eq!(other_data["sha256"], sha2);

    // 6. Renaming Bot or changing its underlying agent preserves its custom avatar!
    let (status, renamed) = call(
        &s,
        "token",
        "PUT",
        &format!("{BOTS}/{id}"),
        json!({
            "name": "Work Companion",
            "spec": { "agent": "claude" },
            "base_rev": 3
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(renamed["rev"], 4);
    assert_eq!(renamed["avatar"]["sha256"], sha2);

    // 7. Stale base_rev on avatar upload returns 409 Conflict with current stored Bot.
    let (status, conflict_body) = call(
        &s,
        "token",
        "PUT",
        &format!("{BOTS}/{id}/avatar/crop"),
        json!({
            "crop": { "x": 0.0, "y": 0.0, "size": 0.5 },
            "base_rev": 2
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict_body["rev"], 4);

    // 8. Reject SVG / non-image payloads and invalid crops cleanly without mutating stored avatar.
    let bad_svg = base64::engine::general_purpose::STANDARD
        .encode(b"<svg xmlns='http://www.w3.org/2000/svg'></svg>");
    let (status, svg_err) = call(
        &s,
        "token",
        "PUT",
        &format!("{BOTS}/{id}/avatar"),
        json!({ "data_base64": bad_svg }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(svg_err["error"]["code"], "invalid_avatar_image");

    let (status, crop_err) = call(
        &s,
        "token",
        "PUT",
        &format!("{BOTS}/{id}/avatar/crop"),
        json!({ "crop": { "x": 0.0, "y": 0.0, "size": 0.0 } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(crop_err["error"]["code"], "invalid_avatar_crop");

    // 9. Remove avatar -> Bot reverts cleanly to `avatar: None` (initial fallback), GET -> 404.
    let (status, cleared) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{id}/avatar/delete"),
        json!({ "base_rev": 4 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cleared["rev"], 5);
    assert!(cleared.get("avatar").is_none());

    let (status, after_clear) = call(
        &s,
        "token",
        "GET",
        &format!("{BOTS}/{id}/avatar/data"),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(after_clear["error"]["code"], "avatar_not_found");
}

#[tokio::test]
async fn bot_supports_both_shepherd_orchestrated_lead_and_solo_project_sessions() {
    use axum::http::StatusCode;
    use serde_json::json;

    assert!(crate::API_CAPABILITIES.contains(&super::BOT_MODES_CAPABILITY));
    let s = state();
    let mut agent = crate::test_support::FakeAgent::new("claude").with_sessions(&[
        ("ses_resident", 1),
        ("ses_solo", 2),
        ("ses_lead", 3),
    ]);
    agent.mcp = Some(std::sync::Arc::new(std::sync::Mutex::new(
        crate::test_support::FakeMcp {
            connected: true,
            ..Default::default()
        },
    )));
    agent
        .next_asids
        .lock()
        .unwrap()
        .extend(["ses_resident", "ses_solo", "ses_lead"].map(String::from));
    s.agent_runtime.attach_for_test(agent.manager()).await;

    let (status, created) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({
            "name": "Turbo Rider",
            "role": "Fast implementation partner.",
            "spec": { "agent": "claude" },
            "fallback": [],
            "default_shepherd": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["default_shepherd"], json!(true));
    let bot_id = created["id"].as_str().unwrap().to_string();
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();

    // 1. Open resident session -> `active_asid` & `backing_asids` populated,
    //    and default Shepherd switch seeded to `true`.
    let (status, opened) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{bot_id}/open"),
        json!({ "cwd": cwd }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    let resident_asid = opened["asid"].as_str().unwrap().to_string();
    let (_, sw) = call(
        &s,
        "token",
        "GET",
        &format!("/api/orchestrations/sessions/{resident_asid}"),
        json!({}),
    )
    .await;
    assert_eq!(sw["enabled"], json!(true), "{sw}");

    // 2. Start a new independent Solo project session (`resident: false, orchestrate: false`):
    //    keeps `active_asid == resident_asid` while adding the new session to `persona_asids`.
    let (status, solo) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{bot_id}/start"),
        json!({
            "goal": "Quick solo bugfix",
            "cwd": cwd,
            "resident": false,
            "orchestrate": false
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{solo}");
    assert_eq!(solo["routed"], json!("solo_session"));
    let solo_asid = solo["asid"].as_str().unwrap().to_string();
    assert_ne!(solo_asid, resident_asid);
    assert_eq!(solo["bot"]["active_asid"], json!(resident_asid));
    assert!(
        solo["bot"]["persona_asids"]
            .as_array()
            .unwrap()
            .contains(&json!(solo_asid)),
        "{solo}"
    );

    // 3. Start a new independent Shepherd-orchestrated Lead project session
    //    (`resident: false, orchestrate: true` / default_shepherd):
    let (status, orch) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{bot_id}/start"),
        json!({
            "goal": "Orchestrated multi-agent feature",
            "cwd": cwd,
            "resident": false,
            "orchestrate": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{orch}");
    assert_eq!(orch["routed"], json!("run"));
    assert_eq!(orch["run"]["request"]["bot_id"], json!(bot_id));
    let lead_asid = orch["coder"]["asid"]
        .as_str()
        .or_else(|| orch["run"]["state"]["coder_asid"].as_str())
        .unwrap()
        .to_string();
    assert_ne!(lead_asid, resident_asid);

    let (_, listed) = call(&s, "token", "GET", BOTS, json!({})).await;
    let bot_view = &listed["bots"][0];
    assert_eq!(bot_view["active_asid"], json!(resident_asid));
    let personas = bot_view["persona_asids"].as_array().unwrap();
    assert!(personas.contains(&json!(solo_asid)), "{bot_view}");
    assert!(personas.contains(&json!(lead_asid)), "{bot_view}");
}

#[tokio::test]
async fn bot_lead_first_turn_merges_role_across_new_resident_failover_busy_and_replay() {
    use axum::http::StatusCode;
    use serde_json::json;

    let s = state();
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();

    // 1. `opencode` (`takes_session_instructions() == true`) + `codex` (`takes_session_instructions() == false`).
    let mut opencode = crate::test_support::FakeAgent::new("opencode")
        .with_sessions(&[("oc_lead_1", 1), ("oc_res_1", 2)]);
    opencode.mcp = Some(std::sync::Arc::new(std::sync::Mutex::new(
        crate::test_support::FakeMcp {
            connected: true,
            ..Default::default()
        },
    )));
    opencode
        .next_asids
        .lock()
        .unwrap()
        .extend(["oc_lead_1", "oc_res_1"].map(String::from));
    let oc_prompts = opencode.prompts.clone();
    s.agent_runtime.attach_for_test(opencode.manager()).await;

    let mut codex = crate::test_support::FakeAgent::new("codex")
        .without_session_instructions()
        .with_sessions(&[("cx_res_1", 1), ("cx_fo_1", 2)]);
    codex.mcp = Some(std::sync::Arc::new(std::sync::Mutex::new(
        crate::test_support::FakeMcp {
            connected: true,
            ..Default::default()
        },
    )));
    codex
        .next_asids
        .lock()
        .unwrap()
        .extend(["cx_res_1", "cx_fo_1"].map(String::from));
    let cx_prompts = codex.prompts.clone();
    s.agent_runtime.attach_for_test(codex.manager()).await;

    // Create Bot A on `opencode` (`takes_session_instructions() == true`) with fallback `codex`.
    let (st, bot_oc) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({
            "name": "Raven Architect",
            "role": "Enforce hexagonal boundaries (TOKEN_RAVEN_101).",
            "spec": { "agent": "opencode" },
            "fallback": [{ "agent": "codex" }],
            "default_shepherd": true
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{bot_oc}");
    let bot_oc_id = bot_oc["id"].as_str().unwrap().to_string();

    // Case A: New Lead on `opencode` (`takes_session_instructions() == true`) + idempotent `client_ref` replay!
    let start_body = json!({
        "client_ref": "bot-oc-replay-ref-1",
        "goal": "Design the storage adapter",
        "cwd": cwd,
        "resident": false,
        "orchestrate": true
    });
    let (st1, run1) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{bot_oc_id}/start"),
        start_body.clone(),
    )
    .await;
    assert_eq!(st1, StatusCode::OK, "{run1}");
    assert_eq!(run1["routed"], json!("run"));
    let run1_id = run1["run"]["id"].as_str().unwrap().to_string();
    let first_oc_wire = oc_prompts.lock().unwrap().first().cloned().unwrap();
    assert!(
        first_oc_wire.contains("TOKEN_RAVEN_101"),
        "takes_session_instructions Lead MUST receive Bot role on turn 1 before send_prompt: {first_oc_wire}"
    );

    // Exact replay with same `client_ref` returns 200 with the same `run.id` (no false 409!).
    let (st_rep, run_rep) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{bot_oc_id}/start"),
        start_body,
    )
    .await;
    assert_eq!(st_rep, StatusCode::OK, "{run_rep}");
    assert_eq!(run_rep["run"]["id"], json!(run1_id));

    // Modified body with the same `client_ref` still returns 409 `client_ref_conflict`!
    let (st_conf, err_conf) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{bot_oc_id}/start"),
        json!({
            "client_ref": "bot-oc-replay-ref-1",
            "goal": "Different mutated goal",
            "cwd": cwd,
            "resident": false,
            "orchestrate": true
        }),
    )
    .await;
    assert_eq!(st_conf, StatusCode::CONFLICT, "{err_conf}");
    assert_eq!(err_conf["error"]["code"], json!("client_ref_conflict"));

    // Case B: Resident Lead on `codex` (`takes_session_instructions() == false`):
    // opening home first leaves `role_rev = 0`, and starting a resident Shepherd Lead
    // MUST still inject the Bot role into turn 1!
    let (st, bot_cx) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({
            "name": "Ghost Reviewer",
            "role": "Check edge cases carefully (TOKEN_GHOST_202).",
            "spec": { "agent": "codex" },
            "default_shepherd": true
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{bot_cx}");
    let bot_cx_id = bot_cx["id"].as_str().unwrap().to_string();

    let (st_open, opened_cx) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{bot_cx_id}/open"),
        json!({ "cwd": cwd }),
    )
    .await;
    assert_eq!(st_open, StatusCode::OK, "{opened_cx}");
    let cx_home_asid = opened_cx["asid"].as_str().unwrap().to_string();

    let res_req = json!({
        "client_ref": "bot-cx-res-lead-1",
        "goal": "Audit error recovery",
        "cwd": cwd,
        "resident": true,
        "orchestrate": true
    });
    let (st_res, res_run) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{bot_cx_id}/start"),
        res_req.clone(),
    )
    .await;
    assert_eq!(st_res, StatusCode::OK, "{res_run}");
    assert_eq!(res_run["routed"], json!("run"));
    let first_cx_wire = cx_prompts.lock().unwrap().first().cloned().unwrap();
    assert!(
        first_cx_wire.contains("TOKEN_GHOST_202"),
        "resident Lead without session-instruction channel MUST receive Bot role on turn 1: {first_cx_wire}"
    );

    // Same `client_ref` replay while resident run is active still returns 200 idempotently...
    let (st_res_rep, res_rep) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{bot_cx_id}/start"),
        res_req,
    )
    .await;
    assert_eq!(st_res_rep, StatusCode::OK, "{res_rep}");
    assert_eq!(res_rep["run"]["id"], res_run["run"]["id"]);

    // ...while a NEW `client_ref` on the busy/active resident Lead returns 409 `bot_busy`
    // with `asid`, NEVER silently dropping the prompt via `200 {"routed": "plain"}`!
    let (st_busy, busy_err) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{bot_cx_id}/start"),
        json!({
            "client_ref": "bot-cx-res-lead-2",
            "goal": "Concurrent conflicting goal",
            "cwd": cwd,
            "resident": true,
            "orchestrate": true
        }),
    )
    .await;
    assert_eq!(st_busy, StatusCode::CONFLICT, "{busy_err}");
    assert_eq!(busy_err["error"]["code"], json!("bot_busy"));
    assert_eq!(busy_err["asid"], json!(cx_home_asid));

    // Case C: Failover from `grok` (quota failure on dispatch) to `codex` fallback preserves Bot role!
    let mut grok_fail = crate::test_support::FakeAgent::new("grok")
        .refusing_dispatch(crate::test_support::DispatchError::Quota)
        .with_sessions(&[("grok_fail_1", 1)]);
    grok_fail.mcp = Some(std::sync::Arc::new(std::sync::Mutex::new(
        crate::test_support::FakeMcp {
            connected: true,
            ..Default::default()
        },
    )));
    grok_fail
        .next_asids
        .lock()
        .unwrap()
        .push_back("grok_fail_1".into());
    s.agent_runtime.attach_for_test(grok_fail.manager()).await;

    let (st_fo_bot, fo_bot) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({
            "name": "Satellite Failover",
            "role": "Keep telemetry clean (TOKEN_FAILOVER_303).",
            "spec": { "agent": "grok" },
            "fallback": [{ "agent": "codex" }],
            "default_shepherd": true
        }),
    )
    .await;
    assert_eq!(st_fo_bot, StatusCode::CREATED, "{fo_bot}");
    let fo_bot_id = fo_bot["id"].as_str().unwrap();
    let (st_fo, fo_run) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{fo_bot_id}/start"),
        json!({
            "client_ref": "bot-fo-lead-1",
            "goal": "Ship metrics exporter",
            "cwd": cwd,
            "resident": false,
            "orchestrate": true
        }),
    )
    .await;
    assert_eq!(st_fo, StatusCode::OK, "{fo_run}");
    let last_cx_wire = cx_prompts.lock().unwrap().last().cloned().unwrap();
    assert!(
        last_cx_wire.contains("TOKEN_FAILOVER_303"),
        "failover Lead candidate must also receive Bot role on turn 1: {last_cx_wire}"
    );
}

#[tokio::test]
async fn start_bot_validates_reserved_refs_and_guards_resident_solo_and_replay_switches() {
    use axum::http::StatusCode;
    use serde_json::json;

    let s = state();
    let mut agent = crate::test_support::FakeAgent::new("claude")
        .with_sessions(&[("ses_res_solo_1", 1), ("ses_res_lead_1", 2)]);
    agent.mcp = Some(std::sync::Arc::new(std::sync::Mutex::new(
        crate::test_support::FakeMcp {
            connected: true,
            ..Default::default()
        },
    )));
    agent
        .next_asids
        .lock()
        .unwrap()
        .extend(["ses_res_solo_1", "ses_res_lead_1"].map(String::from));
    s.agent_runtime.attach_for_test(agent.manager()).await;

    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let (st_c, bot1) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({
            "name": "Solo Guard",
            "role": "Test resident switches.",
            "spec": { "agent": "claude" },
            "fallback": [],
            "default_shepherd": true
        }),
    )
    .await;
    assert_eq!(st_c, StatusCode::CREATED, "{bot1}");
    let bot1_id = bot1["id"].as_str().unwrap();

    // 1. Reserved `client_ref` (`action:...`) is rejected before branch selection in Solo mode,
    // creating no task, no session, and no switch entry.
    let (st_bad_ref, bad_ref) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{bot1_id}/start"),
        json!({
            "client_ref": "action:run_fake:steal",
            "goal": "Attempt reserved ref",
            "cwd": cwd,
            "resident": false,
            "orchestrate": false
        }),
    )
    .await;
    assert_eq!(st_bad_ref, StatusCode::BAD_REQUEST, "{bad_ref}");
    assert!(
        s.tasks
            .open_tasks(Default::default())
            .await
            .unwrap()
            .is_empty(),
        "rejected client_ref must create zero tasks"
    );

    // 2. First-time creation of a Resident Solo session (`resident: true, orchestrate: false`)
    // on a `default_shepherd = true` Bot must explicitly persist `session_switch = Some(false)`.
    let (st_solo, res_solo) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{bot1_id}/start"),
        json!({
            "client_ref": "res-solo-first",
            "goal": "Quick solo edit",
            "cwd": cwd,
            "resident": true,
            "orchestrate": false
        }),
    )
    .await;
    assert_eq!(st_solo, StatusCode::OK, "{res_solo}");
    let solo_asid = res_solo["asid"].as_str().unwrap();
    assert_eq!(
        crate::orchestration::settings::session_switch(&s.db, "claude", solo_asid)
            .await
            .unwrap(),
        Some(false),
        "first-time Resident Solo must store session_switch = false even when default_shepherd is true"
    );

    // 3. Resident Lead (`resident: true, orchestrate: true`) followed by switching back to Solo,
    // then replaying the old Lead `client_ref` (and testing a conflicting `client_ref`):
    // neither replay nor 409 conflict may flip `session_switch` back to `true`!
    let (st_c2, bot2) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({
            "name": "Replay Guard",
            "role": "Test replay switch safety.",
            "spec": { "agent": "claude" },
            "fallback": [],
            "default_shepherd": true
        }),
    )
    .await;
    assert_eq!(st_c2, StatusCode::CREATED);
    let bot2_id = bot2["id"].as_str().unwrap();

    let (st_lead, lead_run) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{bot2_id}/start"),
        json!({
            "client_ref": "res-lead-ref-1",
            "goal": "Coordinate subsystem refactor",
            "cwd": cwd,
            "resident": true,
            "orchestrate": true
        }),
    )
    .await;
    assert_eq!(st_lead, StatusCode::OK, "{lead_run}");
    let lead_asid = lead_run["run"]["state"]["coder_asid"]
        .as_str()
        .unwrap_or("ses_res_lead_1")
        .to_string();

    // User switches the resident session back to Solo (`enabled = false`).
    crate::orchestration::settings::set_session_switch(
        &s.db,
        "claude",
        &lead_asid,
        false,
        "user_test",
    )
    .await
    .unwrap();

    // Exact replay returns 200 without flipping `session_switch` back to `true`.
    let (st_replay, replay_ans) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{bot2_id}/start"),
        json!({
            "client_ref": "res-lead-ref-1",
            "goal": "Coordinate subsystem refactor",
            "cwd": cwd,
            "resident": true,
            "orchestrate": true
        }),
    )
    .await;
    assert_eq!(st_replay, StatusCode::OK, "{replay_ans}");
    assert_eq!(
        crate::orchestration::settings::session_switch(&s.db, "claude", &lead_asid)
            .await
            .unwrap(),
        Some(false),
        "replaying an old Lead client_ref must not re-enable orchestration after user switched to Solo"
    );

    // Conflicting payload with the same `client_ref` returns 409 without flipping `session_switch`.
    let (st_conflict, conflict_ans) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{bot2_id}/start"),
        json!({
            "client_ref": "res-lead-ref-1",
            "goal": "Different conflicting goal",
            "cwd": cwd,
            "resident": true,
            "orchestrate": true
        }),
    )
    .await;
    assert_eq!(st_conflict, StatusCode::CONFLICT, "{conflict_ans}");
    assert_eq!(
        crate::orchestration::settings::session_switch(&s.db, "claude", &lead_asid)
            .await
            .unwrap(),
        Some(false),
        "conflicting client_ref must return 409 with zero side effects on session_switch"
    );
}

#[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
#[tokio::test]
async fn dispatch_records_durable_source_asid_and_parent_task_linkage() {
    use crate::tasks::domain::{PrincipalKind, Requested, TaskId, TaskPrincipal};
    use crate::tasks::service::{DelegateRequest, Delivery};
    use crate::test_support::FakeAgent;
    use axum::http::StatusCode;
    use serde_json::json;

    let mut s = state();
    s.generation = format!("gen-src-{}", uuid::Uuid::new_v4()).into();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();

    let claude = FakeAgent::new("claude").with_sessions(&[("caller-src", 1)]);
    s.agent_runtime.attach_for_test(claude.manager()).await;
    s.agent_runtime
        .record_session_route("caller-src", "claude")
        .await;

    let pi = FakeAgent::new("pi").with_sessions(&[("pi_bot_1", 1)]);
    s.agent_runtime.attach_for_test(pi.manager()).await;

    // Bind a task on `caller-src` so `@Bot` dispatch from `caller-src` inherits
    // both `source_asid` and `parent_task_id`, while preserving `parent_id == None`
    // on the resident catalog Bot's own session.
    let caller_task = s
        .tasks
        .delegate_with(
            &s,
            Requested::mcp(TaskPrincipal {
                kind: PrincipalKind::Device,
                id: "phone".into(),
            }),
            DelegateRequest {
                goal: "User Lead session".into(),
                cwd: Some(cwd.clone()),
                agent_id: Some("claude".into()),
                delivery: Some(Delivery::Session),
                ..Default::default()
            },
            Some("caller-src"),
            None,
            false,
            None,
            None,
        )
        .await
        .unwrap();

    let (st_bot, bot) = call(
        &s,
        "token",
        "POST",
        BOTS,
        json!({"name":"Inspector","role":"Checks paging.","spec":{"agent":"pi"}}),
    )
    .await;
    assert_eq!(st_bot, StatusCode::CREATED);
    let bot_id = bot["id"].as_str().unwrap();

    let (st_disp, disp) = call(
        &s,
        "token",
        "POST",
        &format!("{BOTS}/{bot_id}/dispatch"),
        json!({
            "goal": "Inspect admin paging",
            "cwd": cwd,
            "source_asid": "caller-src"
        }),
    )
    .await;
    assert_eq!(st_disp, StatusCode::OK, "{disp}");
    assert_eq!(disp["source_asid"], "caller-src");
    assert!(
        disp["session"]["parent_id"].is_null(),
        "resident catalog Bot session must remain top-level in Bots catalog"
    );

    let bot_task_id = TaskId(disp["task_id"].as_str().unwrap().to_owned());
    let view = s.tasks.own_view(&bot_task_id).await.unwrap();
    assert_eq!(view.source_asid.as_deref(), Some("caller-src"));
    assert_eq!(
        view.parent_task_id.as_deref(),
        Some(caller_task.task_id.as_str())
    );

    let listed = s.tasks.list_home(50).await.unwrap();
    let listed_bot = listed
        .iter()
        .find(|t| t.task_id == bot_task_id.0)
        .expect("dispatched bot task in list_home");
    assert_eq!(listed_bot.source_asid.as_deref(), Some("caller-src"));
    assert_eq!(
        listed_bot.parent_task_id.as_deref(),
        Some(caller_task.task_id.as_str())
    );
    let caller_listed = listed
        .iter()
        .find(|t| t.task_id == caller_task.task_id)
        .expect("caller task in list_home");
    assert!(
        caller_listed.source_asid.is_none(),
        "standalone task without session notice target must omit source_asid"
    );
    let serialized_caller = serde_json::to_value(caller_listed).unwrap();
    assert!(
        serialized_caller.get("source_asid").is_none(),
        "None source_asid should be skipped in JSON output"
    );
}
