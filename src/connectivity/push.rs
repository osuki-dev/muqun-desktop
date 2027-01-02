//! Push notification payloads and the device records that receive them.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::approvals;
use crate::platform::i18n::{self, Locale};
use crate::platform::manage::truncate;
use crate::{AppState, DeviceRecord};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PushTokenRecord {
    pub(crate) token: String,
    /// Only a currently paired App may receive pushes. Legacy unowned records
    /// remain readable but must be authenticated and registered again to send.
    #[serde(default)]
    pub(crate) device_id: Option<String>,
    /// Distinguishes re-registration even after unregistering in the same ms.
    #[serde(default)]
    pub(crate) registration_id: Option<String>,
    pub(crate) platform: String,
    pub(crate) device_name: Option<String>,
    /// The language this device asked to be notified in, as the exact code the
    /// app persists (`en`, `zh-TW`, `zh-CN`, `ru` and so on; see `i18n.rs`).
    ///
    /// A push is built in a watcher spawned at startup, where there is no
    /// request and therefore no header to read, so the language has to have
    /// been remembered from the last one there was. It is optional and
    /// `#[serde(default)]` because a `push-tokens.json` written before this
    /// field existed -- and a client too old to send it -- must keep working;
    /// both simply get English.
    #[serde(default)]
    pub(crate) locale: Option<String>,
    /// Whether this device asked for reply previews in completion notifications.
    /// Strictly opt-in: absent on registrations from older clients, which never
    /// receive agent reply text through Expo/FCM/APNs until they register with
    /// `rich_pushes: true` (the App's Reply previews setting).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) rich_pushes: Option<bool>,
    /// Optional Expo project/experience identifier (e.g. `@owner/slug` or EAS
    /// project identifier), either supplied on registration or learned from
    /// Expo's `PUSH_TOO_MANY_EXPERIENCE_IDS` response `details` map so tokens
    /// from separate Expo apps are dispatched in isolated per-project requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) experience_id: Option<String>,
    pub(crate) updated_unix_ms: u128,
}

pub(crate) fn normalize_experience_id(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty()
        || trimmed.len() > 256
        || trimmed.chars().any(char::is_control)
        || trimmed.contains("PushToken[")
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn same_registration(current: &PushTokenRecord, candidate: &PushTokenRecord) -> bool {
    current.token == candidate.token
        && current.device_id == candidate.device_id
        && current.registration_id == candidate.registration_id
        && current.platform == candidate.platform
        && current.device_name == candidate.device_name
        && current.locale == candidate.locale
        && current.rich_pushes == candidate.rich_pushes
        && current.updated_unix_ms == candidate.updated_unix_ms
}

fn has_paired_owner(record: &PushTokenRecord, devices: &[DeviceRecord]) -> bool {
    record.device_id.as_deref().is_some_and(|id| {
        devices
            .iter()
            .any(|device| device.id == id && device.kind.is_app())
    })
}

/// All push readers take devices before tokens; poisoning either fails closed.
pub(crate) fn registered_recipients(state: &AppState) -> anyhow::Result<Vec<PushTokenRecord>> {
    let devices = state
        .devices
        .lock()
        .map_err(|_| anyhow::anyhow!("device lock failed"))?;
    let tokens = state
        .push_tokens
        .lock()
        .map_err(|_| anyhow::anyhow!("push token lock failed"))?;
    Ok(tokens
        .iter()
        .filter(|record| has_paired_owner(record, &devices))
        .cloned()
        .collect())
}

/// Admission is repeated immediately before every Expo batch, not just when a
/// watcher snapshots recipients. Revoke/replacement and registration changes
/// are serialized by devices -> tokens. Locks never cross the network await.
/// Once admitted, an in-flight batch cannot be recalled by a later revocation.
fn admit_batch(
    state: &AppState,
    candidates: &[PushTokenRecord],
) -> anyhow::Result<Vec<PushTokenRecord>> {
    let devices = state
        .devices
        .lock()
        .map_err(|_| anyhow::anyhow!("device lock failed"))?;
    let tokens = state
        .push_tokens
        .lock()
        .map_err(|_| anyhow::anyhow!("push token lock failed"))?;
    Ok(candidates
        .iter()
        .filter(|record| {
            has_paired_owner(record, &devices)
                && tokens
                    .iter()
                    .any(|current| same_registration(current, record))
        })
        .cloned()
        .collect())
}

fn group_candidates_by_experience(
    candidates: &[PushTokenRecord],
) -> Vec<(Option<String>, Vec<PushTokenRecord>)> {
    let mut groups: Vec<(Option<String>, Vec<PushTokenRecord>)> = Vec::new();
    for record in candidates {
        let key = normalize_experience_id(record.experience_id.as_deref());
        if let Some((_, bucket)) = groups.iter_mut().find(|(k, _)| *k == key) {
            bucket.push(record.clone());
        } else {
            groups.push((key, vec![record.clone()]));
        }
    }
    groups
}

fn remember_experience_ids_with(
    state: &AppState,
    by_experience: &std::collections::BTreeMap<String, Vec<String>>,
    persist: fn(&[PushTokenRecord]) -> anyhow::Result<()>,
) {
    let mut token_to_exp = std::collections::HashMap::new();
    for (exp_id, list) in by_experience {
        if let Some(clean_exp) = normalize_experience_id(Some(exp_id)) {
            for token in list {
                token_to_exp.insert(token.as_str(), clean_exp.clone());
            }
        }
    }
    if token_to_exp.is_empty() {
        return;
    }
    let snapshot = {
        let Ok(mut tokens) = state.push_tokens.lock() else {
            return;
        };
        let mut changed = false;
        for record in tokens.iter_mut() {
            if let Some(exp_id) = token_to_exp.get(record.token.as_str()) {
                if record.experience_id.as_deref() != Some(exp_id.as_str()) {
                    record.experience_id = Some(exp_id.clone());
                    changed = true;
                }
            }
        }
        changed.then(|| tokens.clone())
    };
    if let Some(snapshot) = snapshot {
        if let Err(err) = persist(&snapshot) {
            tracing::warn!("failed to persist learned Expo project mapping: {err:#}");
        }
    }
}

fn prune_unregistered_tokens_with(
    state: &AppState,
    dead: &[PushTokenRecord],
    persist: fn(&[PushTokenRecord]) -> anyhow::Result<()>,
) {
    if dead.is_empty() {
        return;
    }
    let pruned = {
        let Ok(_devices) = state.devices.lock() else {
            return;
        };
        let Ok(mut tokens) = state.push_tokens.lock() else {
            return;
        };
        let before = tokens.len();
        tokens.retain(|current| !dead.iter().any(|item| same_registration(current, item)));
        let removed = before.saturating_sub(tokens.len());
        (removed > 0).then(|| (removed, tokens.clone()))
    };
    if let Some((removed, snapshot)) = pruned {
        tracing::info!(
            error_code = "DeviceNotRegistered",
            removed,
            "pruned unregistered Expo push registration"
        );
        if let Err(err) = persist(&snapshot) {
            tracing::warn!("failed to persist pruned push tokens: {err:#}");
        }
    }
}

fn scrub_and_inspect_tickets(
    sent: &[PushTokenRecord],
    result: &Value,
    dead_out: &mut Vec<PushTokenRecord>,
) -> Vec<Value> {
    let Some(items) = result.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut sanitized = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let mut clean = item.clone();
        if let Some(obj) = clean.as_object_mut() {
            if let Some(msg) = obj.get("message").and_then(Value::as_str) {
                let redacted = crate::platform::http::redact_push_tokens(msg);
                obj.insert("message".into(), Value::String(redacted));
            }
        }
        if item.get("status").and_then(Value::as_str) == Some("error") {
            let code = item
                .pointer("/details/error")
                .and_then(Value::as_str)
                .and_then(crate::platform::http::sanitize_expo_error_code)
                .unwrap_or_else(|| "UNKNOWN".into());
            let platform = sent
                .get(idx)
                .map(|r| r.platform.as_str())
                .unwrap_or("unknown");
            tracing::warn!(
                error_code = %code,
                platform,
                "Expo push ticket returned error"
            );
            if code == "DeviceNotRegistered" {
                if let Some(record) = sent.get(idx) {
                    dead_out.push(record.clone());
                }
            }
        }
        sanitized.push(clean);
    }
    sanitized
}

