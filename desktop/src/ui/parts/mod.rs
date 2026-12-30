//! Timeline parts: one module per kind of [`AgentPart`] (and per tool family),
//! each drawing from the App's presentation rules (`agent-tool-card.tsx` and
//! friends). [`part`] picks the body; [`ToolCard`] is the shared shell every
//! tool call is drawn in.

pub mod approval;
pub mod context;
pub mod detail;
pub mod diff_rows;
pub mod files;
pub mod glyphs;
pub mod group;
pub mod images;
pub mod message;
pub mod muqun;
pub mod pane;
pub mod question;
pub mod tool;

use muqun_gateway::agents::{AgentPart, TimelineItem};
use rune::{col, icon, row, text, Color, Cursor, El, Icon};
use rune_kit::{Kit, Markdown, MarkdownStyle};

use super::copy::tr_ref;
use super::timeline::SessionTimeline;
use super::UiState;
use crate::config::Language;

/// What every part builder needs: the state, the kit, and whose timeline.
#[derive(Clone, Copy)]
pub struct Tcx<'a> {
    pub s: &'a UiState,
    pub k: &'a Kit,
    pub asid: &'a str,
    pub lang: Language,
    /// Drawing into the detail pane (everything a call has), not the
    /// timeline's dense rows.
    pub pane: bool,
    pub item_id: Option<&'a str>,
    /// The timeline is a narrow column: rows drop their secondary words.
    pub narrow: bool,
}

impl<'a> Tcx<'a> {
    pub fn new(s: &'a UiState, k: &'a Kit, asid: &'a str) -> Self {
        Self {
            s,
            k,
            asid,
            lang: s.cfg.general.language,
            pane: false,
            item_id: None,
            narrow: false,
        }
    }

    /// The same, for the detail pane.
    pub fn for_pane(s: &'a UiState, k: &'a Kit, asid: &'a str) -> Self {
        Self {
            pane: true,
            ..Self::new(s, k, asid)
        }
    }

    /// Row `id` is the reader's: selected with the keyboard or open in the pane.
    pub fn selected(&self, id: &str) -> bool {
        self.tl().and_then(|t| t.selected.as_deref()) == Some(id)
            || self
                .s
                .inspect
                .as_ref()
                .is_some_and(|i| i.asid == self.asid && i.id == id)
    }

    /// Localized string for the owner's language.
    pub fn t(&self, en: &'static str) -> &'static str {
        tr_ref(self.lang, en)
    }

    pub fn zh(&self) -> bool {
        self.lang.is_zh()
    }

    pub fn tl(&self) -> Option<&'a SessionTimeline> {
        self.s.timelines.get(self.asid)
    }

    pub fn is_open(&self, id: &str, default: bool) -> bool {
        self.tl().map_or(default, |t| t.is_open(id, default))
    }

    /// The session has stopped working: a call still pending was cut off.
    pub fn stopped(&self) -> bool {
        !self.s.session_busy(self.asid)
    }

    pub fn reduced_motion(&self) -> bool {
        self.s.cfg.appearance.reduced_motion
    }
}

/// A handler that flips card `id` of session `asid` open or closed.
pub fn flip(asid: &str, id: &str) -> impl Fn(&mut UiState) + 'static {
    let (asid, id) = (asid.to_string(), id.to_string());
    move |s: &mut UiState| {
        if let Some(tl) = s.timelines.get_mut(&asid) {
            tl.flip(&id);
        }
    }
}

/// The body of one timeline item.
pub fn part(cx: &Tcx, item: &TimelineItem) -> El {
    let cx = &Tcx {
        item_id: Some(&item.id),
        ..*cx
    };
    match &item.part {
        AgentPart::Tool(call) => tool::card(cx, item, call),
        AgentPart::ToolGroup(group) => group::view_server_group(cx, item, group),
        AgentPart::Approval { request } => approval::permission_card(cx.s, cx.k, request),
        AgentPart::Form { request } => question::form_card(cx.s, cx.k, request),
        AgentPart::Diff { file, .. } => files::diff_part(cx, item, file),
        AgentPart::Todo { items } => {
            let items: Vec<(String, bool)> =
                items.iter().map(|t| (t.text.clone(), t.done)).collect();
            tool::todo_card(cx, &item.id, &items)
        }
        AgentPart::Shell { .. } => tool::shell_part(cx, item),
        _ => message::part(cx, item),
    }
}

// ---- shared pieces ----------------------------------------------------------

/// A small coloured label beside a row's title (`+3`, `exit 1`): plain
/// text, no pill, so a row of them stays quiet.
pub fn chip(k: &Kit, label: impl Into<String>, color: Color) -> El {
    text(label.into())
        .font(k.ty.small_medium)
        .color(color)
        .single_line()
}

/// Monospace text, capped to `max_lines`, with a note of what is held back.
pub fn mono(cx: &Tcx, key: &str, body: &str, max_lines: usize) -> El {
    // The pane has the room: it shows the whole output, on a well.
    let max_lines = if cx.pane {
        max_lines.max(4000)
    } else {
        max_lines
    };
    let (shown, hidden) = cap_lines(body, max_lines);
    let mut block = col().key(key.to_string()).w_full().gap(4.0);
    if cx.pane {
        block = block
            .px(10.0)
            .py(8.0)
            .radius(cx.k.radius.md)
            .fill(cx.k.c.layer_01);
    }
    let mut block = block.child(
        text(shown.clone())
            .text_highlights(
                rune_kit::search::Fold::default()
                    .find(&shown, search_query(cx))
                    .into_iter()
                    .map(|range| {
                        let mark = rune::TextHighlight::new(
                            range,
                            cx.k.c.bg_accent.alpha(if current_search_item(cx) {
                                0.45
                            } else {
                                0.25
                            }),
                        );
                        if current_search_item(cx) {
                            mark.ring(cx.k.c.text_accent, 1.0)
                        } else {
                            mark
                        }
                    }),
            )
            .font(cx.k.ty.mono)
            .color(cx.k.c.text_muted)
            .wrap_anywhere()
            .selectable(true)
            .selection_color(cx.k.selection())
            .w_full(),
    );
    if hidden > 0 {
        block = block.child(more_lines(cx, hidden));
    }
    block
}

/// Syntax-coloured code (a Markdown fence: Rune's highlighter), capped.
pub fn code(cx: &Tcx, key: &str, body: &str, language: Option<&str>, max_lines: usize) -> El {
    let max_lines = if cx.pane {
        max_lines.max(4000)
    } else {
        max_lines
    };
    let (shown, hidden) = cap_lines(body, max_lines);
    let fence = if shown.contains("```") { "~~~~" } else { "```" };
    let src = format!("{fence}{}\n{shown}\n{fence}", language.unwrap_or(""));
    let mut block = col().key(key.to_string()).w_full().gap(4.0).child(
        // The card's body is the surface; the code draws no box of its own.
        Markdown::new(&src)
            .highlights(search_highlights(cx, &src))
            .selectable(true)
            .style(MarkdownStyle::from_kit(cx.k).code_block(
                cx.k.alpha(cx.k.c.layer_01, 0.0),
                cx.k.alpha(cx.k.c.layer_01, 0.0),
            ))
            .build(cx.k),
    );
    if hidden > 0 {
        block = block.child(more_lines(cx, hidden));
    }
    block
}

