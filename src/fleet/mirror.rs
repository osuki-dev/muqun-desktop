//! A delegation to another of the owner's computers. The task runs there as
//! an ordinary task of that gateway's own ledger; here it is a mirror under
//! the caller's task, moved by the peer's `task` frames while a socket is up
//! (one per peer, while any mirror of it is open) and by the driver's 60 s
//! pass when it is not. A mirror never fails because its peer went quiet:
//! it keeps its last state, and its view says when the peer was last heard.

use std::time::Duration;

use serde_json::json;
use tokio::time::Instant;

use super::peer_client::{
    FeedItem, PeerCallError, PeerClient, PeerError, RemoteTask, RemoteTaskDetail, TaskFeed,
};
use super::peers::Peer;
use crate::tasks::domain::{
    now_ms, one_line, Requested, Task, TaskBinding, TaskChange, TaskFilter, TaskId, TaskKind,
    TaskState, REPORTED_STATES,
};
use crate::tasks::service::{DelegateRequest, TaskError, TaskView, OPEN_STATES, SUMMARY_CHARS};
use crate::AppState;

const SOURCE: &str = "peer";
/// How a failed mirror's summary ends after its computer's name (the one in
/// its binding), and the `reason` its view carries for it: the summary stays
/// prose, and the phone words the reason itself.
const UNLINKED_THERE: &str = " no longer accepts this computer";
const UNLINKED_HERE: &str = " was unlinked";
const NO_LONGER_LINKED: &str = " is no longer linked";
const LOST_THERE: &str = " no longer has this task";
const NOT_CONFIRMED: &str = " did not confirm the task";
const ENDINGS: [(&str, &str); 5] = [
    (UNLINKED_THERE, "peer_unlinked"),
    (UNLINKED_HERE, "peer_unlinked"),
    (NO_LONGER_LINKED, "peer_unlinked"),
    (LOST_THERE, "peer_lost_task"),
    (NOT_CONFIRMED, "peer_not_confirmed"),
];
/// How often a quiet socket re-checks whether any mirror of its peer is
/// still open, and looks for the task of a mirror whose create got no answer.
const IDLE_CHECK: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(30)
};
/// The first wait before a socket is opened again, doubling up to the last.
/// A socket that lived less than [`IDLE_CHECK`] counts as a failed one.
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MOST: Duration = Duration::from_secs(15);
/// How long a mirror whose create got no answer looks for its task over
/// there before it fails as not confirmed.
const ADOPT_WITHIN: Duration = Duration::from_secs(120);

/// Open `request` on `peer` and keep a mirror of it here, under the caller's
/// task. A peer that cannot take it leaves a failed mirror (or none, when it
/// is known to be quiet) and says why. A create that got no answer leaves a
/// dispatching mirror whose task over there is still to be found
/// (`remote_task_id` empty): the next read of the peer finds it, or fails
/// the mirror after [`ADOPT_WITHIN`].
pub(crate) async fn delegate_with_auto_approve(
    state: &AppState,
    by: Requested,
    peer: Peer,
    request: DelegateRequest,
    auto_approve: Option<bool>,
) -> Result<TaskView, TaskError> {
    let name = peer.name.clone();
    let Some(peer) = state.peers.checked(state, peer).await else {
        return Err(TaskError::PeerUnauthorized(name));
    };
    let now = now_ms();
    if !state.peers.reachable(&peer, now) {
        return Err(TaskError::MachineUnreachable(
            state.peers.unreachable_message(&peer, now),
        ));
    }
    // Kept on the mirror (the kernel's own reference, else a new one) and
    // sent with the create (see `sent_ref`): how the task over there is found
    // when the create gets no answer.
    let client_ref = mirror_ref(request.client_ref.as_deref());
    let mirror = state
        .tasks
        .record_with_spec(
            &Task {
                id: TaskId::new(),
                kind: TaskKind::Delegation,
                goal: request.goal.clone(),
                cwd: request.cwd.clone(),
                binding: TaskBinding::None,
                state: TaskState::Queued,
                summary: None,
                exit_code: None,
                created_by: by.by,
                created_ms: now,
                updated_ms: now,
                seq: 0,
                parent: by.parent,
                origin: by.origin,
                label: request.label.clone(),
                requester_name: by.name,
                session_title: None,
                mentions: request.mentions.clone(),
                client_ref: Some(client_ref.clone()),
                requester_server_id: None,
                reopened_ms: None,
                reopen_count: 0,
            },
            request.spec.as_ref(),
        )
        .await?;
    // Filed under the run in that write: a Stop that read the run's tasks
    // before it is seen here, and nothing is asked of the peer.
    if state.tasks.in_closed_run(&mirror.id).await? {
        let _ = state
            .tasks
            .move_to(
                &mirror.id,
                TaskChange {
                    to: TaskState::Cancelled,
                    note: Some("The run was stopped".into()),
                    source: SOURCE.into(),
                    ..Default::default()
                },
            )
            .await;
        return Err(TaskError::RunClosed);
    }
    let mut body = json!({ "goal": request.goal, "client_ref": sent_ref(&client_ref) });
    for (key, value) in [
        ("label", &request.label),
        ("cwd", &request.cwd),
        ("agent_id", &request.agent_id),
        ("mode", &request.mode),
        ("model", &request.model),
        ("variant", &request.variant),
        ("session_id", &request.session_id),
    ] {
        if let Some(value) = value {
            body[key] = json!(value);
        }
    }
    if let Some(enabled) = auto_approve {
        body["auto_approve"] = json!(enabled);
    }
    let created = match PeerClient::for_peer(&peer) {
        Ok(client) => client.create_task_detailed(&body).await,
        Err(_) => Err(PeerError::Unreachable("client".into()).into()),
    };
    let remote = match created {
        Ok(remote) => Some(remote),
        Err(PeerCallError {
            error: PeerError::NoAnswer(_),
            ..
        }) => None,
        Err(error) => {
            let error = refusal_detailed(state, &peer, error).await;
            state
                .tasks
                .record_failure(&mirror, failed(&error.to_string()))
                .await;
            return Err(error);
        }
    };
    if remote.is_some() {
        state.peers.mark_seen(&peer.peer_id).await;
    }
    let remote_task_id = remote
        .as_ref()
        .map(|remote| remote.task_id.clone())
        .unwrap_or_default();
    let bound = binding(&peer, remote_task_id);
    let moved = state
        .tasks
        .move_to(
            &mirror.id,
            TaskChange {
                binding: Some(bound.clone()),
                to: TaskState::Dispatching,
                source: SOURCE.into(),
                ..Default::default()
            },
        )
        .await;
    let mirror = match moved {
        Ok(mirror) => mirror,
        Err(error) => {
            // Ended (a Stop) while the peer was asked: the task there is
            // stopped too before anyone is answered.
            let ended = state.tasks.task(&mirror.id).await.ok().flatten();
            if let Some(ended) = ended.filter(|task| task.state.is_terminal()) {
                // Kept with the remote id: a stop that fails now is asked
                // again from the stored mirror.
                state.tasks.bind_ended_mirror(&ended.id, &bound).await;
                let ended = Task {
                    binding: bound,
                    ..ended
                };
                if let Err(error) = state.tasks.stop_work(state, &ended).await {
                    tracing::warn!(task = %ended.id.0, %error, "a mirror stopped here is not stopped there yet");
                }
                if state.tasks.in_closed_run(&mirror.id).await.unwrap_or(true) {
                    return Err(TaskError::RunClosed);
                }
            }
            return Err(error);
        }
    };
    if let Some(remote) = &remote {
        apply(state, &mirror, remote).await;
        // A frame sent before the binding above found no mirror: read once.
        if let Ok(client) = PeerClient::for_peer(&peer) {
            if let Ok(detail) = client.read_task_full_detail(&remote.task_id).await {
                if let Some(mirror) = state.tasks.task(&mirror.id).await? {
                    apply_detail(state, &mirror, &detail).await;
                }
            }
        }
    }
    watch(state, &peer.peer_id);
    let now = state
        .tasks
        .task(&mirror.id)
        .await?
        .ok_or(TaskError::NotFound)?;
    Ok(state.tasks.present(&now).await)
}

/// How long another computer is asked to wait for a command before it
/// answers: within the peer client's request timeout. The rest of the
/// caller's wait is spent here, on the mirror.
const PEER_COMMAND_WAIT_S: u64 = 5;

/// A command run on another computer (`exec.run` with `machine`), as its
/// create answered.
pub(crate) struct RemoteRun {
    pub task: TaskView,
    pub exit_code: Option<i32>,
    pub stdout_tail: Option<String>,
    pub ready: bool,
}

/// Run `command` on `peer` as a command task of its own ledger -- a
/// visible pane there, no agent session -- and keep a command mirror of it
/// here, under the caller's task, moved as a delegation's mirror is. A peer
/// that cannot take it leaves a failed mirror and says why.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_command(
    state: &AppState,
    by: Requested,
    peer: Peer,
    command: String,
    cwd: Option<String>,
    timeout: Duration,
    command_name: Option<String>,
    ready: Option<String>,
    client_ref: Option<String>,
) -> Result<RemoteRun, TaskError> {
    let name = peer.name.clone();
    let Some(peer) = state.peers.checked(state, peer).await else {
        return Err(TaskError::PeerUnauthorized(name));
    };
    let check_now = now_ms();
    if !state.peers.reachable(&peer, check_now) {
        return Err(TaskError::MachineUnreachable(
            state.peers.unreachable_message(&peer, check_now),
        ));
    }
    if (command_name.is_some() || ready.is_some())
        && !peer
            .capabilities
            .iter()
            .any(|cap| cap == crate::platform::metadata::REMOTE_NAMED_COMMANDS_CAPABILITY)
    {
        let client = PeerClient::for_peer(&peer).map_err(|_| {
            TaskError::MachineUnreachable(state.peers.unreachable_message(&peer, now_ms()))
        })?;
        let caps = match client.capabilities().await {
            Ok(caps) => {
                state.peers.mark_seen(&peer.peer_id).await;
                caps
            }
            Err(error) => return Err(refusal(state, &peer, error).await),
        };
        if !caps
            .names
            .iter()
            .any(|cap| cap == crate::platform::metadata::REMOTE_NAMED_COMMANDS_CAPABILITY)
        {
            return Err(TaskError::FeatureUnsupported(format!(
                "{}'s Muqun Gateway does not support remote name/ready commands (missing capability {}); upgrade the Muqun Gateway on {} and try again.",
                peer.name,
                crate::platform::metadata::REMOTE_NAMED_COMMANDS_CAPABILITY,
                peer.name
            )));
        }
    }
    let now = now_ms();
    let client_ref = mirror_ref(client_ref.as_deref());
    let mirror = state
        .tasks
        .record(&Task {
            id: TaskId::new(),
            kind: TaskKind::Command,
            goal: command.clone(),
            cwd: cwd.clone(),
            binding: TaskBinding::None,
            state: TaskState::Queued,
            summary: None,
            exit_code: None,
            created_by: by.by,
            created_ms: now,
            updated_ms: now,
            seq: 0,
            parent: by.parent,
            origin: by.origin,
            label: command_name.clone(),
            requester_name: by.name,
            session_title: None,
            mentions: Vec::new(),
            client_ref: Some(client_ref.clone()),
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        })
        .await?;
    let max_peer_wait = if ready.is_some() {
        crate::mcp::tools::MAX_WAIT_S
    } else {
        PEER_COMMAND_WAIT_S
    };
    let mut body = json!({
        "kind": "command",
        "command": command,
        "client_ref": sent_ref(&client_ref),
        "timeout_s": timeout.as_secs().clamp(1, max_peer_wait),
    });
    if let Some(cwd) = &cwd {
        body["cwd"] = json!(cwd);
    }
    if let Some(command_name) = &command_name {
        body["name"] = json!(command_name);
    }
    if let Some(ready) = &ready {
        body["ready"] = json!(ready);
    }
    let created = match PeerClient::for_peer(&peer) {
        Ok(client) => client.create_command_detailed(&body).await,
        Err(_) => Err(PeerError::Unreachable("client".into()).into()),
    };
    let (remote, answer) = match created {
        Ok((remote, answer)) => (Some(remote), Some(answer)),
        Err(PeerCallError {
            error: PeerError::NoAnswer(_),
            ..
        }) => (None, None),
        Err(error) => {
            let error = refusal_detailed(state, &peer, error).await;
            state
                .tasks
                .record_failure(&mirror, failed(&error.to_string()))
                .await;
            return Err(error);
        }
    };
    if remote.is_some() {
        state.peers.mark_seen(&peer.peer_id).await;
    }
    let remote_task_id = remote
        .as_ref()
        .map(|remote| remote.task_id.clone())
        .unwrap_or_default();
    let mirror = state
        .tasks
        .move_to(
            &mirror.id,
            TaskChange {
                binding: Some(binding(&peer, remote_task_id)),
                to: TaskState::Dispatching,
                source: SOURCE.into(),
                ..Default::default()
            },
        )
        .await?;
    if let Some(remote) = &remote {
        apply(state, &mirror, remote).await;
    }
    watch(state, &peer.peer_id);
    let now = state
        .tasks
        .task(&mirror.id)
        .await?
        .ok_or(TaskError::NotFound)?;
    let field = |key: &str| answer.as_ref().and_then(|answer| answer.get(key).cloned());
    Ok(RemoteRun {
        task: state.tasks.present(&now).await,
        exit_code: field("exit_code")
            .and_then(|code| code.as_i64())
            .and_then(|code| i32::try_from(code).ok()),
        stdout_tail: field("stdout_tail").and_then(|tail| tail.as_str().map(str::to_owned)),
        ready: field("ready")
            .and_then(|ready| ready.as_bool())
            .unwrap_or(false),
    })
}

/// A command mirror's live or finished output tail and exit code, as the
/// command task over there reports them. `None` when that computer cannot be
/// read.
pub(crate) async fn command_result(state: &AppState, task: &Task) -> Option<(Option<i32>, String)> {
    let TaskBinding::Peer {
        peer_id,
        remote_task_id,
        ..
    } = &task.binding
    else {
        return None;
    };
    let peer = state.peers.get(peer_id).await?;
    let (there, live_tail) = PeerClient::for_peer(&peer)
        .ok()?
        .read_task_detail(remote_task_id)
        .await
        .ok()?;
    state.peers.mark_seen(peer_id).await;
    if there.state.is_terminal() {
        apply(state, task, &there).await;
    }
    let tail = match live_tail {
        Some(tail) => tail,
        None => {
            let summary = there.summary.unwrap_or_default();
            match summary.split_once('\n') {
                Some((first, rest)) if first.starts_with("exit ") => rest.to_owned(),
                _ => String::new(),
            }
        }
    };
    Some((there.exit_code, tail))
}

/// The reference a new mirror keeps: the caller's explicit idempotency/auto
/// reference or the kernel's own effect reference, else a new random nonce.
fn mirror_ref(asked: Option<&str>) -> String {
    asked
        .map(str::trim)
        .filter(|asked| !asked.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string())
}