/// Partition an `admitted` batch using Expo's `PUSH_TOO_MANY_EXPERIENCE_IDS`
/// `details` map while preserving each record's original index in `admitted`.
fn partition_batch_by_experience_details(
    admitted: &[PushTokenRecord],
    by_experience: &std::collections::BTreeMap<String, Vec<String>>,
) -> Vec<Vec<(usize, PushTokenRecord)>> {
    let mut assigned = vec![false; admitted.len()];
    let mut buckets = Vec::new();
    for (exp_id, tokens_in_exp) in by_experience {
        let clean_exp = normalize_experience_id(Some(exp_id));
        let mut bucket = Vec::new();
        for (idx, record) in admitted.iter().enumerate() {
            if !assigned[idx] && tokens_in_exp.iter().any(|t| t == &record.token) {
                assigned[idx] = true;
                let mut updated = record.clone();
                if clean_exp.is_some() {
                    updated.experience_id = clean_exp.clone();
                }
                bucket.push((idx, updated));
            }
        }
        if !bucket.is_empty() {
            buckets.push(bucket);
        }
    }
    let remainder: Vec<(usize, PushTokenRecord)> = admitted
        .iter()
        .enumerate()
        .filter(|(idx, _)| !assigned[*idx])
        .map(|(idx, r)| (idx, r.clone()))
        .collect();
    // Only send an unassigned remainder if `details` actually split off at
    // least one token; never re-send the identical full batch.
    if !remainder.is_empty() && remainder.len() < admitted.len() {
        buckets.push(remainder);
    }
    buckets
}

pub(crate) async fn send_registered_push_notifications(
    state: &AppState,
    candidates: &[PushTokenRecord],
    title: String,
    body: String,
    data: serde_json::Map<String, Value>,
) -> anyhow::Result<Value> {
    send_batches_by_project(
        state,
        candidates,
        crate::write_push_tokens,
        move |admitted| {
            let title = title.clone();
            let body = body.clone();
            let data = data.clone();
            async move { crate::send_expo_push_notifications(&admitted, title, body, data).await }
        },
    )
    .await
}

async fn send_batches_by_project<F, Fut>(
    state: &AppState,
    candidates: &[PushTokenRecord],
    persist_tokens: fn(&[PushTokenRecord]) -> anyhow::Result<()>,
    mut send: F,
) -> anyhow::Result<Value>
where
    F: FnMut(Vec<PushTokenRecord>) -> Fut,
    Fut: std::future::Future<Output = Result<Value, crate::platform::http::ExpoPushError>>,
{
    use crate::platform::http::ExpoPushError;

    let mut all_tickets = Vec::new();
    let mut dead_tokens = Vec::new();
    let mut batch_errors: Vec<ExpoPushError> = Vec::new();
    let mut delivered_batches = 0usize;

    for (_experience, group) in group_candidates_by_experience(candidates) {
        // Expo accepts at most 100 messages per request.
        for chunk in group.chunks(100) {
            let admitted = admit_batch(state, chunk)?;
            if admitted.is_empty() {
                continue;
            }
            match send(admitted.clone()).await {
                Ok(result) => {
                    delivered_batches += 1;
                    let tickets = scrub_and_inspect_tickets(&admitted, &result, &mut dead_tokens);
                    all_tickets.extend(tickets);
                }
                Err(ExpoPushError::TooManyExperienceIds {
                    status,
                    by_experience,
                }) => {
                    tracing::warn!(
                        error_code = "PUSH_TOO_MANY_EXPERIENCE_IDS",
                        projects = by_experience.len(),
                        "Expo push batch spanned multiple projects; splitting by project and retrying once"
                    );
                    remember_experience_ids_with(state, &by_experience, persist_tokens);
                    let split_buckets =
                        partition_batch_by_experience_details(&admitted, &by_experience);
                    if split_buckets.len() <= 1
                        && split_buckets
                            .first()
                            .is_none_or(|b| b.len() == admitted.len())
                    {
                        batch_errors.push(ExpoPushError::TooManyExperienceIds {
                            status,
                            by_experience,
                        });
                        continue;
                    }
                    let mut aligned_slots: Vec<Option<Value>> = vec![None; admitted.len()];
                    let mut any_split_delivered = false;
                    for bucket in split_buckets {
                        let sub_candidates: Vec<PushTokenRecord> =
                            bucket.iter().map(|(_, r)| r.clone()).collect();
                        let re_admitted = admit_batch(state, &sub_candidates)?;
                        if re_admitted.is_empty() {
                            continue;
                        }
                        let active_indices: Vec<usize> = bucket
                            .iter()
                            .filter(|(_, r)| re_admitted.iter().any(|a| same_registration(a, r)))
                            .map(|(idx, _)| *idx)
                            .collect();
                        match send(re_admitted.clone()).await {
                            Ok(sub_result) => {
                                delivered_batches += 1;
                                any_split_delivered = true;
                                let sub_tickets = scrub_and_inspect_tickets(
                                    &re_admitted,
                                    &sub_result,
                                    &mut dead_tokens,
                                );
                                for (pos, ticket) in sub_tickets.into_iter().enumerate() {
                                    if let Some(&orig_idx) = active_indices.get(pos) {
                                        if let Some(slot) = aligned_slots.get_mut(orig_idx) {
                                            *slot = Some(ticket);
                                        }
                                    } else {
                                        all_tickets.push(ticket);
                                    }
                                }
                            }
                            Err(sub_err) => {
                                batch_errors.push(sub_err);
                            }
                        }
                    }
                    if any_split_delivered {
                        all_tickets.extend(aligned_slots.into_iter().flatten());
                    }
                }
                Err(err) => {
                    batch_errors.push(err);
                }
            }
        }
    }

    prune_unregistered_tokens_with(state, &dead_tokens, persist_tokens);

    if delivered_batches == 0 {
        if let Some(first_err) = batch_errors.into_iter().next() {
            return Err(anyhow::Error::new(first_err));
        }
    } else {
        for err in batch_errors {
            tracing::warn!("Expo push project group failed: {err}");
        }
    }

    Ok(json!({ "data": all_tickets }))
}