/// Open a URL or file path clicked from a Markdown link.
/// - Web and mailto URLs (`http://`, `https://`, `mailto:`) open in the default external application.
/// - Local files open in the built-in viewer; directories open in the system file manager.
pub fn open_markdown_link(s: &mut UiState, url: &str, tx: &mut rune::Tx) {
    let url = url.trim();
    if url.is_empty() {
        return;
    }

    if url.starts_with("http://") || url.starts_with("https://") || url.starts_with("mailto:") {
        let _ = tx.open_url(url);
        return;
    }

    if url.starts_with('#') {
        return;
    }

    // Preserve `#L10` / `#L10-L20` line anchors for `open_timeline_file`; strip non-line `#section` fragments.
    let target = match url.rsplit_once('#') {
        Some((_, frag))
            if frag
                .strip_prefix('L')
                .or_else(|| frag.strip_prefix('l'))
                .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit())) =>
        {
            url
        }
        Some((before, _)) => before,
        None => url,
    };
    s.open_timeline_file(target);
}

/// Match a standalone web URL wrapped in inline-code backticks
/// (e.g. `` `https://console.example.com/admin` ``) so it highlights
/// in theme accent ink and opens directly on click, while rejecting shell
/// snippets with whitespace or template placeholders (`<domain>`, `{id}`, `...`).
pub(crate) fn inline_code_url(code: &str) -> Option<String> {
    let trimmed = code.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(char::is_whitespace)
        || trimmed.contains('<')
        || trimmed.contains('>')
        || trimmed.contains('{')
        || trimmed.contains('}')
        || trimmed.contains("...")
        || trimmed.contains('…')
    {
        return None;
    }
    let rest = if trimmed.len() > 8
        && trimmed
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        &trimmed[8..]
    } else if trimmed.len() > 7
        && trimmed
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
    {
        &trimmed[7..]
    } else {
        return None;
    };
    let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let host = &rest[..host_end];
    if host.is_empty()
        || (!host.contains('.')
            && !host.starts_with("localhost")
            && !host.starts_with("127.")
            && !host.starts_with('['))
    {
        return None;
    }
    if trimmed.ends_with(['.', ',', ';', ':', ')', ']', '\'', '"']) {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Enable inline-code URL autolinking (for URLs inside shell commands) plus
/// theme-accent link highlighting for standalone backticked URLs.
pub(crate) fn configure_markdown_links(md: Markdown, k: &Kit) -> Markdown {
    md.autolink_code(true)
        .code_link(k.c.text_accent, inline_code_url)
}

/// Apply theme-aware math ink, subtle inline pill highlight, and display card styling.
pub(crate) fn apply_math_theme(style: MarkdownStyle, k: &Kit) -> MarkdownStyle {
    style
        .link(k.c.text_accent)
        .link_hover(k.c.text_accent)
        .link_underline(k.c.bg_accent.alpha(0.38))
        .math_color(k.c.text_base.mix(k.c.text_accent, 0.68))
        .math_inline_bg(k.c.bg_accent.alpha(if k.dark { 0.14 } else { 0.11 }))
        .math_block(
            k.c.layer_01.mix(k.c.bg_accent, 0.08).alpha(0.78),
            k.c.bg_accent.alpha(0.22),
        )
}

/// Theme roles keep rich text readable in both palette variants.
pub(crate) fn message_style(k: &Kit) -> MarkdownStyle {
    let inline_bg =
        k.c.surface_raised_base
            .alpha(1.0)
            .mix(k.c.bg_accent, 0.14)
            .alpha((k.c.layer_02.a * 0.65).clamp(0.0, 0.42));
    apply_math_theme(
        MarkdownStyle::from_kit(k)
            .body_font(k.ty.body.lh(k.ty.body.size * 1.65))
            .strong_weight(650.0)
            .link(k.c.text_accent)
            .link_underline(k.c.bg_accent.alpha(0.35))
            .inline_code_bg(inline_bg)
            .quote(k.c.bg_accent.alpha(0.55), 2.0, 14.0, k.c.text_muted)
            .rule(k.c.border_muted.alpha(0.6))
            .list(24.0, 8.0)
            // `list` shrinks the marker column from rune-kit's 32 px default to 24 px;
            // set `left = 0` so task checkboxes align flush-left with surrounding prose
            // and keep an 8 px gap (`24 - 0 - 16`) before the item text.
            .task_checkbox(
                16.0,
                k.radius.sm,
                0.0,
                None,
                k.c.surface_weak,
                k.c.std_icon,
                rune::Color::TRANSPARENT,
                k.c.border_weak,
            )
            .table(k.c.border_muted.alpha(0.45), k.c.bg_accent.alpha(0.08))
            .table_header_text(k.c.text_base.mix(k.c.text_accent, 0.75))
            .table_header_weight(650.0)
            .table_header_rule(k.c.bg_accent.alpha(0.25))
            .table_cell_padding(12.0, 9.0)
            .table_margin(14.0, 18.0)
            .code_block(k.c.layer_01, rune::Color::TRANSPARENT)
            .code_block_padding(14.0, 12.0)
            .code_margin(12.0, 12.0),
        k,
    )
}

/// Accent structural emphasis without changing the source or copied text.
pub(crate) fn prose_accents(
    body: &str,
    k: &Kit,
) -> Vec<(std::ops::Range<usize>, rune_kit::markdown::Highlight)> {
    use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
    struct LinkSpan {
        range: std::ops::Range<usize>,
        heading: bool,
        emphasis: bool,
    }
    struct ActiveLink {
        dest_url: String,
        label: String,
        spans: Vec<LinkSpan>,
    }
    let mut emphasis = 0_u32;
    let mut heading = false;
    let mut active_link: Option<ActiveLink> = None;
    let mut ranges = Vec::new();
    let opts = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    for (event, range) in Parser::new_ext(body, opts).into_offset_iter() {
        match event {
            Event::Start(Tag::Heading { .. }) => heading = true,
            Event::End(TagEnd::Heading(_)) => heading = false,
            Event::Start(Tag::Strong) => emphasis += 1,
            Event::End(TagEnd::Strong) => emphasis = emphasis.saturating_sub(1),
            Event::Start(Tag::Link { dest_url, .. }) => {
                active_link = Some(ActiveLink {
                    dest_url: dest_url.into_string(),
                    label: String::new(),
                    spans: Vec::new(),
                });
            }
            Event::End(TagEnd::Link) => {
                if let Some(link) = active_link.take() {
                    if muqun_gateway::agents::skill_mentions::is_skill_markdown_link(
                        &link.label,
                        &link.dest_url,
                    ) {
                        for span in link.spans {
                            ranges.push((
                                span.range,
                                rune_kit::markdown::Highlight::new()
                                    .bg(k.c.bg_accent.alpha(if k.dark { 0.20 } else { 0.14 }))
                                    .fg(k.c.text_accent)
                                    .ring(
                                        k.c.bg_accent.alpha(if k.dark { 0.36 } else { 0.26 }),
                                        1.0,
                                    ),
                            ));
                        }
                    } else {
                        for span in link.spans {
                            if span.heading || span.emphasis {
                                ranges.push((
                                    span.range,
                                    rune_kit::markdown::Highlight::new()
                                        .bg(k.c.bg_base.alpha(0.0))
                                        .fg(k.c.text_base.mix(
                                            k.c.text_accent,
                                            if span.heading { 0.85 } else { 0.65 },
                                        )),
                                ));
                            }
                        }
                    }
                }
            }
            Event::Text(t) | Event::Code(t) if active_link.is_some() => {
                if let Some(link) = active_link.as_mut() {
                    link.label.push_str(&t);
                    link.spans.push(LinkSpan {
                        range,
                        heading,
                        emphasis: emphasis > 0,
                    });
                }
            }
            Event::Text(_) if heading || emphasis > 0 => {
                ranges.push((
                    range,
                    rune_kit::markdown::Highlight::new()
                        .bg(k.c.bg_base.alpha(0.0))
                        .fg(k
                            .c
                            .text_base
                            .mix(k.c.text_accent, if heading { 0.85 } else { 0.65 })),
                ));
            }
            _ => {}
        }
    }
    ranges
}

fn search_query<'a>(cx: &'a Tcx) -> &'a str {
    if cx.s.timeline_search.active && cx.s.selected.as_deref() == Some(cx.asid) {
        cx.s.timeline_search.query.text.trim()
    } else {
        ""
    }
}

