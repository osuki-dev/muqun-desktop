//! Collapse expanded `<skill ...>...</skill>` prompt blocks and link
//! standalone `$<skill-id>` mentions to their local `SKILL.md` files.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Candidate skill directories under a workspace root.
const WORKSPACE_SKILL_DIRS: &[&str] = &[".agents/skills", ".claude/skills", ".codex/skills"];

/// Candidate skill directories under the user's home directory.
const HOME_SKILL_DIRS: &[&str] = &[
    ".agents/skills",
    ".claude/skills",
    ".codex/skills",
    ".gemini/config/skills",
    ".gemini/antigravity-cli/skills",
    ".gemini/antigravity-cli/builtin/skills",
    ".config/opencode/skills",
];

/// Validate a skill identifier before joining it onto a filesystem path.
fn is_valid_skill_id(skill_id: &str) -> bool {
    let trimmed = skill_id.trim();
    !trimmed.is_empty()
        && trimmed != "."
        && !trimmed.contains('/')
        && !trimmed.contains('\\')
        && !trimmed.contains("..")
        && !trimmed.contains('\0')
}

/// Resolve `<dir>/<skill_id>/SKILL.md` across workspace and standard home
/// skill directories when an upstream adapter or prompt block omits `location`.
pub fn resolve_local_skill_file(skill_id: &str, workspace_cwd: Option<&str>) -> Option<PathBuf> {
    let workspace = workspace_cwd
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
        .map(Path::new);
    let home = dirs::home_dir();
    resolve_local_skill_file_in(skill_id, workspace, home.as_deref())
}

