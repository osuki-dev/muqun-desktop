//! Per-agent live inspection, quota and fallback.

use super::*;

// ---- Per-Agent Live Inspection & Quality Gates --------------------------------------------

pub(super) struct AgentLiveSnapshot {
    pub(super) status_label: String,
    pub(super) activity_line: String,
    pub(super) waiting_attention: bool,
}

fn summarize_tool_headline(call: &muqun_gateway::agents::ToolCall) -> String {
    call.title
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .map(|t| concise_excerpt(t, 44))
        .unwrap_or_else(|| readable_catalog_id(&call.name))
}

pub(super) fn inspect_agent_live(
    s: &UiState,
    _k: &Kit,
    asid: Option<&str>,
    is_active_role: bool,
    language: Language,
) -> AgentLiveSnapshot {
    let Some(id) = asid.filter(|id| !id.is_empty() && !id.starts_with("new-")) else {
        return AgentLiveSnapshot {
            status_label: tr(language, "Pending start"),
            activity_line: tr(language, "Waiting for session assignment…"),
            waiting_attention: false,
        };
    };

    let perms = s.waiting_perms.get(id).map_or(0, Vec::len);
    let forms = s.waiting_forms.get(id).map_or(0, Vec::len);
    let waiting_attention = perms + forms > 0;
    let session_status = s.session_by_id(id).map(|info| info.status);

    let mut tool_count = 0usize;
    let mut running_headline: Option<String> = None;
    let mut last_headline: Option<String> = None;

    if let Some(tl) = s.timelines.get(id) {
        for item in &tl.items {
            match &item.part {
                AgentPart::Tool(call) => {
                    tool_count += 1;
                    let head = summarize_tool_headline(call);
                    if matches!(
                        call.state,
                        ToolCallStatus::Pending
                            | ToolCallStatus::Streaming
                            | ToolCallStatus::Running
                    ) {
                        running_headline = Some(head);
                    } else {
                        last_headline = Some(head);
                    }
                }
                AgentPart::Shell {
                    command, status, ..
                } => {
                    tool_count += 1;
                    let head = concise_excerpt(command, 44);
                    if status == "running" {
                        running_headline = Some(head);
                    } else {
                        last_headline = Some(head);
                    }
                }
                _ => {}
            }
        }
    }

    let waiting_attention = is_active_role && waiting_attention;
    if !is_active_role {
        running_headline = None;
    }
    let is_busy = is_active_role
        && (matches!(
            session_status,
            Some(AgentSessionStatus::Busy | AgentSessionStatus::Retry)
        ) || running_headline.is_some()
            || session_status.is_none());

    let status_label = if waiting_attention {
        tr(language, "Waiting for approval")
    } else if is_active_role && matches!(session_status, Some(AgentSessionStatus::Failed)) {
        tr(language, "Failed")
    } else if is_active_role && matches!(session_status, Some(AgentSessionStatus::Interrupted)) {
        tr(language, "Stopped")
    } else if is_busy {
        tr(language, "Running")
    } else {
        tr(language, "Completed")
    };

    let activity_line = if waiting_attention {
        tr(language, "Waiting for approval")
    } else if let Some(running) = running_headline {
        format!("{}: {running}", tr_ref(language, "Active tool"))
    } else if is_busy {
        match last_headline {
            Some(last) if tool_count > 0 => {
                format!("{tool_count} {} · {last}", tr_ref(language, "tool calls"))
            }
            _ => tr(language, "Working…"),
        }
    } else if tool_count > 0 {
        format!("{tool_count} {}", tr_ref(language, "tool calls"))
    } else {
        tr(language, "Completed")
    };

    AgentLiveSnapshot {
        status_label,
        activity_line,
        waiting_attention,
    }
}

pub(super) fn diff_totals(files: &[MaoDeliverableFile]) -> (usize, usize) {
    files.iter().fold((0usize, 0usize), |(a, d), f| {
        (a.saturating_add(f.additions), d.saturating_add(f.deletions))
    })
}

pub(super) fn gate_status_colors(k: &Kit, status: &'static str) -> (Color, Color, Color) {
    match status {
        "completed" => (
            k.c.success.icon.alpha(0.12),
            k.c.success.icon.alpha(0.45),
            k.c.success.fg,
        ),
        "running" => (
            k.c.bg_accent.alpha(0.14),
            k.c.bg_accent.alpha(0.55),
            k.c.text_base,
        ),
        "warning" => (
            k.c.warning.icon.alpha(0.14),
            k.c.warning.icon.alpha(0.45),
            k.c.warning.fg,
        ),
        "failed" => (
            k.c.danger.icon.alpha(0.14),
            k.c.danger.icon.alpha(0.45),
            k.c.danger.fg,
        ),
        _ => (k.c.layer_02, k.c.border_weak, k.c.text_muted),
    }
}

pub(super) fn session_display_title(s: &UiState, run: &MaoRun) -> String {
    if !run.coder_asid.is_empty() && !run.coder_asid.starts_with("new-") {
        // The live session includes renames made on App or another Desktop.
        // A run's original title is only a fallback for legacy internal labels.
        if let Some(info) = s.session_by_id(&run.coder_asid) {
            let t = info.title.trim();
            if !t.is_empty()
                && t != run.coder_asid
                && !t.starts_with("[Shepherd ")
                && !t.starts_with("[MAO ")
            {
                return t.to_string();
            }
        }
        if let Some(preserved) = s
            .orchestration
            .preserved_titles
            .get(&run.coder_asid)
            .map(String::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty() && *t != run.coder_asid)
        {
            return preserved.to_string();
        }
    }
    concise_excerpt(&run.goal, 64)
}

pub(super) fn route_badge_el(
    k: &Kit,
    decision: &MaoRouteDecision,
    language: Language,
) -> Option<El> {
    let (label, fg) = if decision.action == "switch" {
        (tr_ref(language, "Auto-switched"), k.c.warning.fg)
    } else if decision.skip_review || decision.action == "direct_fast" {
        (tr_ref(language, "Fast path"), k.c.success.fg)
    } else if decision.cache_warm {
        (tr_ref(language, "Warm cache"), k.c.info.fg)
    } else {
        return None;
    };
    Some(
        row()
            .h(20.0)
            .px(6.0)
            .center_y()
            .radius(k.radius.sm)
            .fill(k.c.layer_02)
            .border(1.0, k.c.border_weak.alpha(0.6))
            .child(text(label).font(k.ty.small_medium).color(fg).single_line()),
    )
}

fn short_candidate_model(model: &str) -> String {
    let tail = model.rsplit('/').next().unwrap_or(model).trim();
    if tail.is_empty() {
        return String::new();
    }
    readable_catalog_id(tail)
}

pub(super) fn candidate_health_strip(
    s: &UiState,
    k: &Kit,
    candidates: &[MaoCandidateStatus],
    key_prefix: &str,
) -> Option<El> {
    if candidates.is_empty() {
        return None;
    }
    let agents_with_model: std::collections::HashSet<String> = candidates
        .iter()
        .filter(|c| c.model.as_deref().is_some_and(|m| !m.trim().is_empty()))
        .map(|c| c.agent.to_ascii_lowercase())
        .collect();
    let mut seen_labels = std::collections::HashSet::new();
    let mut filtered = Vec::new();
    for c in candidates {
        let has_model = c.model.as_deref().is_some_and(|m| !m.trim().is_empty());
        if !has_model && agents_with_model.contains(&c.agent.to_ascii_lowercase()) {
            continue;
        }
        let agent_label = s.agent_name(&c.agent);
        let label = match c.model.as_deref().map(short_candidate_model) {
            Some(m) if !m.is_empty() => format!("{agent_label} · {m}"),
            _ => agent_label,
        };
        if seen_labels.insert(label.to_ascii_lowercase()) {
            filtered.push((c, label));
        }
    }
    if filtered.is_empty() {
        return None;
    }
    let mut strip = row()
        .key(format!("mao-health-{key_prefix}"))
        .w_full()
        .gap(6.0)
        .flex_wrap()
        .center_y();
    for (idx, (c, label)) in filtered.into_iter().take(6).enumerate() {
        let dot = match c.health.as_str() {
            "healthy" => k.c.success.icon,
            "exhausted" => k.c.warning.icon,
            _ => k.c.text_faint,
        };
        strip = strip.child(
            row()
                .key(format!("mao-cand-{key_prefix}-{idx}"))
                .h(22.0)
                .px(8.0)
                .gap(5.0)
                .center_y()
                .radius(k.radius.md)
                .fill(k.c.layer_02)
                .child(el().size(6.0, 6.0).radius(3.0).fill(dot))
                .child(agents::mark(&c.agent, 11.0, s.dark))
                .child(
                    text(label)
                        .font(k.ty.small)
                        .color(if c.health == "healthy" {
                            k.c.text_base
                        } else {
                            k.c.text_faint
                        })
                        .single_line(),
                ),
        );
    }
    Some(strip)
}