fn current_search_item(cx: &Tcx) -> bool {
    cx.item_id.is_some_and(|id| {
        cx.s.timeline_search
            .matches
            .get(cx.s.timeline_search.active_index)
            .is_some_and(|current| current == id)
    })
}

fn search_highlights(
    cx: &Tcx,
    body: &str,
) -> Vec<(Vec<std::ops::Range<usize>>, rune_kit::markdown::Highlight)> {
    use rune_kit::markdown::{Case, Highlight};
    let query = search_query(cx);
    if query.is_empty() {
        return Vec::new();
    }
    rune_kit::markdown::find(body, query, Case::Folded(Default::default()))
        .into_iter()
        .map(|ranges| {
            (
                ranges,
                Highlight::new().current_match(current_search_item(cx)),
            )
        })
        .collect()
}

enum ProseSegment<'a> {
    Markdown(&'a str),
    PluginFence { lang: &'a str, code: &'a str },
}

fn split_plugin_fences<'a>(
    body: &'a str,
    plugins: &crate::plugin::PluginRegistry,
    disabled: &std::collections::BTreeSet<String>,
) -> Option<Vec<ProseSegment<'a>>> {
    if !body.contains("```") && !body.contains("~~~") {
        return None;
    }
    let mut segments = Vec::new();
    let mut md_start = 0usize;
    let mut offset = 0usize;
    let mut active_fence: Option<(char, usize, &'a str, usize, usize)> = None;
    let mut matched_any = false;

    for raw_line in body.split_inclusive('\n') {
        let line_start = offset;
        let line_end = offset + raw_line.len();
        offset = line_end;
        let trimmed = raw_line.trim_end_matches(['\r', '\n']).trim_start();

        if let Some((f_char, f_len, f_lang, f_open_start, code_start)) = active_fence {
            let run = trimmed.chars().take_while(|&c| c == f_char).count();
            if run >= f_len && trimmed[run..].trim().is_empty() {
                if plugins.has_fence_handler(f_lang, disabled) {
                    if f_open_start > md_start {
                        let before = body[md_start..f_open_start].trim_matches('\n');
                        if !before.trim().is_empty() {
                            segments.push(ProseSegment::Markdown(before));
                        }
                    }
                    let code = body[code_start..line_start].trim_end_matches(['\r', '\n']);
                    segments.push(ProseSegment::PluginFence { lang: f_lang, code });
                    md_start = line_end;
                    matched_any = true;
                }
                active_fence = None;
            }
        } else if let Some(&first_ch) = trimmed.as_bytes().first() {
            if first_ch == b'`' || first_ch == b'~' {
                let ch = first_ch as char;
                let run = trimmed.chars().take_while(|&c| c == ch).count();
                if run >= 3 {
                    let info = trimmed[run..].trim();
                    if !(ch == '`' && info.contains('`')) {
                        let lang = info.split_whitespace().next().unwrap_or("");
                        active_fence = Some((ch, run, lang, line_start, line_end));
                    }
                }
            }
        }
    }

    if !matched_any {
        return None;
    }
    if md_start < body.len() {
        let tail = body[md_start..].trim_matches('\n');
        if !tail.trim().is_empty() {
            segments.push(ProseSegment::Markdown(tail));
        }
    }
    Some(segments)
}

fn prose_plain(cx: &Tcx, key: &str, body: &str) -> El {
    let mut highlights: Vec<_> = prose_accents(body, cx.k)
        .into_iter()
        .map(|(range, paint)| (vec![range], paint))
        .collect();
    highlights.extend(search_highlights(cx, body));
    let md = configure_markdown_links(Markdown::new(body), cx.k)
        .highlights(highlights)
        .style(message_style(cx.k))
        .selectable(true)
        .on_link_tx(|s: &mut UiState, url: &str, tx: &mut rune::Tx| {
            open_markdown_link(s, url, tx);
        })
        .build(cx.k)
        .key(format!("md-{key}"));
    if cx.s.has_multiple_visible_tiles() {
        md.w_full()
    } else {
        md.max_w(760.0)
    }
}

/// Prose an agent wrote, as Markdown (with inline plugin code-fence blocks when matched).
pub fn prose(cx: &Tcx, key: &str, body: &str) -> El {
    let Some(segments) = split_plugin_fences(body, &cx.s.plugins, &cx.s.cfg.plugins_disabled)
    else {
        return prose_plain(cx, key, body);
    };
    let mut block = col().key(format!("md-seg-{key}")).w_full().gap(10.0);
    for (idx, seg) in segments.into_iter().enumerate() {
        let seg_key = format!("{key}-s{idx}");
        match seg {
            ProseSegment::Markdown(md_text) => {
                block = block.child(prose_plain(cx, &seg_key, md_text));
            }
            ProseSegment::PluginFence { lang, code } => {
                if let Some(rendered) = cx.s.plugins.render_markdown_fence(cx, &seg_key, lang, code)
                {
                    block = block.child(rendered);
                } else {
                    let fence = if code.contains("```") { "~~~~" } else { "```" };
                    let raw = format!("{fence}{lang}\n{code}\n{fence}");
                    block = block.child(prose_plain(cx, &seg_key, &raw));
                }
            }
        }
    }
    block
}

pub fn more_lines(cx: &Tcx, hidden: usize) -> El {
    text(if hidden == 1 {
        cx.t("1 more line").to_string()
    } else {
        format!("{hidden} {}", cx.t("more lines"))
    })
    .font(cx.k.ty.small)
    .color(cx.k.c.text_faint)
}

/// "… N more" under a bounded list.
pub fn more_count(cx: &Tcx, hidden: usize) -> El {
    text(format!("… {hidden}"))
        .font(cx.k.ty.small)
        .color(cx.k.c.text_faint)
}

/// The first `max` lines and how many more there were.
pub fn cap_lines(body: &str, max: usize) -> (String, usize) {
    let total = body.lines().count();
    if total <= max {
        return (body.trim_end_matches('\n').to_string(), 0);
    }
    (
        body.lines().take(max).collect::<Vec<_>>().join("\n"),
        total - max,
    )
}

/// A caption-sized label.
pub fn caption(k: &Kit, s: impl Into<String>) -> El {
    text(s.into()).font(k.ty.small).color(k.c.text_faint)
}

/// A labelled value (`Exit code  3`).
pub fn fact(cx: &Tcx, label: &str, value: impl Into<String>) -> El {
    row()
        .gap(8.0)
        .w_full()
        .child(
            text(label.to_string())
                .font(cx.k.ty.small)
                .color(cx.k.c.text_faint),
        )
        .child(
            text(value.into())
                .font(cx.k.ty.small)
                .color(cx.k.c.text_base)
                .wrap_anywhere()
                .selectable(true)
                .shrink(),
        )
}

/// How a card's call is doing, for the mark at its header's end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardState {
    Running,
    Done,
    Failed,
    Stopped,
}