fn resolve_local_skill_file_in(
    skill_id: &str,
    workspace_cwd: Option<&Path>,
    home_dir: Option<&Path>,
) -> Option<PathBuf> {
    let id = skill_id.trim().strip_prefix('$').unwrap_or(skill_id.trim());
    if !is_valid_skill_id(id) {
        return None;
    }
    if let Some(cwd) = workspace_cwd {
        for rel in WORKSPACE_SKILL_DIRS {
            let candidate = cwd.join(rel).join(id).join("SKILL.md");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Some(home) = home_dir {
        for rel in HOME_SKILL_DIRS {
            let candidate = home.join(rel).join(id).join("SKILL.md");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Format a single skill reference as a clickable Markdown pill
/// `[$<name>](file:///...)`, falling back to local skill lookup or inline code
/// `` `$<name>` `` when no file path is available.
pub fn format_skill_mention_markdown(
    name: &str,
    location: Option<&str>,
    workspace_cwd: Option<&str>,
) -> String {
    let clean = name.trim().strip_prefix('$').unwrap_or(name.trim()).trim();
    if clean.is_empty() {
        return String::new();
    }
    let workspace = workspace_cwd
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
        .map(Path::new);
    let home = dirs::home_dir();
    let resolved = location
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            resolve_local_skill_file_in(clean, workspace, home.as_deref())
                .map(|p| p.to_string_lossy().into_owned())
        });
    match resolved {
        Some(path) => format_skill_markdown_link(clean, &path),
        None => format!("`${clean}`"),
    }
}

/// Collapse expanded `<skill ...>...</skill>`, OpenCode
/// `<skill_content ...>...</skill_content>`, and Claude
/// `Base directory for this skill: <dir>` blocks (and streaming unclosed
/// tail blocks) outside fenced code blocks into clickable Markdown links
/// `[$<name>](file:///...)` (or inline code `` `$<name>` `` when no file path
/// is available).
pub fn collapse_skill_blocks_to_markdown(text: &str, workspace_cwd: Option<&str>) -> String {
    let workspace = workspace_cwd
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
        .map(Path::new);
    let home = dirs::home_dir();
    collapse_skill_blocks_with(text, |block| {
        let resolved = block.location.as_deref().map(str::to_owned).or_else(|| {
            resolve_local_skill_file_in(&block.name, workspace, home.as_deref())
                .map(|p| p.to_string_lossy().into_owned())
        });
        match resolved {
            Some(path) => format_skill_markdown_link(&block.name, &path),
            None => format!("`${}`", block.name),
        }
    })
}

/// Collapse both raw `<skill ...>...</skill>` blocks (including provider-truncated
/// `<skill name="..." ...` title prefixes) and already-collapsed
/// `[$<name>](file:///...)` skill Markdown links into plain `$<name>` tokens,
/// suitable for session titles, clipboard copy, and previews.
pub fn collapse_skill_blocks_to_plain(text: &str) -> String {
    let without_xml = collapse_skill_blocks_with(text, |block| format!("${}", block.name));
    let without_links = collapse_skill_links_to_plain(&without_xml);
    collapse_truncated_skill_tag_tail(&without_links)
}

/// Collapse an unclosed `<skill ...` or `<skill_content ...` tag truncated mid-attribute
/// at the end of `text` (for example by an external 80-char session title generator)
/// once its `name="..."` or `id="..."` attribute is already complete.
fn collapse_truncated_skill_tag_tail(text: &str) -> String {
    if !contains_ascii_ignore_case(text, "<skill") {
        return text.to_owned();
    }
    let Some(tag_idx) = text.rfind('<') else {
        return text.to_owned();
    };
    let tail = &text[tag_idx..];
    if tail.contains('>') {
        return text.to_owned();
    }
    let tag_len = if tail.len() > 14
        && tail[..14].eq_ignore_ascii_case("<skill_content")
        && tail.as_bytes()[14].is_ascii_whitespace()
    {
        14
    } else if tail.len() > 6
        && tail[..6].eq_ignore_ascii_case("<skill")
        && tail.as_bytes()[6].is_ascii_whitespace()
    {
        6
    } else {
        return text.to_owned();
    };
    let attrs = &tail[tag_len..];
    for attr_key in ["name=", "id="] {
        if let Some(pos) = attrs.to_ascii_lowercase().find(attr_key) {
            let before = if pos == 0 {
                b' '
            } else {
                attrs.as_bytes()[pos - 1]
            };
            if !before.is_ascii_whitespace() {
                continue;
            }
            let after_eq = attrs[pos + attr_key.len()..].trim_start();
            let Some(quote) = after_eq.as_bytes().first().copied() else {
                continue;
            };
            if quote != b'"' && quote != b'\'' {
                continue;
            }
            let rest = &after_eq[1..];
            if let Some(end_q) = rest.find(quote as char) {
                let raw_name = unescape_xml_attr(&rest[..end_q]);
                let clean = raw_name
                    .trim()
                    .strip_prefix('$')
                    .unwrap_or(raw_name.trim())
                    .trim();
                if is_valid_skill_id(clean) {
                    let mut out = String::with_capacity(tag_idx + clean.len() + 1);
                    out.push_str(&text[..tag_idx]);
                    out.push('$');
                    out.push_str(clean);
                    return out;
                }
            }
        }
    }
    text.to_owned()
}

/// True when a Markdown link represents a local skill file pill:
/// - `label` starts with `$` (length > 1) and `dest_url` is a local file path
///   or URI (not `http://`, `https://`, `mailto:`, or an in-page `#` anchor),
/// - OR `dest_url` points to a local `.../SKILL.md` file (not web/mailto).
pub fn is_skill_markdown_link(label: &str, dest_url: &str) -> bool {
    let dest = dest_url.trim();
    if dest.is_empty() || dest.starts_with('#') || is_external_scheme(dest) {
        return false;
    }
    let path_without_fragment = dest.split('#').next().unwrap_or(dest);
    if path_without_fragment.ends_with("/SKILL.md") || path_without_fragment.ends_with("\\SKILL.md")
    {
        return true;
    }
    let trimmed_label = label.trim();
    trimmed_label.starts_with('$') && trimmed_label.len() > 1
}

/// Rewrite standalone `$<skill-id>` mentions matching `skill_locations` into
/// clickable `[$<skill-id>](file:///...)` Markdown links outside fenced code
/// blocks, inline code spans, existing Markdown links, and LaTeX math
/// (`$...$` / `$$...$$`).
pub fn link_catalog_skill_mentions(text: &str, skill_locations: &[(String, String)]) -> String {
    if skill_locations.is_empty() || !text.contains('$') {
        return text.to_owned();
    }
    let mut lookup: HashMap<String, &str> = HashMap::new();
    for (id, location) in skill_locations {
        let clean_id = id.trim().strip_prefix('$').unwrap_or(id.trim());
        let clean_loc = location.trim();
        if !clean_id.is_empty() && !clean_loc.is_empty() {
            lookup
                .entry(clean_id.to_ascii_lowercase())
                .or_insert(clean_loc);
        }
    }
    if lookup.is_empty() {
        return text.to_owned();
    }

    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut fence: Option<(u8, usize)> = None;
    let mut changed = false;

    while i < bytes.len() {
        if i == 0 || bytes[i - 1] == b'\n' {
            let line_end = line_end_index(bytes, i);
            let line = &text[i..line_end];
            if let Some(updated) = update_fence_state(fence, line) {
                fence = updated;
                out.push_str(line);
                i = line_end;
                continue;
            }
            if fence.is_some() {
                out.push_str(line);
                i = line_end;
                continue;
            }
        }

        if fence.is_some() {
            let line_end = line_end_index(bytes, i);
            out.push_str(&text[i..line_end]);
            i = line_end;
            continue;
        }

        // Preserve backslash escapes such as `\$`.
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next_len = char_len_at(text, i + 1);
            out.push_str(&text[i..i + 1 + next_len]);
            i += 1 + next_len;
            continue;
        }

        // Skip inline code spans `` `...` ``.
        if bytes[i] == b'`' {
            let end = scan_inline_code(bytes, i);
            out.push_str(&text[i..end]);
            i = end;
            continue;
        }

        // Skip existing Markdown links `[...](...)` and images `![...](...)`.
        if bytes[i] == b'[' || (bytes[i] == b'!' && bytes.get(i + 1) == Some(&b'[')) {
            let bracket_start = if bytes[i] == b'!' { i + 1 } else { i };
            if let Some((_, _, link_end)) = parse_markdown_link(text, bracket_start) {
                out.push_str(&text[i..link_end]);
                i = link_end;
                continue;
            }
        }

        // Skip display math `$$...$$`.
        if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'$') {
            let end = scan_display_math(bytes, i);
            out.push_str(&text[i..end]);
            i = end;
            continue;
        }

        if bytes[i] == b'$' {
            let line_end = line_content_end(bytes, i);
            if let Some((token_end, id, location)) = match_standalone_skill_token(text, i, &lookup)
            {
                if !looks_like_inline_math_opener(text, token_end, line_end, &lookup) {
                    out.push_str(&format_skill_markdown_link(id, location));
                    i = token_end;
                    changed = true;
                    continue;
                }
            }

            // If this `$` opens an inline LaTeX math span `$...$` on the same
            // line, copy the whole math span verbatim so nothing inside is rewritten.
            if let Some(math_end) = scan_inline_math_on_line(bytes, i, line_end) {
                out.push_str(&text[i..math_end]);
                i = math_end;
                continue;
            }
        }

        let len = char_len_at(text, i);
        out.push_str(&text[i..i + len]);
        i += len;
    }

    if changed {
        out
    } else {
        text.to_owned()
    }
}

#[derive(Debug, Clone)]
struct ResolvedPromptSkill {
    name: String,
    location: Option<String>,
    body: String,
}

fn escape_xml_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn collect_dollar_id_candidates(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            if let Some(&first) = bytes.get(i + 1) {
                if first.is_ascii_alphanumeric() {
                    let mut end = i + 2;
                    while end < bytes.len()
                        && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-'))
                    {
                        end += 1;
                    }
                    let cand = text[i + 1..end].to_ascii_lowercase();
                    if !out.contains(&cand) {
                        out.push(cand);
                    }
                    i = end;
                    continue;
                }
            }
        }
        i += 1;
    }
    out
}

/// One preloaded user-facing Gateway skill available for `$skill` prompt expansion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptSkill {
    pub name: String,
    pub location: Option<String>,
    pub content: String,
}