/// The reference a mirror sends with its create: its own when already a plain
/// peer-safe token, or a deterministic hex SHA-256 digest for kernel-reserved
/// references and prefixed MCP idempotency keys (`idem:...`, `auto:...`).
fn sent_ref(kept: &str) -> String {
    use sha2::{Digest, Sha256};
    let safe_plain = !crate::orchestration::kernel::store::is_reserved_ref(kept)
        && !kept.is_empty()
        && kept.len() <= 64
        && kept
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if safe_plain {
        return kept.to_owned();
    }
    let digest = Sha256::digest(kept.as_bytes());
    digest.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// Reconcile an unconfirmed peer delegation mirror (`Dispatching` with empty
/// `remote_task_id`) when the caller retries with the same `idempotency_key`:
/// - if the task exists on the peer, bind `remote_task_id` immediately and
///   return the updated [`TaskView`] so the retry deduplicates cleanly;
/// - if the peer answers `own_tasks()` without a match after the initial 5s
///   connect grace window, mark the orphaned mirror failed (`NOT_CONFIRMED`)
///   and return `None` so the caller can re-dispatch instead of being stuck in
///   `dispatching`.
pub(crate) async fn reconcile_unconfirmed_on_retry(
    state: &AppState,
    id: &TaskId,
) -> Option<TaskView> {
    const RETRY_GRACE_MS: u64 = 5_000;
    let mirror = state.tasks.task(id).await.ok().flatten()?;
    let TaskBinding::Peer {
        ref peer_id,
        ref remote_task_id,
        ..
    } = mirror.binding
    else {
        return Some(state.tasks.present(&mirror).await);
    };
    if mirror.state != TaskState::Dispatching || !remote_task_id.is_empty() {
        return Some(state.tasks.present(&mirror).await);
    }
    let Some(peer) = state.peers.get(peer_id).await else {
        return Some(state.tasks.present(&mirror).await);
    };
    let Ok(client) = PeerClient::for_peer(&peer) else {
        return Some(state.tasks.present(&mirror).await);
    };
    match client.own_tasks().await {
        Ok(theirs) => {
            if let Some(remote) = theirs.into_iter().find(|task| sent_for(&mirror, task)) {
                let (agent, model) = reported_agent(&mirror);
                let bound = with_agent(binding(&peer, remote.task_id.clone()), agent, model);
                if let Ok(updated) = state
                    .tasks
                    .move_to(
                        &mirror.id,
                        TaskChange {
                            binding: Some(bound),
                            to: TaskState::Dispatching,
                            source: SOURCE.into(),
                            ..Default::default()
                        },
                    )
                    .await
                {
                    apply(state, &updated, &remote).await;
                }
                let refreshed = state.tasks.task(id).await.ok().flatten().unwrap_or(mirror);
                return Some(state.tasks.present(&refreshed).await);
            }
            if now_ms().saturating_sub(mirror.created_ms) >= RETRY_GRACE_MS {
                state
                    .tasks
                    .record_failure(&mirror, ended(&mirror, NOT_CONFIRMED))
                    .await;
                return None;
            }
            Some(state.tasks.present(&mirror).await)
        }
        Err(_) => Some(state.tasks.present(&mirror).await),
    }
}

/// Whether `theirs` is the task `mirror`'s create opened over there.
fn sent_for(mirror: &Task, theirs: &RemoteTask) -> bool {
    mirror
        .client_ref
        .as_deref()
        .is_some_and(|kept| theirs.client_ref.as_deref() == Some(sent_ref(kept).as_str()))
}

fn binding(peer: &Peer, remote_task_id: String) -> TaskBinding {
    TaskBinding::Peer {
        peer_id: peer.peer_id.clone(),
        peer_server_id: peer.server_id.clone(),
        remote_task_id,
        peer_name: peer.name.clone(),
        agent_id: None,
        model: None,
    }
}

/// `binding` with the agent and model the computer over there reported.
fn with_agent(
    mut binding: TaskBinding,
    agent: Option<String>,
    model: Option<String>,
) -> TaskBinding {
    if let TaskBinding::Peer {
        agent_id: bound_agent,
        model: bound_model,
        ..
    } = &mut binding
    {
        *bound_agent = agent;
        *bound_model = model;
    }
    binding
}

/// The agent and model the computer over there reported for mirror `task`.
fn reported_agent(task: &Task) -> (Option<String>, Option<String>) {
    match &task.binding {
        TaskBinding::Peer {
            agent_id, model, ..
        } => (agent_id.clone(), model.clone()),
        _ => (None, None),
    }
}

/// What the peer's refusal means for the caller; a link the peer no longer
/// knows is forgotten here, so the phone's reconciler links it afresh (§10.10).
async fn refusal(state: &AppState, peer: &Peer, error: PeerError) -> TaskError {
    refusal_detailed(state, peer, error.into()).await
}

async fn refusal_detailed(state: &AppState, peer: &Peer, error: PeerCallError) -> TaskError {
    let machine = peer.name.clone();
    match error.error {
        PeerError::Unreachable(why) => {
            state.peers.presence.down_with(
                &peer.peer_id,
                super::peers::PeerLinkStage::ConnectFailed,
                format!("TCP connect failed ({why})"),
            );
            TaskError::MachineUnreachable(state.peers.unreachable_message(peer, now_ms()))
        }
        PeerError::NoAnswer(why) => {
            state.peers.presence.down_with(
                &peer.peer_id,
                super::peers::PeerLinkStage::HttpTimeout,
                format!(
                    "TCP connected, but Muqun Gateway timed out answering request ({why}; machine may be under heavy load)"
                ),
            );
            TaskError::MachineUnreachable(state.peers.unreachable_message(peer, now_ms()))
        }
        PeerError::Unauthorized => {
            unauthorized(state, &peer.peer_id).await;
            TaskError::PeerUnauthorized(machine)
        }
        PeerError::Refused { code, .. } if code == "delegations_disabled" => {
            TaskError::DelegationsDisabled(machine)
        }
        PeerError::Refused { code, .. } => TaskError::PeerRefused {
            machine,
            code,
            detail: error.detail,
        },
    }
}

/// How `mirror` moves to match `remote`, if at all: never backwards, never
/// out of an end, and on a new question while waiting (a new line). The
/// peer's line is cut to a summary's length, as every local one is.
pub(crate) fn mirror_change(mirror: &Task, remote: &RemoteTask) -> Option<TaskChange> {
    if mirror.state.is_terminal() {
        return None;
    }
    // A task still starting over there is dispatching here, and never goes back.
    let to = match remote.state {
        TaskState::Queued | TaskState::Dispatching if mirror.state == TaskState::Queued => {
            TaskState::Dispatching
        }
        TaskState::Queued | TaskState::Dispatching => return None,
        state => state,
    };
    let summary = remote
        .summary
        .as_deref()
        .map(|line| one_line(line, SUMMARY_CHARS))
        .filter(|line| !line.is_empty());
    let asks_anew = to == TaskState::Waiting && summary.is_some() && summary != mirror.summary;
    if to == mirror.state && !asks_anew {
        return None;
    }
    Some(TaskChange {
        to,
        source: SOURCE.into(),
        summary,
        exit_code: remote.exit_code,
        ..Default::default()
    })
}

/// Copy `remote` into `mirror`: its progress line, and its state when that
/// says something new. When a delegation mirror settles into a reported state,
/// also fetch and cache its full untruncated detail (`answer`, `WorkResult`,
/// archived `report`) from the peer before transitioning so notices and
/// subsequent offline reads retain the full result. Whether the mirror moved.
pub(crate) async fn apply(state: &AppState, mirror: &Task, remote: &RemoteTask) -> bool {
    if mirror.kind == TaskKind::Delegation
        && REPORTED_STATES.contains(&remote.state)
        && remote.reopen_count >= mirror.reopen_count
    {
        if let Some(detail) = fetch_peer_detail(state, mirror).await {
            return apply_detail(state, mirror, &detail).await;
        }
    }
    apply_inner(state, mirror, remote, None).await
}

/// Apply a pre-fetched [`RemoteTaskDetail`] onto `mirror`, caching its full
/// `answer`, `WorkResult`, and archived `report` durably on this gateway.
pub(crate) async fn apply_detail(
    state: &AppState,
    mirror: &Task,
    detail: &RemoteTaskDetail,
) -> bool {
    apply_inner(state, mirror, &detail.task, Some(detail)).await
}

async fn apply_inner(
    state: &AppState,
    mirror: &Task,
    remote: &RemoteTask,
    detail: Option<&RemoteTaskDetail>,
) -> bool {
    if remote.reopen_count < mirror.reopen_count {
        return false;
    }
    let mut reopened = None;
    if mirror.kind == TaskKind::Delegation
        && mirror.state != TaskState::Cancelled
        && remote.reopen_count > mirror.reopen_count
    {
        reopened = state
            .tasks
            .move_to(
                &mirror.id,
                TaskChange {
                    to: TaskState::Working,
                    source: SOURCE.into(),
                    reopen: true,
                    clear_round: true,
                    expected_seq: Some(mirror.seq),
                    reopen_count: Some(remote.reopen_count),
                    reopened_ms: remote.reopened_ms,
                    ..Default::default()
                },
            )
            .await
            .ok();
        if reopened.is_none() {
            return false;
        }
    }
    let mirror = reopened.as_ref().unwrap_or(mirror);
    if let (Some(line), false) = (&remote.progress, remote.state.is_terminal()) {
        state.tasks.note_progress(state, &mirror.id, line).await;
    }
    // Before any move: an ending mirror keeps the title it had.
    if let (Some(title), false) = (&remote.title, mirror.state.is_terminal()) {
        state.tasks.mirror_titled(&mirror.id, title).await;
    }
    // Who works on it is what the computer over there reports, once it does.
    let reported = (remote.agent_id(), remote.model.clone());
    if reported.1.is_some() && reported != reported_agent(mirror) {
        let binding = with_agent(mirror.binding.clone(), reported.0, reported.1);
        state.tasks.mirror_rebound(&mirror.id, &binding).await;
    }
    if remote.state.is_terminal() {
        state.tasks.take_queued_sends(&mirror.id);
    }
    let Some(mut change) = mirror_change(mirror, remote) else {
        if let Some(detail) = detail {
            if mirror.kind == TaskKind::Delegation
                && REPORTED_STATES.contains(&mirror.state)
                && !state.tasks.is_peer_result_hydrated(mirror).await
            {
                state.tasks.cache_peer_detail(mirror, detail).await;
            }
        }
        return reopened.is_some();
    };
    if let Some(detail) = detail {
        if mirror.kind == TaskKind::Delegation && REPORTED_STATES.contains(&change.to) {
            if let Some(ref work_result) = detail.result {
                let _ = state.tasks.set_result(&mirror.id, work_result).await;
            }
            if let Some(ref report) = detail.report {
                let _ = state.tasks.save_report(&mirror.id, report).await;
            }
            let full_answer = detail
                .answer
                .as_deref()
                .or(detail.completion_note.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if full_answer.is_some() {
                change.note = full_answer;
            }
        }
    }
    match state.tasks.move_to(&mirror.id, change).await {
        Ok(updated) => {
            if let Some(detail) = detail {
                if updated.kind == TaskKind::Delegation && REPORTED_STATES.contains(&updated.state)
                {
                    state.tasks.cache_peer_detail(&updated, detail).await;
                }
            }
            true
        }
        Err(error) => {
            tracing::debug!(task = %mirror.id.0, %error, "mirror not moved");
            false
        }
    }
}

async fn fetch_peer_detail(state: &AppState, mirror: &Task) -> Option<RemoteTaskDetail> {
    let TaskBinding::Peer {
        peer_id,
        remote_task_id,
        ..
    } = &mirror.binding
    else {
        return None;
    };
    if remote_task_id.is_empty() {
        return None;
    }
    let peer = state
        .peers
        .get(peer_id)
        .await
        .filter(|peer| !peer.unauthorized)?;
    let client = PeerClient::for_peer_probe(&peer).ok()?;
    let detail = client.read_task_full_detail(remote_task_id).await.ok()?;
    state.peers.mark_seen(peer_id).await;
    Some(detail)
}

/// Ensure a settled peer delegation mirror has its full untruncated `answer`,
/// `WorkResult`, and archived `report` cached locally. Returns `true` when the
/// full result is already cached or was just fetched from the peer, and `false`
/// when the peer could not be reached so only the 240-char preview is present.
pub(crate) async fn hydrate_peer_result(state: &AppState, mirror: &Task) -> bool {
    if mirror.kind != TaskKind::Delegation || !REPORTED_STATES.contains(&mirror.state) {
        return true;
    }
    if state.tasks.is_peer_result_hydrated(mirror).await {
        return true;
    }
    let Some(detail) = fetch_peer_detail(state, mirror).await else {
        return false;
    };
    if detail.task.reopen_count > mirror.reopen_count {
        apply_detail(state, mirror, &detail).await;
        return true;
    }
    state.tasks.cache_peer_detail(mirror, &detail).await;
    true
}

/// Follow `peer_id`'s task socket unless a follower already does.
pub(crate) fn watch(state: &AppState, peer_id: &str) {
    let (follower, id) = (state.clone(), peer_id.to_owned());
    state
        .peers
        .sockets
        .ensure(peer_id, move || tokio::spawn(follow(follower, id)));
}

/// While a mirror of `peer_id` is open: its task socket, opened again after
/// a wait that doubles while it fails (or dies young); the mirrors read over
/// HTTP meanwhile. Ends when none is open, or when the peer no longer knows
/// this gateway.
async fn follow(state: AppState, peer_id: String) {
    let mut retry = RETRY_FIRST;
    loop {
        let Some(peer) = state
            .peers
            .get(&peer_id)
            .await
            .filter(|peer| !peer.unauthorized)
        else {
            return;
        };
        if watched_mirrors(&state, &peer_id).await.is_empty() {
            return leave(&state, &peer_id).await;
        }
        // Restored mirrors negotiate and persist their transport pin before
        // opening a socket, just as a new dispatch does before its request.
        let Some(peer) = state.peers.checked(&state, peer).await else {
            return;
        };
        if !state.peers.reachable(&peer, now_ms()) {
            let wake = state.peers.sockets.notifier(&peer_id);
            tokio::select! {
                _ = tokio::time::sleep(retry) => {
                    retry = (retry * 2).min(RETRY_MOST);
                }
                _ = wake.notified() => {
                    retry = RETRY_FIRST;
                }
            }
            continue;
        }
        let Ok(client) = PeerClient::for_peer(&peer) else {
            return;
        };
        let opened = Instant::now();
        match client.subscribe_tasks().await {
            Ok(mut feed) => {
                state.peers.mark_seen(&peer_id).await;
                match follow_feed(&state, &client, &peer, &mut feed).await {
                    Ended::Idle => return leave(&state, &peer_id).await,
                    Ended::Forgotten => return,
                    // Record the WebSocket drop and immediately re-verify HTTP
                    // reachability on the next iteration before declaring the
                    // machine offline, so a brief load-induced WS drop does
                    // not falsely take a compiling peer offline.
                    Ended::Socket if opened.elapsed() >= IDLE_CHECK => {
                        state.peers.presence.socket_disconnected(&peer_id);
                        retry = RETRY_FIRST;
                        continue;
                    }
                    Ended::Socket => state.peers.presence.socket_disconnected(&peer_id),
                }
            }
            Err(PeerError::Unauthorized) => return unauthorized(&state, &peer_id).await,
            // A socket that cannot open is not the peer gone: the reads say
            // (a proxy without WebSocket still answers them).
            Err(_) => {
                if !read_all(&state, &client, &peer).await {
                    return;
                }
            }
        }
        let wake = state.peers.sockets.notifier(&peer_id);
        tokio::select! {
            _ = tokio::time::sleep(retry) => {
                retry = (retry * 2).min(RETRY_MOST);
            }
            _ = wake.notified() => {
                retry = RETRY_FIRST;
            }
        }
    }
}

/// No mirror of `peer_id` is open: give up the follower's place, unless one
/// was bound meanwhile -- then a new follower takes it.
async fn leave(state: &AppState, peer_id: &str) {
    state.peers.sockets.leave(peer_id);
    if !watched_mirrors(state, peer_id).await.is_empty() {
        watch(state, peer_id);
    }
}

/// Why [`follow_feed`] returned.
enum Ended {
    /// The socket ended; worth opening again.
    Socket,
    /// No mirror of the peer is open.
    Idle,
    /// The peer no longer knows this gateway, and was forgotten.
    Forgotten,
}

/// Apply `feed` to the open mirrors, read afresh after every wait: a mirror
/// bound while the socket was quiet gets its frames too.
async fn follow_feed(
    state: &AppState,
    client: &PeerClient,
    peer: &Peer,
    feed: &mut TaskFeed,
) -> Ended {
    let mut open = watched_mirrors(state, &peer.peer_id).await;
    loop {
        if open.is_empty() {
            return Ended::Idle;
        }
        let item = tokio::time::timeout(IDLE_CHECK, feed.next()).await;
        open = watched_mirrors(state, &peer.peer_id).await;
        match item {
            // Quiet: seen only if B's own pings still arrive; and a mirror
            // whose create got no answer looks for its task (no frame may
            // ever name it).
            Err(_) => {
                if feed.heard().elapsed() < IDLE_CHECK {
                    state.peers.mark_seen(&peer.peer_id).await;
                }
                if open.iter().any(|mirror| remote_id(mirror).is_empty())
                    && !read_all(state, client, peer).await
                {
                    return Ended::Forgotten;
                }
            }
            Ok(None) => return Ended::Socket,
            Ok(Some(FeedItem::Task(remote))) => {
                state.peers.mark_seen(&peer.peer_id).await;
                let mirror = open
                    .iter()
                    .find(|mirror| remote_id(mirror) == remote.task_id);
                if let Some(mirror) = mirror {
                    apply(state, mirror, &remote).await;
                    continue;
                }
                // Perhaps the task of a mirror whose create got no answer.
                let unresolved = open.iter().any(|mirror| remote_id(mirror).is_empty());
                if unresolved && !read_all(state, client, peer).await {
                    return Ended::Forgotten;
                }
            }
            // First on every socket, and when B dropped frames.
            Ok(Some(FeedItem::Resync)) => {
                if !read_all(state, client, peer).await {
                    return Ended::Forgotten;
                }
            }
        }
    }
}

/// Read every open mirror of `peer` from it. `false`: the peer no longer
/// knows this gateway and was forgotten.
async fn read_all(state: &AppState, client: &PeerClient, peer: &Peer) -> bool {
    for mirror in watched_mirrors(state, &peer.peer_id).await {
        if refresh(state, client, peer, &mirror).await.is_none() {
            return false;
        }
    }
    true
}

/// Read `mirror`'s task from `peer` and apply it; whether the mirror moved.
/// `None`: the peer no longer knows this gateway, which is forgotten.
async fn refresh(
    state: &AppState,
    client: &PeerClient,
    peer: &Peer,
    mirror: &Task,
) -> Option<bool> {
    let read = if remote_id(mirror).is_empty() {
        adopt(state, client, peer, mirror).await
    } else {
        match client.read_task_full_detail(remote_id(mirror)).await {
            Ok(detail) => Ok(apply_detail(state, mirror, &detail).await),
            Err(PeerError::Refused { status: 404, .. }) => {
                state
                    .tasks
                    .record_failure(mirror, ended(mirror, LOST_THERE))
                    .await;
                Ok(true)
            }
            Err(error) => Err(error),
        }
    };
    match read {
        Ok(moved) => {
            state.peers.mark_seen(&peer.peer_id).await;
            Some(moved)
        }
        Err(PeerError::Unauthorized) => {
            unauthorized(state, &peer.peer_id).await;
            None
        }
        // Quiet: the mirror keeps its state. Published anyway, so its view's
        // `peer_reachable`/`peer_last_seen_ms` (§10.12) reach the phone and
        // a blocked `tasks.wait` wakes to them.
        Err(error) => {
            match error {
                PeerError::Unreachable(why) => {
                    state.peers.presence.down_with(
                        &peer.peer_id,
                        super::peers::PeerLinkStage::ConnectFailed,
                        format!("TCP connect failed ({why})"),
                    );
                }
                PeerError::NoAnswer(why) => {
                    let probe_alive = match PeerClient::for_peer_busy_probe(peer) {
                        Ok(probe) => tokio::time::timeout(
                            super::peer_client::BUSY_PROBE_REQUEST_TIMEOUT,
                            probe.ping(),
                        )
                        .await
                        .is_ok_and(|res| res.is_ok()),
                        Err(_) => false,
                    };
                    if probe_alive {
                        state.peers.mark_seen(&peer.peer_id).await;
                    } else {
                        state.peers.presence.down_with(
                            &peer.peer_id,
                            super::peers::PeerLinkStage::HttpTimeout,
                            format!(
                                "TCP connected, but Muqun Gateway timed out answering HTTP probe ({why}; machine may be under heavy load)"
                            ),
                        );
                    }
                }
                _ => {}
            }
            state.tasks.republish(mirror).await;
            Some(false)
        }
    }
}

/// Find the task over there that `mirror`'s unanswered create opened: the
/// one carrying the `client_ref` it sent. Bound to it once
/// it has started; failed as not confirmed when none appears within
/// [`ADOPT_WITHIN`].
async fn adopt(
    state: &AppState,
    client: &PeerClient,
    peer: &Peer,
    mirror: &Task,
) -> Result<bool, PeerError> {
    let theirs = client.own_tasks().await?;
    let found = theirs.into_iter().find(|task| sent_for(mirror, task));
    let Some(remote) = found else {
        if now_ms().saturating_sub(mirror.created_ms) < ADOPT_WITHIN.as_millis() as u64 {
            return Ok(false);
        }
        state
            .tasks
            .record_failure(mirror, ended(mirror, NOT_CONFIRMED))
            .await;
        return Ok(true);
    };
    // Bound with its first move; one still starting is found again next time.
    let Some(mut change) = mirror_change(mirror, &remote) else {
        return Ok(false);
    };
    let (agent, model) = reported_agent(mirror);
    change.binding = Some(with_agent(
        binding(peer, remote.task_id.clone()),
        agent,
        model,
    ));
    match state.tasks.move_to(&mirror.id, change).await {
        Ok(updated) => {
            if updated.kind == TaskKind::Delegation && REPORTED_STATES.contains(&updated.state) {
                if let Ok(detail) = client.read_task_full_detail(&remote.task_id).await {
                    state.tasks.cache_peer_detail(&updated, &detail).await;
                }
            }
            Ok(true)
        }
        Err(error) => {
            tracing::debug!(task = %mirror.id.0, %error, "mirror not moved");
            Ok(false)
        }
    }
}

/// The peer answered 401/403: it was unlinked there, or this computer's
/// login revoked. Its open mirrors fail (reason `peer_unlinked`): the task over
/// there can never be read again, since a new link is a new login. Then the
/// peer is marked `unauthorized`, not forgotten: a delegation there says why,
/// and the phone's next link under its name replaces it -- last, since this
/// may run in its follower, which marking ends. Every path that finds a link
/// gone comes here.
pub(crate) async fn unauthorized(state: &AppState, peer_id: &str) {
    tracing::info!(peer = %peer_id, "a peer no longer takes this gateway's token");
    state.peers.presence.gone(peer_id);
    for mirror in open_mirrors(state, peer_id).await {
        let why = ended(&mirror, UNLINKED_THERE);
        state.tasks.record_failure(&mirror, why).await;
    }
    state.peers.mark_unauthorized(peer_id).await;
}

/// The open mirrors of `peer_id`.
async fn open_mirrors(state: &AppState, peer_id: &str) -> Vec<Task> {
    let filter = TaskFilter {
        states: Some(OPEN_STATES.to_vec()),
        peer: Some(peer_id.to_owned()),
        limit: 1000,
        ..Default::default()
    };
    state.tasks.open_tasks(filter).await.unwrap_or_default()
}

/// Ended delegations stay subscribed so a new turn arrives as a normal frame.
/// Whether any non-terminal task mirror is currently watching `peer_id`.
pub(crate) async fn has_open_mirrors(state: &AppState, peer_id: &str) -> bool {
    !watched_mirrors(state, peer_id).await.is_empty()
}

async fn watched_mirrors(state: &AppState, peer_id: &str) -> Vec<Task> {
    // Recent history must not push an older, still-running mirror out of
    // the socket's page. Reserve the existing full page for open work.
    let mut watched = open_mirrors(state, peer_id).await;
    let ended = state
        .tasks
        .open_tasks(TaskFilter {
            peer: Some(peer_id.to_owned()),
            states: Some(vec![TaskState::Done, TaskState::Failed]),
            limit: 1000,
            ..Default::default()
        })
        .await
        .unwrap_or_default();
    watched.extend(
        ended
            .into_iter()
            .filter(|task| task.kind == TaskKind::Delegation),
    );
    watched
}

fn remote_id(task: &Task) -> &str {
    match &task.binding {
        TaskBinding::Peer { remote_task_id, .. } => remote_task_id,
        _ => "",
    }
}

/// The driver's pass for a mirror no socket follows: read it from its peer,
/// then follow the peer again. Whether the mirror moved.
pub(crate) async fn converge(state: &AppState, mirror: &Task) -> bool {
    let TaskBinding::Peer {
        peer_id,
        remote_task_id,
        ..
    } = &mirror.binding
    else {
        return false;
    };
    // Cancelled here while its task there may still run: that task is
    // cancelled once it is found open; the stop is paid once nothing there
    // runs any more.
    if mirror.state == TaskState::Cancelled {
        match cancel_there(state, mirror, true).await {
            Ok(()) => {
                state.tasks.stop_paid(&mirror.id);
                state.tasks.mark_stopped_there(mirror);
            }
            Err(error) => {
                tracing::warn!(task = %mirror.id.0, %error, "a cancelled mirror's task there is not stopped yet");
            }
        }
        return false;
    }
    // A live socket follows a bound mirror; one whose create got no answer
    // is looked for here as well, so its deadline holds whatever the socket does.
    let live = state.peers.sockets.is_live(peer_id);
    if live && !remote_task_id.is_empty() {
        return false;
    }
    let Some(peer) = state
        .peers
        .get(peer_id)
        .await
        .filter(|peer| !peer.unauthorized)
    else {
        // Unlinked, or no longer taking this token (a restart between the
        // mark and its mirrors' end): nothing can read its task again.
        let why = ended(mirror, NO_LONGER_LINKED);
        state.tasks.record_failure(mirror, why).await;
        return true;
    };
    let peer = if state.peers.presence.is_down(peer_id) {
        let Some(checked) = state.peers.checked(state, peer).await else {
            return false;
        };
        checked
    } else {
        peer
    };
    let Ok(client) = PeerClient::for_peer_probe(&peer) else {
        return false;
    };
    let Some(moved) = refresh(state, &client, &peer, mirror).await else {
        return false;
    };
    if !live {
        watch(state, peer_id);
    }
    moved
}

/// Ask the peer to cancel the task `mirror` mirrors: the mirror is
/// cancelled here either way. One whose create got no answer is looked up by
/// its `client_ref` first, so a task that did start there stops too. With
/// `if_open`, the task there is read first and left alone once it ended.
/// A peer no longer linked, or no task there, is nothing to stop.
async fn cancel_there(state: &AppState, mirror: &Task, if_open: bool) -> Result<(), String> {
    let TaskBinding::Peer {
        peer_id,
        remote_task_id,
        ..
    } = &mirror.binding
    else {
        return Ok(());
    };
    let Some(peer) = state.peers.get(peer_id).await else {
        return Ok(());
    };
    let refused = |error: PeerError| format!("the cancel did not reach {} ({error})", peer.name);
    let client =
        PeerClient::for_peer(&peer).map_err(|_| format!("{} cannot be asked", peer.name))?;
    let theirs = match remote_task_id.as_str() {
        "" => {
            let theirs = client.own_tasks().await.map_err(refused)?;
            match theirs.into_iter().find(|task| sent_for(mirror, task)) {
                Some(task) => task,
                None => return Ok(()),
            }
        }
        known if if_open => match client.read_task(known).await {
            Ok(task) => task,
            Err(PeerError::Refused { status: 404, .. }) => return Ok(()),
            Err(error) => return Err(refused(error)),
        },
        known => {
            return match client.cancel_task(known).await {
                Ok(_) | Err(PeerError::Refused { status: 404, .. }) => Ok(()),
                Err(error) => Err(refused(error)),
            }
        }
    };
    if theirs.state.is_terminal() {
        return Ok(());
    }
    match client.cancel_task(&theirs.task_id).await {
        Ok(_) | Err(PeerError::Refused { status: 404, .. }) => Ok(()),
        Err(error) => Err(refused(error)),
    }
}

/// Ask the peer to cancel the task `mirror` mirrors (see [`cancel_there`]).
pub(crate) async fn forward_cancel(state: &AppState, mirror: &Task) -> Result<(), String> {
    cancel_there(state, mirror, false).await
}

pub(crate) async fn forward_send(
    state: &AppState,
    mirror: &Task,
    message: &str,
    delivery: Option<&str>,
) -> Result<(), TaskError> {
    let TaskBinding::Peer {
        peer_id,
        peer_name,
        remote_task_id,
        ..
    } = &mirror.binding
    else {
        return Err(TaskError::InvalidRequest("not a peer task".into()));
    };
    let Some(peer) = state.peers.get(peer_id).await else {
        return Err(TaskError::UnknownMachine {
            wanted: peer_name.clone(),
            known: state.peers.names(),
        });
    };
    let client = PeerClient::for_peer(&peer)
        .map_err(|_| TaskError::MachineUnreachable(peer_name.clone()))?;
    let remote_id = match remote_task_id.as_str() {
        "" => {
            let theirs = client
                .own_tasks()
                .await
                .map_err(|_| TaskError::MachineUnreachable(peer_name.clone()))?;
            let missing_err = if matches!(mirror.state, TaskState::Queued | TaskState::Dispatching)
            {
                TaskError::BetweenAttempts
            } else {
                TaskError::NotFound
            };
            theirs
                .into_iter()
                .find(|task| sent_for(mirror, task))
                .map(|task| task.task_id)
                .ok_or(missing_err)?
        }
        known => known.to_owned(),
    };
    let remote = client
        .send_task_detailed(&remote_id, message, delivery)
        .await
        .map_err(|e| map_peer_task_call_error(peer_name, e))?;
    apply(state, mirror, &remote).await;
    Ok(())
}

fn map_peer_task_error(peer_name: &str, error: PeerError) -> TaskError {
    map_peer_task_call_error(peer_name, error.into())
}

fn map_peer_task_call_error(peer_name: &str, error: PeerCallError) -> TaskError {
    match error.error {
        PeerError::Unreachable(_) | PeerError::NoAnswer(_) => {
            TaskError::MachineUnreachable(peer_name.to_owned())
        }
        PeerError::Unauthorized => TaskError::PeerUnauthorized(peer_name.to_owned()),
        PeerError::Refused { code, .. } => TaskError::PeerRefused {
            machine: peer_name.to_owned(),
            code,
            detail: error.detail,
        },
    }
}

/// Pull fresh `progress` / state from the peer when an open mirror has no
/// in-memory progress line yet (for example right after a local restart or
/// before the next WebSocket push).
pub(crate) async fn refresh_progress_if_missing(state: &AppState, mirror: &Task) {
    if mirror.state.is_terminal() {
        return;
    }
    let TaskBinding::Peer {
        peer_id,
        remote_task_id,
        ..
    } = &mirror.binding
    else {
        return;
    };
    if remote_task_id.is_empty() {
        return;
    }
    let Some(peer) = state
        .peers
        .get(peer_id)
        .await
        .filter(|peer| !peer.unauthorized)
    else {
        return;
    };
    let Ok(client) = PeerClient::for_peer(&peer) else {
        return;
    };
    if let Ok((remote, stdout_tail)) = client.read_task_detail(remote_task_id).await {
        state.peers.mark_seen(peer_id).await;
        apply(state, mirror, &remote).await;
        if remote.progress.is_none() {
            if let Some(tail) = stdout_tail {
                if let Some(last_line) = tail.lines().rev().map(str::trim).find(|l| !l.is_empty()) {
                    state
                        .tasks
                        .note_progress(state, &mirror.id, last_line)
                        .await;
                }
            }
        }
    }
}

/// Read recent timeline items for a delegated peer task, falling back to a
/// live `GET /api/tasks/{id}` progress/output snapshot when the peer Gateway
/// runs an older build without `GET /api/tasks/{id}/timeline` or runs a pane
/// command with `stdout_tail`.
pub(crate) async fn forward_read_timeline(
    state: &AppState,
    mirror: &Task,
    cursor: Option<u64>,
    limit: Option<usize>,
) -> Result<serde_json::Value, TaskError> {
    use serde_json::json;
    use sha2::{Digest, Sha256};

    let TaskBinding::Peer {
        peer_id,
        peer_name,
        remote_task_id,
        ..
    } = &mirror.binding
    else {
        return Err(TaskError::NoTimeline);
    };
    let Some(peer) = state.peers.get(peer_id).await else {
        return Err(TaskError::UnknownMachine {
            wanted: peer_name.clone(),
            known: state.peers.names(),
        });
    };
    let client = PeerClient::for_peer(&peer)
        .map_err(|_| TaskError::MachineUnreachable(peer_name.clone()))?;
    let remote_id = match remote_task_id.as_str() {
        "" => {
            let theirs = client
                .own_tasks()
                .await
                .map_err(|_| TaskError::MachineUnreachable(peer_name.clone()))?;
            match theirs
                .into_iter()
                .find(|task| sent_for(mirror, task))
                .map(|task| task.task_id)
            {
                Some(id) => id,
                None if matches!(mirror.state, TaskState::Queued | TaskState::Dispatching) => {
                    return Ok(json!({
                        "task_id": mirror.id.0,
                        "machine": peer_name,
                        "items": [],
                        "cursor": cursor.unwrap_or(0),
                    }));
                }
                None => return Err(TaskError::NotFound),
            }
        }
        known => known.to_owned(),
    };

    match client.read_task_timeline(&remote_id, cursor, limit).await {
        Ok(mut page) => {
            state.peers.mark_seen(peer_id).await;
            page["task_id"] = json!(mirror.id.0);
            page["remote_task_id"] = json!(remote_id);
            page["machine"] = json!(peer_name);
            Ok(page)
        }
        Err(PeerError::Refused { status: 404, .. }) => {
            let detail = client
                .read_task_full_detail(&remote_id)
                .await
                .map_err(|e| map_peer_task_error(peer_name, e))?;
            state.peers.mark_seen(peer_id).await;
            apply_detail(state, mirror, &detail).await;
            let snapshot_text = detail
                .stdout_tail
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or(detail.answer.as_deref())
                .or(detail.completion_note.as_deref())
                .or(detail.task.progress.as_deref())
                .or(detail.task.summary.as_deref())
                .unwrap_or("");
            let digest =
                Sha256::digest(format!("{:?}\n{snapshot_text}", detail.task.state).as_bytes());
            let rev = (u64::from_be_bytes(digest[..8].try_into().expect("eight bytes"))
                & ((1_u64 << 53) - 1))
                | 1;
            let items = if snapshot_text.is_empty() || cursor == Some(rev) {
                Vec::new()
            } else {
                vec![json!({
                    "seq": rev,
                    "role": "assistant",
                    "kind": if detail.stdout_tail.is_some() {
                        "command_output"
                    } else if detail.answer.is_some() || detail.completion_note.is_some() {
                        "text"
                    } else {
                        "progress"
                    },
                    "text": snapshot_text,
                })]
            };
            let mut out = json!({
                "task_id": mirror.id.0,
                "remote_task_id": remote_id,
                "machine": peer_name,
                "state": detail.task.state,
                "items": items,
                "cursor": rev,
                "peer_timeline_fallback": true,
            });
            if let Some(progress) = detail.task.progress {
                out["progress"] = json!(progress);
            }
            if let Some(tail) = detail.stdout_tail {
                out["stdout_tail"] = json!(tail);
            }
            Ok(out)
        }
        Err(PeerError::Refused { ref code, .. }) if code == "no_timeline" => {
            if let Ok((remote, Some(tail))) = client.read_task_detail(&remote_id).await {
                state.peers.mark_seen(peer_id).await;
                apply(state, mirror, &remote).await;
                let digest = Sha256::digest(tail.as_bytes());
                let rev = (u64::from_be_bytes(digest[..8].try_into().expect("eight bytes"))
                    & ((1_u64 << 53) - 1))
                    | 1;
                let items = if tail.trim().is_empty() || cursor == Some(rev) {
                    Vec::new()
                } else {
                    vec![json!({
                        "seq": rev,
                        "role": "assistant",
                        "kind": "command_output",
                        "text": tail,
                    })]
                };
                return Ok(json!({
                    "task_id": mirror.id.0,
                    "remote_task_id": remote_id,
                    "machine": peer_name,
                    "state": remote.state,
                    "items": items,
                    "stdout_tail": tail,
                    "cursor": rev,
                }));
            }
            Err(TaskError::NoTimeline)
        }
        Err(other) => Err(map_peer_task_error(peer_name, other)),
    }
}

/// `peer_id` was unlinked here: its open mirrors fail (reason `peer_unlinked`).
pub(crate) async fn lose(state: &AppState, peer_id: &str) {
    for mirror in open_mirrors(state, peer_id).await {
        let lost = ended(&mirror, UNLINKED_HERE);
        state.tasks.record_failure(&mirror, lost).await;
    }
}

/// `mirror` fails with its computer's name and `ending` as its summary.
fn ended(mirror: &Task, ending: &str) -> TaskChange {
    let name = match &mirror.binding {
        TaskBinding::Peer { peer_name, .. } => peer_name.as_str(),
        _ => "",
    };
    failed(&format!("{name}{ending}"))
}

/// Why a mirror failed, or why an open one is stuck, for its view: one of
/// the summaries [`ended`] writes (matched whole, so a summary copied from
/// the task over there never counts), or `peer_unreachable` while its
/// computer has not answered lately. `None` for any other task.
pub(crate) fn reason(task: &Task, reachable: Option<bool>) -> Option<&'static str> {
    let TaskBinding::Peer { peer_name, .. } = &task.binding else {
        return None;
    };
    if task.state == TaskState::Failed {
        let rest = task.summary.as_deref()?.strip_prefix(peer_name.as_str())?;
        return ENDINGS
            .iter()
            .find(|(ending, _)| *ending == rest)
            .map(|(_, reason)| *reason);
    }
    (!task.state.is_terminal() && reachable == Some(false)).then_some("peer_unreachable")
}

/// Diagnostic fields for peer-mirrored tasks so Leads can distinguish an
/// actively heartbeating remote `working` task from one whose peer went silent.
pub(crate) fn peer_reachability_note(
    peer_name: &str,
    peer_reachable: Option<bool>,
    peer_last_seen_ms: Option<u64>,
    now: u64,
) -> (Option<&'static str>, Option<u64>, Option<String>) {
    match peer_reachable {
        Some(true) => (Some("reachable"), None, None),
        Some(false) => {
            let offline_ms = peer_last_seen_ms.map(|seen| now.saturating_sub(seen));
            let reason = match offline_ms {
                Some(ms) => {
                    let secs = ms / 1000;
                    if secs >= 120 {
                        format!(
                            "Peer {peer_name} is unreachable (last heartbeat {}m ago); remote task state may be stale.",
                            secs / 60
                        )
                    } else {
                        format!(
                            "Peer {peer_name} is unreachable (last heartbeat {secs}s ago); remote task state may be stale."
                        )
                    }
                }
                None => format!(
                    "Peer {peer_name} is unreachable (no heartbeat recorded yet); remote task state may be stale."
                ),
            };
            (Some("unreachable"), offline_ms, Some(reason))
        }
        None => (None, None, None),
    }
}

fn failed(why: &str) -> TaskChange {
    TaskChange {
        to: TaskState::Failed,
        source: SOURCE.into(),
        note: Some(why.to_owned()),
        ..Default::default()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use serde_json::Value;

    use super::*;
    use crate::mcp::tools::tests_support::{delegate_as, run_as};
    use crate::tasks::domain::{PrincipalKind, TaskOrigin, TaskPrincipal};
    use crate::tasks::service::Outcome;
    use crate::test_support::{
        named, output_state, peer_router, serve, test_peer_device, FakeAgent, FakeHerdr,
    };

    fn mirror(state: TaskState, summary: Option<&str>) -> Task {
        Task {
            id: TaskId::new(),
            kind: TaskKind::Delegation,
            goal: "g".into(),
            cwd: None,
            binding: TaskBinding::Peer {
                peer_id: "srv-mini".into(),
                peer_server_id: "srv-mini".into(),
                remote_task_id: "t_r".into(),
                peer_name: "mini".into(),
                agent_id: None,
                model: None,
            },
            state,
            summary: summary.map(Into::into),
            exit_code: None,
            created_by: TaskPrincipal {
                kind: PrincipalKind::Assistant,
                id: "a".into(),
            },
            created_ms: 1,
            updated_ms: 1,
            seq: 0,
            parent: None,
            origin: TaskOrigin::Agent,
            label: None,
            requester_name: None,
            session_title: None,
            mentions: Vec::new(),
            client_ref: None,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        }
    }

    fn remote(state: TaskState, summary: Option<&str>) -> RemoteTask {
        RemoteTask {
            reopened_ms: None,
            reopen_count: 0,
            task_id: "t_r".into(),
            client_ref: None,
            state,
            summary: summary.map(Into::into),
            exit_code: None,
            progress: None,
            title: None,
            model: None,
            binding: None,
        }
    }

    /// Who works on a task over there is what that computer reports.
    #[tokio::test]
    async fn a_mirror_takes_the_agent_and_model_its_computer_reports() {
        let state = output_state(&FakeHerdr::start(vec!["$ "]));
        let task = state
            .tasks
            .record(&mirror(TaskState::Working, None))
            .await
            .unwrap();
        let reported = |task: &Task| match &task.binding {
            TaskBinding::Peer {
                agent_id, model, ..
            } => (agent_id.clone(), model.clone()),
            other => panic!("{other:?}"),
        };
        assert_eq!(reported(&task), (None, None));
        let mut there = remote(TaskState::Working, None);
        there.model = Some("model-x".into());
        there.binding = Some(crate::fleet::peer_client::RemoteBinding {
            agent_id: Some("codex".into()),
        });
        apply(&state, &task, &there).await;
        let now = state.tasks.get_for_test(&task.id).await;
        assert_eq!(
            reported(&now),
            (Some("codex".into()), Some("model-x".into()))
        );
        assert_eq!(
            state.tasks.present(&now).await.model.as_deref(),
            Some("model-x")
        );
    }

    #[tokio::test]
    async fn finished_history_does_not_displace_an_open_mirror() {
        let state = crate::test_support::test_state("admin", vec![]);
        let active = state
            .tasks
            .record(&mirror(TaskState::Working, None))
            .await
            .unwrap();
        for _ in 0..1000 {
            state
                .tasks
                .record(&mirror(TaskState::Done, Some("history")))
                .await
                .unwrap();
        }
        let watched = watched_mirrors(&state, "srv-mini").await;
        assert_eq!(watched.len(), 1001);
        assert!(watched.iter().any(|task| task.id == active.id));
    }

    #[tokio::test]
    async fn a_reopened_mirror_keeps_its_id_and_follows_a_missed_finish() {
        let state = crate::test_support::test_state("admin", vec![]);
        let task = state
            .tasks
            .record(&mirror(TaskState::Done, Some("first")))
            .await
            .unwrap();
        let mut there = remote(TaskState::Working, Some("first"));
        there.reopen_count = 1;
        there.reopened_ms = Some(42);
        assert!(apply(&state, &task, &there).await);
        let working = state.tasks.task(&task.id).await.unwrap().unwrap();
        assert_eq!(working.state, TaskState::Working);
        assert_eq!(working.reopen_count, 1);
        // The peer completed and reopened while this mirror still said
        // Working. The new generation must still be published to the app.
        there.reopen_count = 2;
        there.reopened_ms = Some(84);
        assert!(apply(&state, &working, &there).await);
        let working = state.tasks.task(&task.id).await.unwrap().unwrap();
        assert_eq!(working.reopen_count, 2);
        assert_eq!(working.reopened_ms, Some(84));
        let mut stale = remote(TaskState::Done, Some("stale first result"));
        stale.reopen_count = 1;
        assert!(!apply(&state, &working, &stale).await);
        there.state = TaskState::Done;
        there.summary = Some("second".into());
        assert!(apply(&state, &working, &there).await);
        let done = state.tasks.task(&task.id).await.unwrap().unwrap();
        // Several turns completed while disconnected: synchronize once.
        there.reopen_count = 3;
        there.summary = Some("fourth".into());
        assert!(apply(&state, &done, &there).await);
        let caught_up = state.tasks.task(&task.id).await.unwrap().unwrap();
        assert_eq!(caught_up.reopen_count, 3);
        assert_eq!(caught_up.state, TaskState::Done);
        assert_eq!(caught_up.summary.as_deref(), Some("fourth"));
        assert!(!apply(&state, &caught_up, &there).await);
    }

    fn peer(id: &str, name: &str, url: &str, seen: Option<u64>) -> Peer {
        Peer {
            peer_id: id.into(),
            server_id: id.into(),
            name: name.into(),
            url: url.into(),
            token: "peer-token".into(),
            device_id: "coding-1".into(),
            transport_key: None,
            transport_min_version: 1,
            added_ms: 0,
            last_seen_ms: seen,
            capabilities: vec![],
            manifest: None,
            unauthorized: false,
        }
    }

    #[test]
    fn a_mirror_moves_only_when_the_remote_task_says_something_new() {
        use TaskState::*;
        for (now, said, there, says, expected) in [
            (Dispatching, None, Working, None, Some(Working)),
            (Dispatching, None, Queued, None, None),
            (Working, None, Dispatching, None, None),
            (Working, None, Working, Some("still going"), None),
            (Working, None, Waiting, Some("Allow edit?"), Some(Waiting)),
            (
                Waiting,
                Some("Allow edit?"),
                Waiting,
                Some("Allow edit?"),
                None,
            ),
            (
                Waiting,
                Some("Allow edit?"),
                Waiting,
                Some("Which branch?"),
                Some(Waiting),
            ),
            (Waiting, Some("Allow edit?"), Working, None, Some(Working)),
            (
                Working,
                None,
                IdleUnconfirmed,
                Some("tests pass"),
                Some(IdleUnconfirmed),
            ),
            (Working, None, Done, Some("screenshot saved"), Some(Done)),
            (Done, Some("ok"), Failed, Some("late"), None),
            (Working, None, Cancelled, None, Some(Cancelled)),
        ] {
            let change = mirror_change(&mirror(now, said), &remote(there, says));
            assert_eq!(
                change.as_ref().map(|c| c.to),
                expected,
                "{now:?}/{said:?} <- {there:?}/{says:?}"
            );
            if let Some(change) = change {
                assert_eq!(
                    change.summary.as_deref(),
                    says,
                    "the remote line travels with the move"
                );
            }
        }
        // The peer's line is cut to a summary's length, as a local one is.
        let long = "x".repeat(10_000);
        let change = mirror_change(&mirror(Working, None), &remote(Waiting, Some(&long))).unwrap();
        assert!(change.summary.unwrap().chars().count() <= SUMMARY_CHARS);
    }

    /// §5.2 on two in-process gateways: coding's agent hands a goal to mini,
    /// mini runs it as its own task, every move on mini reaches the mirror
    /// over the task socket, the 60 s pass catches up a mirror whose socket
    /// is down, and a cancel on the mirror reaches mini.
    #[tokio::test]
    async fn a_delegation_to_another_computer_follows_its_task_there() {
        let herdr = FakeHerdr::start(vec!["$ "]);
        let mini = named(output_state(&herdr), "srv-mini", "mini");
        mini.agent_runtime
            .attach_for_test(
                FakeAgent::new("opencode")
                    .with_sessions(&[("ses_mini", 1)])
                    .manager(),
            )
            .await;
        mini.devices
            .lock()
            .unwrap()
            .push(test_peer_device("coding-1", "peer-token"));
        // Exercise mirror/reconnect behavior independently of provider
        // credential injection. The receiver fixture records an isolated
        // assignment; the real shared-provider route's preflight refusal is
        // covered in tasks::routes. No provider credential is minted here.
        let receiver = mini.clone();
        let router = peer_router(mini.clone()).layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let receiver = receiver.clone();
                async move {
                    use axum::response::IntoResponse as _;
                    if request.method() != axum::http::Method::POST
                        || request.uri().path() != "/api/tasks"
                    {
                        return next.run(request).await;
                    }
                    let caller = match crate::platform::http::require_device_or_peer(
                        &receiver,
                        request.headers(),
                    ) {
                        Ok(caller) => caller,
                        Err(error) => return error.into_response(),
                    };
                    let body = axum::body::to_bytes(request.into_body(), 32768)
                        .await
                        .unwrap();
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    let mut task = mirror(TaskState::Working, None);
                    task.origin = TaskOrigin::Peer;
                    task.created_by = TaskPrincipal {
                        kind: PrincipalKind::Gateway,
                        id: caller.device_id,
                    };
                    task.binding = TaskBinding::AgentSession {
                        agent_id: "opencode".into(),
                        asid: "ses_mini".into(),
                    };
                    task.goal = body["goal"].as_str().unwrap().to_owned();
                    task.client_ref = body["client_ref"].as_str().map(str::to_owned);
                    let task = receiver.tasks.record(&task).await.unwrap();
                    axum::Json(receiver.tasks.present(&task).await).into_response()
                }
            },
        ));
        let url = serve(router).await;
        let coding = named(output_state(&herdr), "srv-coding", "coding");
        coding
            .peers
            .store_for_test(peer("srv-mini", "mini", &url, Some(now_ms())))
            .await;

        let view = delegate_as(
            &coding,
            "MINI",
            "install build 42 on the iPad simulator; screenshot Home",
        )
        .await
        .unwrap();
        assert_eq!(view["binding"]["kind"], "peer");
        assert_eq!(view["binding"]["peer_id"], "srv-mini");
        assert_eq!(view["binding"]["peer_name"], "mini");
        assert_eq!(view["binding"]["peer_server_id"], "srv-mini");
        assert_eq!(view["peer_reachable"], true);
        let (mirror_id, remote_id) = ids(&view);
        let there = mini.tasks.get_for_test(&remote_id).await;
        assert_eq!(
            (there.origin, there.state),
            (TaskOrigin::Peer, TaskState::Working)
        );

        // A frame: mini's agent finishes while coding's wait blocks (§10.14).
        let (finisher, finish_id) = (mini.clone(), remote_id.clone());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            finisher
                .tasks
                .complete(&finish_id, "screenshot saved", Outcome::Done)
                .await
                .unwrap();
        });
        let by = owner(&coding, &mirror_id).await;
        let waited = coding
            .tasks
            .wait(&coding, &by, &mirror_id, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(
            (waited.task.state, waited.task.summary.as_deref()),
            (TaskState::Done, Some("screenshot saved"))
        );

        // A mirror bound while the socket waits gets its frames too: the
        // short goal ends with no frame between its start and its end.
        let view = delegate_as(&coding, "mini", "long goal").await.unwrap();
        let (long_mirror, long_remote) = ids(&view);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let view = delegate_as(&coding, "mini", "short goal").await.unwrap();
        let (short_mirror, short_remote) = ids(&view);
        mini.tasks
            .complete(&short_remote, "short done", Outcome::Done)
            .await
            .unwrap();
        let by = owner(&coding, &short_mirror).await;
        let waited = coding
            .tasks
            .wait(&coding, &by, &short_mirror, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(
            waited.task.state,
            TaskState::Done,
            "the second mirror's frame"
        );
        mini.tasks
            .complete(&long_remote, "long done", Outcome::Done)
            .await
            .unwrap();
        let by = owner(&coding, &long_mirror).await;
        let waited = coding
            .tasks
            .wait(&coding, &by, &long_mirror, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(
            waited.task.state,
            TaskState::Done,
            "the first mirror's frame"
        );

        // No socket: the driver's pass reads mini and catches up.
        let view = delegate_as(&coding, "mini", "second goal").await.unwrap();
        let (mirror_id, remote_id) = ids(&view);
        coding.peers.sockets.stop("srv-mini");
        mini.tasks
            .complete(&remote_id, "second done", Outcome::Done)
            .await
            .unwrap();
        crate::tasks::driver::reconcile(&coding).await;
        assert_eq!(
            coding.tasks.get_for_test(&mirror_id).await.state,
            TaskState::Done
        );

        // A cancel on the mirror stops the task on mini.
        let view = delegate_as(&coding, "mini", "third goal").await.unwrap();
        let (mirror_id, remote_id) = ids(&view);
        let by = owner(&coding, &mirror_id).await;
        assert_eq!(
            coding
                .tasks
                .cancel(&coding, &by, &mirror_id)
                .await
                .unwrap()
                .state,
            TaskState::Cancelled
        );
        assert_eq!(
            mini.tasks.get_for_test(&remote_id).await.state,
            TaskState::Cancelled
        );

        // Unlinked: what is still open over there ends here as lost.
        let view = delegate_as(&coding, "mini", "fourth goal").await.unwrap();
        let (mirror_id, _) = ids(&view);
        let unlinked = coding.peers.unlink(&coding, "srv-mini").await.unwrap();
        assert!(unlinked.forgotten);
        let lost = coding.tasks.get_for_test(&mirror_id).await;
        assert_eq!(lost.state, TaskState::Failed);
        assert_eq!(lost.summary.as_deref(), Some("mini was unlinked"));
        let view = coding.tasks.present(&lost).await;
        assert_eq!(view.reason, Some("peer_unlinked"), "the phone words it");
    }

    /// What the calling agent is told when the computer it names cannot take the work.
    #[tokio::test]
    async fn a_delegation_that_cannot_start_says_why_and_leaves_no_open_mirror() {
        let herdr = FakeHerdr::start(vec!["$ "]);
        let mini = named(output_state(&herdr), "srv-mini", "mini");
        mini.devices
            .lock()
            .unwrap()
            .push(test_peer_device("coding-1", "peer-token"));
        mini.peers.set_accepts_delegations(false).unwrap();
        let url = serve(peer_router(mini.clone())).await;
        let coding = named(output_state(&herdr), "srv-coding", "coding");
        coding
            .peers
            .store_for_test(peer("srv-mini", "mini", &url, Some(now_ms())))
            .await;
        coding
            .peers
            .store_for_test(peer("srv-nas", "nas", "http://127.0.0.1:9", None))
            .await;
        // A link the other computer revoked: forgotten here (§10.10).
        let old = Peer {
            token: "revoked".into(),
            ..peer("srv-old", "old", &url, Some(now_ms()))
        };
        coding.peers.store_for_test(old).await;
        // A mirror still open there when it turns out revoked fails at once.
        let stranded = coding
            .tasks
            .insert_for_test(&Task {
                binding: TaskBinding::Peer {
                    peer_id: "srv-old".into(),
                    peer_server_id: "srv-old".into(),
                    remote_task_id: "task-there".into(),
                    peer_name: "old".into(),
                    agent_id: None,
                    model: None,
                },
                ..mirror(TaskState::Working, None)
            })
            .await;
        // Its own login here may still be good: forgetting leaves it.
        coding
            .devices
            .lock()
            .unwrap()
            .push(crate::connectivity::authority::DeviceRecord {
                server_id: Some("srv-old".into()),
                ..test_peer_device("old-login", "old-token")
            });
        for (machine, code) in [
            ("printer", "machine_unknown"),
            ("nas", "machine_unreachable"),
            ("mini", "delegations_disabled"),
            ("old", "unauthorized"),
        ] {
            let error = delegate_as(&coding, machine, "goal").await.unwrap_err();
            assert_eq!(error["error"], code, "{machine}: {error}");
            // A command there is refused the same way: the switch is that
            // computer's for any work from another.
            if machine != "old" {
                let error = run_as(&coding, machine, "ls", 1).await.unwrap_err();
                assert_eq!(error["error"], code, "exec.run on {machine}: {error}");
            }
            if code == "machine_unknown" {
                let message = error["message"].as_str().unwrap();
                assert!(
                    message.contains("mini") && message.contains("nas"),
                    "{message}"
                );
            }
        }
        // A revoked link is kept, marked: the next delegation there still
        // names the reason, never machine_unknown, and the phone sees it.
        let old = coding.peers.get("srv-old").await.unwrap();
        assert!(old.unauthorized && old.view(now_ms()).unauthorized);
        let again = delegate_as(&coding, "old", "goal").await.unwrap_err();
        assert_eq!(again["error"], "unauthorized", "{again}");
        let stranded = coding.tasks.get_for_test(&stranded).await;
        assert_eq!(
            (stranded.state, stranded.summary.as_deref()),
            (
                TaskState::Failed,
                Some("old no longer accepts this computer")
            )
        );
        assert!(
            coding
                .devices
                .lock()
                .unwrap()
                .iter()
                .any(|d| d.id == "old-login"),
            "a forgotten peer keeps its login here"
        );
        let open = coding
            .tasks
            .open_tasks(TaskFilter {
                states: Some(OPEN_STATES.to_vec()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            open.is_empty(),
            "a refused delegation leaves a failed mirror, never an open one"
        );

        // One hop only: an agent working on a task mini handed here cannot
        // hand work to a linked computer in turn.
        coding
            .tasks
            .insert_for_test(&Task {
                origin: TaskOrigin::Peer,
                binding: TaskBinding::Pane {
                    session_id: "default".into(),
                    pane_id: "%1".into(),
                    tab_id: None,
                    shell_pid: None,
                    agent_id: None,
                    agent_job: None,
                    model: None,
                    variant: None,
                    agent_session_id: None,
                },
                ..mirror(TaskState::Working, None)
            })
            .await;
        let error = delegate_as(&coding, "mini", "goal").await.unwrap_err();
        assert_eq!(error["error"], "delegation_loop", "{error}");
        let error = run_as(&coding, "mini", "ls", 1).await.unwrap_err();
        assert_eq!(error["error"], "delegation_loop", "exec.run: {error}");
    }

    /// A command on another computer (`exec.run` with `machine`) runs there
    /// as a command task of its own ledger -- a pane, no agent session --
    /// with a command mirror here; its exit code and output tail come back.
    #[tokio::test]
    async fn a_command_on_another_computer_runs_there_without_an_agent() {
        let herdr = FakeHerdr::start(vec!["$ "]);
        let mini = named(output_state(&herdr), "srv-mini", "mini");
        mini.devices
            .lock()
            .unwrap()
            .push(test_peer_device("coding-1", "peer-token"));
        let url = serve(peer_router(mini.clone())).await;
        let coding = named(output_state(&herdr), "srv-coding", "coding");
        coding
            .peers
            .store_for_test(peer("srv-mini", "mini", &url, Some(now_ms())))
            .await;

        let ran = run_as(&coding, "mini", "ls ~/Desktop", 1).await.unwrap();
        assert_eq!(ran["machine"], "mini", "{ran}");
        let mirror_id = TaskId(ran["task_id"].as_str().unwrap().into());
        let mirror = coding.tasks.get_for_test(&mirror_id).await;
        assert_eq!(
            (mirror.kind, &mirror.goal[..]),
            (TaskKind::Command, "ls ~/Desktop")
        );
        let TaskBinding::Peer { remote_task_id, .. } = &mirror.binding else {
            panic!("{:?}", mirror.binding);
        };
        let remote_id = TaskId(remote_task_id.clone());
        let there = mini.tasks.get_for_test(&remote_id).await;
        assert_eq!(
            (there.kind, there.origin, &there.goal[..]),
            (TaskKind::Command, TaskOrigin::Peer, "ls ~/Desktop")
        );
        assert!(
            matches!(there.binding, TaskBinding::Pane { .. }),
            "a pane there"
        );
        assert!(mini
            .agent_runtime
            .manager_for_agent("opencode")
            .await
            .is_none());

        // Unnamed remote commands must not register an unsolicited wake-up notice.
        assert!(
            coding.tasks.notice_of(&mirror_id).await.is_none(),
            "unnamed remote exec.run should not register an async task notice"
        );

        // It ends there with output exceeding TaskView's 240-char one-line summary cap:
        // the wait here answers its exit code and full un-truncated tail.
        let full_output = format!(
            "Documents\n{}Notes.txt\n",
            "ffmpeg-progress-line-0123456789\n".repeat(12)
        );
        mini.tasks
            .move_to(
                &remote_id,
                TaskChange {
                    to: TaskState::Done,
                    summary: Some(format!("exit 0\n{full_output}")),
                    exit_code: Some(0),
                    source: "test".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let by = owner(&coding, &mirror_id).await;
        let waited = coding
            .tasks
            .wait(&coding, &by, &mirror_id, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(waited.task.state, TaskState::Done);
        assert_eq!(waited.task.exit_code, Some(0));
        assert_eq!(waited.stdout_tail.as_deref(), Some(full_output.as_str()));
        // A caller may wait only after the result frame has already arrived.
        // Finished mirrors must still return the command output on reread.
        let reread = coding
            .tasks
            .wait(&coding, &by, &mirror_id, Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(reread.task.exit_code, Some(0));
        assert_eq!(reread.stdout_tail, waited.stdout_tail);
    }

    /// A command there whose end its own gateway could not read (its pane
    /// restored at a prompt, the output gone) fails there with its exit
    /// unknown, and the mirror here ends with it instead of staying working.
    #[tokio::test]
    async fn a_command_that_ended_unseen_there_ends_here_too() {
        let herdr = FakeHerdr::start(vec!["$ "]);
        let mini = named(output_state(&herdr), "srv-mini", "mini");
        mini.devices
            .lock()
            .unwrap()
            .push(test_peer_device("coding-1", "peer-token"));
        let url = serve(peer_router(mini.clone())).await;
        let coding = named(output_state(&herdr), "srv-coding", "coding");
        coding
            .peers
            .store_for_test(peer("srv-mini", "mini", &url, Some(now_ms())))
            .await;
        let ran = run_as(&coding, "mini", "sleep 600", 1).await.unwrap();
        let mirror_id = TaskId(ran["task_id"].as_str().unwrap().into());
        let mirror = coding.tasks.get_for_test(&mirror_id).await;
        assert_eq!(mirror.state, TaskState::Working);
        let TaskBinding::Peer { remote_task_id, .. } = &mirror.binding else {
            panic!("{:?}", mirror.binding);
        };
        let there = mini
            .tasks
            .get_for_test(&TaskId(remote_task_id.clone()))
            .await;

        // Its shell is back in front with no marker on screen.
        assert!(crate::tasks::run_command::settle_unreported(&mini, &there, Some(true)).await);
        let by = owner(&coding, &mirror_id).await;
        let waited = coding
            .tasks
            .wait(&coding, &by, &mirror_id, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(waited.task.state, TaskState::Failed);
        assert_eq!(
            waited.task.summary.as_deref(),
            Some(crate::tasks::run_command::ENDED_UNREPORTED)
        );
    }

    /// A mirror reads as the task over there does: its goal's sentence until
    /// that one has a name of its own, then the name.
    #[tokio::test]
    async fn a_mirror_takes_the_title_the_task_over_there_shows() {
        let state = crate::test_support::test_state("admin", vec![]);
        let id = state
            .tasks
            .insert_for_test(&Task {
                goal: "Run xcodebuild -version, then sleep 90".into(),
                ..mirror(TaskState::Working, None)
            })
            .await;
        for (theirs, shown) in [
            (None, "Run xcodebuild -version, then sleep 90"),
            (Some("Checking Xcode version"), "Checking Xcode version"),
        ] {
            let mirrored = state.tasks.get_for_test(&id).await;
            let remote = RemoteTask {
                title: theirs.map(Into::into),
                ..remote(TaskState::Working, None)
            };
            apply(&state, &mirrored, &remote).await;
            let view = state
                .tasks
                .present(&state.tasks.get_for_test(&id).await)
                .await;
            assert_eq!(view.title, shown, "{theirs:?}");
        }
    }

    /// A task is not done while a child it delegated is still out -- working,
    /// paused or waiting: `tasks.complete` names it; blocked still goes.
    #[tokio::test]
    async fn a_parent_is_not_done_while_its_child_is_still_out() {
        let state = crate::test_support::test_state("admin", vec![]);
        let parent = state
            .tasks
            .insert_for_test(&Task {
                binding: TaskBinding::None,
                ..mirror(TaskState::Working, None)
            })
            .await;
        let child = state
            .tasks
            .insert_for_test(&Task {
                parent: Some(parent.clone()),
                goal: "Check the Xcode version".into(),
                ..mirror(TaskState::IdleUnconfirmed, None)
            })
            .await;
        let refused = state
            .tasks
            .complete(&parent, "all done", Outcome::Done)
            .await
            .unwrap_err();
        assert_eq!(
            refused.to_string(),
            "mini is still on 'Check the Xcode version'; wait for it or cancel it."
        );
        let by = owner(&state, &child).await;
        state.tasks.cancel(&state, &by, &child).await.unwrap();
        assert_eq!(
            state
                .tasks
                .complete(&parent, "all done", Outcome::Done)
                .await
                .unwrap()
                .state,
            TaskState::Done
        );
    }

    /// What a mirror says about its computer (§10.12): structured fields,
    /// never a gateway-made line; the phone words them.
    #[tokio::test]
    async fn a_mirror_says_whether_its_computer_answers() {
        let state = crate::test_support::test_state("admin", vec![]);
        let now = now_ms();
        for (seen, down, reachable) in [
            (Some(now), false, true),
            (Some(now - 5 * 60_000), false, false),
            (None, false, false),
            // Its task socket just closed: unreachable at once, its last
            // answer kept.
            (Some(now), true, false),
        ] {
            state
                .peers
                .store_for_test(peer("srv-mini", "mini", "http://127.0.0.1:9", seen))
                .await;
            if down {
                state.peers.presence.down("srv-mini");
            }
            let id = state
                .tasks
                .insert_for_test(&mirror(TaskState::Working, None))
                .await;
            let view = state
                .tasks
                .present(&state.tasks.get_for_test(&id).await)
                .await;
            assert_eq!(
                (view.peer_reachable, view.peer_last_seen_ms),
                (Some(reachable), seen),
                "{seen:?}"
            );
            let stuck = (!reachable).then_some("peer_unreachable");
            assert_eq!(view.reason, stuck, "{seen:?}");
            assert_eq!(view.progress, None, "no gateway-made progress line");
        }
    }

    /// A create that got no answer, through a live follower: the mirror finds
    /// its task over there by the `client_ref` it sent, never by its goal;
    /// one not found fails as not confirmed once the deadline passes, socket
    /// or not.
    #[tokio::test]
    async fn a_mirror_whose_create_got_no_answer_finds_its_task_there() {
        let herdr = FakeHerdr::start(vec!["$ "]);
        let mini = named(output_state(&herdr), "srv-mini", "mini");
        mini.devices
            .lock()
            .unwrap()
            .push(test_peer_device("coding-1", "peer-token"));
        let url = serve(peer_router(mini.clone())).await;
        let now = now_ms();
        let mut there = Vec::new();
        for (goal, client_ref, created_ms) in [
            ("same goal", Some("ref-1"), now),
            ("older run", None, now - 10 * 60_000),
            ("cancelled early", Some("ref-4"), now),
        ] {
            let task = Task {
                state: TaskState::Working,
                binding: TaskBinding::None,
                created_by: TaskPrincipal {
                    kind: PrincipalKind::Gateway,
                    id: "coding-1".into(),
                },
                origin: TaskOrigin::Peer,
                goal: goal.into(),
                created_ms,
                client_ref: client_ref.map(Into::into),
                ..mirror(TaskState::Working, None)
            };
            there.push(mini.tasks.insert_for_test(&task).await.0);
        }
        let coding = named(output_state(&herdr), "srv-coding", "coding");
        coding
            .peers
            .store_for_test(peer("srv-mini", "mini", &url, Some(now)))
            .await;
        let almost_due = now - ADOPT_WITHIN.as_millis() as u64 + 600;
        let mut rows = Vec::new();
        for (goal, client_ref, created_ms, state, bound) in [
            (
                "same goal",
                "ref-1",
                now,
                TaskState::Working,
                Some(&there[0]),
            ),
            ("older run", "ref-3", almost_due, TaskState::Failed, None),
        ] {
            let id = coding
                .tasks
                .insert_for_test(&Task {
                    goal: goal.into(),
                    created_ms,
                    client_ref: Some(client_ref.into()),
                    binding: TaskBinding::Peer {
                        peer_id: "srv-mini".into(),
                        peer_server_id: "srv-mini".into(),
                        remote_task_id: String::new(),
                        peer_name: "mini".into(),
                        agent_id: None,
                        model: None,
                    },
                    ..mirror(TaskState::Dispatching, None)
                })
                .await;
            rows.push((goal, id, state, bound));
        }
        watch(&coding, "srv-mini");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        for (goal, id, state, bound) in rows {
            let now = loop {
                let now = coding.tasks.get_for_test(&id).await;
                if now.state == state || tokio::time::Instant::now() > deadline {
                    break now;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            };
            assert_eq!(now.state, state, "{goal}");
            match bound {
                Some(bound) => assert_eq!(remote_id(&now), bound.as_str(), "{goal}"),
                None => assert_eq!(
                    now.summary.as_deref(),
                    Some("mini did not confirm the task"),
                    "{goal}"
                ),
            }
        }
        assert!(
            coding.peers.sockets.is_live("srv-mini"),
            "found through the live follower"
        );

        // Cancelled before its task was found: the task it did start there stops too.
        let unresolved = Task {
            goal: "cancelled early".into(),
            client_ref: Some("ref-4".into()),
            binding: TaskBinding::Peer {
                peer_id: "srv-mini".into(),
                peer_server_id: "srv-mini".into(),
                remote_task_id: String::new(),
                peer_name: "mini".into(),
                agent_id: None,
                model: None,
            },
            ..mirror(TaskState::Dispatching, None)
        };
        forward_cancel(&coding, &unresolved).await.unwrap();
        assert_eq!(
            mini.tasks
                .get_for_test(&TaskId(there[2].clone()))
                .await
                .state,
            TaskState::Cancelled
        );
    }

    /// A task of `mini`'s own ledger, as a create from `coding` leaves it.
    fn sent_from_coding(goal: &str) -> Task {
        Task {
            origin: TaskOrigin::Peer,
            created_by: TaskPrincipal {
                kind: PrincipalKind::Gateway,
                id: "coding-1".into(),
            },
            binding: TaskBinding::None,
            goal: goal.into(),
            ..mirror(TaskState::Working, None)
        }
    }

    #[tokio::test]
    async fn a_forward_that_fails_right_after_the_peers_create_answered_is_retried_with_the_remote_id(
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, OnceLock};
        let herdr = FakeHerdr::start(vec!["$ "]);
        let mini = named(output_state(&herdr), "srv-mini", "mini");
        mini.devices
            .lock()
            .unwrap()
            .push(test_peer_device("coding-1", "peer-token"));
        let coding_slot: Arc<OnceLock<AppState>> = Arc::default();
        let cancels = Arc::new(AtomicUsize::new(0));
        let (receiver, slot, refused) = (mini.clone(), coding_slot.clone(), cancels.clone());
        // mini records the task, the person stops the mirror here before the
        // create's answer arrives, and mini's first cancel fails.
        let router = peer_router(mini.clone()).layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let (receiver, slot, refused) = (receiver.clone(), slot.clone(), refused.clone());
                async move {
                    use axum::response::IntoResponse as _;
                    let path = request.uri().path().to_owned();
                    if request.method() != axum::http::Method::POST {
                        return next.run(request).await;
                    }
                    if path.ends_with("/cancel") {
                        if refused.fetch_add(1, Ordering::SeqCst) == 0 {
                            return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
                        }
                        return next.run(request).await;
                    }
                    if path != "/api/tasks" {
                        return next.run(request).await;
                    }
                    let body = axum::body::to_bytes(request.into_body(), 32768)
                        .await
                        .unwrap();
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    let mut task = sent_from_coding(body["goal"].as_str().unwrap());
                    task.client_ref = body["client_ref"].as_str().map(str::to_owned);
                    let task = receiver.tasks.record(&task).await.unwrap();
                    let coding = slot.get().unwrap();
                    let open = coding
                        .tasks
                        .open_tasks(TaskFilter {
                            states: Some(OPEN_STATES.to_vec()),
                            ..Default::default()
                        })
                        .await
                        .unwrap();
                    let mirror = open.iter().find(|t| t.goal == task.goal).unwrap();
                    coding
                        .tasks
                        .cancel(coding, &mirror.created_by, &mirror.id)
                        .await
                        .unwrap();
                    axum::Json(receiver.tasks.present(&task).await).into_response()
                }
            },
        ));
        let url = serve(router).await;
        let coding = named(output_state(&herdr), "srv-coding", "coding");
        coding
            .peers
            .store_for_test(peer("srv-mini", "mini", &url, Some(now_ms())))
            .await;
        coding_slot.set(coding.clone()).ok().unwrap();

        delegate_as(&coding, "mini", "build the release")
            .await
            .unwrap_err();
        let there = mini
            .tasks
            .open_tasks(TaskFilter::default())
            .await
            .unwrap()
            .into_iter()
            .find(|task| task.goal == "build the release")
            .unwrap();
        assert_eq!(there.state, TaskState::Working, "the first cancel failed");

        crate::tasks::driver::reconcile(&coding).await;
        assert_eq!(
            mini.tasks.get_for_test(&there.id).await.state,
            TaskState::Cancelled
        );
    }

    #[tokio::test]
    async fn a_cancelled_mirror_whose_owed_stop_is_gone_is_still_cancelled_there_at_the_next_pass()
    {
        let herdr = FakeHerdr::start(vec!["$ "]);
        let mini = named(output_state(&herdr), "srv-mini", "mini");
        mini.devices
            .lock()
            .unwrap()
            .push(test_peer_device("coding-1", "peer-token"));
        let there = mini
            .tasks
            .record(&sent_from_coding("watch the build"))
            .await
            .unwrap();
        let url = serve(peer_router(mini.clone())).await;
        let coding = named(output_state(&herdr), "srv-coding", "coding");
        coding
            .peers
            .store_for_test(peer("srv-mini", "mini", &url, Some(now_ms())))
            .await;
        // Stopped here before a restart: nothing here owes its stop any more.
        let stopped = coding
            .tasks
            .insert_for_test(&Task {
                binding: TaskBinding::Peer {
                    peer_id: "srv-mini".into(),
                    peer_server_id: "srv-mini".into(),
                    remote_task_id: there.id.0.clone(),
                    peer_name: "mini".into(),
                    agent_id: None,
                    model: None,
                },
                updated_ms: now_ms(),
                ..mirror(TaskState::Cancelled, None)
            })
            .await;
        assert!(!coding.tasks.stop_owed(&stopped));

        crate::tasks::driver::reconcile(&coding).await;
        assert_eq!(
            mini.tasks.get_for_test(&there.id).await.state,
            TaskState::Cancelled
        );
    }

    /// A peer mirror filed under a Shepherd orchestration run has no local
    /// `task_attempts` session row, yet `tasks.send` must still steer its
    /// remote session (never fail with `BetweenAttempts`) and `tasks.read`
    /// (`Timeline` and `Summary`) must surface intermediate remote progress
    /// and timeline items.
    #[tokio::test]
    async fn run_filed_peer_mirror_accepts_send_and_reads_remote_timeline() {
        use crate::agents::domain::TimelineItem;
        use crate::tasks::service::ReadWhat;
        use serde_json::json;

        let herdr = FakeHerdr::start(vec!["$ "]);
        let mini = named(output_state(&herdr), "srv-mini", "mini");
        let item: TimelineItem = serde_json::from_value(json!({
            "id": "item-1",
            "seq": 1,
            "message_id": "m-1",
            "role": "assistant",
            "part": {
                "type": "text",
                "text": "Building Android APK on mini",
            },
            "updated_ms": 10,
        }))
        .unwrap();
        let mini_agent = FakeAgent::new("claude")
            .with_sessions(&[("ses_mini_run", 1)])
            .with_timeline(vec![item]);
        let mini_prompts = mini_agent.prompts.clone();
        let mini_deliveries = mini_agent.deliveries.clone();
        mini.agent_runtime
            .attach_for_test(mini_agent.manager())
            .await;
        mini.devices
            .lock()
            .unwrap()
            .push(test_peer_device("coding-1", "peer-token"));

        let receiver = mini.clone();
        let router = peer_router(mini.clone()).layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let receiver = receiver.clone();
                async move {
                    use axum::response::IntoResponse as _;
                    if request.method() != axum::http::Method::POST
                        || request.uri().path() != "/api/tasks"
                    {
                        return next.run(request).await;
                    }
                    let caller = match crate::platform::http::require_device_or_peer(
                        &receiver,
                        request.headers(),
                    ) {
                        Ok(caller) => caller,
                        Err(error) => return error.into_response(),
                    };
                    let body = axum::body::to_bytes(request.into_body(), 32768)
                        .await
                        .unwrap();
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    let mut task = mirror(TaskState::Working, None);
                    task.origin = TaskOrigin::Peer;
                    task.created_by = TaskPrincipal {
                        kind: PrincipalKind::Gateway,
                        id: caller.device_id,
                    };
                    task.binding = TaskBinding::AgentSession {
                        agent_id: "claude".into(),
                        asid: "ses_mini_run".into(),
                    };
                    task.goal = body["goal"].as_str().unwrap().to_owned();
                    task.client_ref = body["client_ref"].as_str().map(str::to_owned);
                    let task = receiver.tasks.record(&task).await.unwrap();
                    receiver
                        .tasks
                        .note_progress(&receiver, &task.id, "Bash `./gradlew assembleDebug`")
                        .await;
                    axum::Json(receiver.tasks.present(&task).await).into_response()
                }
            },
        ));
        let url = serve(router).await;
        let coding = named(output_state(&herdr), "srv-coding", "coding");
        coding
            .peers
            .store_for_test(peer("srv-mini", "mini", &url, Some(now_ms())))
            .await;

        let view = delegate_as(&coding, "mini", "bring up sample-client on emulator")
            .await
            .unwrap();
        let (mirror_id, _remote_id) = ids(&view);
        coding
            .tasks
            .assign_run(&mirror_id, "o_test_shepherd_run")
            .await
            .unwrap();
        let by = owner(&coding, &mirror_id).await;

        // 1. Summary read pulls live progress from mini even before a new WS frame.
        let summary = coding
            .tasks
            .read(&coding, &by, &mirror_id, ReadWhat::Summary, None)
            .await
            .unwrap();
        assert_eq!(summary["progress"], "Bash `./gradlew assembleDebug`");

        // 2. Timeline read forwards to mini's `/api/tasks/{id}/timeline` instead of `NoTimeline`.
        let timeline = coding
            .tasks
            .read(&coding, &by, &mirror_id, ReadWhat::Timeline, None)
            .await
            .unwrap();
        assert_eq!(timeline["task_id"], mirror_id.0);
        assert_eq!(timeline["machine"], "mini");
        let items = timeline["items"].as_array().expect("timeline items");
        assert_eq!(items.len(), 1);
        assert!(items[0]
            .to_string()
            .contains("Building Android APK on mini"));

        // 3. `tasks.send` on a run-filed peer mirror steers mini instead of returning `BetweenAttempts`.
        let (sent_view, delivery_state) = coding
            .tasks
            .send_to_task_with_delivery(
                &coding,
                &by,
                false,
                &mirror_id,
                "focus on Android only; skip iOS",
                Some("steer"),
            )
            .await
            .expect("peer mirror send inside a Shepherd run must succeed");
        assert_eq!(delivery_state, "steered_active_turn");
        assert_eq!(sent_view.state, TaskState::Working);
        assert!(
            mini_prompts
                .lock()
                .unwrap()
                .iter()
                .any(|msg| msg.contains("focus on Android only; skip iOS")),
            "mini session must receive the forwarded steer prompt"
        );
        assert_eq!(
            mini_deliveries.lock().unwrap().as_slice(),
            &[Some("steer".to_owned())]
        );
    }

    #[tokio::test]
    async fn remote_delegation_preserves_idempotency_key_and_recovers_unconfirmed_dispatching_mirror(
    ) {
        use crate::mcp::tokens::{AssistantSession, TokenBinding};
        use crate::mcp::tools::{DelegateArgs, MuqunMcp};
        use rmcp::handler::server::wrapper::Parameters;

        let herdr = FakeHerdr::start(vec!["$ "]);
        let mini = named(output_state(&herdr), "srv-mini", "mini");
        mini.devices
            .lock()
            .unwrap()
            .push(test_peer_device("coding-1", "peer-token"));
        let mut claude = FakeAgent::new("claude")
            .with_sessions(&[("ses_mini_idem_1", 1), ("ses_mini_idem_2", 2)]);
        claude.scoped = Some(Default::default());
        mini.agent_runtime.attach_for_test(claude.manager()).await;
        let url = serve(peer_router(mini.clone())).await;

        let coding = named(output_state(&herdr), "srv-coding", "coding");
        coding
            .peers
            .store_for_test(peer("srv-mini", "mini", &url, Some(now_ms())))
            .await;

        let session = AssistantSession {
            token_id: "tok-%1".into(),
            binding: TokenBinding::Pane {
                session_id: "default".into(),
                pane_id: "%1".into(),
            },
            label: "test".into(),
            expires_ms: None,
        };
        let mcp = MuqunMcp::new(coding.clone(), session);
        let args = || DelegateArgs {
            goal: "Audit tablet navigation".into(),
            machine: Some("mini".into()),
            agent_id: Some("claude".into()),
            idempotency_key: Some("t7-audit-tablet".into()),
            ..Default::default()
        };

        let first_raw =
            serde_json::to_value(mcp.tasks_delegate(Parameters(args())).await.unwrap()).unwrap();
        let first: Value =
            serde_json::from_str(first_raw["content"][0]["text"].as_str().unwrap()).unwrap();
        let first_id = first["task_id"].as_str().unwrap().to_owned();
        assert!(first.get("deduplicated").is_none(), "{first}");

        // Retrying with the same idempotency_key returns the existing remote mirror.
        let retry_raw =
            serde_json::to_value(mcp.tasks_delegate(Parameters(args())).await.unwrap()).unwrap();
        let retry: Value =
            serde_json::from_str(retry_raw["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(retry["task_id"].as_str(), Some(first_id.as_str()));
        assert_eq!(retry["deduplicated"], json!(true));

        // Simulate an earlier timed-out create that never reached `mini` (`remote_task_id` empty,
        // created 10s ago): retrying marks the orphaned ghost failed and dispatches once.
        let ghost_id = coding
            .tasks
            .insert_for_test(&Task {
                id: TaskId("t_ghost_unconfirmed".into()),
                kind: TaskKind::Delegation,
                goal: "Ghost attempt".into(),
                cwd: None,
                binding: TaskBinding::Peer {
                    peer_id: "srv-mini".into(),
                    peer_server_id: "srv-mini".into(),
                    remote_task_id: String::new(),
                    peer_name: "mini".into(),
                    agent_id: Some("claude".into()),
                    model: None,
                },
                state: TaskState::Dispatching,
                summary: None,
                exit_code: None,
                created_by: owner(&coding, &TaskId(first_id)).await,
                created_ms: now_ms().saturating_sub(10_000),
                updated_ms: now_ms().saturating_sub(10_000),
                seq: 0,
                parent: None,
                origin: TaskOrigin::Agent,
                label: None,
                requester_name: None,
                session_title: None,
                mentions: vec![],
                client_ref: Some("idem:t7-ghost-key".into()),
                requester_server_id: None,
                reopened_ms: None,
                reopen_count: 0,
            })
            .await;

        let recovered_raw = serde_json::to_value(
            mcp.tasks_delegate(Parameters(DelegateArgs {
                goal: "Recovered tablet audit".into(),
                machine: Some("mini".into()),
                agent_id: Some("claude".into()),
                idempotency_key: Some("t7-ghost-key".into()),
                ..Default::default()
            }))
            .await
            .unwrap(),
        )
        .unwrap();
        let recovered: Value =
            serde_json::from_str(recovered_raw["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_ne!(recovered["task_id"].as_str(), Some(ghost_id.0.as_str()));
        assert_eq!(
            coding.tasks.get_for_test(&ghost_id).await.state,
            TaskState::Failed
        );
    }

    #[tokio::test]
    async fn offline_peer_recovers_via_on_demand_probe_and_tasks_read_exposes_peer_heartbeat() {
        use crate::mcp::tokens::{AssistantSession, TokenBinding};
        use crate::mcp::tools::{MuqunMcp, ReadArgs, What};
        use rmcp::handler::server::wrapper::Parameters;

        let herdr = FakeHerdr::start(vec!["$ "]);
        // 1. Start with a genuinely unreachable peer address (closed ephemeral port) and a
        //    10-minute-old `last_seen_ms` heartbeat.
        let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        drop(dead_listener);
        let dead_url = format!("http://{dead_addr}");
        let ten_min_ago = now_ms().saturating_sub(10 * 60 * 1000);

        let coding = named(output_state(&herdr), "srv-coding", "coding");
        coding
            .peers
            .store_for_test(peer("srv-mini", "mini", &dead_url, Some(ten_min_ago)))
            .await;
        coding.peers.presence.down("srv-mini");

        let owner_session = AssistantSession {
            token_id: "tok-%1".into(),
            binding: TokenBinding::Pane {
                session_id: "default".into(),
                pane_id: "%1".into(),
            },
            label: "test".into(),
            expires_ms: None,
        };
        let mirror_id = coding
            .tasks
            .insert_for_test(&Task {
                id: TaskId("t_peer_stale_heartbeat".into()),
                kind: TaskKind::Delegation,
                goal: "3-hour remote build on mini".into(),
                cwd: None,
                binding: TaskBinding::Peer {
                    peer_id: "srv-mini".into(),
                    peer_server_id: "srv-mini".into(),
                    remote_task_id: "t_remote_1".into(),
                    peer_name: "mini".into(),
                    agent_id: Some("claude".into()),
                    model: None,
                },
                state: TaskState::Working,
                summary: None,
                exit_code: None,
                created_by: owner_session.principal(),
                created_ms: ten_min_ago,
                updated_ms: ten_min_ago,
                seq: 0,
                parent: None,
                origin: TaskOrigin::Mcp,
                label: None,
                requester_name: None,
                session_title: None,
                mentions: Vec::new(),
                client_ref: None,
                requester_server_id: None,
                reopened_ms: None,
                reopen_count: 0,
            })
            .await;

        let mcp = MuqunMcp::new(coding.clone(), owner_session);
        // `tasks.read(what: "status")` exposes `peer_last_seen_ms`, `peer_offline_ms`,
        // `peer_status: "unreachable"`, and a clear `waiting_reason`.
        let status_raw = serde_json::to_value(
            mcp.tasks_read(Parameters(ReadArgs {
                task_id: Some(mirror_id.0.clone()),
                what: What::Status,
                ..Default::default()
            }))
            .await
            .unwrap(),
        )
        .unwrap();
        let status_body = &status_raw["structuredContent"];
        assert_eq!(status_body["peer_reachable"], json!(false), "{status_body}");
        assert_eq!(
            status_body["peer_last_seen_ms"],
            json!(ten_min_ago),
            "{status_body}"
        );
        assert_eq!(
            status_body["peer_status"],
            json!("unreachable"),
            "{status_body}"
        );
        assert!(
            status_body["peer_offline_ms"].as_u64().unwrap_or(0) >= 600_000,
            "{status_body}"
        );
        assert!(
            status_body["waiting_reason"]
                .as_str()
                .unwrap_or("")
                .contains("mini is unreachable"),
            "{status_body}"
        );

        // `tasks.read(what: "summary")` also carries `peer_last_seen_ms`, `peer_offline_ms`,
        // `peer_status`, and `waiting_reason`.
        let summary_raw = serde_json::to_value(
            mcp.tasks_read(Parameters(ReadArgs {
                task_id: Some(mirror_id.0.clone()),
                what: What::Summary,
                ..Default::default()
            }))
            .await
            .unwrap(),
        )
        .unwrap();
        let summary_body: Value =
            serde_json::from_str(summary_raw["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            summary_body["peer_reachable"],
            json!(false),
            "{summary_body}"
        );
        assert_eq!(
            summary_body["peer_last_seen_ms"],
            json!(ten_min_ago),
            "{summary_body}"
        );
        assert_eq!(
            summary_body["peer_status"],
            json!("unreachable"),
            "{summary_body}"
        );
        assert!(
            summary_body["peer_offline_ms"].as_u64().unwrap_or(0) >= 600_000,
            "{summary_body}"
        );
        assert!(
            summary_body["waiting_reason"]
                .as_str()
                .unwrap_or("")
                .contains("mini is unreachable"),
            "{summary_body}"
        );

        // 2. Now `mini` comes back online at a reachable address while `coding` STILL has
        //    `presence.down("srv-mini")` and stale `last_seen_ms`: on-demand `exec.run`
        //    and `fleet.describe` probe immediately and succeed on the very first call!
        let mini = named(output_state(&herdr), "srv-mini", "mini");
        mini.devices
            .lock()
            .unwrap()
            .push(test_peer_device("coding-1", "peer-token"));
        let live_url = serve(peer_router(mini.clone())).await;
        coding
            .peers
            .store_for_test(peer("srv-mini", "mini", &live_url, Some(ten_min_ago)))
            .await;
        coding.peers.presence.down("srv-mini");
        assert!(coding.peers.presence.is_down("srv-mini"));

        // `fleet.describe("mini")` recovers the offline peer on the first call.
        let described = coding
            .fleet
            .describe(&coding, Some("mini"))
            .await
            .expect("on-demand probe must recover reachable peer before failing");
        assert_eq!(described["label"], json!("mini"));
        assert!(!coding.peers.presence.is_down("srv-mini"));

        // Mark `mini` down again and verify `exec.run(machine: "mini")` also wakes it on demand.
        coding.peers.presence.down("srv-mini");
        let ran = run_as(&coding, "mini", "echo recovered", 5)
            .await
            .expect("exec.run must trigger on-demand probe and succeed");
        assert_eq!(ran["machine"], json!("mini"));
        assert!(!coding.peers.presence.is_down("srv-mini"));

        // Verify `refresh_later` (used by `fleet.list`) does not stay stuck offline forever
        // when `presence.down` is set without a recent probe timestamp.
        coding
            .peers
            .store_for_test(peer("srv-mini", "mini", &live_url, Some(ten_min_ago)))
            .await;
        coding.peers.presence.down("srv-mini");
        let stored_mini = coding.peers.get("srv-mini").await.unwrap();
        // Reset `pinged_at` by using a fresh PeerService or calling `refresh_later` after unlink/re-store.
        let fresh_coding = named(output_state(&herdr), "srv-coding-2", "coding-2");
        fresh_coding.peers.store_for_test(stored_mini.clone()).await;
        fresh_coding.peers.presence.down("srv-mini");
        assert_eq!(
            fresh_coding.peers.reachability(&stored_mini, now_ms()),
            Some(false)
        );
        fresh_coding.peers.refresh_later(&fresh_coding, stored_mini);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while fresh_coding.peers.presence.is_down("srv-mini") {
            assert!(
                tokio::time::Instant::now() < deadline,
                "refresh_later must re-probe a peer marked down instead of leaving it stuck offline"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    fn ids(view: &Value) -> (TaskId, TaskId) {
        (
            TaskId(view["task_id"].as_str().unwrap().into()),
            TaskId(view["binding"]["remote_task_id"].as_str().unwrap().into()),
        )
    }

    async fn owner(state: &AppState, id: &TaskId) -> TaskPrincipal {
        state.tasks.get_for_test(id).await.created_by
    }

    /// `tasks.send` resumes a completed (`done`) peer task on `mini` even when
    /// `pending_queued_messages == 1` lingered at completion, delivers the
    /// follow-up prompt to the warm session on `mini`, and propagates specific
    /// peer refusal messages when `mini` returns `400 invalid_request`.
    #[tokio::test]
    async fn tasks_send_resumes_done_peer_task_with_pending_queued_and_propagates_peer_refusal_reason(
    ) {
        use crate::mcp::tokens::{AssistantSession, TokenBinding};
        use crate::mcp::tools::{MuqunMcp, SendArgs};
        use rmcp::handler::server::wrapper::Parameters;

        let scratch = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::start(vec!["$ "]);
        let mini = named(output_state(&herdr), "srv-mini", "mini");
        mini.devices
            .lock()
            .unwrap()
            .push(test_peer_device("coding-1", "peer-token"));
        let mut agent = FakeAgent::new("claude").with_sessions(&[("mini-ios-warm", 1)]);
        agent.scoped = Some(std::sync::Arc::default());
        let prompts = agent.prompts.clone();
        mini.agent_runtime.attach_for_test(agent.manager()).await;

        let url = serve(peer_router(mini.clone())).await;
        let coding = named(output_state(&herdr), "srv-coding", "coding");
        coding
            .peers
            .store_for_test(peer("srv-mini", "mini", &url, Some(now_ms())))
            .await;

        // Delegate to `mini`.
        let owner_session = AssistantSession {
            token_id: "tok-send-peer".into(),
            binding: TokenBinding::Runtime {
                agent_id: "claude".into(),
            },
            label: "claude".into(),
            expires_ms: None,
        };
        let mcp = MuqunMcp::new(coding.clone(), owner_session.clone());
        let delegated = delegate_as(&coding, "mini", "Build iOS release archive")
            .await
            .expect("peer delegation succeeds");
        let _ = &scratch;
        let (local_id, remote_id) = ids(&delegated);
        let mirror_owner = owner(&coding, &local_id).await;

        // Simulate a stale queued send count on the mirror when the remote task completes.
        coding.tasks.note_queued_send(&local_id);
        assert_eq!(coding.tasks.pending_queued_sends(&local_id), 1);

        // Complete the task on `mini`.
        mini.tasks
            .complete_with(&remote_id, "Archive v1 succeeded", Outcome::Done, None)
            .await
            .unwrap();
        // Wait for mirror convergence to `done`.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let current = coding.tasks.get_for_test(&local_id).await;
            if current.state == TaskState::Done {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "mirror did not converge to done: {:?}",
                current.state
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        // Completing a mirror clears stale queued_sends; also test when a stale
        // queued count is present right as `tasks.send` resumes a `done` task.
        assert_eq!(coding.tasks.pending_queued_sends(&local_id), 0);
        coding.tasks.note_queued_send(&local_id);
        assert_eq!(coding.tasks.pending_queued_sends(&local_id), 1);

        // Send a follow-up via `tasks.send` to the `done` peer task.
        let (view, delivery_state) = coding
            .tasks
            .send_to_task_with_options(
                &coding,
                &mirror_owner,
                false,
                &local_id,
                "Now upload the archive to TestFlight",
                None,
                true,
            )
            .await
            .expect("tasks.send must resume a done peer task instead of returning invalid_request");
        assert_eq!(delivery_state, "started_new_turn");
        assert_eq!(view.state, TaskState::Working);
        assert_eq!(view.reopen_count, 1);
        assert_eq!(coding.tasks.pending_queued_sends(&local_id), 0);

        let remote_after = mini.tasks.get_for_test(&remote_id).await;
        assert_eq!(remote_after.state, TaskState::Working);
        assert_eq!(remote_after.reopen_count, 1);
        assert!(
            prompts
                .lock()
                .unwrap()
                .iter()
                .any(|p| p.contains("Now upload the archive to TestFlight")),
            "follow-up prompt must reach warm session on mini: {:?}",
            *prompts.lock().unwrap()
        );

        // Now cancel the remote task on `mini`, keep the local mirror open, and
        // verify a 400 `invalid_request` from `mini` surfaces `mini`'s actual reason.
        mini.tasks
            .cancel(
                &mini,
                &TaskPrincipal {
                    kind: PrincipalKind::Device,
                    id: "d1".into(),
                },
                &remote_id,
            )
            .await
            .unwrap();
        // Create a fresh mirror pointing to the cancelled remote task so `tasks.send`
        // reaches `mini`'s `POST /api/tasks/{id}/send` endpoint and triggers `mini`'s refusal.
        let probe_mirror_id = coding
            .tasks
            .insert_for_test(&Task {
                id: TaskId::new(),
                kind: TaskKind::Delegation,
                goal: "probe refusal".into(),
                cwd: None,
                binding: TaskBinding::Peer {
                    peer_id: "srv-mini".into(),
                    peer_server_id: "srv-mini".into(),
                    remote_task_id: remote_id.0.clone(),
                    peer_name: "mini".into(),
                    agent_id: Some("claude".into()),
                    model: None,
                },
                state: TaskState::Working,
                summary: None,
                exit_code: None,
                created_by: owner_session.principal(),
                created_ms: now_ms(),
                updated_ms: now_ms(),
                seq: 0,
                parent: None,
                origin: TaskOrigin::Mcp,
                label: None,
                requester_name: None,
                session_title: None,
                mentions: Vec::new(),
                client_ref: None,
                requester_server_id: None,
                reopened_ms: None,
                reopen_count: 0,
            })
            .await;
        let refused_raw = serde_json::to_value(
            mcp.tasks_send(Parameters(SendArgs {
                task_id: probe_mirror_id.0.clone(),
                message: "follow up on cancelled task".into(),
                ..Default::default()
            }))
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(refused_raw["isError"], json!(true), "{refused_raw}");
        let msg = refused_raw["structuredContent"]["message"]
            .as_str()
            .unwrap_or("");
        assert!(
            msg.contains("mini refused the arguments (invalid_request):")
                && msg.contains("cancelled task"),
            "expected specific peer refusal reason, got: {refused_raw}"
        );
    }

    /// Remote peer `tasks.read(what: "result" | "report" | "timeline")` preserves
    /// the full multi-KiB `answer`, structured `WorkResult`, archived `report`,
    /// and real `timeline` across a linked peer (and retains them locally if the
    /// peer later goes offline), while reporting `truncated: true` and
    /// `truncation_reason: "peer_unreachable_full_result_pending"` when the peer
    /// went offline before full hydration.
    #[tokio::test]
    async fn peer_task_read_result_report_timeline_preserves_full_payload_and_flags_offline_preview_truncated(
    ) {
        use crate::agents::domain::{AgentPart, TimelineItem, TimelineRole};
        use crate::mcp::tokens::{AssistantSession, TokenBinding};
        use crate::mcp::tools::{MuqunMcp, ReadArgs, What};
        use crate::orchestration::kernel::types::{VerifyClaim, WorkResult};
        use rmcp::handler::server::wrapper::Parameters;

        let scratch = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::start(vec!["$ "]);
        let mini = named(output_state(&herdr), "srv-mini", "mini");
        mini.devices
            .lock()
            .unwrap()
            .push(test_peer_device("coding-1", "peer-token"));
        let mut agent = FakeAgent::new("claude").with_sessions(&[("mini-full-1", 1)]);
        agent.scoped = Some(std::sync::Arc::default());
        agent.timeline = vec![
            TimelineItem {
                id: "p1".into(),
                message_id: "m1".into(),
                role: TimelineRole::User,
                part: AgentPart::Text {
                    text: "Run full iOS verification".into(),
                },
                seq: 1,
                created_ms: None,
                updated_ms: 1_700_000_000_001,
                ordinal: 0,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            },
            TimelineItem {
                id: "p2".into(),
                message_id: "m2".into(),
                role: TimelineRole::Assistant,
                part: AgentPart::Text {
                    text: "Executed xcodebuild test and collected all 42 test results.".into(),
                },
                seq: 2,
                created_ms: None,
                updated_ms: 1_700_000_000_002,
                ordinal: 0,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            },
        ];
        mini.agent_runtime.attach_for_test(agent.manager()).await;

        let url = serve(peer_router(mini.clone())).await;
        let coding = named(output_state(&herdr), "srv-coding", "coding");
        coding
            .peers
            .store_for_test(peer("srv-mini", "mini", &url, Some(now_ms())))
            .await;

        let delegated = delegate_as(&coding, "mini", "Run full iOS verification")
            .await
            .expect("peer delegation succeeds");
        let _ = &scratch;
        let (local_id, remote_id) = ids(&delegated);
        let mirror_owner = owner(&coding, &local_id).await;

        // Complete the task on `mini` with a multi-KiB answer (> 240 chars),
        // structured `WorkResult`, and an archived markdown `report`.
        let long_body = format!(
            "Full iOS verification completed cleanly across all targets.\n{}",
            "- Verified simulator matrix entry and code signing check OK.\n".repeat(45)
        );
        assert!(long_body.len() > 2000);
        let archived_report = format!(
            "# iOS Release Report\n\n## Build\n- Archive signed cleanly.\n\n## Tests\n{}\n",
            "- Suite passed with 0 regressions.\n".repeat(25)
        );
        mini.tasks
            .save_report(&remote_id, &archived_report)
            .await
            .unwrap();
        mini.tasks
            .complete_with(
                &remote_id,
                &long_body,
                Outcome::Done,
                Some(&WorkResult {
                    files: vec!["ios/MuqunApp/Sources/AppDelegate.swift".into()],
                    verification: vec![VerifyClaim {
                        command: "xcodebuild test".into(),
                        passed: Some(true),
                        ..Default::default()
                    }],
                    open_issues: vec!["Follow-up: profile cold launch on iOS 18".into()],
                    ..Default::default()
                }),
            )
            .await
            .unwrap();

        // Wait for mirror convergence to `done`.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let current = coding.tasks.get_for_test(&local_id).await;
            if current.state == TaskState::Done {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "mirror did not converge to done: {:?}",
                current.state
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let _ = mirror_owner;
        let owner_session = AssistantSession {
            token_id: "tok-%1".into(),
            binding: TokenBinding::Pane {
                session_id: "default".into(),
                pane_id: "%1".into(),
            },
            label: "test".into(),
            expires_ms: None,
        };
        let mcp = MuqunMcp::new(coding.clone(), owner_session.clone());

        // 1. `tasks.read(what: "result")` returns the FULL multi-KiB `answer`,
        //    structured `result`, `has_report: true`, and `truncated: false`.
        let res_raw = serde_json::to_value(
            mcp.tasks_read(Parameters(ReadArgs {
                task_id: Some(local_id.0.clone()),
                what: What::Result,
                ..Default::default()
            }))
            .await
            .unwrap(),
        )
        .unwrap();
        let res = &res_raw["structuredContent"];
        assert_eq!(res["truncated"], json!(false), "{res}");
        assert_eq!(res["has_report"], json!(true), "{res}");
        let answer_text = res["answer"].as_str().expect("full answer string");
        assert!(
            answer_text.len() > 2000 && answer_text.contains("Full iOS verification completed"),
            "expected full untruncated answer (>2000 chars), got {} chars: {answer_text}",
            answer_text.len()
        );
        assert_eq!(
            res["result"]["files"][0],
            json!("ios/MuqunApp/Sources/AppDelegate.swift"),
            "{res}"
        );
        assert_eq!(
            res["result"]["verification"][0]["command"],
            json!("xcodebuild test"),
            "{res}"
        );

        // 2. `tasks.read(what: "report")` returns the full archived report.
        let rep_raw = serde_json::to_value(
            mcp.tasks_read(Parameters(ReadArgs {
                task_id: Some(local_id.0.clone()),
                what: What::Report,
                ..Default::default()
            }))
            .await
            .unwrap(),
        )
        .unwrap();
        let rep = &rep_raw["structuredContent"];
        assert_eq!(rep["has_report"], json!(true), "{rep}");
        assert!(
            rep["content"]
                .as_str()
                .unwrap_or("")
                .contains("# iOS Release Report"),
            "{rep}"
        );

        // 3. `tasks.read(what: "timeline")` returns real timeline items from `mini`,
        //    NOT a 1-item `peer_timeline_fallback`.
        let tl_raw = serde_json::to_value(
            mcp.tasks_read(Parameters(ReadArgs {
                task_id: Some(local_id.0.clone()),
                what: What::Timeline,
                ..Default::default()
            }))
            .await
            .unwrap(),
        )
        .unwrap();
        let tl: Value =
            serde_json::from_str(tl_raw["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(
            tl.get("peer_timeline_fallback").is_none(),
            "expected real peer timeline, got fallback: {tl}"
        );
        let items = tl["items"].as_array().expect("timeline items");
        assert!(items.len() >= 2, "expected real timeline items: {tl}");
        assert!(
            items.iter().any(|item| item["text"]
                .as_str()
                .unwrap_or("")
                .contains("42 test results")),
            "{tl}"
        );

        // 4. Now take `mini` offline: the hydrated local mirror on `coding` STILL
        //    serves the full cached `answer`, `result`, and `report` with `truncated: false`.
        coding
            .peers
            .store_for_test(peer("srv-mini", "mini", "http://127.0.0.1:9", Some(1)))
            .await;
        coding.peers.presence.down("srv-mini");
        let cached_raw = serde_json::to_value(
            mcp.tasks_read(Parameters(ReadArgs {
                task_id: Some(local_id.0.clone()),
                what: What::Result,
                ..Default::default()
            }))
            .await
            .unwrap(),
        )
        .unwrap();
        let cached = &cached_raw["structuredContent"];
        assert_eq!(cached["truncated"], json!(false), "{cached}");
        assert!(
            cached["answer"].as_str().unwrap_or("").len() > 2000,
            "cached full answer must survive peer disconnect: {cached}"
        );
        assert_eq!(
            cached["result"]["files"][0],
            json!("ios/MuqunApp/Sources/AppDelegate.swift")
        );

        // 5. A peer mirror that settled with only a 240-char preview while `mini`
        //    was ALREADY offline (never hydrated) MUST report `truncated: true`
        //    and `truncation_reason: "peer_unreachable_full_result_pending"`.
        let preview_summary = format!("{}…", "Preview line from mini ".repeat(11));
        let unhydrated_id = coding
            .tasks
            .insert_for_test(&Task {
                id: TaskId::new(),
                kind: TaskKind::Delegation,
                goal: "Offline peer task".into(),
                cwd: None,
                binding: TaskBinding::Peer {
                    peer_id: "srv-mini".into(),
                    peer_server_id: "srv-mini".into(),
                    remote_task_id: "t_remote_unfetched".into(),
                    peer_name: "mini".into(),
                    agent_id: Some("claude".into()),
                    model: None,
                },
                state: TaskState::Done,
                summary: Some(preview_summary),
                exit_code: None,
                created_by: owner_session.principal(),
                created_ms: now_ms(),
                updated_ms: now_ms(),
                seq: 1,
                parent: None,
                origin: TaskOrigin::Mcp,
                label: None,
                requester_name: None,
                session_title: None,
                mentions: Vec::new(),
                client_ref: None,
                requester_server_id: None,
                reopened_ms: None,
                reopen_count: 0,
            })
            .await;
        let offline_raw = serde_json::to_value(
            mcp.tasks_read(Parameters(ReadArgs {
                task_id: Some(unhydrated_id.0.clone()),
                what: What::Result,
                ..Default::default()
            }))
            .await
            .unwrap(),
        )
        .unwrap();
        let offline = &offline_raw["structuredContent"];
        assert_eq!(offline["truncated"], json!(true), "{offline}");
        assert_eq!(
            offline["truncation_reason"],
            json!("peer_unreachable_full_result_pending"),
            "{offline}"
        );
    }

    #[tokio::test]
    async fn overloaded_peer_answers_slow_health_check_stays_online_and_exposes_link_stage() {
        use crate::fleet::manifest::MachineState;
        use crate::fleet::peers::PeerLinkStage;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let herdr = FakeHerdr::start(vec!["$ "]);
        let mini = named(output_state(&herdr), "srv-mini", "mini");
        mini.devices
            .lock()
            .unwrap()
            .push(test_peer_device("coding-1", "peer-token"));
        let stall_ping = Arc::new(AtomicBool::new(true));
        let stall_flag = stall_ping.clone();
        let router = peer_router(mini.clone()).layer(axum::middleware::from_fn(
            move |req: axum::http::Request<axum::body::Body>, next: axum::middleware::Next| {
                let stall_flag = stall_flag.clone();
                async move {
                    if req.uri().path() == "/api/fleet/ping" && stall_flag.load(Ordering::SeqCst) {
                        // Simulate load > 120 where HTTP response takes longer than the 5 s fast probe.
                        tokio::time::sleep(Duration::from_millis(5600)).await;
                    }
                    next.run(req).await
                }
            },
        ));
        let live_url = serve(router).await;

        let coding = named(output_state(&herdr), "srv-coding", "coding");
        let seventy_s_ago = now_ms().saturating_sub(70_000);
        coding
            .peers
            .store_for_test(peer("srv-mini", "mini", &live_url, Some(seventy_s_ago)))
            .await;

        // 1. Even with >5 s ping latency during heavy compilation, `exec.run` escalates
        //    to the busy probe (4 s TCP connect, 20 s HTTP read) and succeeds instead of
        //    falsely failing with `machine_unreachable`.
        let ran = run_as(&coding, "mini", "uptime", 10)
            .await
            .expect("overloaded peer answering within busy probe window must stay reachable");
        assert_eq!(ran["machine"], json!("mini"));
        assert!(!coding.peers.presence.is_down("srv-mini"));

        let listed = coding.fleet.list(&coding).await;
        let mini_summary = listed
            .iter()
            .find(|m| m.label == "mini")
            .expect("mini in fleet.list");
        assert_eq!(mini_summary.online, Some(true));
        assert_eq!(mini_summary.state, MachineState::Online);
        assert_eq!(mini_summary.link_stage, Some(PeerLinkStage::DegradedSlow));
        assert!(
            mini_summary
                .status_detail
                .as_deref()
                .unwrap_or("")
                .contains("answered slowly"),
            "{mini_summary:?}"
        );

        // 2. A genuinely closed TCP port still fails fast with `ConnectFailed` and
        //    reports the specific TCP connect segment in both `fleet.list` and `exec.run`.
        let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_url = format!("http://{}", closed_listener.local_addr().unwrap());
        drop(closed_listener);
        let three_min_ago = now_ms().saturating_sub(180_000);
        coding
            .peers
            .store_for_test(peer("srv-mini", "mini", &closed_url, Some(three_min_ago)))
            .await;

        let started = std::time::Instant::now();
        let err = run_as(&coding, "mini", "uptime", 5)
            .await
            .expect_err("closed TCP port must fail with machine_unreachable");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "closed port must fail fast, took {:?}",
            started.elapsed()
        );
        assert_eq!(err["error"], json!("machine_unreachable"), "{err}");
        assert!(
            err["message"]
                .as_str()
                .unwrap_or("")
                .contains("TCP connect failed"),
            "expected specific connect failure segment in message: {err}"
        );

        let listed = coding.fleet.list(&coding).await;
        let mini_offline = listed
            .iter()
            .find(|m| m.label == "mini")
            .expect("mini in fleet.list");
        assert_eq!(mini_offline.online, Some(false));
        assert_eq!(mini_offline.state, MachineState::Offline);
        assert_eq!(mini_offline.link_stage, Some(PeerLinkStage::ConnectFailed));
    }
}