#[cfg(test)]
async fn send_batches<F, Fut>(
    state: &AppState,
    candidates: &[PushTokenRecord],
    mut send: F,
) -> anyhow::Result<Value>
where
    F: FnMut(Vec<PushTokenRecord>) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Value>>,
{
    send_batches_by_project(
        state,
        candidates,
        |_| Ok(()),
        move |admitted| {
            let fut = send(admitted);
            async move {
                fut.await
                    .map_err(|err| crate::platform::http::ExpoPushError::Transport(err.to_string()))
            }
        },
    )
    .await
}

impl PushTokenRecord {
    /// The language to write this device's pushes in. Anything unrecognized,
    /// including nothing at all, is English.
    pub(crate) fn locale(&self) -> Locale {
        self.locale
            .as_deref()
            .and_then(Locale::from_code)
            .unwrap_or_default()
    }

    /// Whether completion notifications sent to this device include the
    /// assistant's cleaned outcome summary instead of a generic status line.
    /// Reply previews are strictly opt-in per registered device.
    pub(crate) fn allows_completion_summary(&self) -> bool {
        self.rich_pushes == Some(true)
    }
}

/// A push after it has been put into words: exactly what one Expo message
/// carries.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AgentPushNotification {
    pub(crate) title: String,
    pub(crate) body: String,
    pub(crate) data: serde_json::Map<String, Value>,
}

/// What happened, before a registered device chooses its language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AgentNotice {
    ApprovalPending,
    AgentBlocked,
    AgentCompleted,
}

/// A push *before* it has been put into words.
///
/// The watchers that raise these are spawned at startup and run for the life of
/// the process; there is no request in scope and therefore no header to read a
/// language off. Choosing the words there would mean choosing one language for
/// every phone. So the ingredients travel instead, and [`AgentPushNotice::render`]
/// is called once per distinct locale among the registered devices -- each phone
/// is notified in the language it registered with.
///
/// Everything held here is either locale-free or a name a person chose: the ids
/// and urls in `data`, the server label the user typed, the agent's own name,
/// and the answers as [`approvals::PushChoice`], which is an index and a
/// decision and nothing the agent wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentPushNotice {
    pub(crate) notice: AgentNotice,
    /// The label the user gave this server. Never translated -- it is theirs.
    pub(crate) server_label: String,
    /// The agent's own name. `None` renders as the reader's word for an agent.
    pub(crate) agent_name: Option<String>,
    /// The agent session's title, already cleaned by [`push_session_title`];
    /// `None` when the session has no real title. When set it is the push's
    /// title, so the owner sees which conversation it is about.
    pub(crate) session_title: Option<String>,
    pub(crate) data: serde_json::Map<String, Value>,
    /// Only an approval has these, and only ever as indices and decisions.
    pub(crate) choices: Vec<approvals::PushChoice>,
    /// The agent's own words, present only when the owner of the machine turned
    /// `rich_agent_pushes` on. The single exception to the rule above, and the
    /// reason the flag exists rather than the behaviour.
    pub(crate) detail: Option<PushDetail>,
    /// Cleaned plain-text summary of a completed turn's final outcome.
    pub(crate) completion_summary: Option<String>,
}

/// What an approval or question push says when the operator has opted into it: the question
/// the agent asked, and the answers it is offering, both verbatim and both cut
/// short.
///
/// Verbatim because a paraphrase of "Run `rm -rf build/`?" is not something to
/// approve from a lock screen, and cut short because a notification is a
/// glance: past a line or two the reader is opening the app anyway, which is
/// the outcome this is trying to make unnecessary rather than the one it is
/// trying to produce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PushDetail {
    pub(crate) question: String,
    pub(crate) option_labels: Vec<String>,
}

/// A glance's worth of the agent's question.
pub(crate) const MAX_PUSH_QUESTION_CHARS: usize = 120;

impl PushDetail {
    /// A question with no answers to offer, such as a form's title; `None`
    /// when there is no question to quote.
    pub(crate) fn from_question(question: &str) -> Option<Self> {
        let question = question.trim();
        (!question.is_empty()).then(|| Self {
            question: truncate(question, MAX_PUSH_QUESTION_CHARS),
            option_labels: Vec::new(),
        })
    }
}

/// Visible characters of a session title a push shows.
const MAX_PUSH_TITLE_CHARS: usize = 40;

/// A session's title as a push title, or `None` when it has no real one: empty,
/// the session id, the agent's own name, a stock "new session" label or a path.
/// Whitespace runs become one space, control characters are dropped, and the
/// result is cut at [`MAX_PUSH_TITLE_CHARS`] grapheme clusters with "…".
pub(crate) fn push_session_title(raw: &str, asid: &str, agent_id: &str) -> Option<String> {
    use unicode_segmentation::UnicodeSegmentation;
    let mut clean = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !clean.is_empty() && !clean.ends_with(' ') {
                clean.push(' ');
            }
        } else if !ch.is_control() {
            clean.push(ch);
        }
    }
    let clean = clean.trim_end();
    let lower = clean.to_lowercase();
    let is_id = clean == asid
        || (clean.len() > 4
            && clean.starts_with("ses_")
            && clean[4..].chars().all(|c| c.is_ascii_alphanumeric()));
    let is_path = clean.starts_with(['/', '~', '\\'])
        || clean
            .get(1..3)
            .is_some_and(|rest| rest == ":\\" || rest == ":/");
    let is_stock = matches!(
        lower.as_str(),
        "new session"
            | "new chat"
            | "new conversation"
            | "untitled"
            | "untitled session"
            | "session"
    ) || crate::agents::runtime::agent_display_name(agent_id)
        .is_some_and(|name| name.to_lowercase() == lower);
    if clean.is_empty() || is_id || is_path || is_stock {
        return None;
    }
    let mut graphemes = clean.graphemes(true);
    let mut title: String = graphemes.by_ref().take(MAX_PUSH_TITLE_CHARS).collect();
    if graphemes.next().is_some() {
        title.push('…');
    }
    Some(title)
}

impl AgentPushNotice {
    #[cfg(test)]
    pub(crate) fn render(&self, locale: Locale) -> AgentPushNotification {
        self.render_for(locale, true)
    }

