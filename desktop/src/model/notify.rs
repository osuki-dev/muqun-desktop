//! Which agent events earn a system notification, and what it says.
//!
//! The rules and the words are the gateway's native agent pushes
//! (`terminal/routes.rs` `AgentPushGates`, `connectivity/push.rs`), so the
//! desktop says what the phone says:
//!
//! * a pending approval or question notifies once per request (T3 announces
//!   open requests again with every snapshot);
//! * a turn end is a busy-to-idle change that stayed idle for
//!   [`COMPLETION_GRACE`] (an agent pausing between steps is not finished),
//!   at most once per [`COMPLETION_COOLDOWN`] per session, and never for a
//!   child session -- its parent's turn is what the owner waits on;
//! * the title is the session's title when it has a real one, else the
//!   heading ("Approval needed"); the body names the agent and what happened,
//!   never the agent's own words.
//!
//! The fleet attention monitor feeds the gate; the UI thread decides
//! whether the owner is looking at that session ([`compose`] is pure).

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use muqun_gateway::agents::{
    AgentDomainEvent, AgentPart, AgentSessionInfo, AgentSessionStatus, TimelineItem, TimelineRole,
};
use muqun_gateway::connectivity::push::summarize_completion_text;
use muqun_gateway::platform::i18n;
use serde_json::Value;

use crate::config::Language;
use crate::platform::notify::Notice;

/// Idle this long after a turn before it counts as finished (gateway
/// `COMPLETION_GRACE`).
pub const COMPLETION_GRACE: Duration = Duration::from_secs(30);
/// No second "finished" for a session within this (gateway `COMPLETION_COOLDOWN`).
pub const COMPLETION_COOLDOWN: Duration = Duration::from_secs(120);
/// Forget everything past this many open requests or sessions; costs at most
/// a repeated or a missed notification.
const CAPACITY: usize = 1024;
const MAX_TURN_SUMMARY_BYTES: usize = 2 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttentionKind {
    Approval,
    Question,
    Finished,
}

/// A session wants the owner (or is done).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attention {
    pub asid: String,
    pub kind: AttentionKind,
    pub summary: Option<String>,
}

/// The gateway's `AgentPushGates`, keyed the same way.
#[derive(Debug, Default)]
pub struct Gate {
    approvals: HashSet<(String, String)>,
    forms: HashSet<(String, String)>,
    statuses: HashMap<String, AgentSessionStatus>,
    idle_since: HashMap<String, Instant>,
    completed_at: HashMap<String, Instant>,
    turn_summaries: HashMap<String, TurnSummaryState>,
}

#[derive(Debug, Clone, Default)]
struct CompactTextItem {
    id: String,
    message_id: String,
    text: String,
}

#[derive(Debug, Default)]
struct TurnSummaryState {
    texts: Vec<CompactTextItem>,
    tasks_complete: Option<String>,
    tasks_complete_id: Option<String>,
    internal_envelope: bool,
    bytes: usize,
}

fn truncate_bytes(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut cut = max;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    s[..cut].to_owned()
}

impl TurnSummaryState {
    fn clear(&mut self) {
        self.texts.clear();
        self.tasks_complete = None;
        self.tasks_complete_id = None;
        self.internal_envelope = false;
        self.bytes = 0;
    }

    fn recompute_bytes(&mut self) {
        self.bytes = self
            .texts
            .iter()
            .map(|item| item.id.len() + item.message_id.len() + item.text.len())
            .sum::<usize>()
            + self.tasks_complete.as_ref().map_or(0, String::len);
    }

    fn trim_to_budget(&mut self) {
        if let Some(summary) = self.tasks_complete.as_mut() {
            *summary = truncate_bytes(summary, MAX_TURN_SUMMARY_BYTES.min(512));
        }
        let tasks_len = self.tasks_complete.as_ref().map_or(0, String::len);
        let budget = MAX_TURN_SUMMARY_BYTES.saturating_sub(tasks_len);
        loop {
            let total: usize = self
                .texts
                .iter()
                .map(|item| item.id.len() + item.message_id.len() + item.text.len())
                .sum();
            if total <= budget || self.texts.len() <= 1 {
                break;
            }
            self.texts.remove(0);
        }
        if let Some(last) = self.texts.last_mut() {
            let fixed = last.id.len() + last.message_id.len();
            let allowed = budget.saturating_sub(fixed);
            if allowed == 0 {
                self.texts.clear();
            } else if last.text.len() > allowed {
                last.text = truncate_bytes(&last.text, allowed);
            }
        }
        self.recompute_bytes();
    }