/// Expand standalone `$<skill-id>` mentions that match the preloaded
/// user-facing Gateway skills into `<skill ...>...</skill>` blocks for the
/// wire prompt sent to the agent, while rewriting the visible user message
/// into clickable `[$<skill-id>](file:///...)` Markdown links.
///
/// Only the supplied Gateway skills are expanded; local workspace/home agent
/// skills and arbitrary `$name` tokens remain untouched. Code fences, inline
/// code spans, existing Markdown links, and LaTeX math (`$...$` / `$$...$$`)
/// also remain untouched.
pub fn expand_prompt_skill_mentions(text: &str, skills: &[PromptSkill]) -> (String, String) {
    if !text.contains('$') || skills.is_empty() {
        return (text.to_owned(), text.to_owned());
    }
    let candidates = collect_dollar_id_candidates(text);
    if candidates.is_empty() {
        return (text.to_owned(), text.to_owned());
    }

    let mut resolved_map: HashMap<String, ResolvedPromptSkill> = HashMap::new();
    for cand in candidates {
        let Some(skill) = skills.iter().find(|skill| {
            let name = skill
                .name
                .trim()
                .strip_prefix('$')
                .unwrap_or(skill.name.trim())
                .trim();
            name.eq_ignore_ascii_case(&cand)
        }) else {
            continue;
        };
        let name = skill
            .name
            .trim()
            .strip_prefix('$')
            .unwrap_or(skill.name.trim())
            .trim();
        if name.is_empty() || skill.content.trim().is_empty() {
            continue;
        }
        resolved_map.insert(
            cand,
            ResolvedPromptSkill {
                name: name.to_owned(),
                location: skill.location.clone(),
                body: skill.content.clone(),
            },
        );
    }

    if resolved_map.is_empty() {
        return (text.to_owned(), text.to_owned());
    }

    let mut lookup: HashMap<String, &str> = HashMap::with_capacity(resolved_map.len());
    for (key, item) in &resolved_map {
        lookup.insert(key.clone(), item.location.as_deref().unwrap_or(""));
    }

    let bytes = text.as_bytes();
    let mut wire_out = String::with_capacity(text.len() + 512);
    let mut display_out = String::with_capacity(text.len() + 64);
    let mut i = 0usize;
    let mut fence: Option<(u8, usize)> = None;
    let mut changed = false;

    while i < bytes.len() {
        if i == 0 || bytes[i - 1] == b'\n' {
            let line_end = line_end_index(bytes, i);
            let line = &text[i..line_end];
            if let Some(updated) = update_fence_state(fence, line) {
                fence = updated;
                wire_out.push_str(line);
                display_out.push_str(line);
                i = line_end;
                continue;
            }
            if fence.is_some() {
                wire_out.push_str(line);
                display_out.push_str(line);
                i = line_end;
                continue;
            }
        }

        if fence.is_some() {
            let line_end = line_end_index(bytes, i);
            let slice = &text[i..line_end];
            wire_out.push_str(slice);
            display_out.push_str(slice);
            i = line_end;
            continue;
        }

        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next_len = char_len_at(text, i + 1);
            let slice = &text[i..i + 1 + next_len];
            wire_out.push_str(slice);
            display_out.push_str(slice);
            i += 1 + next_len;
            continue;
        }

        if bytes[i] == b'`' {
            let end = scan_inline_code(bytes, i);
            let slice = &text[i..end];
            wire_out.push_str(slice);
            display_out.push_str(slice);
            i = end;
            continue;
        }

        if bytes[i] == b'[' || (bytes[i] == b'!' && bytes.get(i + 1) == Some(&b'[')) {
            let bracket_start = if bytes[i] == b'!' { i + 1 } else { i };
            if let Some((_, _, link_end)) = parse_markdown_link(text, bracket_start) {
                let slice = &text[i..link_end];
                wire_out.push_str(slice);
                display_out.push_str(slice);
                i = link_end;
                continue;
            }
        }

        if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'$') {
            let end = scan_display_math(bytes, i);
            let slice = &text[i..end];
            wire_out.push_str(slice);
            display_out.push_str(slice);
            i = end;
            continue;
        }

        if bytes[i] == b'$' {
            let line_end = line_content_end(bytes, i);
            if let Some((token_end, id, _)) = match_standalone_skill_token(text, i, &lookup) {
                if !looks_like_inline_math_opener(text, token_end, line_end, &lookup) {
                    if let Some(resolved) = resolved_map.get(&id.to_ascii_lowercase()) {
                        let escaped_name = escape_xml_attr(&resolved.name);
                        match resolved.location.as_deref() {
                            Some(loc) if !loc.is_empty() => {
                                let escaped_loc = escape_xml_attr(loc);
                                wire_out.push_str(&format!(
                                    "<skill name=\"{escaped_name}\" location=\"{escaped_loc}\">\n{}\n</skill>",
                                    resolved.body.trim()
                                ));
                                display_out.push_str(&format_skill_markdown_link(id, loc));
                            }
                            _ => {
                                wire_out.push_str(&format!(
                                    "<skill name=\"{escaped_name}\">\n{}\n</skill>",
                                    resolved.body.trim()
                                ));
                                display_out.push_str(&format!("`${id}`"));
                            }
                        }
                        i = token_end;
                        changed = true;
                        continue;
                    }
                }
            }

            if let Some(math_end) = scan_inline_math_on_line(bytes, i, line_end) {
                let slice = &text[i..math_end];
                wire_out.push_str(slice);
                display_out.push_str(slice);
                i = math_end;
                continue;
            }
        }

        let len = char_len_at(text, i);
        let slice = &text[i..i + len];
        wire_out.push_str(slice);
        display_out.push_str(slice);
        i += len;
    }

    if changed {
        (wire_out, display_out)
    } else {
        (text.to_owned(), text.to_owned())
    }
}

#[derive(Debug, Clone)]
struct ParsedSkillBlock {
    name: String,
    location: Option<String>,
}

enum Segment<'a> {
    Literal(&'a str),
    Replaced(String),
}

const CLAUDE_BASE_DIR_PREFIX: &str = "Base directory for this skill:";

fn collapse_skill_blocks_with(
    text: &str,
    mut render: impl FnMut(&ParsedSkillBlock) -> String,
) -> String {
    let has_xml = contains_ascii_ignore_case(text, "<skill");
    let has_claude_base = contains_ascii_ignore_case(text, CLAUDE_BASE_DIR_PREFIX);
    if !has_xml && !has_claude_base {
        return text.to_owned();
    }

    // Claude Code's standalone skill injection begins with
    // `Base directory for this skill: <dir>\n\n...` (outside fenced code).
    if has_claude_base {
        if let Some(block) = parse_claude_base_dir_message(text) {
            return render(&block);
        }
    }

    if !has_xml {
        return text.to_owned();
    }

    let bytes = text.as_bytes();
    let mut segments: Vec<Segment<'_>> = Vec::new();
    let mut lit_start = 0usize;
    let mut i = 0usize;
    let mut fence: Option<(u8, usize)> = None;
    let mut found_any = false;

    while i < bytes.len() {
        if i == 0 || bytes[i - 1] == b'\n' {
            let line_end = line_end_index(bytes, i);
            let line = &text[i..line_end];
            if let Some(updated) = update_fence_state(fence, line) {
                fence = updated;
                i = line_end;
                continue;
            }
            if fence.is_some() {
                i = line_end;
                continue;
            }
        }

        if fence.is_some() {
            i = line_end_index(bytes, i);
            continue;
        }

        if bytes[i] == b'<' {
            if let Some((block, block_end)) = parse_skill_block_at(text, i) {
                if i > lit_start {
                    segments.push(Segment::Literal(&text[lit_start..i]));
                }
                segments.push(Segment::Replaced(render(&block)));
                found_any = true;
                i = block_end;
                lit_start = block_end;
                continue;
            }
        }

        i += char_len_at(text, i);
    }

    if !found_any {
        return text.to_owned();
    }

    if lit_start < text.len() {
        segments.push(Segment::Literal(&text[lit_start..]));
    }

    assemble_normalized_segments(&segments)
}