    pub(crate) fn render_for(
        &self,
        locale: Locale,
        include_completion_summary: bool,
    ) -> AgentPushNotification {
        let (heading, body) = match self.notice {
            AgentNotice::ApprovalPending => {
                ("Approval needed", "{name} is waiting for your approval.")
            }
            AgentNotice::AgentBlocked => ("Agent blocked", "{name} needs your input."),
            AgentNotice::AgentCompleted => ("Agent done", "{name} finished running."),
        };
        // Title carries which server so a multi-server user knows where to
        // look; body carries which agent and what happened. Only the server
        // label (which the user set) and the agent name -- never terminal
        // output or prompts.
        let heading = i18n::t(locale, heading);
        let title = if let Some(session_title) = &self.session_title {
            session_title.clone()
        } else if self.server_label.is_empty() {
            heading.to_owned()
        } else {
            format!("{heading} · {}", truncate(&self.server_label, 32))
        };
        let agent = match &self.agent_name {
            Some(name) => name.clone(),
            None => i18n::t(locale, "Agent").to_owned(),
        };
        let mut data = self.data.clone();
        if !self.choices.is_empty() {
            data.insert(
                "options".into(),
                json!(approvals::push_options(&self.choices, locale)),
            );
        }
        // The agent's own words are not translated and never will be: they are
        // a quotation. When they are here at all, they are also the body -- the
        // question is the whole reason the owner turned this on, and "{name}
        // needs your input." above it would be a line saying nothing.
        let body = if let Some(detail) = &self.detail {
            data.insert("question".into(), json!(detail.question));
            if !detail.option_labels.is_empty() {
                data.insert("option_labels".into(), json!(detail.option_labels));
            }
            detail.question.clone()
        } else if self.notice == AgentNotice::AgentCompleted && include_completion_summary {
            if let Some(summary) = self
                .completion_summary
                .as_deref()
                .filter(|text| !text.trim().is_empty())
            {
                summary.to_owned()
            } else {
                i18n::t_slots(locale, body, &[("name", &agent)])
            }
        } else {
            i18n::t_slots(locale, body, &[("name", &agent)])
        };
        AgentPushNotification { title, body, data }
    }
}

/// Grapheme budget for expanded completion notifications across iOS, Android,
/// in-app banners, and desktop system notifications.
pub const MAX_PUSH_COMPLETION_CHARS: usize = 200;
const MAX_COMPLETION_LEAD_CHARS: usize = 96;
const MAX_COMPLETION_LINE_CHARS: usize = 68;
const MAX_COMPLETION_LINES: usize = 4;
const MIN_REMAINING_LINE_CHARS: usize = 16;