    fn upsert_text(&mut self, id: &str, message_id: &str, text: &str) {
        if let Some(existing) = self.texts.iter_mut().find(|item| item.id == id) {
            existing.message_id = message_id.to_owned();
            existing.text = text.to_owned();
        } else {
            self.texts.push(CompactTextItem {
                id: id.to_owned(),
                message_id: message_id.to_owned(),
                text: text.to_owned(),
            });
        }
        self.recompute_bytes();
        self.trim_to_budget();
    }

    fn set_tasks_complete(&mut self, id: &str, summary: &str) {
        let trimmed = summary.trim();
        if trimmed.is_empty() {
            return;
        }
        self.tasks_complete = Some(truncate_bytes(trimmed, MAX_TURN_SUMMARY_BYTES.min(512)));
        self.tasks_complete_id = Some(id.to_owned());
        self.recompute_bytes();
        self.trim_to_budget();
    }

    fn remove_ids(&mut self, ids: &[String]) {
        self.texts.retain(|item| !ids.contains(&item.id));
        if self
            .tasks_complete_id
            .as_ref()
            .is_some_and(|id| ids.contains(id))
        {
            self.tasks_complete = None;
            self.tasks_complete_id = None;
        }
        self.recompute_bytes();
    }

    fn summarize(&self) -> Option<String> {
        if let Some(last) = self
            .texts
            .iter()
            .rev()
            .find(|item| !item.text.trim().is_empty())
        {
            let message_id = &last.message_id;
            let joined = self
                .texts
                .iter()
                .filter(|item| &item.message_id == message_id && !item.text.trim().is_empty())
                .map(|item| item.text.trim())
                .collect::<Vec<_>>()
                .join("\n");
            if let Some(summary) = summarize_completion_text(&joined) {
                return Some(summary);
            }
        }
        self.tasks_complete
            .as_deref()
            .and_then(summarize_completion_text)
    }
}

impl Gate {
    pub(super) fn reconcile(&mut self, asid: &str, permissions: &[String], forms: &[String]) {
        self.approvals.retain(|(s, _)| s != asid);
        self.forms.retain(|(s, _)| s != asid);
        self.approvals
            .extend(permissions.iter().map(|p| (asid.to_owned(), p.clone())));
        self.forms
            .extend(forms.iter().map(|f| (asid.to_owned(), f.clone())));
    }

    /// What `event` raises now, if anything.
    pub fn admit(&mut self, event: &AgentDomainEvent, now: Instant) -> Option<Attention> {
        use AgentDomainEvent as E;
        let raise = |asid: &str, kind| {
            Some(Attention {
                asid: asid.to_string(),
                kind,
                summary: None,
            })
        };
        match event {
            E::PermissionPending { asid, request, .. } => {
                if first_sighting(&mut self.approvals, &asid.0, &request.id) {
                    return raise(&asid.0, AttentionKind::Approval);
                }
            }
            E::FormPending { asid, request, .. } => {
                if first_sighting(&mut self.forms, &asid.0, &request.id) {
                    return raise(&asid.0, AttentionKind::Question);
                }
            }
            E::PermissionResolved {
                asid, request_id, ..
            } => {
                self.approvals.remove(&(asid.0.clone(), request_id.clone()));
            }
            E::FormResolved { asid, form_id, .. } => {
                self.forms.remove(&(asid.0.clone(), form_id.clone()));
            }
            E::TimelineUpsert { asid, items, .. } => {
                self.observe_timeline(&asid.0, items);
            }
            E::TimelineRemoved { asid, ids, .. } => {
                if let Some(held) = self.turn_summaries.get_mut(&asid.0) {
                    held.remove_ids(ids);
                }
            }
            E::StatusChanged { asid, status, .. } => self.observe(&asid.0, *status, now),
            _ => {}
        }
        None
    }

    fn observe_timeline(&mut self, asid: &str, incoming: &[TimelineItem]) {
        if incoming.is_empty() {
            return;
        }
        if !self.turn_summaries.contains_key(asid) && self.turn_summaries.len() >= CAPACITY {
            self.turn_summaries.clear();
        }
        let held = self.turn_summaries.entry(asid.to_string()).or_default();
        for item in incoming {
            if item.role == TimelineRole::User {
                held.clear();
                if let AgentPart::Text { text } = &item.part {
                    if muqun_gateway::is_agent_message_envelope(text) {
                        held.internal_envelope = true;
                    }
                }
                continue;
            }
            match &item.part {
                AgentPart::Text { text } if item.role == TimelineRole::Assistant => {
                    held.upsert_text(&item.id, &item.message_id, text);
                }
                AgentPart::Tool(call)
                    if call.name == "tasks.complete" || call.name.ends_with("tasks_complete") =>
                {
                    if let Some(summary) = call.input.get("summary").and_then(Value::as_str) {
                        held.set_tasks_complete(&item.id, summary);
                    }
                }
                _ => {}
            }
        }
    }