/// Join literal and replaced segments while normalizing excess blank lines
/// adjacent to replaced skill blocks without disturbing unrelated text.
fn assemble_normalized_segments(segments: &[Segment<'_>]) -> String {
    let mut out = String::new();
    let last_idx = segments.len().saturating_sub(1);

    for (idx, seg) in segments.iter().enumerate() {
        match seg {
            Segment::Replaced(rep) => out.push_str(rep),
            Segment::Literal(lit) => {
                let prev_replaced = idx > 0 && matches!(segments[idx - 1], Segment::Replaced(_));
                let next_replaced =
                    idx < last_idx && matches!(segments[idx + 1], Segment::Replaced(_));

                let mut slice = *lit;
                // Standalone leading/trailing whitespace-only padding around a skill block.
                if idx == 0 && next_replaced && slice.trim().is_empty() {
                    continue;
                }
                if idx == last_idx && prev_replaced && slice.trim().is_empty() {
                    continue;
                }

                // Cap leading blank lines right after a replaced block to at most `\n\n`.
                let mut leading_blank_cap = false;
                if prev_replaced {
                    let (nl_count, after_nls) = count_leading_newlines(slice);
                    if nl_count >= 3 {
                        leading_blank_cap = true;
                        slice = &slice[after_nls..];
                    }
                }

                // Cap trailing blank lines right before a replaced block to at most `\n\n`.
                let mut trailing_blank_cap = false;
                if next_replaced {
                    let (nl_count, before_nls) = count_trailing_newlines(slice);
                    if nl_count >= 3 {
                        trailing_blank_cap = true;
                        slice = &slice[..before_nls];
                    }
                }

                if leading_blank_cap {
                    out.push_str("\n\n");
                }
                out.push_str(slice);
                if trailing_blank_cap && !(leading_blank_cap && slice.is_empty()) {
                    out.push_str("\n\n");
                }
            }
        }
    }

    out
}

fn count_leading_newlines(s: &str) -> (usize, usize) {
    let bytes = s.as_bytes();
    let mut pos = 0;
    let mut count = 0;
    while pos < bytes.len() {
        if bytes[pos] == b'\r' && bytes.get(pos + 1) == Some(&b'\n') {
            count += 1;
            pos += 2;
        } else if bytes[pos] == b'\n' {
            count += 1;
            pos += 1;
        } else {
            break;
        }
    }
    (count, pos)
}

fn count_trailing_newlines(s: &str) -> (usize, usize) {
    let bytes = s.as_bytes();
    let mut pos = bytes.len();
    let mut count = 0;
    while pos > 0 {
        if bytes[pos - 1] == b'\n' {
            count += 1;
            pos -= 1;
            if pos > 0 && bytes[pos - 1] == b'\r' {
                pos -= 1;
            }
        } else {
            break;
        }
    }
    (count, pos)
}

fn parse_claude_base_dir_message(text: &str) -> Option<ParsedSkillBlock> {
    let trimmed = text.trim_start();
    if !starts_with_ignore_case(trimmed, CLAUDE_BASE_DIR_PREFIX) {
        return None;
    }
    let after_prefix = &trimmed[CLAUDE_BASE_DIR_PREFIX.len()..];
    let first_line = after_prefix.lines().next().unwrap_or("").trim();
    if first_line.is_empty() {
        return None;
    }
    let (name, location) = skill_name_and_file_from_base_dir(first_line)?;
    Some(ParsedSkillBlock {
        name,
        location: Some(location),
    })
}

fn skill_name_and_file_from_base_dir(raw_dir: &str) -> Option<(String, String)> {
    let cleaned = raw_dir.trim().trim_end_matches(['/', '\\']);
    if cleaned.is_empty() {
        return None;
    }
    let (dir, file) = if cleaned.ends_with("/SKILL.md") || cleaned.ends_with("\\SKILL.md") {
        let parent = &cleaned[..cleaned.len() - "/SKILL.md".len()];
        (parent.trim_end_matches(['/', '\\']), cleaned.to_owned())
    } else {
        let sep = if cleaned.contains('\\') && !cleaned.contains('/') {
            '\\'
        } else {
            '/'
        };
        (cleaned, format!("{cleaned}{sep}SKILL.md"))
    };
    let basename = dir
        .rsplit(['/', '\\'])
        .next()
        .map(str::trim)
        .and_then(|s| s.strip_prefix('$').or(Some(s)))
        .filter(|s| !s.is_empty())?;
    Some((basename.to_owned(), file))
}

fn extract_body_base_dir_skill_file(body: &str) -> Option<String> {
    for line in body.lines().take(6) {
        let trimmed = line.trim();
        if starts_with_ignore_case(trimmed, CLAUDE_BASE_DIR_PREFIX) {
            let dir = trimmed[CLAUDE_BASE_DIR_PREFIX.len()..].trim();
            if let Some((_, file)) = skill_name_and_file_from_base_dir(dir) {
                return Some(file);
            }
        }
    }
    None
}

fn parse_skill_block_at(text: &str, start: usize) -> Option<(ParsedSkillBlock, usize)> {
    let rest = text.get(start..)?;
    let (tag_name, tag_len) = if rest.len() >= 15
        && rest[..14].eq_ignore_ascii_case("<skill_content")
        && matches!(rest.as_bytes()[14], b' ' | b'\t' | b'\n' | b'\r')
    {
        ("skill_content", 14)
    } else if rest.len() >= 7
        && rest[..6].eq_ignore_ascii_case("<skill")
        && matches!(rest.as_bytes()[6], b' ' | b'\t' | b'\n' | b'\r')
    {
        ("skill", 6)
    } else {
        return None;
    };

    let bytes = text.as_bytes();
    let mut pos = start + tag_len;
    let mut attr_name: Option<String> = None;
    let mut attr_id: Option<String> = None;
    let mut attr_location: Option<String> = None;
    let mut attr_path: Option<String> = None;
    let mut self_closing = false;

    loop {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= bytes.len() {
            return None;
        }
        if bytes[pos] == b'>' {
            pos += 1;
            break;
        }
        if bytes[pos] == b'/' && bytes.get(pos + 1) == Some(&b'>') {
            self_closing = true;
            pos += 2;
            break;
        }

        let key_start = pos;
        while pos < bytes.len()
            && (bytes[pos].is_ascii_alphanumeric() || matches!(bytes[pos], b'_' | b'-' | b':'))
        {
            pos += 1;
        }
        if pos == key_start {
            return None;
        }
        let key = &text[key_start..pos];

        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if bytes.get(pos) != Some(&b'=') {
            return None;
        }
        pos += 1;
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }

        let quote = *bytes.get(pos)?;
        if quote != b'"' && quote != b'\'' {
            return None;
        }
        pos += 1;
        let val_start = pos;
        while pos < bytes.len() && bytes[pos] != quote {
            pos += 1;
        }
        if pos >= bytes.len() {
            return None;
        }
        let raw_val = &text[val_start..pos];
        pos += 1; // consume closing quote

        if pos < bytes.len()
            && !bytes[pos].is_ascii_whitespace()
            && bytes[pos] != b'>'
            && !(bytes[pos] == b'/' && bytes.get(pos + 1) == Some(&b'>'))
        {
            return None;
        }

        let val = unescape_xml_attr(raw_val);
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            if key.eq_ignore_ascii_case("name") {
                attr_name = Some(trimmed.to_owned());
            } else if key.eq_ignore_ascii_case("id") {
                attr_id = Some(trimmed.to_owned());
            } else if key.eq_ignore_ascii_case("location") {
                attr_location = Some(trimmed.to_owned());
            } else if key.eq_ignore_ascii_case("path") {
                attr_path = Some(trimmed.to_owned());
            }
        }
    }

    let raw_name = attr_name.or(attr_id)?;
    let clean_name = raw_name
        .trim()
        .strip_prefix('$')
        .unwrap_or(raw_name.trim())
        .trim();
    if clean_name.is_empty() {
        return None;
    }
    let (block_end, body_slice) = if self_closing {
        (pos, "")
    } else {
        match find_closing_tag_span(text, pos, tag_name) {
            Some((close_start, close_end)) => (close_end, &text[pos..close_start]),
            None => (text.len(), &text[pos..]),
        }
    };
    let location = attr_location
        .or(attr_path)
        .or_else(|| extract_body_base_dir_skill_file(body_slice));

    Some((
        ParsedSkillBlock {
            name: clean_name.to_owned(),
            location,
        },
        block_end,
    ))
}