/// Extract a compact, plain-text outcome summary from the newest turn in `items`.
pub fn summarize_completion_turn(items: &[crate::agents::TimelineItem]) -> Option<String> {
    use crate::agents::{AgentPart, TimelineRole};

    let start = items
        .iter()
        .rposition(|item| item.role == TimelineRole::User)
        .map_or(0, |idx| idx + 1);
    let turn = items.get(start..)?;

    if let Some(last_idx) = turn.iter().rposition(|item| {
        item.role == TimelineRole::Assistant
            && matches!(&item.part, AgentPart::Text { text } if !text.trim().is_empty())
    }) {
        let message_id = &turn[last_idx].message_id;
        let mut segments = Vec::new();
        for item in turn {
            if item.role == TimelineRole::Assistant && &item.message_id == message_id {
                if let AgentPart::Text { text } = &item.part {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        segments.push(trimmed);
                    }
                }
            }
        }
        let joined = segments.join("\n");
        if let Some(summary) = summarize_completion_text(&joined) {
            return Some(summary);
        }
    }

    for item in turn.iter().rev() {
        if let AgentPart::Tool(call) = &item.part {
            if crate::mcp::lineage::tool_call_names(call, "tasks.complete") {
                let (_, args) = crate::mcp::lineage::unwrap_mcp_tool_call(call);
                if let Some(summary) = args.get("summary").and_then(Value::as_str) {
                    if let Some(cleaned) = summarize_completion_text(summary) {
                        return Some(cleaned);
                    }
                }
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
struct SummaryLine {
    text: String,
    is_bullet: bool,
}

/// Convert Markdown assistant output into a concise, notification-ready summary
/// with the primary outcome first and up to three bullet points below it.
pub fn summarize_completion_text(raw: &str) -> Option<String> {
    let mut outside_code = Vec::new();
    let mut inside_code = Vec::new();
    let mut fence: Option<&str> = None;

    for raw_line in raw.lines() {
        let trimmed = raw_line.trim();
        if let Some(active) = fence {
            if trimmed.starts_with(active) {
                fence = None;
            } else if !trimmed.is_empty() {
                inside_code.push(raw_line);
            }
            continue;
        }
        if trimmed.starts_with("```") {
            fence = Some("```");
            continue;
        }
        if trimmed.starts_with("~~~") {
            fence = Some("~~~");
            continue;
        }
        outside_code.push(raw_line);
    }

    let source = if outside_code.iter().any(|line| !line.trim().is_empty()) {
        &outside_code
    } else {
        &inside_code
    };

    let mut parsed = Vec::new();
    let mut in_xml_tag_block = false;
    for line in source {
        let mut s = line.trim();
        if s.is_empty() {
            continue;
        }
        if s.starts_with("<muqun-") {
            if !s.contains("</muqun-") {
                in_xml_tag_block = true;
            }
            continue;
        }
        if in_xml_tag_block {
            if s.contains("</muqun-") {
                in_xml_tag_block = false;
            }
            continue;
        }
        if (s.starts_with("<!--") && s.ends_with("-->")) || is_horizontal_rule_or_table_sep(s) {
            continue;
        }

        while let Some(rest) = s.strip_prefix('>') {
            s = rest.trim_start();
        }
        for alert in [
            "[!NOTE]",
            "[!TIP]",
            "[!IMPORTANT]",
            "[!WARNING]",
            "[!CAUTION]",
        ] {
            if let Some(rest) = s.strip_prefix(alert) {
                s = rest.trim_start();
            }
        }

        let (s, is_heading) = strip_markdown_heading(s);
        if is_heading {
            continue;
        }
        let (s, is_bullet) = strip_list_marker(s);
        let cleaned = clean_inline_markdown(s);
        if !cleaned.is_empty() {
            parsed.push(SummaryLine {
                text: cleaned,
                is_bullet,
            });
        }
    }

    if parsed.is_empty() {
        return None;
    }
    if parsed.len() == 1 {
        let line = &parsed[0];
        let text = if line.is_bullet {
            format!("• {}", line.text)
        } else {
            line.text.clone()
        };
        return Some(truncate_graphemes(&text, MAX_PUSH_COMPLETION_CHARS));
    }

    let mut out = String::new();
    let mut used = 0usize;
    for (idx, line) in parsed.iter().take(MAX_COMPLETION_LINES).enumerate() {
        let remaining = MAX_PUSH_COMPLETION_CHARS.saturating_sub(used);
        if idx > 0 && remaining < MIN_REMAINING_LINE_CHARS + 1 {
            break;
        }
        let sep = usize::from(idx > 0);
        let line_cap = if idx == 0 && !line.is_bullet {
            MAX_COMPLETION_LEAD_CHARS
        } else {
            MAX_COMPLETION_LINE_CHARS
        };
        let budget = line_cap.min(remaining.saturating_sub(sep));
        if budget == 0 {
            break;
        }
        let candidate = if line.is_bullet {
            format!("• {}", line.text)
        } else {
            line.text.clone()
        };
        let fitted = truncate_graphemes(&candidate, budget);
        if idx > 0 {
            out.push('\n');
            used += 1;
        }
        used += grapheme_count(&fitted);
        out.push_str(&fitted);
    }

    (!out.is_empty()).then_some(out)
}

fn is_horizontal_rule_or_table_sep(s: &str) -> bool {
    let compact: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.len() >= 3
        && (compact.chars().all(|c| c == '-')
            || compact.chars().all(|c| c == '*')
            || compact.chars().all(|c| c == '_'))
    {
        return true;
    }
    compact.starts_with('|')
        && compact.ends_with('|')
        && compact.chars().all(|c| matches!(c, '|' | '-' | ':'))
}

fn strip_markdown_heading(s: &str) -> (&str, bool) {
    let hashes = s.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        if let Some(rest) = s.get(hashes..) {
            if rest.starts_with(char::is_whitespace) {
                return (rest.trim_start(), true);
            }
        }
    }
    (s, false)
}

fn strip_list_marker(s: &str) -> (&str, bool) {
    for prefix in ["- [x] ", "- [X] ", "- [ ] ", "* [x] ", "* [ ] "] {
        if let Some(rest) = s.strip_prefix(prefix) {
            return (rest.trim_start(), true);
        }
    }
    for marker in ["- ", "* ", "+ ", "• "] {
        if let Some(rest) = s.strip_prefix(marker) {
            return (rest.trim_start(), true);
        }
    }
    let digits = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if (1..=3).contains(&digits) {
        if let Some(rest) = s.get(digits..) {
            for sep in [". ", ") "] {
                if let Some(after) = rest.strip_prefix(sep) {
                    return (after.trim_start(), true);
                }
            }
        }
    }
    (s, false)
}

fn clean_inline_markdown(input: &str) -> String {
    let unlinked = strip_markdown_links(input);
    let mut plain = String::with_capacity(unlinked.len());
    let chars: Vec<char> = unlinked.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '`' {
            i += 1;
            continue;
        }
        if (ch == '*' || ch == '_' || ch == '~') && i + 1 < chars.len() && chars[i + 1] == ch {
            i += 2;
            continue;
        }
        if ch.is_whitespace() {
            if !plain.is_empty() && !plain.ends_with(' ') {
                plain.push(' ');
            }
        } else if !ch.is_control() {
            plain.push(ch);
        }
        i += 1;
    }
    compact_noisy_tokens(plain.trim())
}

fn strip_markdown_links(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let is_image = bytes[i] == b'!' && i + 1 < bytes.len() && bytes[i + 1] == b'[';
        if is_image || bytes[i] == b'[' {
            let open = if is_image { i + 1 } else { i };
            if let Some(close_rel) = input[open + 1..].find(']') {
                let close = open + 1 + close_rel;
                if bytes.get(close + 1) == Some(&b'(') {
                    if let Some(end_rel) = input[close + 2..].find(')') {
                        let end = close + 2 + end_rel;
                        let label = input[open + 1..close].trim();
                        if !label.is_empty() {
                            out.push_str(label);
                        }
                        i = end + 1;
                        continue;
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn compact_noisy_tokens(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < chars.len() {
        if let Some((short, consumed)) = match_inline_uuid(&chars, i) {
            out.push_str(&short);
            i += consumed;
            continue;
        }
        if let Some((short, consumed)) = match_inline_hex_hash(&chars, i) {
            out.push_str(&short);
            i += consumed;
            continue;
        }
        if let Some((short, consumed)) = match_inline_path(&chars, i) {
            out.push_str(&short);
            i += consumed;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out.trim().to_owned()
}

fn uuid_boundary(ch: char) -> bool {
    !(ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

fn match_inline_uuid(chars: &[char], i: usize) -> Option<(String, usize)> {
    if i + 36 > chars.len() {
        return None;
    }
    if i > 0 && !uuid_boundary(chars[i - 1]) {
        return None;
    }
    if i + 36 < chars.len() && !uuid_boundary(chars[i + 36]) {
        return None;
    }
    for (offset, ch) in chars[i..i + 36].iter().enumerate() {
        if matches!(offset, 8 | 13 | 18 | 23) {
            if *ch != '-' {
                return None;
            }
        } else if !ch.is_ascii_hexdigit() {
            return None;
        }
    }
    let short = format!("{}…", chars[i..i + 8].iter().collect::<String>());
    Some((short, 36))
}

fn match_inline_hex_hash(chars: &[char], i: usize) -> Option<(String, usize)> {
    if !chars[i].is_ascii_hexdigit() {
        return None;
    }
    if i > 0 {
        let prev = chars[i - 1];
        if prev.is_ascii_alphanumeric() || prev == '_' || prev == '-' {
            return None;
        }
    }
    let mut j = i;
    while j < chars.len() && chars[j].is_ascii_hexdigit() {
        j += 1;
    }
    let len = j - i;
    if !(32..=64).contains(&len) {
        return None;
    }
    if j < chars.len() {
        let next = chars[j];
        if next.is_ascii_alphanumeric() || next == '_' || next == '-' {
            return None;
        }
    }
    let short = format!("{}…", chars[i..i + 8].iter().collect::<String>());
    Some((short, len))
}

fn path_char(ch: char) -> bool {
    ch.is_ascii_graphic()
        && !matches!(
            ch,
            '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '<' | '>' | '\\' | '`'
        )
}

fn match_inline_path(chars: &[char], i: usize) -> Option<(String, usize)> {
    let file_prefix: String = chars[i..(i + 7).min(chars.len())].iter().collect();
    let starts_file = file_prefix.eq_ignore_ascii_case("file://");
    let starts_tilde = chars[i] == '~' && chars.get(i + 1) == Some(&'/');
    let starts_slash = chars[i] == '/';
    if !(starts_file || starts_tilde || starts_slash) {
        return None;
    }
    if starts_slash && !starts_file && i > 0 {
        let prev = chars[i - 1];
        if prev.is_ascii_alphanumeric() || matches!(prev, ':' | '/' | '\\' | '.' | '_' | '-') {
            return None;
        }
    }
    let mut j = i;
    while j < chars.len() && path_char(chars[j]) {
        j += 1;
    }
    let mut end = j;
    while end > i && matches!(chars[end - 1], '.' | ',' | ';' | ':' | '!' | '?') {
        end -= 1;
    }
    let raw: String = chars[i..end].iter().collect();
    let path = raw.strip_prefix("file://").unwrap_or(&raw);
    if !(path.starts_with('/') || path.starts_with("~/")) || path.chars().count() <= 28 {
        return None;
    }
    let clean = path.split('#').next().unwrap_or(path);
    let segments: Vec<&str> = clean.split('/').filter(|seg| !seg.is_empty()).collect();
    if segments.len() < 3 {
        return None;
    }
    let tail = &segments[segments.len() - 2..];
    Some((format!("…/{}/{}", tail[0], tail[1]), end - i))
}

fn grapheme_count(s: &str) -> usize {
    use unicode_segmentation::UnicodeSegmentation;
    s.graphemes(true).count()
}

fn truncate_graphemes(s: &str, max: usize) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    if max == 0 {
        return String::new();
    }
    let mut graphemes = s.graphemes(true);
    let mut out: String = graphemes.by_ref().take(max).collect();
    if graphemes.next().is_some() {
        let mut trimmed = s.graphemes(true);
        out = trimmed.by_ref().take(max.saturating_sub(1)).collect();
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;

    /// What a native agent push titles itself with: the session's title when
    /// it is a real one, cleaned and cut by characters; today's heading when
    /// not.
    #[test]
    fn a_push_is_titled_with_the_session_when_it_has_a_real_title() {
        let long_cjk =
            "修复登录页面在深色模式下按钮对比度不足的问题并补充对应的测试用例以及文档说明并且同步更新所有相关的设计稿和发布说明";
        let long_cjk_cut = format!("{}…", long_cjk.chars().take(40).collect::<String>());
        let long_ascii = "a".repeat(60);
        let long_ascii_cut = format!("{}…", "a".repeat(40));
        let family = "👨‍👩‍👧‍👦".repeat(41);
        let family_cut = format!("{}…", "👨‍👩‍👧‍👦".repeat(40));
        let cases: [(&str, Option<&str>); 14] = [
            ("Fix the login bug", Some("Fix the login bug")),
            (
                "  Fix\n the\t\tlogin \r\n bug \u{7} ",
                Some("Fix the login bug"),
            ),
            (long_cjk, Some(long_cjk_cut.as_str())),
            (long_ascii.as_str(), Some(long_ascii_cut.as_str())),
            (family.as_str(), Some(family_cut.as_str())),
            ("", None),
            (" \n\t ", None),
            ("New session", None),
            ("codex", None),
            ("Codex", None),
            ("ses_abc123", None),
            ("ses_1", None),
            ("/home/someone/project", None),
            ("C:\\work\\project", None),
        ];
        for (raw, want) in cases {
            assert_eq!(
                push_session_title(raw, "ses_1", "codex").as_deref(),
                want,
                "{raw:?}"
            );
        }
        let notice = |session_title: Option<String>| AgentPushNotice {
            notice: AgentNotice::ApprovalPending,
            server_label: "home".into(),
            agent_name: Some("Codex".into()),
            session_title,
            data: Default::default(),
            choices: vec![],
            detail: None,
            completion_summary: None,
        };
        let titled = notice(Some("Fix the login bug".into())).render(Locale::En);
        assert_eq!(titled.title, "Fix the login bug");
        assert_eq!(titled.body, "Codex is waiting for your approval.");
        let plain = notice(None).render(Locale::En);
        assert_eq!(plain.title, "Approval needed · home");
        assert_eq!(plain.body, titled.body);
    }

    fn registration(token: &str, owner: Option<&str>) -> PushTokenRecord {
        PushTokenRecord {
            token: token.into(),
            device_id: owner.map(str::to_owned),
            registration_id: Some(uuid::Uuid::new_v4().to_string()),
            platform: "ios".into(),
            device_name: None,
            locale: Some("zh-TW".into()),
            rich_pushes: None,
            experience_id: None,
            updated_unix_ms: 1,
        }
    }

    #[test]
    fn recipients_require_current_app_membership_and_exact_registration() {
        let state = test_state(
            "admin",
            vec![
                test_device("app", "app-token"),
                test_peer_device("peer", "peer-token"),
            ],
        );
        let active = registration("ExpoPushToken[active]", Some("app"));
        let candidates = vec![
            active.clone(),
            registration("ExpoPushToken[revoked]", Some("gone")),
            registration("ExpoPushToken[legacy]", None),
            registration("ExpoPushToken[peer]", Some("peer")),
        ];
        *state.push_tokens.lock().unwrap() = candidates.clone();
        assert_eq!(registered_recipients(&state).unwrap(), vec![active.clone()]);
        assert_eq!(
            admit_batch(&state, &candidates).unwrap(),
            vec![active.clone()]
        );
        state.push_tokens.lock().unwrap()[0].registration_id = Some("new-generation".into());
        assert!(admit_batch(&state, &[active]).unwrap().is_empty());
        state.devices.lock().unwrap().clear();
        assert!(registered_recipients(&state).unwrap().is_empty());
    }

    #[test]
    fn install_replacement_and_capacity_eviction_cut_off_old_pushes() {
        for replace_install in [false, true] {
            let mut old = test_device("old", "old-token");
            old.install_id = Some("install".into());
            let state = test_state("admin", vec![old]);
            let record = registration("ExpoPushToken[old]", Some("old"));
            state.push_tokens.lock().unwrap().push(record.clone());
            let mut new = test_device("new", "new-token");
            new.paired_unix_ms = 2_000;
            new.install_id = replace_install.then(|| "install".into());
            authority::enroll_device(&mut state.devices.lock().unwrap(), new, 1).unwrap();
            assert!(admit_batch(&state, &[record]).unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn every_batch_rechecks_membership_without_holding_locks_over_send() {
        let state = test_state("admin", vec![test_device("app", "token")]);
        let candidates: Vec<_> = (0..101)
            .map(|n| registration(&format!("ExpoPushToken[{n}]"), Some("app")))
            .collect();
        *state.push_tokens.lock().unwrap() = candidates.clone();
        let mut calls = 0;
        let result = send_batches(&state, &candidates, |batch| {
            calls += 1;
            assert_eq!(batch.len(), 100);
            let mut devices = state.devices.try_lock().expect("no device lock over send");
            let _tokens = state
                .push_tokens
                .try_lock()
                .expect("no token lock over send");
            devices.clear();
            std::future::ready(Ok(json!({ "data": [{ "status": "ok" }] })))
        })
        .await
        .unwrap();
        assert_eq!(calls, 1, "second batch is suppressed after revoke");
        assert_eq!(result["data"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn next_batch_rechecks_registration_even_when_the_owner_is_still_paired() {
        let state = test_state("admin", vec![test_device("app", "token")]);
        let candidates: Vec<_> = (0..101)
            .map(|n| registration(&format!("ExpoPushToken[{n}]"), Some("app")))
            .collect();
        *state.push_tokens.lock().unwrap() = candidates.clone();
        let mut calls = 0;
        send_batches(&state, &candidates, |_| {
            calls += 1;
            state.push_tokens.lock().unwrap()[100].registration_id = Some("reregistered".into());
            std::future::ready(Ok(json!({ "data": [] })))
        })
        .await
        .unwrap();
        assert_eq!(calls, 1);
    }

    #[test]
    fn admission_fails_closed_if_either_lock_is_poisoned() {
        for poison_devices in [false, true] {
            let state = test_state("admin", vec![test_device("app", "token")]);
            let record = registration("ExpoPushToken[active]", Some("app"));
            state.push_tokens.lock().unwrap().push(record.clone());
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if poison_devices {
                    let _guard = state.devices.lock().unwrap();
                    panic!("poison devices");
                } else {
                    let _guard = state.push_tokens.lock().unwrap();
                    panic!("poison tokens");
                }
            }));
            assert!(registered_recipients(&state).is_err());
            assert!(admit_batch(&state, &[record]).is_err());
        }
    }

    #[tokio::test]
    async fn stale_and_legacy_records_never_reach_the_sender() {
        let state = test_state("admin", vec![]);
        let candidates = vec![
            registration("ExpoPushToken[old]", Some("old")),
            registration("ExpoPushToken[legacy]", None),
        ];
        *state.push_tokens.lock().unwrap() = candidates.clone();
        let result = send_batches(&state, &candidates, |_| async {
            anyhow::bail!("no Expo request may be made")
        })
        .await
        .unwrap();
        assert_eq!(result, json!({ "data": [] }));
        // Drive both public routes without any eligible recipient: no traffic.
        let response = crate::connectivity::routes::send_test_notification(
            State(test_state("admin", vec![test_device("app", "token")])),
            bearer_headers("token"),
            Json(crate::connectivity::routes::SendPushNotificationBody {
                title: None,
                body: None,
                data: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(response.0["device_count"], 0);
        crate::terminal::routes::deliver_agent_notification(
            &state,
            AgentPushNotice {
                notice: AgentNotice::AgentCompleted,
                server_label: "test".into(),
                agent_name: None,
                session_title: None,
                data: Default::default(),
                choices: vec![],
                detail: None,
                completion_summary: None,
            },
        )
        .await;
    }

    #[test]
    fn completion_summary_cleans_markdown_shortens_ids_and_respects_device_opt_out() {
        let raw = "### Summary\n\n\
            Preview OTA release is live (ID: `01a2b5ec-8254-7ea0-b013-bc144d4db1b9`):\n\
            - **Mobile update ready**: [agent-protocol.ts](file:///workspace/app/src/lib/agent-protocol.ts#L2482) enables `promptSteering` without restarting Gateway.\n\
            - Updated `/home/someone/very/deep/install/bin/muqun-gateway` binary (`3da6715f2549a8d3919798d617b44f521072ecfa`).\n\
            ```bash\n\
            cargo test --locked\n\
            ```";
        let summary = summarize_completion_text(raw).expect("non-empty summary");
        assert!(summary.starts_with("Preview OTA release is live (ID: 01a2b5ec…):"));
        assert!(summary.contains("• Mobile update ready: agent-protocol.ts"));
        assert!(summary.contains("…/bin/muqun-gateway"));
        assert!(summary.contains("3da6715f…"));
        assert!(!summary.contains("01a2b5ec-8254"));
        assert!(!summary.contains("```"));
        assert!(!summary.contains("file://"));
        assert!(grapheme_count(&summary) <= MAX_PUSH_COMPLETION_CHARS);

        let notice = AgentPushNotice {
            notice: AgentNotice::AgentCompleted,
            server_label: "box".into(),
            agent_name: Some("Antigravity".into()),
            session_title: Some("Gateway fixes".into()),
            data: Default::default(),
            choices: vec![],
            detail: None,
            completion_summary: Some(summary.clone()),
        };
        let rich = notice.render_for(Locale::En, true);
        assert_eq!(rich.title, "Gateway fixes");
        assert_eq!(rich.body, summary);

        let plain = notice.render_for(Locale::En, false);
        assert_eq!(plain.body, "Antigravity finished running.");
    }

    #[test]
    fn summarize_completion_turn_picks_latest_turn_final_message_not_earlier_chatter() {
        use crate::agents::{AgentPart, TimelineItem, TimelineRole};
        let item = |id: &str, msg: &str, role: TimelineRole, part: AgentPart| TimelineItem {
            id: id.into(),
            message_id: msg.into(),
            role,
            part,
            seq: 1,
            created_ms: None,
            updated_ms: 1,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        };
        let timeline = vec![
            item(
                "u1",
                "m1",
                TimelineRole::User,
                AgentPart::Text {
                    text: "Old question".into(),
                },
            ),
            item(
                "a1",
                "m2",
                TimelineRole::Assistant,
                AgentPart::Text {
                    text: "Old answer that must be ignored".into(),
                },
            ),
            item(
                "u2",
                "m3",
                TimelineRole::User,
                AgentPart::Text {
                    text: "Check the build".into(),
                },
            ),
            item(
                "a2",
                "m4",
                TimelineRole::Assistant,
                AgentPart::Text {
                    text: "Let me inspect the logs first.".into(),
                },
            ),
            item(
                "a3",
                "m5",
                TimelineRole::Assistant,
                AgentPart::Reasoning {
                    text: "Internal reasoning must never appear".into(),
                    duration_ms: None,
                },
            ),
            item(
                "a4",
                "m5",
                TimelineRole::Assistant,
                AgentPart::Text {
                    text: "**All 2,961 tests passed** and the binary is staged.".into(),
                },
            ),
        ];
        let summary = summarize_completion_turn(&timeline).expect("turn summary");
        assert_eq!(summary, "All 2,961 tests passed and the binary is staged.");
    }

    #[test]
    fn all_push_paths_use_authoritative_admission() {
        // Prevent a future route/watcher from reverting to the raw HTTP sender.
        assert!(!include_str!("routes.rs").contains("send_expo_push_notifications"));
        assert!(!include_str!("../terminal/routes.rs").contains("send_expo_push_notifications"));
        assert_eq!(
            include_str!("../terminal/routes.rs")
                .matches("send_registered_push_notifications(")
                .count(),
            1,
            "every terminal and agent push goes through deliver_agent_notification"
        );
    }
    #[test]
    fn completion_summaries_are_opt_in_per_registered_device() {
        let mut record = registration("ExpoPushToken[opt-in]", Some("app"));
        assert!(!record.allows_completion_summary());
        record.rich_pushes = Some(false);
        assert!(!record.allows_completion_summary());
        record.rich_pushes = Some(true);
        assert!(record.allows_completion_summary());
    }

    #[test]
    fn chinese_multi_section_reply_skips_headings_and_shortens_inline_ids() {
        let raw = "## 已完成\n\n\
            ### 1. 做了什么\n\
            - 修复了构建脚本并补了测试。\n\n\
            ### 2. 验证\n\
            （版本 ID：01a2b5ec-8254-7ea0-b013-bc144d4db1b9）\n\
            提交 3da6715f2549a8d3919798d617b44f521072ecfa 已推送。\n\
            路径 /home/someone/very/deep/install/bin/muqun-gateway 已更新。";
        let summary = summarize_completion_text(raw).expect("summary");
        assert!(!summary.contains("做了什么"));
        assert!(!summary.contains("###"));
        assert!(summary.contains("01a2b5ec…"), "{summary}");
        assert!(summary.contains("3da6715f…"), "{summary}");
        assert!(summary.contains("…/bin/muqun-gateway"), "{summary}");
        assert!(summary.contains("（版本 ID：01a2b5ec…）"), "{summary}");
    }

    #[tokio::test]
    async fn mixed_expo_projects_split_on_400_remember_experience_ids_and_prune_dead_tokens() {
        use axum::{extract::State as AxumState, http::StatusCode, routing::post, Json, Router};

        #[derive(Clone, Default)]
        struct FakeExpo {
            requests: std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>>,
        }

        async fn fake_expo_send(
            AxumState(expo): AxumState<FakeExpo>,
            Json(messages): Json<Vec<Value>>,
        ) -> (StatusCode, Json<Value>) {
            assert!(
                messages
                    .iter()
                    .all(|m| m.get("priority").and_then(Value::as_str) == Some("high")),
                "every Expo push message must carry priority: high for sleeping Android delivery"
            );
            let recipients: Vec<String> = messages
                .iter()
                .filter_map(|m| m.get("to").and_then(Value::as_str).map(str::to_owned))
                .collect();
            expo.requests.lock().unwrap().push(recipients.clone());

            let has_old = recipients.iter().any(|t| t.contains("old-"));
            let has_lite = recipients.iter().any(|t| t.contains("lite-"));
            if has_old && has_lite {
                let old_tokens: Vec<String> = recipients
                    .iter()
                    .filter(|t| t.contains("old-"))
                    .cloned()
                    .collect();
                let lite_tokens: Vec<String> = recipients
                    .iter()
                    .filter(|t| t.contains("lite-"))
                    .cloned()
                    .collect();
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "data": Value::Null,
                        "errors": [{
                            "code": "PUSH_TOO_MANY_EXPERIENCE_IDS",
                            "message": "All push notification messages in the same request must be for the same project; check the details field to investigate conflicting tokens.",
                            "details": {
                                "@sample/app-classic": old_tokens,
                                "@sample/app-lite": lite_tokens,
                            },
                            "isTransient": false
                        }]
                    })),
                );
            }

            let tickets: Vec<Value> = recipients
                .iter()
                .map(|tok| {
                    if tok.contains("dead") {
                        json!({
                            "status": "error",
                            "message": format!("\"{tok}\" is not a registered push notification recipient"),
                            "details": { "error": "DeviceNotRegistered" }
                        })
                    } else {
                        json!({
                            "status": "ok",
                            "id": format!("ticket-for-{}", tok.len())
                        })
                    }
                })
                .collect();
            (StatusCode::OK, Json(json!({ "data": tickets })))
        }

        let expo = FakeExpo::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/--/api/v2/push/send", post(fake_expo_send))
            .with_state(expo.clone());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let endpoint = format!("http://{addr}/--/api/v2/push/send");

        let state = test_state(
            "admin",
            vec![
                test_device("dev-1", "tok-1"),
                test_device("dev-2", "tok-2"),
                test_device("dev-3", "tok-3"),
            ],
        );
        // Legacy registrations have `experience_id: None` across two distinct Expo apps,
        // interleaved `[old-live, lite-live, old-dead]` to verify ticket positional alignment.
        let candidates = vec![
            registration("ExponentPushToken[old-live]", Some("dev-1")),
            registration("ExponentPushToken[lite-live]", Some("dev-2")),
            registration("ExponentPushToken[old-dead]", Some("dev-3")),
        ];
        *state.push_tokens.lock().unwrap() = candidates.clone();

        let first = send_batches_by_project(
            &state,
            &candidates,
            |_| Ok(()),
            |admitted| {
                let endpoint = endpoint.clone();
                async move {
                    crate::platform::http::send_expo_push_notifications_to(
                        &endpoint,
                        &admitted,
                        "Build finished".into(),
                        "All checks green".into(),
                        Default::default(),
                    )
                    .await
                }
            },
        )
        .await
        .expect("mixed-project batch splits and delivers both projects");

        let tickets = first["data"].as_array().expect("merged tickets array");
        assert_eq!(tickets.len(), 3, "all three split tickets merged in order");
        assert_eq!(tickets[0]["status"], "ok");
        assert_eq!(tickets[1]["status"], "ok");
        assert_eq!(tickets[2]["status"], "error");
        assert_eq!(
            tickets[2]["details"]["error"], "DeviceNotRegistered",
            "ticket alignment preserved across split batches"
        );
        assert!(
            !tickets[2]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("old-dead"),
            "returned ticket message scrubs raw push token"
        );

        // 1 initial mixed attempt (400) + 2 per-project split requests (200 each) = 3 calls.
        assert_eq!(expo.requests.lock().unwrap().len(), 3);

        // Verify `old-dead` was pruned while `old-live` and `lite-live` retained their learned
        // `experience_id` values!
        let remaining = registered_recipients(&state).unwrap();
        assert_eq!(remaining.len(), 2);
        assert_eq!(
            remaining[0].experience_id.as_deref(),
            Some("@sample/app-classic")
        );
        assert_eq!(
            remaining[1].experience_id.as_deref(),
            Some("@sample/app-lite")
        );

        // Second send pre-groups by learned `experience_id` immediately without hitting 400!
        expo.requests.lock().unwrap().clear();
        let second = send_batches_by_project(
            &state,
            &remaining,
            |_| Ok(()),
            |admitted| {
                let endpoint = endpoint.clone();
                async move {
                    crate::platform::http::send_expo_push_notifications_to(
                        &endpoint,
                        &admitted,
                        "Follow-up".into(),
                        "Direct per-project batches".into(),
                        Default::default(),
                    )
                    .await
                }
            },
        )
        .await
        .expect("second delivery pre-groups by remembered experience_id");
        assert_eq!(second["data"].as_array().unwrap().len(), 2);
        assert_eq!(
            expo.requests.lock().unwrap().len(),
            2,
            "pre-grouped delivery sends 1 request per project with zero 400 retries"
        );

        server.abort();
    }

    #[tokio::test]
    async fn failing_expo_project_group_does_not_drop_healthy_project_group_and_redacts_tokens() {
        let state = test_state(
            "admin",
            vec![test_device("dev-a", "tok-a"), test_device("dev-b", "tok-b")],
        );
        let mut group_a = registration("ExponentPushToken[secret-alpha-111]", Some("dev-a"));
        group_a.experience_id = Some("@sample/broken-app".into());
        let mut group_b = registration("ExponentPushToken[secret-beta-222]", Some("dev-b"));
        group_b.experience_id = Some("@sample/healthy-app".into());
        let candidates = vec![group_a, group_b];
        *state.push_tokens.lock().unwrap() = candidates.clone();

        let result = send_batches_by_project(&state, &candidates, |_| Ok(()), |admitted| {
            async move {
                if admitted[0].experience_id.as_deref() == Some("@sample/broken-app") {
                    Err(crate::platform::http::parse_expo_error_response(
                        axum::http::StatusCode::BAD_REQUEST,
                        br#"{"errors":[{"code":"PUSH_INVALID_CREDENTIALS","message":"Invalid credentials for ExponentPushToken[secret-alpha-111]"}]}"#,
                    ))
                } else {
                    Ok(json!({ "data": [{ "status": "ok", "id": "ok-beta" }] }))
                }
            }
        })
        .await
        .expect("healthy project group must still succeed when sibling project fails");

        assert_eq!(result["data"].as_array().unwrap().len(), 1);
        assert_eq!(result["data"][0]["id"], "ok-beta");

        // When ALL groups fail, the returned error carries Expo's error code and zero tokens.
        let only_broken = vec![candidates[0].clone()];
        let err = send_batches_by_project(&state, &only_broken, |_| Ok(()), |_| async move {
            Err(crate::platform::http::parse_expo_error_response(
                axum::http::StatusCode::BAD_REQUEST,
                br#"{"errors":[{"code":"PUSH_TOO_MANY_EXPERIENCE_IDS","message":"Conflict on ExponentPushToken[secret-alpha-111] and ExpoPushToken[secret-beta-222]"}]}"#,
            ))
        })
        .await
        .expect_err("all groups failing returns error");
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("PUSH_TOO_MANY_EXPERIENCE_IDS"),
            "error must include Expo error code: {rendered}"
        );
        assert!(
            !rendered.contains("secret-alpha-111")
                && !rendered.contains("secret-beta-222")
                && !rendered.contains("PushToken["),
            "error must never contain any push token: {rendered}"
        );
    }
}