/// The shell every tool call is drawn in: a one-line header (glyph, verb,
/// title, folder, chips, state, chevron) that opens and closes the body,
/// an always-visible preview (images, a question to answer), and the body.
pub struct ToolCard<'a> {
    pub id: &'a str,
    pub glyph: &'static Icon,
    pub verb: String,
    pub title: String,
    pub caption: String,
    pub chips: Vec<El>,
    pub state: CardState,
    /// Open when the reader has not said otherwise.
    pub open_default: bool,
    pub preview: Option<El>,
    pub body: Option<El>,
    pub actions: Vec<El>,
    pub error: Option<String>,
    /// Tint the glyph (danger for a failed command, accent for an approval).
    pub accent: Option<Color>,
    /// Waiting on the reader (a question to answer): the border says so.
    pub attention: bool,
    /// What the row's Copy puts on the clipboard (the command, the path).
    pub copy: Option<String>,
    /// A file the row's Open shows in the viewer.
    pub open: Option<String>,
    /// A file the row's Diff button shows in the session diff reviewer.
    pub diff: Option<String>,
    /// When pressed, directly open the file (e.g. for `Read` tool calls) instead of toggling body.
    pub open_file_on_press: bool,
}

impl<'a> ToolCard<'a> {
    pub fn new(id: &'a str, glyph: &'static Icon, verb: impl Into<String>) -> Self {
        Self {
            id,
            glyph,
            verb: verb.into(),
            title: String::new(),
            caption: String::new(),
            chips: Vec::new(),
            state: CardState::Done,
            open_default: false,
            preview: None,
            body: None,
            actions: Vec::new(),
            error: None,
            accent: None,
            attention: false,
            copy: None,
            open: None,
            diff: None,
            open_file_on_press: false,
        }
    }

    /// The call as the timeline shows it: a dense row (anything waiting on
    /// the reader stays a full card), or everything it has in the pane.
    pub fn build(self, cx: &Tcx) -> El {
        if cx.pane {
            self.build_pane(cx)
        } else if self.attention {
            self.build_card(cx)
        } else {
            self.build_row(cx)
        }
    }

    /// The one-line title: a multi-line command shows its first line.
    fn one_line(title: &str) -> String {
        let mut lines = title.lines().map(str::trim).filter(|l| !l.is_empty());
        let mut first = lines.next().unwrap_or("").to_string();
        if lines.next().is_some() {
            first.push_str(" …");
        }
        first
    }

    /// One dense line: glyph, verb, target (monospace; its folder or what it
    /// is for, muted), meta on the right, and on hover Copy / Open and the
    /// call's own actions. A click opens the call in the detail pane.
    fn build_row(self, cx: &Tcx) -> El {
        let k = cx.k;
        let id = self.id.to_string();
        let open_path = self.open.clone();
        let open_file_on_press =
            self.open_file_on_press && self.state != CardState::Failed && open_path.is_some();
        let has_body = !open_file_on_press && (self.body.is_some() || self.error.is_some());
        let open = has_body && cx.is_open(&id, self.open_default);
        let failed = self.state == CardState::Failed;
        let glyph_color = if failed {
            k.c.danger.icon
        } else {
            self.accent.unwrap_or(k.c.text_accent)
        };
        let selected = cx.selected(&id);
        let mut line = row()
            .key("line")
            .w_full()
            .h(30.0)
            .px(6.0)
            .gap(8.0)
            .center_y()
            .radius(k.radius.md)
            .fill(k.c.bg_accent.alpha(0.04))
            .child(icon(self.glyph, 13.0).color(glyph_color).a11y_hidden());
        if !self.verb.is_empty() {
            line = line.child(
                text(self.verb)
                    .key("verb")
                    .font(k.ty.small_medium)
                    .color(if failed {
                        k.c.danger.fg
                    } else {
                        k.c.text_accent
                    })
                    .single_line(),
            );
        }
        let title = Self::one_line(&self.title);
        if !title.is_empty() {
            line = line.child(
                text(title)
                    .key("title")
                    .font(k.ty.mono)
                    .color(k.c.text_base)
                    .single_line()
                    .truncate()
                    .shrink(),
            );
        }
        let caption_text = if cx.narrow {
            String::new()
        } else {
            self.caption.lines().next().unwrap_or("").to_string()
        };
        line = line.child(if caption_text.is_empty() {
            col().key("caption").grow(1.0)
        } else {
            text(caption_text)
                .key("caption")
                .font(k.ty.small)
                .color(k.c.text_faint)
                .single_line()
                .truncate_head()
                .shrink()
                .grow(1.0)
        });
        // The tray: what a hover offers, over the meta's leading edge.
        let mut tray = row()
            .key("tray")
            .gap(2.0)
            .center_y()
            .group_opacity(0.0, 1.0);
        for (i, a) in self.actions.into_iter().enumerate() {
            tray = tray.child(a.key(format!("act-{i}")));
        }
        if let Some(path) = self.open.clone().filter(|p| !p.is_empty()) {
            tray = tray.child(tray_button(
                cx,
                "open",
                &glyphs::OPEN,
                cx.t("Open file"),
                move |s: &mut UiState, _tx: &mut rune::Tx| s.open_timeline_file(&path),
            ));
        }
        if let Some(path) = self.diff.clone().filter(|p| !p.is_empty()) {
            let asid = cx.asid.to_string();
            let p = path.clone();
            tray = tray.child(tray_button(
                cx,
                "diff",
                &glyphs::DIFF,
                cx.t("View in Diff"),
                move |s: &mut UiState, tx: &mut rune::Tx| {
                    s.send(crate::model::commands::Command::OpenDiff {
                        asid: muqun_gateway::agents::AgentSessionId(asid.clone()),
                        file: Some(p.clone()),
                    });
                    s.show_diff = true;
                    if let Some(diff) = &mut s.diff {
                        if let Some(idx) = diff.file_index(&p) {
                            s.diff_active_file = idx;
                            diff.scroll_to_file(idx, tx);
                        }
                    }
                },
            ));
        }
        if let Some(copy) = self.copy.clone().filter(|c| !c.is_empty()) {
            tray = tray.child(tray_button(
                cx,
                "copy",
                &rune_kit::glyphs::COPY,
                cx.t("Copy"),
                move |_: &mut UiState, tx: &mut rune::Tx| tx.copy(copy.clone()),
            ));
        }
        line = line.child(tray);
        for (i, c) in self.chips.into_iter().enumerate() {
            line = line.child(c.key(format!("chip-{i}")));
        }
        line = line.child(state_mark(cx, self.state));
        if has_body {
            let turn = if open {
                0.0
            } else {
                -std::f32::consts::FRAC_PI_2
            };
            line = line.child(
                crate::ui::art::directional_arrow(
                    cx.s,
                    k,
                    11.0,
                    turn + std::f32::consts::FRAC_PI_2,
                    k.c.icon_faint,
                )
                .key("chevron")
                .a11y_hidden(),
            );
        }
        if selected {
            line = line.fill(k.c.surface_raised_hover);
        }
        let (asid, open_id) = (cx.asid.to_string(), id.clone());
        let mut line = k
            .interactive(line)
            .cursor(Cursor::Pointer)
            .hover_group()
            .role("button")
            .expanded(open);
        if open_file_on_press {
            let label = format!("{}: {}", cx.t("Open file"), self.title);
            line = line.label(label.clone()).help(label);
        }
        let line = line.on_press(move |s: &mut UiState, tx: &mut rune::Tx| {
            if open_file_on_press {
                if let Some(path) = &open_path {
                    tx.blur();
                    s.draft.focused = false;
                    if let Some(tl) = s.timelines.get_mut(&asid) {
                        tl.selected = Some(open_id.clone());
                    }
                    s.open_timeline_file(path);
                    return;
                }
            }
            s.press_row_inline(&asid, &open_id, has_body, tx)
        });
        let asid = cx.asid.to_string();
        let menu_id = id.clone();
        let line = line.on_secondary_press(move |s: &mut UiState, press, tx: &mut rune::Tx| {
            s.row_menu = Some(crate::ui::RowMenu::at(&asid, &menu_id, press, tx));
        });
        let mut block = col()
            .key(format!("call-{id}"))
            .w_full()
            .gap(4.0)
            .child(line);
        // A picture, a presented file or a checklist is the point: in view.
        if let Some(preview) = self.preview {
            block = block.child(col().key("preview").w_full().pb(4.0).child(preview));
        }
        if open {
            if let Some(err) = self.error {
                block = block.child(
                    col()
                        .key("error")
                        .w_full()
                        .pb(4.0)
                        .child(text(err).font(k.ty.small).color(k.c.danger.fg)),
                );
            }
            if let Some(body) = self.body {
                block = block.child(col().key("body").w_full().pb(4.0).child(body));
            }
        }
        block
    }