    fn observe(&mut self, asid: &str, status: AgentSessionStatus, now: Instant) {
        use AgentSessionStatus as S;
        if self.statuses.len() >= CAPACITY {
            self.statuses.clear();
        }
        let previous = self.statuses.insert(asid.to_string(), status);
        match status {
            S::Idle if matches!(previous, Some(S::Busy | S::Retry)) => {
                self.idle_since.insert(asid.to_string(), now);
            }
            S::Idle => {}
            _ => {
                self.idle_since.remove(asid);
            }
        }
    }

    /// Sessions whose turn end is confirmed by `now`; each is handed out once.
    #[cfg(test)]
    pub fn finished(&mut self, now: Instant) -> Vec<String> {
        self.finished_attentions(now)
            .into_iter()
            .map(|attention| attention.asid)
            .collect()
    }

    /// Confirmed turn-end attentions with their cleaned outcome summaries.
    pub fn finished_attentions(&mut self, now: Instant) -> Vec<Attention> {
        let ready: Vec<String> = self
            .idle_since
            .iter()
            .filter(|(_, since)| now.saturating_duration_since(**since) >= COMPLETION_GRACE)
            .map(|(asid, _)| asid.clone())
            .collect();
        self.completed_at
            .retain(|_, sent| now.saturating_duration_since(*sent) < COMPLETION_COOLDOWN);
        let mut confirmed = Vec::new();
        for asid in ready {
            self.idle_since.remove(&asid);
            let turn = self.turn_summaries.remove(&asid);
            if turn.as_ref().is_some_and(|t| t.internal_envelope) {
                continue;
            }
            if !self.completed_at.contains_key(&asid) {
                self.completed_at.insert(asid.clone(), now);
                let summary = turn.as_ref().and_then(TurnSummaryState::summarize);
                confirmed.push(Attention {
                    asid,
                    kind: AttentionKind::Finished,
                    summary,
                });
            }
        }
        confirmed
    }
}

fn first_sighting(open: &mut HashSet<(String, String)>, asid: &str, id: &str) -> bool {
    if open.len() >= CAPACITY {
        open.clear();
    }
    open.insert((asid.to_string(), id.to_string()))
}

/// Visible characters of a session title a notification shows.
const MAX_TITLE_CHARS: usize = 40;

/// A session's title as a notification title, or `None` when it has no real
/// one (gateway `push_session_title`): empty, the session id, the agent's own
/// name, a stock "new session" label or a path. Whitespace runs become one
/// space, control characters go, and it is cut at 40 graphemes with "…".
pub fn session_title(raw: &str, asid: &str, agent_id: &str) -> Option<String> {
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
    ) || muqun_gateway::agents::runtime::agent_display_name(agent_id)
        .is_some_and(|name| name.to_lowercase() == lower);
    if clean.is_empty() || is_id || is_path || is_stock {
        return None;
    }
    let mut graphemes = clean.graphemes(true);
    let mut title: String = graphemes.by_ref().take(MAX_TITLE_CHARS).collect();
    if graphemes.next().is_some() {
        title.push('…');
    }
    Some(title)
}

