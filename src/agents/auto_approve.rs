//! Each agent's own "auto-approve everything" control, by agent kind.
//!
//! The Gateway owns one preference per agent, defaulting to auto-approve.
//! Settings changes apply through the agent's native control on subsequent
//! deliveries or launches. Neither App nor Desktop answers prompts on the
//! agent's behalf. Discovery describes the adapter's native capabilities.
use serde_json::{json, Value};

/// Where the agent's bypass control lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BypassScope {
    /// Switchable on a live session: through the agent's own protocol, or
    /// (a launch flag) by relaunching that session's process with it.
    Session,
    /// A process flag or environment of the agent that no session switch
    /// reaches: new processes only.
    Launch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeBypass {
    /// The agent's own name for the control (a mode id, flag or setting).
    pub native: &'static str,
    pub scope: BypassScope,
}

/// The agent's native bypass control, or `None` for an agent that has
/// nothing beyond answering each request.
pub fn native_bypass(kind: &str) -> Option<NativeBypass> {
    let bypass = match kind {
        "claude" => NativeBypass {
            native: "bypassPermissions",
            scope: BypassScope::Session,
        },
        "qoder" => NativeBypass {
            native: "yolo",
            scope: BypassScope::Session,
        },
        "copilot" => NativeBypass {
            native: "allow_all",
            scope: BypassScope::Session,
        },
        "codex" => NativeBypass {
            native: "approvalPolicy=never",
            scope: BypassScope::Session,
        },
        "opencode" => NativeBypass {
            native: "permission * allow",
            scope: BypassScope::Session,
        },
        "t3" => NativeBypass {
            native: "full-access",
            scope: BypassScope::Session,
        },
        "antigravity" => NativeBypass {
            native: "--dangerously-skip-permissions",
            scope: BypassScope::Session,
        },
        "grok" | "cursor" => NativeBypass {
            native: "--always-approve",
            scope: BypassScope::Session,
        },
        "fx" => NativeBypass {
            native: "full-access",
            scope: BypassScope::Session,
        },
        "pi" => NativeBypass {
            native: "MUQUN_PI_APPROVALS=never",
            scope: BypassScope::Launch,
        },
        _ => return None,
    };
    Some(bypass)
}

/// The session modes that make an agent stop asking -- its bypass mode and
/// its "the agent decides" classifier mode -- by the ids its ACP
/// `modes.availableModes` uses. A device may select one of these (by the
/// mode route, on session creation, or through the auto-approve switch)
/// only where the owner allowed it (`allow_remote_auto_approve`).
pub fn elevating_modes(kind: &str) -> &'static [&'static str] {
    match kind {
        "claude" => &["bypassPermissions", "auto"],
        "qoder" => &["yolo", "bypassPermissions", "auto"],
        // Native Autopilot enables blanket permissions in addition to autonomy.
        "copilot" => &["https://agentclientprotocol.com/protocol/session-modes#autopilot"],
        _ => &[],
    }
}

pub fn is_elevating(kind: &str, mode: &str) -> bool {
    elevating_modes(kind)
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(mode))
}

/// Session mode ids that represent the agent's blanket permission bypass
/// (`session/set_mode`) rather than a separate permission setting.
pub fn bypass_mode_ids(kind: &str) -> &'static [&'static str] {
    match kind {
        "claude" => &["bypassPermissions"],
        "qoder" => &["yolo", "bypassPermissions"],
        _ => &[],
    }
}

/// Whether the agent's bypass control shares `session/set_mode` with its
/// selectable session modes (`default`, `acceptEdits`, `plan`, `auto`, ...).
pub fn uses_session_mode(kind: &str) -> bool {
    !bypass_mode_ids(kind).is_empty()
}

/// State each agent's native bypass in its discovery features.
pub fn annotate(agents: &mut [crate::discovery::AgentDiscoveryInfo]) {
    for agent in agents {
        agent
            .features
            .extra
            .insert("autoApprove".into(), feature(&agent.kind));
    }
}

/// What discovery states as `features.autoApprove`: the scope and the
/// native name, or `{"scope":"none"}` for an agent without one.
pub fn feature(kind: &str) -> Value {
    match native_bypass(kind) {
        Some(bypass) => json!({
            "scope": match bypass.scope {
                BypassScope::Session => "session",
                BypassScope::Launch => "launch",
            },
            "native": bypass.native,
            // Additive metadata: older clients still use scope/native.
            "applies": match kind {
                "codex" => "next_turn",
                "grok" | "cursor" | "antigravity" | "fx" => "restart_when_idle",
                "pi" => "next_launch",
                _ => "immediate",
            },
            "modeIds": bypass_mode_ids(kind),
        }),
        None => json!({ "scope": "none" }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_based_bypass_agents_and_case_insensitive_elevation_are_detected() {
        assert!(uses_session_mode("claude"));
        assert!(uses_session_mode("qoder"));
        assert!(!uses_session_mode("codex"));
        assert!(!uses_session_mode("opencode"));
        assert!(!uses_session_mode("copilot"));

        assert!(is_elevating("claude", "bypassPermissions"));
        assert!(is_elevating("claude", "bypasspermissions"));
        assert!(is_elevating("claude", "auto"));
        assert!(!is_elevating("claude", "default"));
        assert!(!is_elevating("claude", "acceptEdits"));
        assert!(!is_elevating("claude", "acceptedits"));
        assert!(!is_elevating("claude", "plan"));
    }
}