    /// Everything the call has, for the detail pane: the full title and
    /// caption, meta, error, pictures, the body and its actions.
    fn build_pane(self, cx: &Tcx) -> El {
        let k = cx.k;
        let failed = self.state == CardState::Failed;
        let mut head = row().key("head").w_full().gap(8.0).center_y().child(
            icon(self.glyph, 15.0)
                .color(if failed {
                    k.c.danger.icon
                } else {
                    self.accent.unwrap_or(k.c.icon_muted)
                })
                .a11y_hidden(),
        );
        if !self.verb.is_empty() {
            head = head.child(
                text(self.verb)
                    .font(k.ty.ui_medium)
                    .color(k.c.text_base)
                    .single_line(),
            );
        }
        head = head.child(col().grow(1.0));
        for (i, c) in self.chips.into_iter().enumerate() {
            head = head.child(c.key(format!("chip-{i}")));
        }
        head = head.child(state_mark(cx, self.state));
        let mut pane = col()
            .key(format!("detail-{}", self.id))
            .w_full()
            .gap(12.0)
            .child(head);
        if !self.title.trim().is_empty() {
            pane = pane.child(
                text(self.title.trim().to_string())
                    .key("title")
                    .font(k.ty.mono)
                    .color(k.c.text_base)
                    .wrap_anywhere()
                    .selectable(true)
                    .selection_color(k.selection())
                    .w_full(),
            );
        }
        if !self.caption.trim().is_empty() {
            pane = pane.child(
                text(self.caption.trim().to_string())
                    .key("caption")
                    .font(k.ty.small)
                    .color(k.c.text_muted)
                    .wrap_anywhere()
                    .selectable(true)
                    .w_full(),
            );
        }
        if let Some(err) = self.error {
            pane = pane.child(
                text(err)
                    .key("error")
                    .font(k.ty.small)
                    .color(k.c.danger.fg)
                    .wrap()
                    .selectable(true)
                    .w_full(),
            );
        }
        if let Some(preview) = self.preview {
            pane = pane.child(col().key("preview").w_full().child(preview));
        }
        if let Some(body) = self.body {
            pane = pane.child(col().key("body").w_full().child(body));
        }
        let mut actions = self.actions;
        if let Some(path) = self.diff.clone().filter(|p| !p.is_empty()) {
            actions.extend(cx.s.plugins.render_tool_card_actions(cx, &path));
        }
        if !actions.is_empty() {
            let mut line = row().key("actions").w_full().gap(6.0).wrap();
            for (i, a) in actions.into_iter().enumerate() {
                line = line.child(a.key(format!("act-{i}")));
            }
            pane = pane.child(line);
        }
        pane
    }

    /// The bordered card, for a call waiting on the reader.
    fn build_card(self, cx: &Tcx) -> El {
        let k = cx.k;
        let has_body = self.body.is_some() || self.error.is_some();
        let open = has_body && cx.is_open(self.id, self.open_default);
        let glyph_color = match self.state {
            CardState::Failed => k.c.danger.icon,
            _ => self.accent.unwrap_or(k.c.icon_muted),
        };
        let mut header = row()
            .key("head")
            .w_full()
            .min_h(34.0)
            .px(10.0)
            .py(6.0)
            .gap(8.0)
            .center_y()
            .child(icon(self.glyph, 14.0).color(glyph_color).a11y_hidden());
        if !self.verb.is_empty() {
            header = header.child(
                text(self.verb)
                    .key("verb")
                    .font(k.ty.small_medium)
                    .color(k.c.text_muted)
                    .single_line(),
            );
        }
        // One line: a multi-line command or title shows its first line.
        let mut lines = self.title.lines().map(str::trim).filter(|l| !l.is_empty());
        let mut title = lines.next().unwrap_or("").to_string();
        if lines.next().is_some() {
            title.push_str(" …");
        }
        // A long title takes the row; its folder would only be an ellipsis.
        let caption_text = if title.chars().count() > 56 {
            String::new()
        } else {
            self.caption.lines().next().unwrap_or("").to_string()
        };
        if !title.is_empty() {
            header = header.child(
                text(title)
                    .key("title")
                    .font(k.ty.ui_compact)
                    .color(k.c.text_base)
                    .single_line()
                    .truncate()
                    .shrink(),
            );
        }
        // An empty caption is a spacer, never an ellipsis.
        header = header.child(if caption_text.is_empty() {
            col().key("caption").grow(1.0)
        } else {
            text(caption_text)
                .key("caption")
                .font(k.ty.small)
                .color(k.c.text_faint)
                .single_line()
                .truncate_head()
                .shrink()
                .grow(1.0)
        });
        for (i, c) in self.chips.into_iter().enumerate() {
            header = header.child(c.key(format!("chip-{i}")));
        }
        header = header.child(state_mark(cx, self.state));
        if has_body {
            let turn = if open {
                0.0
            } else {
                -std::f32::consts::FRAC_PI_2
            };
            header = k
                .interactive(
                    header.child(
                        crate::ui::art::directional_arrow(
                            cx.s,
                            k,
                            12.0,
                            turn + std::f32::consts::FRAC_PI_2,
                            k.c.icon_faint,
                        )
                        .key("chevron")
                        .a11y_hidden(),
                    ),
                )
                .cursor(Cursor::Pointer)
                .expanded(open)
                .on_press(flip(cx.asid, self.id));
        }
        let mut card = col()
            .key(format!("card-{}", self.id))
            .w_full()
            .radius(k.radius.md)
            .fill(k.c.surface_raised_base)
            .clip_rounded(k.radius.md)
            .child(header);
        if self.attention {
            card = card.border(1.0, k.alpha(k.c.icon_accent, 0.5));
        }
        if let Some(preview) = self.preview {
            card = card.child(
                col()
                    .key("preview")
                    .w_full()
                    .px(10.0)
                    .pb(10.0)
                    .child(preview),
            );
        }
        if open {
            let mut body = col()
                .key("body")
                .w_full()
                .px(12.0)
                .pt(10.0)
                .pb(12.0)
                .gap(10.0)
                .border(0.0, k.c.border_weak)
                .fill(k.c.surface_base);
            if let Some(err) = self.error {
                body = body.child(
                    text(err)
                        .font(k.ty.small)
                        .color(k.c.danger.fg)
                        .wrap()
                        .selectable(true)
                        .w_full(),
                );
            }
            if let Some(b) = self.body {
                body = body.child(b);
            }
            let body = if cx.reduced_motion() {
                body
            } else {
                body.transition(rune::Transition::opacity())
            };
            card = card.child(body);
        }
        if !self.actions.is_empty() {
            let mut line = row()
                .key("actions")
                .w_full()
                .px(8.0)
                .pb(8.0)
                .gap(6.0)
                .wrap();
            for (i, a) in self.actions.into_iter().enumerate() {
                line = line.child(a.key(format!("act-{i}")));
            }
            card = card.child(line);
        }
        card
    }
}

