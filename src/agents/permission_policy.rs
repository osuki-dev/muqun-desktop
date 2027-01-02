//! Gateway-owned permission preference, shared by session creation and delivery.
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Mutex;

use super::ports::agent::{AgentError, AgentPort};

const MAX_SESSION_MODE_OVERRIDES: usize = 4096;

/// Zero in `state` is reserved for standalone services without a Gateway configuration.
#[derive(Default)]
pub(crate) struct PermissionPolicy {
    state: AtomicU8,
    generation: AtomicU64,
    changed_at_ms: AtomicU64,
    session_mode_overrides: Mutex<HashMap<String, u64>>,
}

impl PermissionPolicy {
    pub(crate) fn set(&self, enabled: bool) {
        let next = if enabled { 2 } else { 1 };
        let prev = self.state.swap(next, Ordering::AcqRel);
        if prev == 0 {
            self.generation
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Relaxed)
                .ok();
            return;
        }
        if prev != next {
            self.generation.fetch_add(1, Ordering::AcqRel);
            let now = (crate::now_unix_ms().max(1)) as u64;
            let mut current = self.changed_at_ms.load(Ordering::Acquire);
            loop {
                let target = now.max(current.saturating_add(1));
                match self.changed_at_ms.compare_exchange_weak(
                    current,
                    target,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(actual) => current = actual,
                }
            }
            self.session_mode_overrides
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear();
        }
    }

    pub(crate) fn configured(&self) -> Option<bool> {
        match self.state.load(Ordering::Acquire) {
            0 => None,
            value => Some(value == 2),
        }
    }

    /// Record an explicit per-session mode choice (from session creation with
    /// `mode` or `POST /api/agent-sessions/{asid}/mode`) on an adapter whose
    /// bypass control shares `session/set_mode` (`claude`, `qoder`), so prompt
    /// delivery preserves the user's chosen mode until the owner flips the
    /// agent's global `auto_approve` preference.
    pub(crate) fn record_session_mode(&self, kind: &str, asid: &str) {
        if !super::auto_approve::uses_session_mode(kind) || asid.is_empty() {
            return;
        }
        let gen = self.generation.load(Ordering::Acquire);
        let mut overrides = self
            .session_mode_overrides
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if overrides.len() >= MAX_SESSION_MODE_OVERRIDES && !overrides.contains_key(asid) {
            if let Some(evict) = overrides.keys().next().cloned() {
                overrides.remove(&evict);
            }
        }
        overrides.insert(asid.to_owned(), gen);
    }

    fn has_session_mode_override(&self, agent: &dyn AgentPort, asid: &str) -> bool {
        if !super::auto_approve::uses_session_mode(agent.kind()) {
            return false;
        }
        let current_gen = self.generation.load(Ordering::Acquire);
        {
            let overrides = self
                .session_mode_overrides
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if overrides.get(asid).copied() == Some(current_gen) {
                return true;
            }
        }
        let changed_at = self.changed_at_ms.load(Ordering::Acquire);
        if let Some(chosen_at) = agent.session_mode_chosen_at(asid) {
            if chosen_at > changed_at {
                self.record_session_mode(agent.kind(), asid);
                return true;
            }
        }
        false
    }

    pub(crate) async fn apply(&self, agent: &dyn AgentPort, asid: &str) -> Result<(), AgentError> {
        let Some(enabled) = self.configured() else {
            return Ok(());
        };
        let Some(bypass) = super::auto_approve::native_bypass(agent.kind()) else {
            return Ok(());
        };
        if bypass.scope == super::auto_approve::BypassScope::Launch {
            return Ok(());
        }
        if self.has_session_mode_override(agent, asid) {
            return Ok(());
        }
        match agent.auto_approve(asid).await {
            Ok(None) => return Ok(()),
            Ok(Some(current)) if current == enabled => return Ok(()),
            Err(AgentError::Unsupported(_)) if enabled => return Ok(()),
            Err(error) => return Err(error),
            Ok(Some(_)) => {}
        }
        // Launch-only adapters cannot change a running process. The next idle
        // turn applies the preference; a follow-up must never kill that turn.
        if matches!(agent.kind(), "grok" | "cursor" | "antigravity" | "fx")
            && agent.get_session(asid).await?.status == super::domain::AgentSessionStatus::Busy
        {
            return Ok(());
        }
        match agent.set_auto_approve(asid, enabled).await {
            // A provider may support bypass generally but omit it from this
            // session. Keep its native permission handling and allow ordinary
            // chat; never fabricate approval or ignore a failed disable.
            Err(AgentError::Unsupported(_)) if enabled => Ok(()),
            Err(AgentError::NotAvailable(message))
                if matches!(agent.kind(), "grok" | "cursor" | "antigravity" | "fx")
                    && message.ends_with("is working; switch YOLO when it is idle") =>
            {
                // Admission can turn busy after the check above. The adapter
                // rejected before changing anything; preserve the original turn.
                Ok(())
            }
            result => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::{
        use_cases::{prompt_service::PromptService, session_service::SessionService},
        AgentSessionId,
    };
    use crate::test_support::FakeAgent;
    use std::sync::Arc;

    #[tokio::test]
    async fn global_preference_replaces_session_choice_and_followups_are_delivered_once() {
        let agent = Arc::new(FakeAgent::new("codex"));
        *agent.auto_approve_state.lock().unwrap() = Some(false);
        let policy = Arc::new(PermissionPolicy::default());
        policy.set(true);
        let mut sessions = SessionService::new(
            agent.clone(),
            Arc::new(crate::agents::adapters::memory_mirror::MemoryMirror::for_agent("codex")),
        );
        sessions.permissions = policy.clone();
        let session = sessions
            .create_session_with_auto_approve(None, None, None, false)
            .await
            .unwrap();
        assert_eq!(*agent.auto_approve_state.lock().unwrap(), Some(true));
        let mut prompts = PromptService::new(agent.clone());
        prompts.permissions = policy.clone();
        // A native old-session preference cannot override the Gateway setting.
        *agent.auto_approve_state.lock().unwrap() = Some(false);
        prompts
            .send_prompt(&session.asid, "first", &[], Some("steer"))
            .await
            .unwrap();
        policy.set(false);
        prompts
            .send_prompt(&session.asid, "follow-up", &[], Some("queue"))
            .await
            .unwrap();
        assert_eq!(*agent.auto_approve_state.lock().unwrap(), Some(false));
        assert_eq!(
            agent
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| call.as_str() == "send_prompt")
                .count(),
            2
        );
        assert_eq!(
            agent.deliveries.lock().unwrap().as_slice(),
            &[Some("steer".into()), Some("queue".into())]
        );
    }

    #[tokio::test]
    async fn a_session_without_native_permission_control_still_receives_its_prompt() {
        let agent = Arc::new(FakeAgent::new("claude"));
        let prompts = PromptService::new(agent.clone());
        prompts.permissions.set(true);
        prompts
            .send_prompt(
                &AgentSessionId("native-permissions".into()),
                "continue",
                &[],
                None,
            )
            .await
            .unwrap();
        assert_eq!(agent.prompts.lock().unwrap().len(), 1);
        assert!(!agent
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.starts_with("set_auto_approve:")));
    }

    #[tokio::test]
    async fn running_launch_scoped_agent_is_not_restarted_by_a_followup() {
        let mut fake = FakeAgent::new("grok");
        *fake.auto_approve_state.lock().unwrap() = Some(false);
        fake.sessions.push(serde_json::from_value(serde_json::json!({"asid":"busy", "agent_id":"grok", "status":"busy", "title":"Busy", "updated_ms":1})).unwrap());
        let agent = Arc::new(fake);
        let mut prompts = PromptService::new(agent.clone());
        prompts.permissions = Arc::default();
        prompts.permissions.set(true);
        prompts
            .send_prompt(&AgentSessionId("busy".into()), "continue", &[], None)
            .await
            .unwrap();
        assert!(!agent
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.starts_with("set_auto_approve:")));
        assert_eq!(agent.prompts.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn explicit_claude_session_mode_survives_prompts_until_global_policy_flips() {
        let agent = Arc::new(FakeAgent::new("claude"));
        *agent.auto_approve_state.lock().unwrap() = Some(true);
        let policy = Arc::new(PermissionPolicy::default());
        policy.set(true);

        let mut sessions = SessionService::new(
            agent.clone(),
            Arc::new(crate::agents::adapters::memory_mirror::MemoryMirror::for_agent("claude")),
        );
        sessions.permissions = policy.clone();
        let mut prompts = PromptService::new(agent.clone());
        prompts.permissions = policy.clone();

        // Session created without an explicit mode gets the global auto-approve default.
        let session = sessions
            .create_session_with_auto_approve(None, None, None, false)
            .await
            .unwrap();
        assert_eq!(*agent.auto_approve_state.lock().unwrap(), Some(true));

        // User switches the Claude session to Manual ("default").
        sessions
            .switch_mode(&session.asid.0, "default")
            .await
            .unwrap();
        *agent.auto_approve_state.lock().unwrap() = Some(false);
        agent.calls.lock().unwrap().clear();

        // Subsequent prompts must NOT overwrite Manual back to bypassPermissions.
        prompts
            .send_prompt(&session.asid, "touch perm-test.txt", &[], None)
            .await
            .unwrap();
        prompts
            .send_prompt(&session.asid, "rm perm-test.txt", &[], None)
            .await
            .unwrap();
        assert_eq!(*agent.auto_approve_state.lock().unwrap(), Some(false));
        assert!(!agent
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.starts_with("set_auto_approve:")));

        // Re-saving the same `true` preference (for example unrelated config save) preserves Manual.
        policy.set(true);
        prompts
            .send_prompt(&session.asid, "still manual", &[], None)
            .await
            .unwrap();
        assert_eq!(*agent.auto_approve_state.lock().unwrap(), Some(false));

        // Only an actual owner toggle of the global preference overrides the session.
        policy.set(false);
        policy.set(true);
        prompts
            .send_prompt(&session.asid, "owner re-enabled global bypass", &[], None)
            .await
            .unwrap();
        assert_eq!(*agent.auto_approve_state.lock().unwrap(), Some(true));
    }

    #[tokio::test]
    async fn creating_claude_session_with_explicit_mode_skips_bypass_override() {
        let agent = Arc::new(FakeAgent::new("claude"));
        *agent.auto_approve_state.lock().unwrap() = Some(false);
        let policy = Arc::new(PermissionPolicy::default());
        policy.set(true);

        let mut sessions = SessionService::new(
            agent.clone(),
            Arc::new(crate::agents::adapters::memory_mirror::MemoryMirror::for_agent("claude")),
        );
        sessions.permissions = policy.clone();
        let mut prompts = PromptService::new(agent.clone());
        prompts.permissions = policy.clone();

        let session = sessions
            .create_session_with_auto_approve(None, None, Some("default"), false)
            .await
            .unwrap();
        prompts
            .send_prompt(&session.asid, "first prompt in manual mode", &[], None)
            .await
            .unwrap();
        assert_eq!(*agent.auto_approve_state.lock().unwrap(), Some(false));
        assert!(!agent
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.starts_with("set_auto_approve:")));
    }
}