pub(super) fn advisor_box_el(
    s: &UiState,
    k: &Kit,
    run: &MaoRun,
    language: Language,
    key_prefix: &str,
) -> Option<El> {
    if !run.advisor_running && run.advisor_summary.is_empty() {
        return None;
    }
    let adv_name = run
        .advisor_agent
        .as_deref()
        .map(|a| s.agent_name(a))
        .unwrap_or_else(|| tr(language, "Advisor"));
    let mut header = row()
        .w_full()
        .gap(6.0)
        .center_y()
        .child(
            el().size(6.0, 6.0)
                .radius(3.0)
                .fill(if run.advisor_running {
                    k.c.text_accent
                } else {
                    k.c.info.icon
                }),
        )
        .children(
            run.advisor_agent
                .as_deref()
                .map(|a| agents::mark(a, 12.0, s.dark)),
        )
        .child(
            text(format!("{} · {adv_name}", tr_ref(language, "Advisor")))
                .font(k.ty.small_medium)
                .color(k.c.text_base)
                .grow(1.0),
        );
    if let Some(ref adv_asid) = run.advisor_asid {
        if !adv_asid.is_empty() && !adv_asid.starts_with("new-") {
            let jump = adv_asid.clone();
            let parent = (!run.coder_asid.is_empty() && !run.coder_asid.starts_with("new-"))
                .then(|| run.coder_asid.clone());
            let agent = run.advisor_agent.clone();
            header = header.child(
                Button::new(tr_ref(language, "Enter session"))
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut UiState| {
                        s.remember_subagent_context_with_agent(
                            &jump,
                            parent.as_deref(),
                            agent.as_deref(),
                        );
                        s.open_session(&jump);
                    })
                    .build(k)
                    .key(format!("mao-adv-open-{key_prefix}")),
            );
        }
    }
    Some(
        col()
            .key(format!("mao-advisor-{key_prefix}"))
            .w_full()
            .px(10.0)
            .py(8.0)
            .gap(5.0)
            .radius(k.radius.md)
            .fill(k.c.layer_02)
            .border(1.0, k.c.info.icon.alpha(0.35))
            .child(header)
            .child(
                if run.advisor_running && run.advisor_summary.trim().is_empty() {
                    text(tr(language, "Advisor consulting…"))
                        .font(k.ty.small)
                        .color(k.c.text_muted)
                        .wrap()
                        .w_full()
                } else {
                    mao_summary_markdown(
                        k,
                        &format!("mao-advisor-md-{key_prefix}"),
                        run.advisor_summary.trim(),
                    )
                },
            ),
    )
}

pub(super) fn mao_summary_markdown(k: &Kit, key: &str, body: &str) -> El {
    let highlights: Vec<_> = super::parts::prose_accents(body, k)
        .into_iter()
        .map(|(range, paint)| (vec![range], paint))
        .collect();
    let style = super::parts::message_style(k)
        .body_font(k.ty.small.lh(k.ty.small.size * 1.62))
        .table_cell_padding(10.0, 7.0)
        .table_margin(10.0, 12.0)
        .code_block(k.c.layer_02, k.c.border_muted.alpha(0.45))
        .code_block_padding(12.0, 10.0)
        .code_margin(8.0, 8.0);
    super::parts::configure_markdown_links(rune_kit::Markdown::new(body), k)
        .highlights(highlights)
        .style(style)
        .selectable(true)
        .on_link_tx(|s: &mut UiState, url: &str, tx: &mut rune::Tx| {
            super::parts::open_markdown_link(s, url, tx);
        })
        .build(k)
        .key(key.to_string())
        .w_full()
}

pub(super) fn full_or_saved_coder_summary<'a>(
    s: &'a UiState,
    run: &'a MaoRun,
) -> std::borrow::Cow<'a, str> {
    let saved = run.coder_summary.trim();
    if !run.is_active() && (saved.ends_with('…') || saved.ends_with("...")) {
        let prefix = saved
            .trim_end_matches('…')
            .trim_end_matches("...")
            .trim_end();
        if prefix.chars().count() >= 40 {
            if let Some((_, full)) = latest_assistant_entry(&s.timelines, &run.coder_asid) {
                let full_trimmed = full.trim();
                if full_trimmed.starts_with(prefix) && full_trimmed.len() > saved.len() {
                    return std::borrow::Cow::Owned(concise_excerpt(full_trimmed, 4000));
                }
            }
        }
    }
    std::borrow::Cow::Borrowed(saved)
}

pub(super) fn format_elapsed_short(created_ms: u64, now: u64) -> Option<String> {
    if created_ms == 0 || now <= created_ms {
        return None;
    }
    let secs = (now - created_ms) / 1000;
    if secs < 5 {
        return None;
    }
    if secs < 60 {
        Some(format!("{secs}s"))
    } else if secs < 3600 {
        let mins = secs / 60;
        let rem = secs % 60;
        if rem == 0 {
            Some(format!("{mins}m"))
        } else {
            Some(format!("{mins}m {rem}s"))
        }
    } else {
        let hrs = secs / 3600;
        let mins = (secs % 3600) / 60;
        Some(format!("{hrs}h {mins}m"))
    }
}

pub(super) fn role_model_short(s: &UiState, role: &MaoRole) -> Option<String> {
    let m = role.model.as_ref()?;
    let display = catalog_for_agent(s, &role.agent)
        .and_then(|v| catalog_model_info(v, m))
        .map(|i| i.name.as_str());
    let name = format_model_name(m, "", display);
    if name.trim().is_empty() {
        return None;
    }
    Some(match m.variant.as_deref() {
        Some(v) if !v.trim().is_empty() => format!("{name} · {}", readable_catalog_id(v)),
        _ => name,
    })
}

pub(super) fn open_run_inspector(s: &mut UiState, run_id: &str) {
    s.orchestration.selected_run = Some(run_id.to_string());
    s.orchestration.finding_severity_filter = None;
    s.open_plugin_drawer("mao");
}

pub fn session_banner(s: &UiState, k: &Kit) -> Option<El> {
    let current_asid = s.selected.as_deref()?;
    session_banner_for(s, k, current_asid, false)
}

fn grok_window_applies_bare(window_id: &str, target_bare: Option<&str>) -> bool {
    let wid = window_id.trim().to_ascii_lowercase();
    if !matches!(
        wid.as_str(),
        "grok-api" | "grok-auto" | "cursor-api" | "cursor-auto"
    ) {
        return true;
    }
    let Some(bare) = target_bare.map(str::trim).filter(|m| !m.is_empty()) else {
        return true;
    };
    let is_auto = bare == "auto"
        || bare == "default"
        || bare.starts_with("auto[")
        || bare.starts_with("composer");
    if wid == "grok-auto" || wid == "cursor-auto" {
        is_auto
    } else {
        !is_auto
    }
}

fn bucket_json_exhausted_reason(
    bucket: &serde_json::Value,
    target_bare: Option<&str>,
) -> Option<String> {
    if bucket
        .get("spend_control_reached")
        .and_then(|v| v.as_bool())
        == Some(true)
    {
        return Some(
            bucket
                .get("limit_reached_reason")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| "spend control limit reached".into()),
        );
    }
    if let Some(reason) = bucket
        .get("limit_reached_reason")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        return Some(reason.to_string());
    }
    if bucket
        .pointer("/individual_limit/remaining_percent")
        .and_then(|v| v.as_f64())
        .is_some_and(|pct| pct <= 0.5)
    {
        return Some("individual quota exhausted".into());
    }
    let is_grok = bucket
        .get("id")
        .and_then(|v| v.as_str())
        .is_some_and(|id| id.eq_ignore_ascii_case("grok") || id.eq_ignore_ascii_case("cursor"));
    if let Some(windows) = bucket.get("windows").and_then(|v| v.as_array()) {
        for w in windows {
            let wid = w.get("id").and_then(|v| v.as_str()).unwrap_or("");
            if is_grok && !grok_window_applies_bare(wid, target_bare) {
                continue;
            }
            let label = w
                .get("label")
                .and_then(|v| v.as_str())
                .or_else(|| (!wid.is_empty()).then_some(wid))
                .unwrap_or("quota");
            if w.get("remaining")
                .and_then(|v| v.as_f64())
                .is_some_and(|r| r <= 0.0)
            {
                return Some(format!("rate window `{label}` exhausted"));
            }
            if let (Some(used), Some(cap)) = (
                w.get("used").and_then(|v| v.as_f64()),
                w.get("limit").and_then(|v| v.as_f64()),
            ) {
                if cap > 0.0 && used >= cap {
                    return Some(format!("rate window `{label}` reached 100%"));
                }
            }
            if w.get("unit")
                .and_then(|v| v.as_str())
                .is_some_and(|u| u.eq_ignore_ascii_case("percent"))
                && w.get("used")
                    .and_then(|v| v.as_f64())
                    .is_some_and(|u| u >= 99.5)
            {
                return Some(format!("rate window `{label}` reached 100%"));
            }
        }
    }
    None
}