fn state_mark(cx: &Tcx, state: CardState) -> El {
    let k = cx.k;
    match state {
        CardState::Running => crate::ui::art::ActivityMark::Inline.build(k).key("state"),
        CardState::Failed => icon(&glyphs::DISMISS, 13.0)
            .key("state")
            .color(k.c.danger.icon)
            .help(cx.t("Failed")),
        CardState::Stopped => text(cx.t("Stopped"))
            .key("state")
            .font(k.ty.small)
            .color(k.c.text_faint)
            .single_line(),
        CardState::Done => col().key("state"),
    }
}

/// A dense row's height.
pub const ROW_H: f32 = 24.0;

/// A small icon button for a row's hover tray.
pub fn tray_button(
    cx: &Tcx,
    key: &str,
    glyph: &'static Icon,
    label: &str,
    f: impl Fn(&mut UiState, &mut rune::Tx) + 'static,
) -> El {
    cx.k.interactive(
        row()
            .key(format!("tray-{key}"))
            .size(20.0, 20.0)
            .center()
            .radius(cx.k.radius.sm)
            .child(icon(glyph, 12.0).color(cx.k.c.icon_muted).a11y_hidden()),
    )
    .cursor(Cursor::Pointer)
    .role("button")
    .label(label.to_string())
    .help(label.to_string())
    .on_press(f)
}

/// A plain block with the card look, for parts that are not tool calls.
pub fn plate(k: &Kit, key: String) -> El {
    col()
        .key(key)
        .w_full()
        .radius(k.radius.md)
        .clip_rounded(k.radius.md)
        .fill(k.c.surface_raised_base)
}