fn find_closing_tag_span(text: &str, from: usize, tag_name: &str) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let tag_len = tag_name.len();
    let min_len = 2 + tag_len + 1;
    let mut i = from;
    while i + min_len <= bytes.len() {
        if bytes[i] == b'<'
            && bytes[i + 1] == b'/'
            && text[i + 2..i + 2 + tag_len].eq_ignore_ascii_case(tag_name)
        {
            let mut j = i + 2 + tag_len;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if bytes.get(j) == Some(&b'>') {
                return Some((i, j + 1));
            }
        }
        i += 1;
    }
    None
}

fn unescape_xml_attr(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_owned();
    }
    raw.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn collapse_skill_links_to_plain(text: &str) -> String {
    if !text.contains("[$") {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut fence: Option<(u8, usize)> = None;
    let mut changed = false;

    while i < bytes.len() {
        if i == 0 || bytes[i - 1] == b'\n' {
            let line_end = line_end_index(bytes, i);
            let line = &text[i..line_end];
            if let Some(updated) = update_fence_state(fence, line) {
                fence = updated;
                out.push_str(line);
                i = line_end;
                continue;
            }
            if fence.is_some() {
                out.push_str(line);
                i = line_end;
                continue;
            }
        }

        if fence.is_some() {
            let line_end = line_end_index(bytes, i);
            out.push_str(&text[i..line_end]);
            i = line_end;
            continue;
        }

        if bytes[i] == b'`' {
            let end = scan_inline_code(bytes, i);
            out.push_str(&text[i..end]);
            i = end;
            continue;
        }

        if bytes[i] == b'[' && (i == 0 || bytes[i - 1] != b'!') {
            if let Some((label, dest, end)) = parse_markdown_link(text, i) {
                let trimmed = label.trim();
                if trimmed.starts_with('$') && is_skill_markdown_link(trimmed, dest) {
                    out.push_str(trimmed);
                    i = end;
                    changed = true;
                    continue;
                }
            }
        }

        let len = char_len_at(text, i);
        out.push_str(&text[i..i + len]);
        i += len;
    }

    if changed {
        out
    } else {
        text.to_owned()
    }
}

fn format_skill_markdown_link(name: &str, location: &str) -> String {
    let clean = name.trim().strip_prefix('$').unwrap_or(name.trim());
    let dest = format_skill_destination(location);
    format!("[${clean}]({dest})")
}

fn format_skill_destination(location: &str) -> String {
    let loc = location.trim();
    let uri = if starts_with_ignore_case(loc, "file://") || starts_with_ignore_case(loc, "sandbox:")
    {
        loc.to_owned()
    } else if let Some(rest) = loc.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            path_to_file_uri(&home.join(rest).to_string_lossy())
        } else {
            loc.to_owned()
        }
    } else {
        path_to_file_uri(loc)
    };
    if uri
        .chars()
        .any(|c| c.is_ascii_whitespace() || matches!(c, '(' | ')' | '<' | '>'))
    {
        let escaped = uri.replace('<', "%3C").replace('>', "%3E");
        format!("<{escaped}>")
    } else {
        uri
    }
}

fn path_to_file_uri(path: &str) -> String {
    if path.starts_with('/') {
        format!("file://{path}")
    } else if is_windows_drive_path(path) {
        let normalized = path.replace('\\', "/");
        format!("file:///{normalized}")
    } else {
        path.to_owned()
    }
}

fn is_windows_drive_path(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'/' | b'\\')
}

fn is_external_scheme(dest: &str) -> bool {
    starts_with_ignore_case(dest, "http://")
        || starts_with_ignore_case(dest, "https://")
        || starts_with_ignore_case(dest, "mailto:")
}