fn antigravity_chat_bucket_group(id: &str) -> Option<&'static str> {
    if id == "antigravity-gemini" || id.starts_with("antigravity-gemini-") {
        Some("gemini")
    } else if id == "antigravity-3p"
        || id.starts_with("antigravity-3p-")
        || id.starts_with("antigravity-claude")
    {
        Some("3p")
    } else {
        None
    }
}

fn antigravity_model_chat_group(bare: &str) -> Option<&'static str> {
    if bare.starts_with("gemini") || bare.starts_with("orchestrator") {
        Some("gemini")
    } else if bare.starts_with("claude") || bare.starts_with("gpt") {
        Some("3p")
    } else {
        None
    }
}

fn provider_scoped_bucket(id: &str) -> Option<&str> {
    let id = id.trim();
    if matches!(
        id,
        "nexus-fireworks" | "pi-fireworks" | "fireworks" | "fireworks-ai"
    ) {
        Some("fireworks")
    } else if matches!(id, "opencode-go" | "opencode") {
        Some("opencode-go")
    } else if matches!(id, "github-copilot" | "pi-github-copilot") {
        Some("github-copilot")
    } else if matches!(id, "openai-codex" | "pi-openai-codex") {
        Some("openai-codex")
    } else if id == "deepseek"
        || id.starts_with("deepseek-")
        || id == "pi-deepseek"
        || id.starts_with("pi-deepseek")
    {
        Some("deepseek")
    } else if let Some(rest) = id.strip_prefix("pi-") {
        (!rest.is_empty()).then_some(rest)
    } else {
        None
    }
}

fn model_provider_family(provider_id: &str) -> &str {
    let provider = provider_id.trim();
    if provider.eq_ignore_ascii_case("nexus-fireworks")
        || provider.eq_ignore_ascii_case("fireworks")
        || provider.eq_ignore_ascii_case("fireworks-ai")
        || provider.eq_ignore_ascii_case("fireworks-azure")
    {
        "fireworks"
    } else if provider.eq_ignore_ascii_case("opencode-go")
        || provider.eq_ignore_ascii_case("opencode")
    {
        "opencode-go"
    } else if provider.eq_ignore_ascii_case("copilot")
        || provider.eq_ignore_ascii_case("github-copilot")
    {
        "github-copilot"
    } else if provider.eq_ignore_ascii_case("openai-codex")
        || provider.eq_ignore_ascii_case("codex")
        || provider.eq_ignore_ascii_case("openai")
    {
        "openai-codex"
    } else if provider.eq_ignore_ascii_case("deepseek") {
        "deepseek"
    } else {
        provider
    }
}