#[cfg(test)]
mod tests {
    #[test]
    fn session_search_marks_rendered_text_and_clears_when_closed() {
        use super::*;
        use serde_json::json;
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.selected = Some("a".into());
        s.timeline_search.active = true;
        s.timeline_search.query = rune::TextEdit::new("中文 api");
        let body = "中文 **API** and [link](https://hidden.example)";
        let item: TimelineItem = serde_json::from_value(json!({
            "id":"m", "message_id":"m", "role":"assistant", "seq":0,
            "updated_ms":0, "ordinal":0, "part":{"type":"text", "text":body}
        }))
        .unwrap();
        let mut timeline = SessionTimeline::default();
        timeline.replace(vec![item]);
        s.timelines.insert("a".into(), timeline);
        s.update_timeline_search_matches("a");
        assert_eq!(s.timeline_search.matches, ["m"]);
        let k = Kit::neutral(true);
        let cx = Tcx {
            item_id: Some("m"),
            ..Tcx::new(&s, &k, "a")
        };
        let marks = search_highlights(&cx, body);
        assert_eq!(marks.len(), 1);
        let visible: String = marks[0]
            .0
            .iter()
            .map(|range| &body[range.clone()])
            .collect();
        assert_eq!(visible, "中文 API");
        assert!(search_highlights(&Tcx::new(&s, &k, "other"), body).is_empty());
        s.timeline_search.query = rune::TextEdit::new("hidden.example");
        s.update_timeline_search_matches("a");
        assert!(
            s.timeline_search.matches.is_empty(),
            "hidden link destinations are not visible matches"
        );
        s.close_timeline_search();
        assert!(search_highlights(&Tcx::new(&s, &k, "a"), body).is_empty());
    }
    #[test]
    fn tool_stdout_with_git_diff_is_parsed_as_diff() {
        use muqun_gateway::agents::{AgentPart, TimelineItem, TimelineRole, ToolCall};
        use serde_json::json;

        let diff_text = "diff --git a/src/main.rs b/src/main.rs\nindex 1234567..89abcdef 100644\n--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,3 +1,3 @@\n-fn old() {}\n+fn new() {}\n";

        let call: ToolCall = serde_json::from_value(json!({
            "id": "call_1",
            "name": "run_command",
            "state": "completed",
            "status": "completed",
            "input": {"command": "git diff"},
            "output": diff_text,
        }))
        .expect("valid tool call");

        let item = TimelineItem {
            id: "item_1".into(),
            message_id: "m-item_1".into(),
            role: TimelineRole::Assistant,
            part: AgentPart::Tool(call),
            seq: 0,
            updated_ms: 0,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        };

        let res = super::files::diff_source(&item);
        assert!(
            res.is_some(),
            "expected git diff to be extracted as diff source"
        );
        let (_, build) = res.unwrap();
        let files = build();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path(), "src/main.rs");
        assert_eq!(files[0].additions(), 1);
        assert_eq!(files[0].deletions(), 1);
    }

    #[test]
    fn test_no_index_diff() {
        use muqun_gateway::agents::{AgentPart, TimelineItem, TimelineRole, ToolCall};
        use serde_json::json;

        let diff_text = r#"diff --git 1/home/dev/Work/myapp/apps/server/src/adapters/kms/token-cipher-envelope.ts 2/apps/server/src/adapters/kms/token-cipher-envelope.ts
index cd5e778..0d09cd9 100644
--- 1/home/dev/Work/myapp/apps/server/src/adapters/kms/token-cipher-envelope.ts
+++ 2/apps/server/src/adapters/kms/token-cipher-envelope.ts
@@ -2,7 +2,6 @@ import { TokenKeyManagement } from "@example/kernel"
 import { base64Decode, base64Encode, CryptoError, outboundHttp, RetryPolicies, utf8, utf8String } from "@example/sdk"
 import { Effect, Layer, Redacted, Schema, Stream } from "effect"
 import { FetchHttpClient, HttpClient, HttpClientRequest, type HttpClientResponse } from "effect/http"
-import { createHash } from "node:crypto"

 const MAX_RESPONSE_BYTES = 64 * 1_024
 const DATA_KEY_BYTES = 32
@@ -137,10 +136,8 @@ const keyVersion = (ciphertext: string): number | undefined => {
   return Number.isSafeInteger(version) && version > 0 ? version : undefined
 }

-// Field envelopes delimit their fields with colons and bound key ids to 128 bytes.
-// Hash the unambiguous locator, keeping version identity without delimiter collisions.
 const keyIdFor = (config: TokenEnvelopeConfig, version: number) =>
-  `token-cipher-${createHash("sha256").update(`${config.mount}:${config.wrappingKey}`).digest("hex")}-v${version}`
+  `token-cipher:${config.mount}:${config.wrappingKey}:v${version}`

 const expectedKeyId = (config: TokenEnvelopeConfig, ciphertext: string) => {
   const version = keyVersion(ciphertext)
name: Quality
on:
  push:
    branches:
      - main
.gitea/workflows/quality.yml
"#;

        let call: ToolCall = serde_json::from_value(json!({
            "id": "call_1",
            "name": "run_command",
            "state": "completed",
            "status": "completed",
            "input": {
                "command": "git diff --no-index /home/dev/Work/myapp/apps/server/src/adapters/kms/token-cipher-envelope.ts apps/server/src/adapters/kms/token-cipher-envelope.ts | head -75; sed -n '1,80p' /home/dev/Work/myapp/.gitea/workflows/quality.yml 2>/dev/null; rg --files /home/dev/Work/myapp/.gitea/workflows"
            },
            "output": diff_text,
        }))
        .expect("valid tool call");

        let item = TimelineItem {
            id: "item_1".into(),
            message_id: "m-item_1".into(),
            role: TimelineRole::Assistant,
            part: AgentPart::Tool(call),
            seq: 0,
            updated_ms: 0,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        };

        let res = super::files::diff_source(&item);
        assert!(res.is_some());
        let (_, build) = res.unwrap();
        let files = build();
        assert!(!files.is_empty());
        assert!(!files[0].hunks.is_empty());
    }

    #[test]
    fn task_list_checkbox_aligns_with_prose_and_keeps_gap_before_label() {
        use super::{message_style, Kit, Markdown};
        use rune::{Env, Runtime};

        let body = "Must be done before release:\n\n- [ ] **Settle the code scope**: 132 pending in the backend\n- [x] **Tidy the workspace**: separate the 9 projects";
        let mut rt = Runtime::new(
            body,
            |src: &&str, _: &mut rune::Cx<&str>| {
                let k = Kit::neutral(false);
                Markdown::new(*src).style(message_style(&k)).build(&k)
            },
            (720.0, 400.0),
            Env::new(false, 1.0),
        );
        rt.frame(0.0);
        let nodes = rt.elements();
        let checkbox = nodes
            .iter()
            .find(|n| n.role == "checkbox")
            .expect("checkbox row");
        let control = nodes
            .iter()
            .find(|n| n.key.as_deref() == Some("control"))
            .expect("checkbox control circle");
        let item_text = nodes
            .iter()
            .find(|n| {
                n.rect[0] > control.rect[0] + control.rect[2]
                    && (n.rect[1] - checkbox.rect[1]).abs() < 20.0
            })
            .expect("task item body");

        assert!(
            (control.rect[0] - checkbox.rect[0]).abs() < 0.5,
            "checkbox control should align flush-left with prose ({} vs {})",
            control.rect[0],
            checkbox.rect[0]
        );
        let gap = item_text.rect[0] - (control.rect[0] + control.rect[2]);
        assert!(
            gap >= 7.5,
            "checkbox should keep an 8px breathing gap before item text, got {gap}px"
        );
    }

    #[test]
    fn split_plugin_fences_extracts_handled_fences_and_preserves_unhandled() {
        use super::{split_plugin_fences, ProseSegment};
        use crate::config::Language;
        use crate::plugin::{DesktopPlugin, PluginRegistry, PluginViewContext};
        use std::{collections::BTreeSet, sync::Arc};

        struct MockMermaidPlugin;
        impl DesktopPlugin for MockMermaidPlugin {
            fn id(&self) -> &'static str {
                "pele-mermaid"
            }
            fn title(&self, _lang: Language) -> String {
                "Pele Mermaid".into()
            }
            fn icon(&self) -> &'static rune::Icon {
                &crate::ui::parts::glyphs::WORKFLOW
            }
            fn render_tile(
                &self,
                _ctx: &PluginViewContext<'_>,
                _layer: &mut Vec<rune::El>,
            ) -> Option<rune::El> {
                None
            }
            fn is_external(&self) -> bool {
                true
            }
            fn markdown_fence_languages(&self) -> Vec<String> {
                vec!["mermaid".into(), "flowchart".into()]
            }
        }

        let mut reg = PluginRegistry::new();
        reg.register(Arc::new(MockMermaidPlugin));

        let body = "Intro text\n\n```rust\nfn main() {}\n```\n\n```mermaid\nflowchart LR\n  A --> B\n```\n\nOutro.";
        let disabled = BTreeSet::new();
        let segs = split_plugin_fences(body, &reg, &disabled).expect("matched mermaid fence");
        assert_eq!(segs.len(), 3);
        match segs[0] {
            ProseSegment::Markdown(md) => {
                assert!(md.contains("```rust") && md.contains("Intro text"))
            }
            ProseSegment::PluginFence { .. } => panic!("expected markdown before mermaid fence"),
        }
        match segs[1] {
            ProseSegment::PluginFence { lang, code } => {
                assert_eq!(lang, "mermaid");
                assert!(code.contains("A --> B"));
            }
            ProseSegment::Markdown(_) => panic!("expected plugin fence"),
        }
        match segs[2] {
            ProseSegment::Markdown(md) => assert_eq!(md, "Outro."),
            ProseSegment::PluginFence { .. } => panic!("expected trailing markdown"),
        }

        let mut disabled_diagrams = BTreeSet::new();
        disabled_diagrams.insert("pele-mermaid".to_string());
        assert!(
            split_plugin_fences(body, &reg, &disabled_diagrams).is_none(),
            "disabling the fence plugin must fall back to plain markdown"
        );
    }

    #[test]
    fn cjk_math_formulas_rasterize_with_theme_ink_and_non_overlapping_width() {
        let warm_ink = rune::Color::srgb_u8(148, 52, 42);
        // Bundled KaTeX glyphs always rasterize even on minimal headless Linux CI images
        // that only install `fonts-dejavu-core` without a system CJK fallback font.
        let (latin_w, latin_h, latin_rgba) = rune_kit::math::render_rgba_for_proof(
            r"\text{Margin}=\frac{\text{Profit}}{\text{Cost}}\times100\%",
            true,
            14.0,
            warm_ink,
            2.0,
        )
        .expect("bundled KaTeX formula must always rasterize");
        assert!(latin_w >= 200 && latin_h >= 24);
        let (latin_chunks, _) = latin_rgba.as_chunks::<4>();
        let mut latin_ink = 0usize;
        for px in latin_chunks {
            if px[3] > 32 {
                latin_ink += 1;
                assert!(
                    px[0] > px[1].saturating_add(40) && px[0] > px[2].saturating_add(40),
                    "expected bundled math ink pixel to adopt theme color: {px:?}"
                );
            }
        }
        assert!(latin_ink > 100);

        if rune_kit::math::render_rgba_for_proof(r"\text{中}", false, 14.0, warm_ink, 2.0).is_none()
        {
            // Host has no system CJK fallback font installed (e.g. minimal Ubuntu CI container);
            // graceful `None` fallback is expected so Markdown renders raw readable text instead of tofu.
            return;
        }

        let cases: &[(&str, bool, u32)] = &[
            (
                r"\text{命中率}=\frac{\text{命中}}{\text{总数}}\times100\%",
                true,
                250,
            ),
            (r"(1+\text{增长率})", false, 120),
            (r"(1-\text{增长率})", false, 120),
            (r"\text{基准值}\times(1+20\%)", false, 200),
            (r"\text{测量值}-\text{请求总数}", false, 190),
            (r"\text{测量值}\div(1+20\%)", false, 200),
            (
                r"\text{命中率}=\frac{\text{命中}}{\text{请求总数}}\times 100\%",
                true,
                300,
            ),
            (r"x_{\text{总}}+\text{耗时（秒）}", false, 160),
        ];

        for &(tex, display, min_px_w) in cases {
            let (w, h, rgba) =
                rune_kit::math::render_rgba_for_proof(tex, display, 14.0, warm_ink, 2.0)
                    .unwrap_or_else(|| panic!("expected CJK math to rasterize cleanly: {tex}"));
            assert!(
                w >= min_px_w && h >= 24,
                "unexpected dimensions {w}x{h} for {tex} (min_w={min_px_w})"
            );
            assert_eq!(rgba.len(), (w as usize) * (h as usize) * 4);
            let mut ink_pixels = 0usize;
            let mut tinted_pixels = 0usize;
            let (chunks, rem) = rgba.as_chunks::<4>();
            assert!(rem.is_empty());
            for px in chunks {
                if px[3] > 32 {
                    ink_pixels += 1;
                    // Red channel dominates blue/green for `warm_ink`, confirming theme recoloring.
                    if px[0] > px[1].saturating_add(40) && px[0] > px[2].saturating_add(40) {
                        tinted_pixels += 1;
                    }
                }
            }
            assert!(
                ink_pixels > 100,
                "expected visible ink pixels for {tex}, got {ink_pixels}"
            );
            assert!(
                tinted_pixels == ink_pixels,
                "expected all unstyled math ink pixels to adopt theme color for {tex}: {tinted_pixels}/{ink_pixels}"
            );
        }

        // Verify the 4-character denominator (`请求总数`) renders substantially wider than the
        // 2-character denominator (`总数`), proving CJK characters advance cleanly without overlap.
        let (w_short, _, _) = rune_kit::math::render_rgba_for_proof(
            r"\text{命中率}=\frac{\text{命中}}{\text{总数}}\times100\%",
            true,
            14.0,
            warm_ink,
            2.0,
        )
        .expect("short denominator renders");
        let (w_long, _, _) = rune_kit::math::render_rgba_for_proof(
            r"\text{命中率}=\frac{\text{命中}}{\text{请求总数}}\times 100\%",
            true,
            14.0,
            warm_ink,
            2.0,
        )
        .expect("long denominator renders");
        assert!(
            w_long >= w_short + 50,
            "expected 4-char CJK denominator to widen fraction bar ({w_long} vs {w_short})"
        );
    }

    #[test]
    fn markdown_style_math_properties_invalidate_hash_digest() {
        use super::{Kit, MarkdownStyle};
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        fn hash_style(s: &MarkdownStyle) -> u64 {
            let mut h = DefaultHasher::new();
            s.hash(&mut h);
            h.finish()
        }

        let k = Kit::neutral(false);
        let base = MarkdownStyle::from_kit(&k);
        let h_base = hash_style(&base);

        let with_color = base.clone().math_color(rune::Color::srgb_u8(153, 51, 25));
        assert_ne!(
            hash_style(&with_color),
            h_base,
            "math_color must change MarkdownStyle digest"
        );

        let with_inline_bg = base
            .clone()
            .math_inline_bg(rune::Color::srgba_u8(153, 51, 25, 31));
        assert_ne!(
            hash_style(&with_inline_bg),
            h_base,
            "math_inline_bg must change MarkdownStyle digest"
        );

        let with_block = base.clone().math_block(
            rune::Color::srgba_u8(242, 235, 224, 204),
            rune::Color::srgba_u8(153, 51, 25, 64),
        );
        assert_ne!(
            hash_style(&with_block),
            h_base,
            "math_block must change MarkdownStyle digest"
        );
    }

    #[test]
    fn message_style_renders_cjk_display_and_inline_math_with_theme_accents() {
        use super::{message_style, Kit, Markdown};
        use rune::{Env, Runtime};

        struct State {
            body: &'static str,
            math_rev: u64,
        }

        let has_cjk_font = rune_kit::math::render_rgba_for_proof(
            r"\text{中}",
            false,
            14.0,
            rune::Color::srgb_u8(148, 52, 42),
            2.0,
        )
        .is_some();
        let body = if has_cjk_font {
            concat!(
                "设基数为 $1$，系数为 $(1+\\text{增长率})$，核心公式：\n\n",
                "$$\\text{命中率}=\\frac{\\text{命中}}{\\text{请求总数}}\\times 100\\%$$"
            )
        } else {
            concat!(
                "Let base price be $1$, factor be $(1+\\text{rate})$, core formula:\n\n",
                "$$\\text{Margin}=\\frac{\\text{Profit}}{\\text{ActualCost}}\\times 100\\%$$"
            )
        };
        let client = rune_kit::math::Client::default();
        let mut rt = Runtime::new(
            State { body, math_rev: 0 },
            |s: &State, _: &mut rune::Cx<State>| {
                let _ = s.math_rev;
                let k = Kit::neutral(false);
                Markdown::new(s.body).style(message_style(&k)).build(&k)
            },
            (720.0, 400.0),
            Env::new(false, 2.0),
        );
        rt.frame(0.0);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if client.changed() {
                rt.state.math_rev += 1;
                rt.invalidate();
                rt.frame(0.016);
                let has_display_img = rt
                    .elements()
                    .iter()
                    .any(|n| n.key.as_deref() == Some("math") && n.role == "img");
                let image_quads = rt
                    .instances
                    .iter()
                    .filter(|q| q.kind() == Some(rune::render::Kind::Image))
                    .count();
                if has_display_img && image_quads >= 3 {
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        let nodes = rt.elements();
        let display_math = nodes
            .iter()
            .find(|n| n.key.as_deref() == Some("math") && n.role == "img")
            .expect("CJK display math should render as an img node instead of raw fallback");
        assert!(
            display_math.rect[2] > 120.0 && display_math.rect[3] > 20.0,
            "display math bounds should be non-trivial: {:?}",
            display_math.rect
        );
        // 2 inline math formulas ($1$ and $(1+\text{增长率})$) + 1 display math formula = 3 image quads.
        let image_quads = rt
            .instances
            .iter()
            .filter(|q| q.kind() == Some(rune::render::Kind::Image))
            .count();
        assert!(
            image_quads >= 3,
            "expected all inline and display CJK formulas to render as images, got {image_quads}"
        );
    }

    #[test]
    fn prose_accents_highlights_skill_file_links_but_not_regular_web_links() {
        let k = super::Kit::neutral(true);
        let body = "[$release-checklist](file:///home/dev/.agents/skills/release-checklist/SKILL.md) and [docs](https://example.com) and [$web](https://example.com/SKILL.md)";
        let accents = super::prose_accents(body, &k);
        assert_eq!(accents.len(), 1, "only local skill link should be accented");
        assert_eq!(&body[accents[0].0.clone()], "$release-checklist");

        let spaced = "[$my-skill](<file:///home/dev/my skills (v2)/SKILL.md>)";
        let spaced_accents = super::prose_accents(spaced, &k);
        assert_eq!(spaced_accents.len(), 1);
        let multi = "[$alpha](file:///a/SKILL.md) [$beta](file:///b/SKILL.md)";
        let multi_accents = super::prose_accents(multi, &k);
        assert_eq!(multi_accents.len(), 2);
        assert_eq!(&multi[multi_accents[0].0.clone()], "$alpha");
        assert_eq!(&multi[multi_accents[1].0.clone()], "$beta");
    }

    #[test]
    fn inline_code_and_prose_urls_are_highlighted_and_clickable() {
        use rune::{Env, Runtime};

        assert_eq!(
            super::inline_code_url("https://console.example.com/admin").as_deref(),
            Some("https://console.example.com/admin")
        );
        assert_eq!(
            super::inline_code_url("http://localhost:3000/api").as_deref(),
            Some("http://localhost:3000/api")
        );
        assert_eq!(super::inline_code_url("https://<domain>/admin"), None);
        assert_eq!(
            super::inline_code_url("curl -fsSL https://muqun.dev/gateway.sh | sh"),
            None
        );
        // Multibyte UTF-8 strings whose byte length >= 8 must never panic on char boundaries.
        assert_eq!(super::inline_code_url("——status—check——"), None);
        assert_eq!(super::inline_code_url("café—résumé—node"), None);
        assert_eq!(
            super::inline_code_url("https://example.com/docs/overview").as_deref(),
            Some("https://example.com/docs/overview")
        );

        #[derive(Default)]
        struct LinkState {
            opened: Vec<String>,
        }

        const SRC: &str = "1. Verify domain configuration.\n2. Open `https://console.example.com/admin`, or run `curl -fsSL https://muqun.dev/gateway.sh | sh`.";
        let mut rt = Runtime::new(
            LinkState::default(),
            |_: &LinkState, _: &mut rune::Cx<LinkState>| {
                let k = super::Kit::neutral(false);
                super::configure_markdown_links(super::Markdown::new(SRC), &k)
                    .style(super::message_style(&k))
                    .selectable(true)
                    .on_link(|st: &mut LinkState, url: &str| st.opened.push(url.to_owned()))
                    .build(&k)
            },
            (720.0, 240.0),
            Env::new(false, 1.0),
        );
        rt.frame(0.0);

        let links: Vec<String> = rt
            .elements()
            .into_iter()
            .filter(|e| e.role == "link")
            .filter_map(|e| e.key)
            .collect();
        assert_eq!(
            links,
            [
                "https://console.example.com/admin",
                "https://muqun.dev/gateway.sh"
            ]
        );
    }
}