/// The notification for `attention`, or `None` when it should not be raised
/// (a child session's turn end). `info` is the session as listed, when it is;
/// `agent` the agent's name as the UI shows it.
pub fn compose(
    attention: &Attention,
    info: Option<&AgentSessionInfo>,
    agent: Option<&str>,
    language: Language,
) -> Option<Notice> {
    if attention.kind == AttentionKind::Finished && info.is_some_and(|i| i.parent_id.is_some()) {
        return None;
    }
    let locale = language.locale();
    let (heading, body) = match attention.kind {
        AttentionKind::Approval => ("Approval needed", "{name} is waiting for your approval."),
        AttentionKind::Question => ("Agent blocked", "{name} needs your input."),
        AttentionKind::Finished => ("Agent done", "{name} finished running."),
    };
    let agent_id = info.map_or("", |i| i.agent_id.as_str());
    let name = agent
        .filter(|n| !n.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| muqun_gateway::agents::runtime::agent_display_name(agent_id).map(str::to_owned))
        .unwrap_or_else(|| i18n::t(locale, "Agent").to_owned());
    let title = info
        .and_then(|i| session_title(&i.title, &attention.asid, agent_id))
        .unwrap_or_else(|| i18n::t(locale, heading).to_owned());
    let rendered_body = if attention.kind == AttentionKind::Finished {
        attention
            .summary
            .as_deref()
            .filter(|text| !text.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| i18n::t_slots(locale, body, &[("name", &name)]))
    } else {
        i18n::t_slots(locale, body, &[("name", &name)])
    };
    Some(Notice {
        key: attention.asid.clone(),
        title,
        body: rendered_body,
        waiting: attention.kind != AttentionKind::Finished,
        action: crate::ui::copy::tr(language, "Open"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use muqun_gateway::agents::AgentSessionId;

    fn status(asid: &str, status: AgentSessionStatus) -> AgentDomainEvent {
        AgentDomainEvent::StatusChanged {
            asid: AgentSessionId(asid.into()),
            status,
            error: None,
            seq: 0,
        }
    }

    /// The gateway's turn-end rule: busy then idle, confirmed after the
    /// grace, at most once per cooldown; working again cancels it.
    #[test]
    fn a_turn_end_is_raised_after_the_grace_and_once_per_cooldown() {
        use AgentSessionStatus::{Busy, Idle};
        let mut gate = Gate::default();
        let t0 = Instant::now();
        assert_eq!(gate.admit(&status("a", Idle), t0), None);
        gate.admit(&status("a", Busy), t0);
        gate.admit(&status("a", Idle), t0);
        assert!(gate.finished(t0 + Duration::from_secs(29)).is_empty());
        assert_eq!(gate.finished(t0 + COMPLETION_GRACE), vec!["a".to_string()]);
        assert!(gate.finished(t0 + Duration::from_secs(40)).is_empty());

        // A second turn inside the cooldown is not announced again.
        let t1 = t0 + Duration::from_secs(60);
        gate.admit(&status("a", Busy), t1);
        gate.admit(&status("a", Idle), t1);
        assert!(gate.finished(t1 + COMPLETION_GRACE).is_empty());

        // Idle, then busy again within the grace: not finished.
        let t2 = t0 + Duration::from_secs(600);
        gate.admit(&status("b", Busy), t2);
        gate.admit(&status("b", Idle), t2);
        gate.admit(&status("b", Busy), t2 + Duration::from_secs(5));
        assert!(gate.finished(t2 + COMPLETION_GRACE * 2).is_empty());
    }

    #[test]
    fn titles_follow_the_gateway_push_rule() {
        let long = "a".repeat(60);
        let cut = format!("{}…", "a".repeat(40));
        let cases: [(&str, Option<&str>); 7] = [
            ("  Fix\n the\tlogin bug ", Some("Fix the login bug")),
            (long.as_str(), Some(cut.as_str())),
            ("", None),
            ("New session", None),
            ("Codex", None),
            ("ses_abc123", None),
            ("/home/someone/project", None),
        ];
        for (raw, want) in cases {
            assert_eq!(
                session_title(raw, "ses_1", "codex").as_deref(),
                want,
                "{raw:?}"
            );
        }
    }

    #[test]
    fn finished_attention_carries_cleaned_turn_summary_into_notice_body() {
        use muqun_gateway::agents::AgentPart;
        let mut gate = Gate::default();
        let t0 = Instant::now();
        gate.admit(&status("s1", AgentSessionStatus::Busy), t0);
        gate.admit(
            &AgentDomainEvent::TimelineUpsert {
                asid: AgentSessionId("s1".into()),
                items: vec![TimelineItem {
                    id: "m1".into(),
                    message_id: "msg1".into(),
                    role: TimelineRole::Assistant,
                    part: AgentPart::Text {
                        text: "**Build succeeded**: all 42 checks passed.".into(),
                    },
                    seq: 1,
                    created_ms: None,
                    updated_ms: 1,
                    ordinal: 0,
                    attachments: None,
                    image_assets: None,
                    generation: None,
                    origin: None,
                }],
                groups: vec![],
                seq: 1,
            },
            t0,
        );
        gate.admit(&status("s1", AgentSessionStatus::Idle), t0);
        let raised = gate.finished_attentions(t0 + COMPLETION_GRACE);
        assert_eq!(raised.len(), 1);
        assert_eq!(
            raised[0].summary.as_deref(),
            Some("Build succeeded: all 42 checks passed.")
        );
        let notice = compose(&raised[0], None, Some("Codex"), Language::En).unwrap();
        assert_eq!(notice.body, "Build succeeded: all 42 checks passed.");
    }
    #[test]
    fn compact_turn_summary_stays_bounded_and_ignores_tool_outputs() {
        let mut gate = Gate::default();
        let t0 = Instant::now();
        let huge = "x".repeat(64 * 1024);
        let tool_item: TimelineItem = serde_json::from_value(serde_json::json!({
            "id": "tool",
            "message_id": "m-tool",
            "role": "assistant",
            "seq": 1,
            "updated_ms": 1,
            "part": {
                "type": "tool",
                "id": "c1",
                "name": "bash",
                "input": {"command": "ls"},
                "output": huge,
                "state": "completed",
                "status": "completed"
            }
        }))
        .unwrap();
        let text_item: TimelineItem = serde_json::from_value(serde_json::json!({
            "id": "text",
            "message_id": "m-text",
            "role": "assistant",
            "seq": 1,
            "updated_ms": 1,
            "part": {
                "type": "text",
                "text": format!("**All checks passed** {}", "y".repeat(8 * 1024))
            }
        }))
        .unwrap();
        gate.admit(&status("s1", AgentSessionStatus::Busy), t0);
        gate.admit(
            &AgentDomainEvent::TimelineUpsert {
                asid: AgentSessionId("s1".into()),
                items: vec![tool_item, text_item],
                groups: vec![],
                seq: 1,
            },
            t0,
        );
        let held = gate.turn_summaries.get("s1").unwrap();
        assert!(held.bytes <= MAX_TURN_SUMMARY_BYTES);
        assert_eq!(held.texts.len(), 1);
        gate.admit(&status("s1", AgentSessionStatus::Idle), t0);
        let raised = gate.finished_attentions(t0 + COMPLETION_GRACE);
        assert_eq!(raised.len(), 1);
        assert!(raised[0]
            .summary
            .as_deref()
            .is_some_and(|s| s.starts_with("All checks passed")));
    }

    #[test]
    fn cross_session_agent_message_turns_do_not_raise_user_finished_notice() {
        let mut gate = Gate::default();
        let t0 = Instant::now();
        let envelope_user: TimelineItem = serde_json::from_value(serde_json::json!({
            "id": "u-env",
            "message_id": "m-env",
            "role": "user",
            "seq": 1,
            "updated_ms": 1,
            "part": {
                "type": "text",
                "text": "<muqun-agent-message msg_id=\"msg_1\" from_machine=\"box\" from_agent=\"codex\">Ping</muqun-agent-message>"
            }
        }))
        .unwrap();
        let assistant_reply: TimelineItem = serde_json::from_value(serde_json::json!({
            "id": "a-env",
            "message_id": "m-env-a",
            "role": "assistant",
            "seq": 2,
            "updated_ms": 2,
            "part": {
                "type": "text",
                "text": "Internal coordination reply"
            }
        }))
        .unwrap();
        gate.admit(&status("s-env", AgentSessionStatus::Busy), t0);
        gate.admit(
            &AgentDomainEvent::TimelineUpsert {
                asid: AgentSessionId("s-env".into()),
                items: vec![envelope_user, assistant_reply],
                groups: vec![],
                seq: 2,
            },
            t0,
        );
        gate.admit(&status("s-env", AgentSessionStatus::Idle), t0);
        assert!(
            gate.finished_attentions(t0 + COMPLETION_GRACE).is_empty(),
            "internal agent-to-agent turn must not notify the user"
        );

        // A subsequent real user turn in the same session notifies normally.
        let t1 = t0 + COMPLETION_COOLDOWN + Duration::from_secs(10);
        let real_user: TimelineItem = serde_json::from_value(serde_json::json!({
            "id": "u-real",
            "message_id": "m-real",
            "role": "user",
            "seq": 3,
            "updated_ms": 3,
            "part": { "type": "text", "text": "Deploy the update" }
        }))
        .unwrap();
        let real_reply: TimelineItem = serde_json::from_value(serde_json::json!({
            "id": "a-real",
            "message_id": "m-real-a",
            "role": "assistant",
            "seq": 4,
            "updated_ms": 4,
            "part": { "type": "text", "text": "Deployment finished." }
        }))
        .unwrap();
        gate.admit(&status("s-env", AgentSessionStatus::Busy), t1);
        gate.admit(
            &AgentDomainEvent::TimelineUpsert {
                asid: AgentSessionId("s-env".into()),
                items: vec![real_user, real_reply],
                groups: vec![],
                seq: 4,
            },
            t1,
        );
        gate.admit(&status("s-env", AgentSessionStatus::Idle), t1);
        let raised = gate.finished_attentions(t1 + COMPLETION_GRACE);
        assert_eq!(raised.len(), 1);
        assert_eq!(raised[0].summary.as_deref(), Some("Deployment finished."));
    }
}