fn starts_with_ignore_case(haystack: &str, prefix: &str) -> bool {
    haystack
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

fn line_end_index(bytes: &[u8], from: usize) -> usize {
    match bytes[from..].iter().position(|&b| b == b'\n') {
        Some(rel) => from + rel + 1,
        None => bytes.len(),
    }
}

fn line_content_end(bytes: &[u8], from: usize) -> usize {
    let mut end = match bytes[from..].iter().position(|&b| b == b'\n') {
        Some(rel) => from + rel,
        None => bytes.len(),
    };
    if end > from && bytes[end - 1] == b'\r' {
        end -= 1;
    }
    end
}

/// Update CommonMark fenced code block state on a line. Returns `Some(next)`
/// if this line opens or closes a fence, or `None` if it is a normal line.
fn update_fence_state(current: Option<(u8, usize)>, raw_line: &str) -> Option<Option<(u8, usize)>> {
    let line = raw_line.trim_end_matches(['\r', '\n']);
    let bytes = line.as_bytes();
    let mut indent = 0;
    while indent < bytes.len() && indent < 3 && bytes[indent] == b' ' {
        indent += 1;
    }
    let rest = &bytes[indent..];
    let &ch = rest.first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let run = rest.iter().take_while(|&&b| b == ch).count();
    if run < 3 {
        return None;
    }
    let tail = &rest[run..];
    match current {
        None => {
            if ch == b'`' && tail.contains(&b'`') {
                return None;
            }
            Some(Some((ch, run)))
        }
        Some((open_ch, open_len)) => {
            if ch == open_ch && run >= open_len && tail.iter().all(|b| b.is_ascii_whitespace()) {
                Some(None)
            } else {
                None
            }
        }
    }
}

fn scan_inline_code(bytes: &[u8], start: usize) -> usize {
    let tick_len = bytes[start..].iter().take_while(|&&b| b == b'`').count();
    let mut i = start + tick_len;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if run == tick_len {
                return i + run;
            }
            i += run;
            continue;
        }
        i += 1;
    }
    start + tick_len
}

fn scan_display_math(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 2;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'$' && bytes[i + 1] == b'$' {
            return i + 2;
        }
        i += 1;
    }
    bytes.len()
}

fn scan_inline_math_on_line(bytes: &[u8], start: usize, line_end: usize) -> Option<usize> {
    if start + 1 >= line_end {
        return None;
    }
    let mut i = start + 1;
    while i < line_end {
        if bytes[i] == b'\\' && i + 1 < line_end {
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            i = scan_inline_code(bytes, i).min(line_end);
            continue;
        }
        if bytes[i] == b'$' {
            if bytes.get(i + 1) == Some(&b'$') {
                return None;
            }
            if i > start + 1 {
                return Some(i + 1);
            }
            return None;
        }
        i += 1;
    }
    None
}

/// Parse an inline Markdown link `[label](dest)` or `[label](<dest>)` starting
/// at `start` (pointing at `[`). Returns `(label, dest, end_index)`.
fn parse_markdown_link(text: &str, start: usize) -> Option<(&str, &str, usize)> {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&b'[') {
        return None;
    }
    let mut i = start + 1;
    let mut depth = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() => i += 2,
            b'\n' | b'\r' => return None,
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    if depth != 0 || i >= bytes.len() || bytes.get(i + 1) != Some(&b'(') {
        return None;
    }
    let label = &text[start + 1..i];
    let dest_open = i + 2;
    if dest_open >= bytes.len() {
        return None;
    }

    if bytes[dest_open] == b'<' {
        let mut j = dest_open + 1;
        while j < bytes.len() {
            match bytes[j] {
                b'\\' if j + 1 < bytes.len() => j += 2,
                b'\n' | b'\r' | b'<' => return None,
                b'>' => {
                    if bytes.get(j + 1) == Some(&b')') {
                        return Some((label, &text[dest_open + 1..j], j + 2));
                    }
                    return None;
                }
                _ => j += 1,
            }
        }
        None
    } else {
        let mut j = dest_open;
        let mut paren_depth = 0usize;
        while j < bytes.len() {
            match bytes[j] {
                b'\\' if j + 1 < bytes.len() => j += 2,
                b'\n' | b'\r' | b' ' | b'\t' => return None,
                b'(' => {
                    paren_depth += 1;
                    j += 1;
                }
                b')' => {
                    if paren_depth == 0 {
                        if j == dest_open {
                            return None;
                        }
                        return Some((label, &text[dest_open..j], j + 1));
                    }
                    paren_depth -= 1;
                    j += 1;
                }
                _ => j += 1,
            }
        }
        None
    }
}

/// Match a standalone `$<id>` at `pos` against `lookup`.
fn match_standalone_skill_token<'a>(
    text: &'a str,
    pos: usize,
    lookup: &HashMap<String, &'a str>,
) -> Option<(usize, &'a str, &'a str)> {
    let bytes = text.as_bytes();
    if bytes.get(pos) != Some(&b'$') {
        return None;
    }
    if pos > 0 {
        let prev = text[..pos].chars().next_back()?;
        if !prev.is_whitespace() {
            return None;
        }
    }
    let id_start = pos + 1;
    let first = *bytes.get(id_start)?;
    if !first.is_ascii_alphanumeric() {
        return None;
    }
    let mut end = id_start + 1;
    while end < bytes.len()
        && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-'))
    {
        end += 1;
    }
    if end < bytes.len() {
        let next = text[end..].chars().next()?;
        if !next.is_whitespace() {
            return None;
        }
    }
    let id = &text[id_start..end];
    let location = *lookup.get(&id.to_ascii_lowercase())?;
    Some((end, id, location))
}

/// Guard against mistaking the start of inline LaTeX math (e.g. `$x + y$` when
/// a skill named `x` happens to exist) for a standalone skill mention.
fn looks_like_inline_math_opener<'a>(
    text: &'a str,
    after_token: usize,
    line_end: usize,
    lookup: &HashMap<String, &'a str>,
) -> bool {
    let bytes = text.as_bytes();
    let mut dollars: Vec<(bool, bool)> = Vec::new();
    let mut i = after_token;

    while i < line_end {
        if bytes[i] == b'\\' && i + 1 < line_end {
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            i = scan_inline_code(bytes, i).min(line_end);
            continue;
        }
        if bytes[i] == b'$' {
            if bytes.get(i + 1) == Some(&b'$') {
                i += 2;
                continue;
            }
            let preceded_by_ws = i == 0
                || text[..i]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace);
            if let Some((tok_end, _, _)) = match_standalone_skill_token(text, i, lookup) {
                dollars.push((preceded_by_ws, true));
                i = tok_end;
                continue;
            }
            dollars.push((preceded_by_ws, false));
        }
        i += 1;
    }

    let mut idx = 0;
    while idx < dollars.len() {
        let (preceded_by_ws, is_skill) = dollars[idx];
        if !preceded_by_ws {
            // A closing `$` (e.g. `y$` in `$x + y$`) closes the candidate opener.
            return true;
        }
        if !is_skill {
            // A non-skill `$` pairs with the next `$` as a self-contained inline
            // math span (e.g. `$1$`), or else closes the candidate opener (e.g. `$x + 1 $`).
            if idx + 1 < dollars.len() {
                idx += 2;
                continue;
            }
            return true;
        }
        // A standalone skill token later on the same line: if immediately followed
        // by a closing `$` (e.g. `$x + y$` after `$release-checklist`), consume that
        // self-contained math pair; otherwise treat it as another skill mention.
        if let Some(&(next_ws, next_is_skill)) = dollars.get(idx + 1) {
            if !next_ws || (!next_is_skill && idx + 2 == dollars.len()) {
                idx += 2;
                continue;
            }
        }
        idx += 1;
    }
    false
}

