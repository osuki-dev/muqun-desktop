use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelVariantInfo {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub provider_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variants: Option<Vec<ModelVariantInfo>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<serde_json::Value>,
    /// `Model.Info.enabled`: OpenCode knows the model but it is switched off.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// `alpha`, `beta`, `deprecated` or `active`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

/// Order effort levels low to high: default, none, minimal, low, medium, high,
/// xhigh, max. Adapters list them alphabetically; unknown levels keep their
/// relative order after the known ones.
pub fn order_efforts<T>(items: &mut [T], effort: impl Fn(&T) -> Option<&str>) {
    const KNOWN: [&str; 8] = [
        "default", "none", "minimal", "low", "medium", "high", "xhigh", "max",
    ];
    items.sort_by_key(|item| {
        effort(item)
            .and_then(|level| KNOWN.iter().position(|known| *known == level))
            .unwrap_or(KNOWN.len())
    });
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeInfo {
    pub id: String,
    pub name: String,
    /// The mode's configured model, distinct from the session's selected model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<super::ModelRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// `Agent.Info.hidden`: built-ins like `title` and `compaction` that a
    /// picker must not offer.
    #[serde(default)]
    pub hidden: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerInfo {
    pub name: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    /// `Skill.Info.slash`: the skill is offered as a slash entry. The app's
    /// slash menu lists only these; the rest are for the agent to find.
    /// Omitted in the payload means `false`.
    #[serde(default)]
    pub slash: bool,
    /// `Skill.Info.autoinvoke`: the agent may activate this one by itself.
    #[serde(default)]
    pub autoinvoke: bool,
    /// Local `SKILL.md` file path on the host when reported or resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
}

/// One model as a provider lists it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderModelInfo {
    pub id: String,
    pub name: String,
    /// `false` when OpenCode has the model but it is switched off; the app
    /// greys it out rather than hiding it.
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<ModelVariantInfo>,
    /// `Model.Info.limit`: `{context, input?, output}` verbatim.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<serde_json::Value>,
    /// `alpha`, `beta`, `deprecated` or `active`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

fn default_true() -> bool {
    true
}

/// A provider and the models it offers. Auth is not the app's business -- the
/// user configures OpenCode on the host -- so only the activation state is
/// carried, for a "configure OpenCode on the host" hint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderInfo {
    pub id: String,
    pub name: String,
    /// `auto`, `enabled` or `disabled`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activation: Option<String>,
    /// Whether the provider can start a session now: installed, enabled and
    /// offering at least one model. An unavailable provider is still listed so
    /// the app can say what the host needs.
    #[serde(default = "default_true")]
    pub available: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ProviderModelInfo>,
}

/// A slash command OpenCode will run for a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandInfo {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
}

/// Whether `text` begins with a direct `/command` token rather than a
/// filesystem path (`/path/to/file`, `/dir/`), URL/comment (`//...`,
/// `/*...`), or prose starting with `/` punctuation.
pub fn looks_like_slash_command(text: &str) -> bool {
    let Some(token) = text.split_whitespace().next() else {
        return false;
    };
    let Some(name) = token.strip_prefix('/') else {
        return false;
    };
    !name.is_empty()
        && name.len() <= 256
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && !name.contains(['/', '\\'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':' | b'.'))
}

/// What a new session gets when the app does not pick: the choice last made
/// in that folder (or on this computer) when the gateway remembers one, else
/// the agent's own default.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Default)]
pub struct CatalogDefaults {
    pub model: Option<super::session::ModelRef>,
    pub mode: Option<String>,
}

/// On the wire `effort` repeats `model.variant` (where the App keeps the
/// reasoning effort), so a client can read it without knowing that.
impl Serialize for CatalogDefaults {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            #[serde(skip_serializing_if = "Option::is_none")]
            model: Option<&'a super::session::ModelRef>,
            #[serde(skip_serializing_if = "Option::is_none")]
            mode: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            effort: Option<&'a str>,
        }
        Wire {
            model: self.model.as_ref(),
            mode: self.mode.as_deref(),
            effort: self
                .model
                .as_ref()
                .and_then(|model| model.variant.as_deref()),
        }
        .serialize(serializer)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct AgentCatalog {
    pub models: Vec<ModelInfo>,
    pub modes: Vec<ModeInfo>,
    pub mcp: Vec<McpServerInfo>,
    #[serde(default)]
    pub skills: Vec<SkillInfo>,
    #[serde(default)]
    pub providers: Vec<ProviderInfo>,
    #[serde(default)]
    pub commands: Vec<CommandInfo>,
    #[serde(default)]
    pub defaults: CatalogDefaults,
}

/// Active client surface and rich rendering capabilities declared with a prompt
/// or handoff (`agent_client_capabilities_v1`), allowing Gateway to brief the
/// session agent on what the requesting App or Desktop renders natively.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ClientCapabilities {
    #[serde(default)]
    pub surface: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renders: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fence_languages: Vec<String>,
}

impl ClientCapabilities {
    pub fn is_empty(&self) -> bool {
        self.surface.trim().is_empty() && self.renders.is_empty() && self.fence_languages.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::{looks_like_slash_command, order_efforts};

    #[test]
    fn slash_command_detection_distinguishes_commands_from_paths_and_comments() {
        for command in [
            "/compact",
            " \t /extension-command arguments",
            "/rename /workspace/docs/proposal.pdf",
            "/skill:code-review",
            "/plugin:task",
            "/mcp.status --verbose",
        ] {
            assert!(
                looks_like_slash_command(command),
                "expected slash command: {command:?}"
            );
        }

        for prompt in [
            "",
            "/",
            "/workspace/docs/proposal.pdf",
            "  /Users/alice/Downloads/report.html please review",
            "/etc/hosts",
            "/tmp/",
            "// comment line",
            "/* block comment */",
            "/.env",
            "/regex/gi",
            "plain text /compact",
        ] {
            assert!(
                !looks_like_slash_command(prompt),
                "expected ordinary prompt: {prompt:?}"
            );
        }
    }

    #[test]
    fn efforts_run_low_to_high_with_unknown_levels_last_in_original_order() {
        for (given, want) in [
            (
                &["default", "high", "low", "max", "medium", "xhigh"][..],
                &["default", "low", "medium", "high", "xhigh", "max"][..],
            ),
            (&["high", "low"], &["low", "high"]),
            (
                &["zeta", "max", "alpha", "minimal"],
                &["minimal", "max", "zeta", "alpha"],
            ),
            (&[], &[]),
        ] {
            let mut levels = given.to_vec();
            order_efforts(&mut levels, |level| Some(*level));
            assert_eq!(levels, want, "{given:?}");
        }
    }
}