fn bucket_json_provider_ids(bucket: &serde_json::Value) -> Vec<&str> {
    bucket
        .get("provider_ids")
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn is_provider_scoped_bucket_json(bucket: &serde_json::Value) -> bool {
    !bucket_json_provider_ids(bucket).is_empty()
        || bucket
            .get("id")
            .and_then(|v| v.as_str())
            .is_some_and(|id| provider_scoped_bucket(id).is_some())
}

fn bucket_json_matches_provider(bucket: &serde_json::Value, provider_id: &str) -> bool {
    let provider = provider_id.trim();
    if provider.is_empty() {
        return false;
    }
    let declared = bucket_json_provider_ids(bucket);
    if !declared.is_empty() {
        let family = model_provider_family(provider);
        return declared
            .iter()
            .any(|pid| pid.eq_ignore_ascii_case(provider) || pid.eq_ignore_ascii_case(family));
    }
    bucket
        .get("id")
        .and_then(|v| v.as_str())
        .and_then(provider_scoped_bucket)
        .is_some_and(|family| provider_family_matches(family, provider))
}

fn model_target_provider(model: &ModelRef) -> Option<&str> {
    let provider = model.provider_id.trim();
    if !provider.is_empty() {
        return Some(provider);
    }
    model
        .model_id
        .split_once('/')
        .map(|(prefix, _)| prefix.trim())
        .filter(|prefix| !prefix.is_empty())
}

fn provider_family_matches(family: &str, provider_id: &str) -> bool {
    let provider = provider_id.trim();
    if provider.is_empty() {
        return false;
    }
    let eq = |expected: &str| provider.eq_ignore_ascii_case(expected);
    if family.eq_ignore_ascii_case("fireworks") {
        eq("nexus-fireworks") || eq("fireworks") || eq("fireworks-ai") || eq("fireworks-azure")
    } else if family.eq_ignore_ascii_case("opencode-go") {
        eq("opencode-go") || eq("opencode")
    } else if family.eq_ignore_ascii_case("github-copilot") {
        eq("copilot") || eq("github-copilot")
    } else if family.eq_ignore_ascii_case("openai-codex") {
        eq("openai-codex") || eq("codex") || eq("openai")
    } else if family.eq_ignore_ascii_case("deepseek") {
        eq("deepseek")
    } else {
        provider.eq_ignore_ascii_case(family)
    }
}

pub(crate) fn agent_min_remaining_pct(
    s: &UiState,
    agent_id: &str,
    model: Option<&ModelRef>,
) -> Option<f64> {
    let raw = s.account_limits.get(agent_id)?.as_ref()?;
    if raw.get("status").and_then(|v| v.as_str()) != Some("available") {
        return None;
    }
    let ordinary_allowed = raw.get("ordinary_usage_allowed").and_then(|v| v.as_bool());
    let buckets = raw.get("limits").and_then(|v| v.as_array())?;
    let all_provider_scoped =
        !buckets.is_empty() && buckets.iter().all(is_provider_scoped_bucket_json);
    if !all_provider_scoped && ordinary_allowed == Some(false) {
        return Some(0.0);
    }
    if buckets.is_empty() {
        return None;
    }
    let target_bare = model
        .map(|m| {
            m.model_id
                .rsplit('/')
                .next()
                .unwrap_or(&m.model_id)
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|m| !m.is_empty());
    let target_provider = model.and_then(model_target_provider);
    let all_agy = buckets.iter().all(|b| {
        b.get("id")
            .and_then(|v| v.as_str())
            .is_some_and(|id| id.starts_with("antigravity-"))
    });
    let agy_group = target_bare
        .as_deref()
        .and_then(antigravity_model_chat_group);
    let mut bucket_pcts: Vec<f64> = Vec::new();
    for bucket in buckets {
        let bucket_id = bucket.get("id").and_then(|v| v.as_str()).unwrap_or("");
        if all_agy {
            let Some(chat_group) = antigravity_chat_bucket_group(bucket_id) else {
                continue;
            };
            if let Some(wanted) = agy_group {
                if chat_group != wanted {
                    continue;
                }
            }
        } else if all_provider_scoped {
            if let Some(provider) = target_provider {
                if !bucket_json_matches_provider(bucket, provider) {
                    continue;
                }
            }
        } else if let (Some(limit_model), Some(target)) = (
            bucket
                .get("model_id")
                .and_then(|v| v.as_str())
                .map(|m| {
                    m.rsplit('/')
                        .next()
                        .unwrap_or(m)
                        .trim()
                        .to_ascii_lowercase()
                })
                .filter(|m| !m.is_empty()),
            target_bare.as_deref(),
        ) {
            if limit_model != target
                && !limit_model.contains(target)
                && !target.contains(&limit_model)
            {
                continue;
            }
        }
        let mut bucket_min: Option<f64> = None;
        let mut observe = |pct: f64| {
            let clamped = pct.clamp(0.0, 100.0);
            bucket_min = Some(match bucket_min {
                Some(cur) => cur.min(clamped),
                None => clamped,
            });
        };
        if let Some(pct) = bucket
            .pointer("/individual_limit/remaining_percent")
            .and_then(|v| v.as_f64())
        {
            observe(pct);
        }
        let is_grok =
            bucket_id.eq_ignore_ascii_case("grok") || bucket_id.eq_ignore_ascii_case("cursor");
        if let Some(windows) = bucket.get("windows").and_then(|v| v.as_array()) {
            for w in windows {
                let wid = w.get("id").and_then(|v| v.as_str()).unwrap_or("");
                if is_grok && !grok_window_applies_bare(wid, target_bare.as_deref()) {
                    continue;
                }
                if w.get("unit")
                    .and_then(|v| v.as_str())
                    .is_some_and(|u| u.eq_ignore_ascii_case("percent"))
                {
                    if let Some(rem) = w.get("remaining").and_then(|v| v.as_f64()) {
                        observe(rem);
                    } else if let Some(used) = w.get("used").and_then(|v| v.as_f64()) {
                        observe(100.0 - used);
                    }
                }
            }
        }
        if let Some(pct) = bucket_min {
            bucket_pcts.push(pct);
        }
    }
    if bucket_pcts.is_empty() {
        return None;
    }
    // Independent multi-group pools (Antigravity chat groups, Pi provider
    // buckets) report the best available group when no specific group/provider
    // is pinned; single-account agents always report the tightest constraint.
    let independent_unpinned =
        (all_agy && agy_group.is_none()) || (all_provider_scoped && target_provider.is_none());
    let pct = if independent_unpinned {
        bucket_pcts.into_iter().reduce(f64::max)?
    } else {
        bucket_pcts.into_iter().reduce(f64::min)?
    };
    if all_provider_scoped
        && target_provider.is_none()
        && pct <= 0.0
        && ordinary_allowed == Some(true)
    {
        return None;
    }
    Some(pct)
}

pub(crate) fn agent_limits_exhausted(
    s: &UiState,
    agent_id: &str,
    model: Option<&ModelRef>,
) -> Option<String> {
    let raw = s.account_limits.get(agent_id)?.as_ref()?;
    if raw.get("status").and_then(|v| v.as_str()) != Some("available") {
        return None;
    }
    let ordinary_allowed = raw.get("ordinary_usage_allowed").and_then(|v| v.as_bool());
    let buckets = raw.get("limits").and_then(|v| v.as_array())?;
    let all_provider_scoped =
        !buckets.is_empty() && buckets.iter().all(is_provider_scoped_bucket_json);
    if !all_provider_scoped && ordinary_allowed == Some(false) {
        return Some("account usage limit reached".into());
    }
    if buckets.is_empty() {
        return None;
    }
    let target_bare = model
        .map(|m| {
            m.model_id
                .rsplit('/')
                .next()
                .unwrap_or(&m.model_id)
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|m| !m.is_empty());
    let target_provider = model.and_then(model_target_provider);
    let all_agy = buckets.iter().all(|b| {
        b.get("id")
            .and_then(|v| v.as_str())
            .is_some_and(|id| id.starts_with("antigravity-"))
    });
    if all_agy {
        let chat_buckets: Vec<_> = buckets
            .iter()
            .filter(|b| {
                b.get("id")
                    .and_then(|v| v.as_str())
                    .is_some_and(|id| antigravity_chat_bucket_group(id).is_some())
            })
            .collect();
        if chat_buckets.is_empty() {
            return None;
        }
        if let Some(wanted) = target_bare
            .as_deref()
            .and_then(antigravity_model_chat_group)
        {
            let matching: Vec<_> = chat_buckets
                .iter()
                .copied()
                .filter(|b| {
                    b.get("id")
                        .and_then(|v| v.as_str())
                        .and_then(antigravity_chat_bucket_group)
                        == Some(wanted)
                })
                .collect();
            if matching.is_empty() {
                return None;
            }
            let reasons: Vec<_> = matching
                .iter()
                .filter_map(|b| bucket_json_exhausted_reason(b, target_bare.as_deref()))
                .collect();
            return (reasons.len() == matching.len())
                .then(|| reasons.into_iter().next())
                .flatten();
        }
        let reasons: Vec<_> = chat_buckets
            .iter()
            .filter_map(|b| bucket_json_exhausted_reason(b, target_bare.as_deref()))
            .collect();
        return (reasons.len() == chat_buckets.len())
            .then(|| reasons.into_iter().next())
            .flatten();
    }
    if all_provider_scoped {
        if let Some(provider) = target_provider {
            let matching: Vec<_> = buckets
                .iter()
                .filter(|b| bucket_json_matches_provider(b, provider))
                .collect();
            if matching.is_empty() {
                return None;
            }
            let reasons: Vec<_> = matching
                .iter()
                .filter_map(|b| bucket_json_exhausted_reason(b, target_bare.as_deref()))
                .collect();
            return (reasons.len() == matching.len())
                .then(|| reasons.into_iter().next())
                .flatten();
        }
        if ordinary_allowed == Some(true) {
            return None;
        }
        let reasons: Vec<_> = buckets
            .iter()
            .filter_map(|b| bucket_json_exhausted_reason(b, target_bare.as_deref()))
            .collect();
        return (reasons.len() == buckets.len())
            .then(|| reasons.into_iter().next())
            .flatten();
    }

    for bucket in buckets {
        if let (Some(limit_model), Some(target)) = (
            bucket
                .get("model_id")
                .and_then(|v| v.as_str())
                .map(|m| {
                    m.rsplit('/')
                        .next()
                        .unwrap_or(m)
                        .trim()
                        .to_ascii_lowercase()
                })
                .filter(|m| !m.is_empty()),
            target_bare.as_deref(),
        ) {
            if limit_model != target
                && !limit_model.contains(target)
                && !target.contains(&limit_model)
            {
                continue;
            }
        }
        if let Some(reason) = bucket_json_exhausted_reason(bucket, target_bare.as_deref()) {
            return Some(reason);
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchReasonKind {
    Quota,
    Auth,
    Manual,
}

const MAX_HANDOVER_HISTORY_PAGES: u16 = 64;

#[derive(Debug, Clone)]
pub struct PendingHandover {
    pub computer: String,
    pub source_asid: String,
    pub fallback: MaoRole,
    pub reason_kind: SwitchReasonKind,
    pub pages_loaded: u16,
    pub cursor_retries: u8,
}

#[derive(Debug, Clone)]
pub struct InFlightHandover {
    pub source_asid: String,
    pub prev_name: String,
    pub next_name: String,
    pub reason_kind: SwitchReasonKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoverCandidate {
    pub role: MaoRole,
    pub routable: bool,
}

pub fn is_auth_or_login_expired_error(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "failed to authenticate",
        "authentication failed",
        "login reached its time limit",
        "sign in again",
        "claude auth login",
        "claude setup-token",
        "not_authenticated",
        "not authenticated",
        "auth_required",
        "authentication required",
        "oauth token expired",
        "token has expired",
        "invalid_api_key",
        "invalid api key",
        "401 unauthorized",
    ];
    PATTERNS.iter().any(|needle| lower.contains(needle))
}

fn is_short_plain_cli_notice(text: &str) -> bool {
    let trimmed = text.trim();
    !trimmed.is_empty()
        && trimmed.chars().count() <= 360
        && trimmed.lines().count() <= 3
        && !trimmed.contains("```")
}

/// Unmistakable CLI / adapter auth-expiry notice emitted as a trailing `Text`
/// item on a session that settled to `Idle` (guarded against normal assistant
/// prose that merely discusses authentication or HTTP 401 bugs).
fn is_cli_auth_expiry_notice(text: &str) -> bool {
    if !is_short_plain_cli_notice(text) {
        return false;
    }
    let lower = text.trim().to_ascii_lowercase();
    lower.starts_with("failed to authenticate")
        || lower.starts_with("error: failed to authenticate")
        || lower.starts_with("authentication failed")
        || lower.starts_with("api error: 401")
        || lower.starts_with("not authenticated")
        || lower.starts_with("authentication required")
        || lower.contains("login reached its time limit")
        || lower.contains("claude auth login")
        || lower.contains("claude setup-token")
}

/// Unmistakable CLI quota-rejection banner emitted as a trailing `Text` item on
/// a session that settled to `Idle` (guarded against normal assistant prose
/// mentioning the word "quota" or "rate limit").
fn is_cli_quota_limit_notice(text: &str) -> bool {
    if !is_short_plain_cli_notice(text) {
        return false;
    }
    let lower = text.trim().to_ascii_lowercase();
    ((lower.contains("you've hit your ")
        || lower.contains("you have hit your ")
        || lower.contains("you've reached your ")
        || lower.contains("you have reached your ")
        || lower.contains("you've exceeded your "))
        && lower.contains(" limit"))
        || lower.contains(" limit · resets ")
        || lower.starts_with("usage limit reached")
        || lower.starts_with("rate limit exceeded")
}

/// Recognizable CLI / adapter auth or quota error chunk that should be stripped
/// from handover progress without discarding normal technical prose that happens
/// to mention words like "quota" or "401 unauthorized".
fn is_error_notice_text_chunk(text: &str) -> bool {
    if !is_short_plain_cli_notice(text) {
        return false;
    }
    if is_cli_auth_expiry_notice(text) || is_cli_quota_limit_notice(text) {
        return true;
    }
    let lower = text.trim().to_ascii_lowercase();
    (lower.starts_with("error:")
        || lower.starts_with("api error")
        || lower.starts_with("http 429")
        || lower.starts_with("http 401")
        || lower.starts_with("status 429")
        || lower.starts_with("status 401")
        || lower.starts_with("429 ")
        || lower.starts_with("401 ")
        || lower.starts_with("rate_limit_error")
        || lower.starts_with("insufficient_quota"))
        && (is_auth_or_login_expired_error(text)
            || muqun_gateway::orchestration::is_quota_or_capacity_error(text))
}

fn agent_limits_not_authenticated(s: &UiState, agent_id: &str) -> bool {
    let Some(limits) = s
        .account_limits
        .get(agent_id)
        .and_then(Option::as_ref)
        .or_else(|| {
            s.account_limits.iter().find_map(|(k, v)| {
                k.eq_ignore_ascii_case(agent_id)
                    .then_some(v.as_ref())
                    .flatten()
            })
        })
    else {
        return false;
    };
    limits.get("status").and_then(|v| v.as_str()) == Some("unavailable")
        && matches!(
            limits.get("reason").and_then(|v| v.as_str()),
            Some("not_authenticated" | "auth_required")
        )
}

fn latest_meaningful_assistant_progress_items(
    items: &[muqun_gateway::agents::TimelineItem],
) -> Option<(usize, String)> {
    let (last_valid_idx, last_item) = items.iter().enumerate().rev().find(|(_, item)| {
        if item.role != TimelineRole::Assistant {
            return false;
        }
        let AgentPart::Text { text } = &item.part else {
            return false;
        };
        let t = text.trim();
        !t.is_empty() && !is_error_notice_text_chunk(t)
    })?;
    let target_msg = &last_item.message_id;
    let mut combined = String::new();
    for item in &items[..=last_valid_idx] {
        if item.role == TimelineRole::Assistant && &item.message_id == target_msg {
            if let AgentPart::Text { text: chunk } = &item.part {
                let t = chunk.trim();
                if t.is_empty() || is_error_notice_text_chunk(t) {
                    continue;
                }
                if !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str(t);
            }
        }
    }
    let trimmed = combined.trim();
    (!trimmed.is_empty()).then(|| (last_valid_idx, trimmed.to_owned()))
}

fn collect_user_turns(items: &[muqun_gateway::agents::TimelineItem]) -> Vec<(usize, String)> {
    let mut turns: Vec<(String, usize, String)> = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        if item.role != TimelineRole::User {
            continue;
        }
        let AgentPart::Text { text } = &item.part else {
            continue;
        };
        let t = text.trim();
        if t.is_empty() {
            continue;
        }
        if !item.message_id.is_empty()
            && turns
                .last()
                .is_some_and(|(msg_id, _, _)| msg_id == &item.message_id)
        {
            if let Some((_, last_idx, body)) = turns.last_mut() {
                *last_idx = idx;
                body.push('\n');
                body.push_str(t);
            }
        } else {
            turns.push((item.message_id.clone(), idx, t.to_owned()));
        }
    }
    turns
        .into_iter()
        .map(|(_, idx, body)| (idx, body))
        .collect()
}

fn build_handover_conversation_context(
    items: &[muqun_gateway::agents::TimelineItem],
    fallback_title: &str,
    prev_name: &str,
) -> (String, String) {
    let user_turns = collect_user_turns(items);
    let latest_progress = latest_meaningful_assistant_progress_items(items);
    let default_goal = {
        let t = fallback_title.trim();
        if t.is_empty() {
            "Continue current development task".to_string()
        } else {
            t.to_string()
        }
    };

    if user_turns.is_empty() {
        let mut ctx = default_goal.clone();
        if let Some((_, prog)) = latest_progress {
            ctx.push_str(&format!(
                "\n\nLatest progress from {prev_name}:\n{}",
                concise_excerpt(&prog, 900)
            ));
        }
        return (default_goal, ctx);
    }

    let first_goal = concise_excerpt(&user_turns[0].1, 1200);
    if user_turns.len() == 1 {
        let (user_idx, _) = user_turns[0];
        let mut ctx = first_goal.clone();
        match latest_progress {
            Some((asst_idx, prog)) if asst_idx > user_idx => {
                ctx.push_str(&format!(
                    "\n\nLatest progress from {prev_name}:\n{}",
                    concise_excerpt(&prog, 900)
                ));
            }
            Some((_, prog)) => {
                ctx.push_str(&format!(
                    "\n\nPrior progress from {prev_name}:\n{}\n\nNote: {prev_name} stopped before completing the request above.",
                    concise_excerpt(&prog, 900)
                ));
            }
            None => {
                ctx.push_str(&format!(
                    "\n\nNote: {prev_name} stopped before producing a valid response to this request."
                ));
            }
        }
        return (first_goal, ctx);
    }

    let mut ctx = format!("Original task:\n{}", concise_excerpt(&user_turns[0].1, 600));
    let mid_slice = &user_turns[1..user_turns.len() - 1];
    if !mid_slice.is_empty() {
        let start = mid_slice.len().saturating_sub(4);
        ctx.push_str("\n\nFollow-up instructions & constraints:");
        for (_, mid_text) in &mid_slice[start..] {
            ctx.push_str(&format!("\n- {}", concise_excerpt(mid_text, 360)));
        }
    }

    let (last_user_idx, latest_user_text) = &user_turns[user_turns.len() - 1];
    let latest_unanswered = latest_progress
        .as_ref()
        .is_none_or(|(asst_idx, _)| *asst_idx < *last_user_idx);
    match (&latest_progress, latest_unanswered) {
        (Some((_, prog)), true) => {
            ctx.push_str(&format!(
                "\n\nPrior progress from {prev_name} (before latest request):\n{}",
                concise_excerpt(prog, 900)
            ));
            ctx.push_str(&format!(
                "\n\nLatest user request (unanswered — {prev_name} stopped before completing this request; address this next while respecting all earlier constraints):\n{}",
                concise_excerpt(latest_user_text, 1200)
            ));
        }
        (Some((_, prog)), false) => {
            ctx.push_str(&format!(
                "\n\nLatest user request:\n{}",
                concise_excerpt(latest_user_text, 1200)
            ));
            ctx.push_str(&format!(
                "\n\nLatest progress from {prev_name}:\n{}",
                concise_excerpt(prog, 900)
            ));
        }
        (None, _) => {
            ctx.push_str(&format!(
                "\n\nLatest user request (unanswered — {prev_name} stopped before completing this request):\n{}",
                concise_excerpt(latest_user_text, 1200)
            ));
        }
    }
    (first_goal, ctx)
}

fn is_session_running_turn(
    s: &UiState,
    asid: &str,
    info: &muqun_gateway::agents::AgentSessionInfo,
) -> bool {
    matches!(
        info.status,
        AgentSessionStatus::Busy | AgentSessionStatus::Retry
    ) || s.session_busy(asid)
}

fn session_switch_banner_reason(s: &UiState, asid: &str) -> Option<(SwitchReasonKind, String)> {
    if asid.is_empty() || asid.starts_with("new-") {
        return None;
    }
    let info = s.session_by_id(asid)?;
    if is_session_running_turn(s, asid, info) {
        return None;
    }
    if let Some(reason) = agent_limits_exhausted(s, &info.agent_id, info.model.as_ref()) {
        return Some((SwitchReasonKind::Quota, reason));
    }
    if agent_limits_not_authenticated(s, &info.agent_id) {
        return Some((
            SwitchReasonKind::Auth,
            tr(s.cfg.general.language, "Sign-in expired"),
        ));
    }
    if let Some(ref err) = info.error {
        if is_auth_or_login_expired_error(&err.message) {
            return Some((SwitchReasonKind::Auth, concise_excerpt(&err.message, 120)));
        }
        if err.status == Some(429)
            || muqun_gateway::orchestration::is_quota_or_capacity_error(&err.message)
        {
            return Some((SwitchReasonKind::Quota, concise_excerpt(&err.message, 120)));
        }
    }
    if let Some(tl) = s.timelines.get(asid) {
        // Inspect the trailing non-empty Text / Status item of the finished turn:
        // Claude CLI and native adapters surface expired OAuth login or CLI
        // rate-limit notices at the end of the timeline even when the session
        // settles back to `Idle`.
        if let Some((is_status_part, tail_text)) = tl.items.iter().rev().find_map(|item| {
            if item.role == TimelineRole::User {
                return Some((false, ""));
            }
            match &item.part {
                AgentPart::Status { text } if !text.trim().is_empty() => Some((true, text.trim())),
                AgentPart::Text { text } if !text.trim().is_empty() => Some((false, text.trim())),
                _ => None,
            }
        }) {
            if !tail_text.is_empty() {
                let is_failed = info.status == AgentSessionStatus::Failed;
                if if is_failed || is_status_part {
                    is_auth_or_login_expired_error(tail_text)
                } else {
                    is_cli_auth_expiry_notice(tail_text)
                } {
                    return Some((SwitchReasonKind::Auth, concise_excerpt(tail_text, 120)));
                }
                if if is_failed || is_status_part {
                    muqun_gateway::orchestration::is_quota_or_capacity_error(tail_text)
                } else {
                    is_cli_quota_limit_notice(tail_text)
                } {
                    return Some((SwitchReasonKind::Quota, concise_excerpt(tail_text, 120)));
                }
            }
        }
    }
    None
}

fn desktop_fallback_rank(agent: &str) -> u8 {
    match agent.trim().to_ascii_lowercase().as_str() {
        "codex" => 0,
        "opencode" => 1,
        "antigravity" => 2,
        "claude" => 3,
        "grok" | "cursor" => 4,
        "copilot" => 5,
        "fx" => 6,
        "deepseek" => 7,
        "pi" => 8,
        "qoder" => 9,
        _ => 10,
    }
}

fn role_remote_machine<'a>(s: &UiState, role: &'a MaoRole) -> Option<&'a str> {
    let m = role.machine.as_deref()?.trim();
    if m.is_empty() {
        return None;
    }
    let cur = s.current_computer();
    if m.eq_ignore_ascii_case(cur)
        || (cur == "local"
            && (m.eq_ignore_ascii_case("local")
                || m.eq_ignore_ascii_case("self")
                || (!s.hub_label.trim().is_empty() && m.eq_ignore_ascii_case(s.hub_label.trim()))
                || s.local_computer_name
                    .as_deref()
                    .is_some_and(|local| m.eq_ignore_ascii_case(local.trim()))))
    {
        None
    } else {
        Some(m)
    }
}

fn is_remote_machine_routable_for_session(
    s: &UiState,
    asid: Option<&str>,
    role: &MaoRole,
    remote_machine: &str,
) -> bool {
    if !plugin_enabled(s) || !gateway_dispatch_available(s) {
        return false;
    }
    if !settings_view::agent_supports_remote_peer_session(&role.agent) {
        return false;
    }
    if let Some(id) = asid {
        let has_cwd = s
            .session_by_id(id)
            .and_then(|i| i.directory.as_deref())
            .is_some_and(|d| !d.trim().is_empty());
        if !has_cwd {
            return false;
        }
    }
    if !s.peers.is_empty() {
        let peer_ok = s.peers.iter().any(|p| {
            !p.current
                && p.reachable
                && !p.revoked
                && (p.name.eq_ignore_ascii_case(remote_machine)
                    || p.server_id.eq_ignore_ascii_case(remote_machine))
        });
        if !peer_ok {
            return false;
        }
    }
    true
}

fn is_local_role_healthy(s: &UiState, agent: &str, model: Option<&ModelRef>) -> bool {
    s.agents
        .iter()
        .any(|a| a.id.eq_ignore_ascii_case(agent) && Standing::of(a) == Standing::Usable)
        && agent_limits_exhausted(s, agent, model).is_none()
        && !agent_limits_not_authenticated(s, agent)
}

/// Ordered candidate agents for the "Continue with another agent" menu on
/// `asid` (configured `shepherd_pool` first, then `agent_pool`, then other
/// attached usable agents on this computer). Unroutable remote pool entries
/// remain visible as `routable: false` so menus render them disabled rather
/// than silently dropping or rerouting them to the local machine.
pub fn handover_menu_candidates_for_session(
    s: &UiState,
    asid: Option<&str>,
    current_agent: &str,
) -> Vec<HandoverCandidate> {
    let mut out: Vec<HandoverCandidate> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    let pools = [&s.cfg.ui.mao.shepherd_pool, &s.cfg.ui.mao.agent_pool];
    for pool in pools {
        for entry in pool {
            let agent_trimmed = entry.agent.trim();
            if agent_trimmed.is_empty() {
                continue;
            }
            let role = MaoRole {
                agent: agent_trimmed.to_owned(),
                model: entry.model.clone(),
                machine: entry.machine.clone(),
            };
            let remote = role_remote_machine(s, &role);
            if remote.is_none() && agent_trimmed.eq_ignore_ascii_case(current_agent) {
                continue;
            }
            let routable = match remote {
                Some(remote_m) => is_remote_machine_routable_for_session(s, asid, &role, remote_m),
                None => {
                    if !is_local_role_healthy(s, agent_trimmed, entry.model.as_ref()) {
                        continue;
                    }
                    true
                }
            };
            let dedup_key = match remote {
                Some(m) => format!(
                    "{}@{}",
                    agent_trimmed.to_ascii_lowercase(),
                    m.to_ascii_lowercase()
                ),
                None => agent_trimmed.to_ascii_lowercase(),
            };
            if seen_keys.insert(dedup_key) {
                out.push(HandoverCandidate { role, routable });
            }
        }
    }
    let mut extra: Vec<(u8, u8, String)> = Vec::new();
    for agent in usable_agents(s) {
        if agent.id.eq_ignore_ascii_case(current_agent) {
            continue;
        }
        let lower = agent.id.to_ascii_lowercase();
        if seen_keys.contains(&lower) {
            continue;
        }
        if agent_limits_exhausted(s, &agent.id, None).is_some()
            || agent_limits_not_authenticated(s, &agent.id)
        {
            continue;
        }
        let low_tier = match agent_min_remaining_pct(s, &agent.id, None) {
            Some(pct) if pct < 5.0 => 1,
            _ => 0,
        };
        extra.push((low_tier, desktop_fallback_rank(&agent.id), agent.id));
    }
    extra.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (_, _, agent) in extra {
        if seen_keys.insert(agent.to_ascii_lowercase()) {
            out.push(HandoverCandidate {
                role: MaoRole {
                    agent,
                    model: None,
                    machine: None,
                },
                routable: true,
            });
        }
    }
    // Stable-partition routable candidates ahead of disabled unroutable remote
    // pool entries so `.take(4)` in context menus never hides healthy local
    // fallbacks behind offline remotes.
    out.sort_by_key(|c| !c.routable);
    out
}

/// Ordered healthy and routable alternative agents that can take over
/// `current_agent`'s session right now.
#[cfg(test)]
pub fn available_handover_roles(s: &UiState, current_agent: &str) -> Vec<MaoRole> {
    handover_menu_candidates_for_session(s, None, current_agent)
        .into_iter()
        .filter(|c| c.routable)
        .map(|c| c.role)
        .collect()
}

pub fn handover_role_menu_label(s: &UiState, role: &MaoRole) -> String {
    let name = s.agent_name(&role.agent);
    let base = match role
        .model
        .as_ref()
        .map(|m| format_model_name(m, "Default", None))
        .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("Default"))
    {
        Some(model) => format!("{name} · {model}"),
        None => name,
    };
    match role_remote_machine(s, role) {
        Some(remote_m) => format!("{base} · @{}", s.computer_short_name(remote_m)),
        None => base,
    }
}

pub fn next_healthy_fallback_role_for(
    s: &UiState,
    asid: Option<&str>,
    current_agent: &str,
) -> Option<MaoRole> {
    if let Some(diff) = handover_menu_candidates_for_session(s, asid, current_agent)
        .into_iter()
        .find(|c| c.routable)
    {
        return Some(diff.role);
    }
    // Same-agent alternative model in configured pools (e.g. Fable -> Sonnet).
    for pool in [&s.cfg.ui.mao.shepherd_pool, &s.cfg.ui.mao.agent_pool] {
        for entry in pool {
            if !entry.agent.eq_ignore_ascii_case(current_agent) {
                continue;
            }
            let role = MaoRole {
                agent: entry.agent.clone(),
                model: entry.model.clone(),
                machine: entry.machine.clone(),
            };
            let ok = match role_remote_machine(s, &role) {
                Some(remote_m) => is_remote_machine_routable_for_session(s, asid, &role, remote_m),
                None => is_local_role_healthy(s, &entry.agent, entry.model.as_ref()),
            };
            if ok {
                return Some(role);
            }
        }
    }
    None
}

pub fn next_healthy_fallback_role(s: &UiState, current_agent: &str) -> Option<MaoRole> {
    next_healthy_fallback_role_for(s, None, current_agent)
}

pub fn switch_session_to_fallback(s: &mut UiState, asid: &str) {
    let Some(info) = s.session_by_id(asid).cloned() else {
        return;
    };
    if is_session_running_turn(s, asid, &info) {
        s.notify(
            ToastLevel::Warning,
            tr(
                s.cfg.general.language,
                "Stop the current turn before handing over",
            ),
            None,
        );
        return;
    }
    let kind = session_switch_banner_reason(s, asid)
        .map(|(k, _)| k)
        .unwrap_or(SwitchReasonKind::Quota);
    let Some(fallback) = next_healthy_fallback_role_for(s, Some(asid), &info.agent_id) else {
        s.notify(
            ToastLevel::Warning,
            tr(s.cfg.general.language, "No backup agent available"),
            None,
        );
        return;
    };
    switch_session_to_role(s, asid, fallback, kind);
}

fn agent_supports_earlier_on(s: &UiState, computer: &str, agent_id: &str) -> Option<bool> {
    s.agents_for_computer(computer)
        .iter()
        .find(|agent| agent.id.eq_ignore_ascii_case(agent_id))
        .and_then(|agent| {
            agent
                .features
                .extra
                .get("timelineEarlier")
                .and_then(serde_json::Value::as_bool)
        })
}

fn timeline_ready_for_handover(s: &UiState, computer: &str, asid: &str, agent_id: &str) -> bool {
    s.timelines.get(asid).is_some_and(|tl| {
        tl.earlier_exhausted
            || (!tl.items.is_empty()
                && agent_supports_earlier_on(s, computer, agent_id) == Some(false))
    })
}

pub fn is_pending_handover_session(s: &UiState, computer: &str, asid: &str) -> bool {
    let comp = crate::config::normalize_active_computer(computer);
    s.orchestration
        .pending_handover
        .as_ref()
        .is_some_and(|p| p.computer == comp && p.source_asid == asid)
}

fn request_next_handover_earlier_page(s: &mut UiState, asid: &str) {
    let already_loading = s.timelines.get(asid).is_some_and(|tl| tl.loading_earlier);
    if !already_loading {
        if let Some(tl) = s.timelines.get_mut(asid) {
            tl.loading_earlier = true;
        }
        s.send(Command::LoadEarlier(AgentSessionId(asid.to_owned())));
    }
}

fn validate_handover_preconditions(
    s: &mut UiState,
    asid: &str,
    info: &muqun_gateway::agents::AgentSessionInfo,
    fallback: &MaoRole,
) -> bool {
    if is_session_running_turn(s, asid, info) {
        s.notify(
            ToastLevel::Warning,
            tr(
                s.cfg.general.language,
                "Stop the current turn before handing over",
            ),
            None,
        );
        return false;
    }
    if let Some(remote_m) = role_remote_machine(s, fallback) {
        if !is_remote_machine_routable_for_session(s, Some(asid), fallback, remote_m)
            || info
                .directory
                .as_deref()
                .map(str::trim)
                .unwrap_or_default()
                .is_empty()
        {
            s.notify(
                ToastLevel::Warning,
                tr(
                    s.cfg.general.language,
                    "Cannot route handover to target computer",
                ),
                Some(format!("@{}", s.computer_short_name(remote_m))),
            );
            return false;
        }
    } else if !s
        .agents
        .iter()
        .any(|a| a.id.eq_ignore_ascii_case(&fallback.agent) && Standing::of(a) == Standing::Usable)
    {
        s.notify(
            ToastLevel::Warning,
            tr(s.cfg.general.language, "No backup agent available"),
            Some(s.agent_name(&fallback.agent)),
        );
        return false;
    }
    true
}

pub fn switch_session_to_role(
    s: &mut UiState,
    asid: &str,
    fallback: MaoRole,
    reason_kind: SwitchReasonKind,
) {
    let cur_comp = crate::config::normalize_active_computer(s.current_computer());
    let Some(info) = s
        .session_by_id(asid)
        .or_else(|| s.session_on_computer(&cur_comp, asid))
        .cloned()
    else {
        return;
    };
    if !validate_handover_preconditions(s, asid, &info, &fallback) {
        return;
    }
    if !timeline_ready_for_handover(s, &cur_comp, asid, &info.agent_id) {
        let already_reading = s
            .orchestration
            .pending_handover
            .as_ref()
            .is_some_and(|p| p.computer == cur_comp && p.source_asid == asid);
        let has_initial_window = s.timelines.get(asid).is_some_and(|tl| !tl.items.is_empty());
        let prev_progress = s
            .orchestration
            .pending_handover
            .as_ref()
            .filter(|p| p.computer == cur_comp && p.source_asid == asid)
            .map(|p| (p.pages_loaded, p.cursor_retries))
            .unwrap_or((0, 0));
        s.orchestration.pending_handover = Some(PendingHandover {
            computer: cur_comp,
            source_asid: asid.to_owned(),
            fallback,
            reason_kind,
            pages_loaded: prev_progress.0,
            cursor_retries: prev_progress.1,
        });
        if has_initial_window {
            request_next_handover_earlier_page(s, asid);
        } else if !already_reading {
            s.send(Command::ReadDetail(AgentSessionId(asid.to_owned())));
        }
        return;
    }
    if s.orchestration
        .pending_handover
        .as_ref()
        .is_some_and(|p| p.source_asid == asid)
    {
        s.orchestration.pending_handover = None;
    }
    execute_session_handover(s, asid, &info, fallback, reason_kind);
}

pub fn on_pending_handover_detail(
    s: &mut UiState,
    computer: &str,
    asid: &str,
    result: &Result<Box<muqun_gateway::agents::ports::AgentSessionSnapshot>, String>,
) {
    let comp = crate::config::normalize_active_computer(computer);
    let matches_pending = s
        .orchestration
        .pending_handover
        .as_ref()
        .is_some_and(|p| p.computer == comp && p.source_asid == asid);
    if !matches_pending {
        return;
    }
    let Some(pending) = s.orchestration.pending_handover.take() else {
        return;
    };
    if crate::config::normalize_active_computer(s.current_computer()) != comp {
        return;
    }
    match result {
        Ok(snapshot) => {
            s.merge_sessions_on(&comp, vec![snapshot.info.clone()]);
            s.remember_timeline_lineage(&snapshot.info.asid.0, &snapshot.timeline);
            let supports_earlier = agent_supports_earlier_on(s, &comp, &snapshot.info.agent_id);
            let exhausted =
                supports_earlier == Some(false) || snapshot.earlier_exhausted == Some(true);
            let flat = s.cfg.general.flat_tool_calls;
            let tl = s.timelines.entry(asid.to_owned()).or_default();
            tl.flat = flat;
            tl.earlier_exhausted = exhausted;
            tl.replace(snapshot.timeline.clone());
            if !validate_handover_preconditions(s, asid, &snapshot.info, &pending.fallback) {
                return;
            }
            if !exhausted {
                s.orchestration.pending_handover = Some(pending);
                request_next_handover_earlier_page(s, asid);
                return;
            }
            execute_session_handover(
                s,
                asid,
                &snapshot.info,
                pending.fallback,
                pending.reason_kind,
            );
        }
        Err(err) => {
            s.notify(
                ToastLevel::Warning,
                tr(s.cfg.general.language, "Could not load the session"),
                Some(crate::model::inbox::clean_error_message(err)),
            );
        }
    }
}

pub fn on_pending_handover_snapshot(s: &mut UiState, computer: &str, asid: &str) {
    let comp = crate::config::normalize_active_computer(computer);
    if !is_pending_handover_session(s, &comp, asid) {
        return;
    }
    let Some(pending) = s.orchestration.pending_handover.take() else {
        return;
    };
    if crate::config::normalize_active_computer(s.current_computer()) != comp {
        return;
    }
    let Some(info) = s
        .session_by_id(asid)
        .or_else(|| s.session_on_computer(&comp, asid))
        .cloned()
    else {
        return;
    };
    if !validate_handover_preconditions(s, asid, &info, &pending.fallback) {
        return;
    }
    if !timeline_ready_for_handover(s, &comp, asid, &info.agent_id) {
        s.orchestration.pending_handover = Some(pending);
        request_next_handover_earlier_page(s, asid);
        return;
    }
    execute_session_handover(s, asid, &info, pending.fallback, pending.reason_kind);
}

pub fn on_pending_handover_earlier(
    s: &mut UiState,
    computer: &str,
    asid: &str,
    item_count: usize,
    exhausted: bool,
) {
    let comp = crate::config::normalize_active_computer(computer);
    if !is_pending_handover_session(s, &comp, asid) {
        return;
    }
    let Some(mut pending) = s.orchestration.pending_handover.take() else {
        return;
    };
    if crate::config::normalize_active_computer(s.current_computer()) != comp {
        return;
    }
    let Some(info) = s
        .session_by_id(asid)
        .or_else(|| s.session_on_computer(&comp, asid))
        .cloned()
    else {
        return;
    };
    if !validate_handover_preconditions(s, asid, &info, &pending.fallback) {
        return;
    }
    if exhausted || timeline_ready_for_handover(s, &comp, asid, &info.agent_id) {
        execute_session_handover(s, asid, &info, pending.fallback, pending.reason_kind);
        return;
    }
    if item_count > 0 && pending.pages_loaded < MAX_HANDOVER_HISTORY_PAGES {
        pending.pages_loaded = pending.pages_loaded.saturating_add(1);
        pending.cursor_retries = 0;
        s.orchestration.pending_handover = Some(pending);
        request_next_handover_earlier_page(s, asid);
        return;
    }
    if item_count == 0 && pending.cursor_retries == 0 {
        pending.cursor_retries = 1;
        s.orchestration.pending_handover = Some(pending);
        request_next_handover_earlier_page(s, asid);
        return;
    }
    s.notify(
        ToastLevel::Warning,
        tr(
            s.cfg.general.language,
            "Could not load full session history",
        ),
        Some(tr(
            s.cfg.general.language,
            "Open the session and load earlier messages before handing over",
        )),
    );
}

fn execute_session_handover(
    s: &mut UiState,
    asid: &str,
    info: &muqun_gateway::agents::AgentSessionInfo,
    fallback: MaoRole,
    reason_kind: SwitchReasonKind,
) {
    let cwd = info.directory.clone().unwrap_or_default();
    let remote_machine = role_remote_machine(s, &fallback).map(str::to_owned);
    let prev_name = s.agent_name(&info.agent_id);
    let next_name = match remote_machine.as_deref() {
        Some(m) => format!(
            "{} (@{})",
            s.agent_name(&fallback.agent),
            s.computer_short_name(m)
        ),
        None => s.agent_name(&fallback.agent),
    };
    let items: &[muqun_gateway::agents::TimelineItem] =
        s.timelines.get(asid).map_or(&[], |tl| tl.items.as_slice());
    let (first_goal, conversation_ctx) =
        build_handover_conversation_context(items, &info.title, &prev_name);
    let intro = match reason_kind {
        SwitchReasonKind::Quota => {
            format!("Previous agent ({prev_name}) reached its quota/usage limit.")
        }
        SwitchReasonKind::Auth => {
            format!("Previous agent ({prev_name}) lost authentication / sign-in session.")
        }
        SwitchReasonKind::Manual => {
            format!("Handing over this ongoing session from {prev_name} to {next_name}.")
        }
    };
    let handoff_prompt = format!(
        "{intro} Inspect `git status` and `git diff` in this workspace so all completed edits are preserved, avoid redoing finished work, and continue the task:\n\n{conversation_ctx}"
    );

    let token = s.token(Slot::Start);
    let pending_asid = format!("new-{token}");
    let wants_gateway_mao = is_session_mao_enabled(s, asid) || remote_machine.is_some();
    if wants_gateway_mao {
        let host_computer = s.current_computer().to_string();
        if super::gateway::gateway_lacks_strict_handover(
            s,
            &host_computer,
            remote_machine.is_some(),
        ) {
            s.notify(
                ToastLevel::Warning,
                tr(s.cfg.general.language, "Gateway upgrade required"),
                Some(crate::hub::REMOTE_GATEWAY_MANUAL_UPGRADE_CMD.to_string()),
            );
            return;
        }
    }
    let use_gateway_mao = wants_gateway_mao
        && !cwd.trim().is_empty()
        && dispatch_gateway_handover_start(
            s,
            &pending_asid,
            token,
            &handoff_prompt,
            &cwd,
            &fallback.agent,
            fallback.model.as_ref(),
            info.mode.as_deref(),
            remote_machine.clone(),
        );
    if remote_machine.is_some() && !use_gateway_mao {
        s.notify(
            ToastLevel::Warning,
            tr(
                s.cfg.general.language,
                "Cannot route handover to target computer",
            ),
            remote_machine.map(|m| format!("@{}", s.computer_short_name(&m))),
        );
        return;
    }

    s.orchestration
        .dismissed_quota_banners
        .insert(asid.to_string());
    s.orchestration.in_flight_handovers.insert(
        token,
        InFlightHandover {
            source_asid: asid.to_string(),
            prev_name: prev_name.clone(),
            next_name: next_name.clone(),
            reason_kind,
        },
    );
    let title = if info.title.trim().is_empty() {
        concise_excerpt(&first_goal, 40)
    } else {
        info.title.clone()
    };
    if let Ok(pending_info) = serde_json::from_value(serde_json::json!({
        "asid": pending_asid,
        "agent_id": fallback.agent,
        "title": title,
        "directory": cwd,
        "status": "idle",
        "updated_ms": now_ms(),
    })) {
        s.sessions.insert(0, pending_info);
    }
    s.echo_sent(&pending_asid, token, handoff_prompt.clone(), &[], None);
    s.pending_start = Some((pending_asid.clone(), token));
    s.open_session_current(&pending_asid);
    s.timelines
        .entry(pending_asid)
        .or_default()
        .earlier_exhausted = true;
    if !use_gateway_mao {
        s.send(Command::Compose(ComposeCommand::Submit {
            token,
            target: Target::New {
                agent: fallback.agent,
                cwd: PathBuf::from(cwd),
                model: fallback.model.clone(),
                mode: info.mode.clone(),
                worktree: false,
            },
            deliver: Deliver::Prompt(handoff_prompt),
            attachments: Vec::new(),
            computer_ids: Vec::new(),
            delivery: None,
            auto_approve: is_session_mao_enabled(s, asid),
        }));
    }
    let toast_title = tr(s.cfg.general.language, "Handing over to another agent…");
    s.notify(
        ToastLevel::Info,
        toast_title,
        Some(format!("{prev_name} → {next_name}")),
    );
}

pub(crate) fn settle_in_flight_handover(
    s: &mut UiState,
    token: u64,
    accepted: bool,
) -> Option<String> {
    let in_flight = s.orchestration.in_flight_handovers.remove(&token)?;
    if accepted {
        let toast_title = if in_flight.reason_kind == SwitchReasonKind::Manual {
            tr(s.cfg.general.language, "Handed over to another agent")
        } else {
            tr(s.cfg.general.language, "Switched to backup agent")
        };
        s.notify(
            ToastLevel::Info,
            toast_title,
            Some(format!("{} → {}", in_flight.prev_name, in_flight.next_name)),
        );
        None
    } else {
        s.orchestration
            .dismissed_quota_banners
            .remove(&in_flight.source_asid);
        Some(in_flight.source_asid)
    }
}

pub(super) fn quota_exhausted_banner_for(
    s: &UiState,
    k: &Kit,
    asid: &str,
    compact: bool,
) -> Option<El> {
    if s.orchestration.dismissed_quota_banners.contains(asid) {
        return None;
    }
    let (reason_kind, reason) = session_switch_banner_reason(s, asid)?;
    let info = s.session_by_id(asid)?;
    let fallback = next_healthy_fallback_role_for(s, Some(asid), &info.agent_id)?;
    let language = s.cfg.general.language;
    let cur_name = s.agent_name(&info.agent_id);
    let next_name = match role_remote_machine(s, &fallback) {
        Some(m) => format!(
            "{} (@{})",
            s.agent_name(&fallback.agent),
            s.computer_short_name(m)
        ),
        None => s.agent_name(&fallback.agent),
    };
    let next_target = match fallback
        .model
        .as_ref()
        .map(|m| format_model_name(m, "Default", None))
    {
        Some(m) if !compact => format!("{next_name} ({m})"),
        _ => next_name.clone(),
    };
    let pill_badge = match reason_kind {
        SwitchReasonKind::Auth => tr_ref(language, "Sign-in expired"),
        SwitchReasonKind::Quota | SwitchReasonKind::Manual => tr_ref(language, "Quota limited"),
    };
    let (p_fill, _, p_ink) = gate_status_colors(k, "warning");
    let pill = row()
        .key("mao-quota-pill")
        .h(22.0)
        .px(8.0)
        .center_y()
        .gap(5.0)
        .radius(k.radius.md)
        .fill(p_fill)
        .child(el().size(6.0, 6.0).radius(3.0).fill(k.c.warning.icon))
        .child(agents::mark(&info.agent_id, 11.0, s.dark))
        .child(
            text(format!("{cur_name} · {pill_badge}"))
                .font(k.ty.small_medium)
                .color(p_ink)
                .single_line(),
        );
    let detail = if compact {
        format!("→ {next_target}")
    } else {
        format!(
            "{} → {next_target} ({})",
            tr_ref(language, "Ready to continue"),
            clean_one_line(&reason)
        )
    };
    let switch_id = asid.to_string();
    let dismiss_id = asid.to_string();
    let switch_label = if compact {
        tr(language, "Switch")
    } else {
        format!("{} · {next_name}", tr_ref(language, "Switch & continue"))
    };
    Some(
        row()
            .key("mao-quota-switch-banner")
            .w_full()
            .h(34.0)
            .px(if compact { 10.0 } else { 14.0 })
            .gap(8.0)
            .center_y()
            .fill(
                s.look()
                    .tint(k.c.layer_01.mix(k.c.warning.icon, 0.08), 0.76),
            )
            .child(pill)
            .child(
                text(detail)
                    .font(k.ty.small)
                    .color(k.c.warning.fg)
                    .single_line()
                    .truncate()
                    .grow(1.0)
                    .min_w(24.0),
            )
            .child(
                Button::new(switch_label)
                    .variant(ButtonVariant::Submit)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut UiState| switch_session_to_fallback(s, &switch_id))
                    .build(k)
                    .key("mao-quota-switch-btn"),
            )
            .child(
                super::icons::header_button(k.glyph.close, tr_ref(language, "Dismiss"))
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut UiState| {
                        s.orchestration
                            .dismissed_quota_banners
                            .insert(dismiss_id.clone());
                    })
                    .build(k)
                    .key("mao-quota-dismiss"),
            ),
    )
}