fn char_len_at(s: &str, idx: usize) -> usize {
    s[idx..].chars().next().map_or(1, char::len_utf8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapses_pi_expanded_skill_block_preserving_user_prompt() {
        let input = concat!(
            "<skill name=\"release-checklist\" location=\"/home/dev/.agents/skills/release-checklist/SKILL.md\">\n",
            "References are relative to /home/dev/.agents/skills/release-checklist.\n\n",
            "# Release Checklist\n",
            "Lots of instructions...\n",
            "</skill>\n\n",
            "Export architecture diagram to the output folder"
        );
        assert_eq!(
            collapse_skill_blocks_to_markdown(input, None),
            "[$release-checklist](file:///home/dev/.agents/skills/release-checklist/SKILL.md)\n\nExport architecture diagram to the output folder"
        );
        assert_eq!(
            collapse_skill_blocks_to_plain(input),
            "$release-checklist\n\nExport architecture diagram to the output folder"
        );
    }

    #[test]
    fn supports_attribute_orders_single_quotes_id_path_and_multiple_blocks() {
        let input = concat!(
            "<skill path='/tmp/skills/alpha/SKILL.md' id='alpha'>\nbody a\n</skill>\n\n",
            "<skill location=\"/tmp/my skills (v2)/beta/SKILL.md\" name=\"beta\">\nbody b\n</skill>\n\n",
            "Run both"
        );
        assert_eq!(
            collapse_skill_blocks_to_markdown(input, None),
            "[$alpha](file:///tmp/skills/alpha/SKILL.md)\n\n[$beta](<file:///tmp/my skills (v2)/beta/SKILL.md>)\n\nRun both"
        );
        assert_eq!(
            collapse_skill_blocks_to_plain(input),
            "$alpha\n\n$beta\n\nRun both"
        );
    }

    #[test]
    fn collapses_streaming_unclosed_skill_tail_and_standalone_blocks() {
        let streaming =
            "<skill name=\"release-checklist\" location=\"/a/SKILL.md\">\n# Partial streamed SKILL.md";
        assert_eq!(
            collapse_skill_blocks_to_markdown(streaming, None),
            "[$release-checklist](file:///a/SKILL.md)"
        );
        assert_eq!(
            collapse_skill_blocks_to_plain(streaming),
            "$release-checklist"
        );

        let standalone = "\n<skill name=\"commit\" location=\"/b/SKILL.md\">\nbody\n</skill>\n";
        assert_eq!(
            collapse_skill_blocks_to_markdown(standalone, None),
            "[$commit](file:///b/SKILL.md)"
        );
    }

    #[test]
    fn ignores_skill_blocks_inside_fenced_code_blocks() {
        let input = "Example:\n```xml\n<skill name=\"demo\" location=\"/x/SKILL.md\">\nbody\n</skill>\n```\n~~~xml\n<skill name=\"demo2\" location=\"/y/SKILL.md\">\nbody\n</skill>\n~~~";
        assert_eq!(collapse_skill_blocks_to_markdown(input, None), input);
        assert_eq!(collapse_skill_blocks_to_plain(input), input);
    }

    #[test]
    fn falls_back_to_inline_code_when_no_location_or_local_file_exists() {
        let input = "<skill name=\"nonexistent-skill-xyz-999\">\nbody\n</skill>\n\nHello";
        assert_eq!(
            collapse_skill_blocks_to_markdown(input, None),
            "`$nonexistent-skill-xyz-999`\n\nHello"
        );
        assert_eq!(
            collapse_skill_blocks_to_plain(input),
            "$nonexistent-skill-xyz-999\n\nHello"
        );
    }

    #[test]
    fn resolves_local_skill_file_and_blocks_path_traversal() {
        let base = std::env::temp_dir().join(format!(
            "muqun-skill-mentions-test-{}",
            uuid::Uuid::new_v4()
        ));
        let workspace = base.join("ws");
        let home = base.join("home");
        let ws_skill = workspace.join(".agents/skills/ws-only/SKILL.md");
        let home_skill = home.join(".gemini/config/skills/home-only/SKILL.md");
        std::fs::create_dir_all(ws_skill.parent().unwrap()).unwrap();
        std::fs::create_dir_all(home_skill.parent().unwrap()).unwrap();
        std::fs::write(&ws_skill, "# ws").unwrap();
        std::fs::write(&home_skill, "# home").unwrap();

        assert_eq!(
            resolve_local_skill_file_in("ws-only", Some(&workspace), Some(&home)),
            Some(ws_skill.clone())
        );
        assert_eq!(
            resolve_local_skill_file_in("home-only", Some(&workspace), Some(&home)),
            Some(home_skill.clone())
        );
        assert_eq!(
            resolve_local_skill_file_in("../escape", Some(&workspace), Some(&home)),
            None
        );
        assert_eq!(
            resolve_local_skill_file_in("a/b", Some(&workspace), Some(&home)),
            None
        );
        assert_eq!(
            resolve_local_skill_file_in("a\\b", Some(&workspace), Some(&home)),
            None
        );

        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn collapses_skill_markdown_links_to_plain_text_without_touching_regular_links() {
        let input = "[$release-checklist](file:///home/dev/.agents/skills/release-checklist/SKILL.md)\n\nSee [docs](https://example.com) and [$spaced](<file:///home/dev/my skills/SKILL.md>) and `[$code](file:///a/SKILL.md)`";
        assert_eq!(
            collapse_skill_blocks_to_plain(input),
            "$release-checklist\n\nSee [docs](https://example.com) and $spaced and `[$code](file:///a/SKILL.md)`"
        );
    }

    #[test]
    fn identifies_skill_markdown_links_accurately() {
        assert!(is_skill_markdown_link(
            "$release-checklist",
            "file:///home/dev/.agents/skills/release-checklist/SKILL.md"
        ));
        assert!(is_skill_markdown_link(
            "$release-checklist",
            "/home/dev/.agents/skills/release-checklist/SKILL.md"
        ));
        assert!(is_skill_markdown_link(
            "release-checklist",
            "file:///home/dev/.agents/skills/release-checklist/SKILL.md"
        ));
        assert!(is_skill_markdown_link(
            "demo",
            "C:\\Users\\me\\.agents\\skills\\demo\\SKILL.md"
        ));
        assert!(!is_skill_markdown_link(
            "$release-checklist",
            "https://example.com/SKILL.md"
        ));
        assert!(!is_skill_markdown_link(
            "$release-checklist",
            "mailto:test@example.com"
        ));
        assert!(!is_skill_markdown_link(
            "notes",
            "file:///home/dev/notes.md"
        ));
        assert!(!is_skill_markdown_link("$", "file:///home/dev/notes.md"));
    }

    #[test]
    fn links_catalog_skill_mentions_while_never_touching_latex_math_or_code() {
        let catalog = vec![
            (
                "release-checklist".to_string(),
                "/home/dev/.agents/skills/release-checklist/SKILL.md".to_string(),
            ),
            (
                "find-skills".to_string(),
                "/home/dev/.agents/skills/find-skills/SKILL.md".to_string(),
            ),
            // Deliberately include single-letter `x` to prove LaTeX `$x + y$` is still protected!
            (
                "x".to_string(),
                "/home/dev/.agents/skills/x/SKILL.md".to_string(),
            ),
        ];

        assert_eq!(
            link_catalog_skill_mentions("$release-checklist Export architecture diagram", &catalog),
            "[$release-checklist](file:///home/dev/.agents/skills/release-checklist/SKILL.md) Export architecture diagram"
        );
        assert_eq!(
            link_catalog_skill_mentions("$release-checklist $find-skills please", &catalog),
            "[$release-checklist](file:///home/dev/.agents/skills/release-checklist/SKILL.md) [$find-skills](file:///home/dev/.agents/skills/find-skills/SKILL.md) please"
        );
        assert_eq!(
            link_catalog_skill_mentions("$release-checklist solve $x + y$", &catalog),
            "[$release-checklist](file:///home/dev/.agents/skills/release-checklist/SKILL.md) solve $x + y$"
        );

        // LaTeX math must NEVER be touched.
        for untouched in [
            r"$\text{measured}-\text{requested}$",
            "$x + y$",
            "$x + 1$",
            "$x + 1 $",
            "$$x + y$$",
            "Let base be $1$, factor be $(1+\\text{growth})$, find $x + y$",
            "`$release-checklist`",
            "```\n$release-checklist\n```",
            "[$release-checklist](file:///home/dev/.agents/skills/release-checklist/SKILL.md)",
            "prefix$release-checklist",
            "$release-checklist-extra",
        ] {
            assert_eq!(
                link_catalog_skill_mentions(untouched, &catalog),
                untouched,
                "must not rewrite: {untouched}"
            );
        }
    }

    #[test]
    fn collapses_opencode_skill_content_and_claude_base_directory_blocks() {
        let opencode = concat!(
            "<skill_content name=\"release-checklist\">\n",
            "Base directory for this skill: /home/dev/.agents/skills/release-checklist\n\n",
            "# Release Checklist\nLong instructions...\n",
            "</skill_content>\n\n",
            "Upload answers"
        );
        assert_eq!(
            collapse_skill_blocks_to_markdown(opencode, None),
            "[$release-checklist](file:///home/dev/.agents/skills/release-checklist/SKILL.md)\n\nUpload answers"
        );
        assert_eq!(
            collapse_skill_blocks_to_plain(opencode),
            "$release-checklist\n\nUpload answers"
        );

        let claude = concat!(
            "Base directory for this skill: /home/dev/.claude/skills/release-checklist\n\n",
            "# Release Checklist\nFull Claude expanded SKILL.md body..."
        );
        assert_eq!(
            collapse_skill_blocks_to_markdown(claude, None),
            "[$release-checklist](file:///home/dev/.claude/skills/release-checklist/SKILL.md)"
        );
        assert_eq!(collapse_skill_blocks_to_plain(claude), "$release-checklist");

        // Prose or fenced code mentioning the phrase mid-text must not be collapsed.
        let fenced = "```text\nBase directory for this skill: /home/dev/.claude/skills/demo\n```";
        assert_eq!(collapse_skill_blocks_to_markdown(fenced, None), fenced);
        let prose = "Note: Claude prints Base directory for this skill: /tmp/foo";
        assert_eq!(collapse_skill_blocks_to_markdown(prose, None), prose);
    }

    #[test]
    fn expands_gateway_prompt_skills_while_preserving_latex_and_roundtripping_collapse() {
        let temp = tempfile::tempdir().unwrap();
        let location = temp.path().join("homework-check").join("SKILL.md");
        let skills = vec![PromptSkill {
            name: "homework-check".into(),
            location: Some(location.to_string_lossy().into_owned()),
            content: "# Homework & Worksheet Review\nCheck each answer in order.".into(),
        }];
        let input = "$homework-check Please check question 3 where $x^2 - 5x + 6 = 0$";
        let (wire, display) = expand_prompt_skill_mentions(input, &skills);
        assert!(wire.contains("<skill name=\"homework-check\""));
        assert!(wire.contains("# Homework & Worksheet Review"));
        assert!(wire.contains("$x^2 - 5x + 6 = 0$"));
        assert!(display.starts_with("[$homework-check]("));
        assert!(display.ends_with("Please check question 3 where $x^2 - 5x + 6 = 0$"));
        assert_eq!(collapse_skill_blocks_to_markdown(&wire, None), display);
        let truncated_title: String = wire.chars().take(64).collect();
        assert_eq!(
            collapse_skill_blocks_to_plain(&truncated_title),
            "$homework-check"
        );

        // Only preloaded user-facing Gateway skills expand; arbitrary $tokens stay untouched.
        let (unchanged_wire, unchanged_display) = expand_prompt_skill_mentions(
            "Use $local-only and $release-checklist with $homework-check",
            &skills[..1],
        );
        assert!(unchanged_wire.contains("$local-only"));
        assert!(unchanged_wire.contains("$release-checklist"));
        assert!(unchanged_wire.contains("<skill name=\"homework-check\""));
        assert!(unchanged_display.contains("$local-only"));
        assert!(unchanged_display.contains("$release-checklist"));

        // No preloaded skills means no expansion and no filesystem lookup.
        let (empty_wire, empty_display) = expand_prompt_skill_mentions("$homework-check", &[]);
        assert_eq!(empty_wire, "$homework-check");
        assert_eq!(empty_display, "$homework-check");
    }
}
