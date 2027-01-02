//! Automatic dynamic `cwd` perception for Named Bots across all 11 agent
//! adapters (`pi`, `opencode`, `codex`, `claude`, `antigravity`, `copilot`,
//! `fx`, `grok`, `qoder`, `deepseek`, `t3`).
//!
//! Persistent Named Bot resident sessions (`bot_homes.asid`) should never stay
//! stuck on their creation directory when the user or the Bot works in another
//! repository or project folder:
//! - While a turn is running (`Busy`), Gateway perceives workspace changes from
//!   tool calls and location events, updates an in-memory live overlay read by
//!   `SessionService::overlay_one` and `agent_event_record`, persists the new
//!   `cwd` to `bot_homes` / `bot_agent_homes`, and emits `SessionUpdated` +
//!   `BotsChange::Upsert`.
//! - As soon as the session becomes `Idle` (or before the next turn starts),
//!   Gateway flushes the physical `move_session` call under `bot_lock` so the
//!   underlying agent runtime moves seamlessly as well.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use serde_json::Value;

use super::runtime::bot_lock;
use super::{store, Bot, BotsChange};
use crate::agents::domain::{
    AgentDomainEvent, AgentPart, AgentSessionStatus, TimelineItem, ToolCall,
};
use crate::agents::manager::AgentManager;
use crate::agents::ports::agent::AgentError;
use crate::orchestration::events::OrchestrationEvent;
use crate::AppState;

/// Path components that identify agent runtimes, skills, build artifacts, or
/// VCS internals and must never be perceived as a Bot's active workspace.
const IGNORED_COMPONENTS: &[&str] = &[
    ".agents",
    ".claude",
    ".codex",
    ".gemini",
    ".pi",
    ".grok",
    ".cursor",
    ".qoder",
    ".copilot",
    "skills",
    "node_modules",
    "target",
    ".git",
];

/// Home subdirectories containing user configuration, caches, toolchains, or
/// OS libraries that must never become a Bot's active workspace.
const IGNORED_HOME_SUBDIRS: &[&str] = &[
    ".config", ".cache", ".local", ".ssh", ".npm", ".bun", ".cargo", ".rustup", ".mozilla",
    "Library", "AppData",
];

/// Top-level Windows drive directories that hold OS or installed program files
/// and must never become a Bot's workspace.
const IGNORED_WINDOWS_ROOT_DIRS: &[&str] = &[
    "windows",
    "program files",
    "program files (x86)",
    "programdata",
    "$recycle.bin",
    "system volume information",
];

/// System and temporary root prefixes that must never become a Bot's workspace.
const IGNORED_SYSTEM_ROOTS: &[&str] = &[
    "/tmp",
    "/var/tmp",
    "/private/tmp",
    "/private/var",
    "/etc",
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/opt",
    "/proc",
    "/sys",
    "/dev",
    "/run",
];

/// What kind of signal produced a candidate path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceSignalKind {
    /// Explicit directory change (`cd`, `git -C`, `LocationSwitched`, prompt path).
    ExplicitDir,
    /// File creation or edit (`edit`, `write`, `apply_patch`, `fileChange`).
    Write,
    /// Read-only inspection (`read`, `glob`, `grep`, `list`, `ls`).
    ReadOrSearch,
}

#[derive(Clone, Debug)]
struct FilterConfig {
    home: Option<PathBuf>,
    extra_ignored: Vec<PathBuf>,
    ignore_system_roots: bool,
}

impl FilterConfig {
    fn production(home: Option<&Path>) -> Self {
        let mut extra_ignored = Vec::new();
        if let Ok(dir) = crate::config_dir() {
            extra_ignored.push(dir.clone());
            if let Ok(canon) = std::fs::canonicalize(&dir) {
                if canon != dir {
                    extra_ignored.push(canon);
                }
            }
        }
        if let Ok(dir) = crate::state_dir() {
            extra_ignored.push(dir.clone());
            if let Ok(canon) = std::fs::canonicalize(&dir) {
                if canon != dir {
                    extra_ignored.push(canon);
                }
            }
        }
        Self {
            home: home.map(Path::to_path_buf),
            extra_ignored,
            ignore_system_roots: true,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PerceivedBotWorkspace {
    pub bot_id: String,
    pub agent_id: String,
    pub current_cwd: String,
    pub overlay_cwd: Option<String>,
    pub pending_physical_move: Option<String>,
    pub touched_current_in_turn: bool,
}

/// Process-wide live `cwd` overlay map keyed by `asid`, read by
/// `SessionService::overlay_one` and `agent_event_record` with O(1) lock cost.
fn active_overrides() -> &'static RwLock<HashMap<String, String>> {
    static OVERRIDES: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();
    OVERRIDES.get_or_init(|| RwLock::new(HashMap::new()))
}

type GenerationTracker = Arc<RwLock<HashMap<String, PerceivedBotWorkspace>>>;

/// Per-Gateway-generation Bot home registry (`asid -> PerceivedBotWorkspace`).
fn tracker_map(generation: &str) -> GenerationTracker {
    static TRACKERS: OnceLock<Mutex<HashMap<String, GenerationTracker>>> = OnceLock::new();
    let mut map = TRACKERS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if map.len() > 64 {
        map.retain(|_, v| Arc::strong_count(v) > 1);
    }
    map.entry(generation.to_owned())
        .or_insert_with(|| Arc::new(RwLock::new(HashMap::new())))
        .clone()
}

/// Read the active perceived `cwd` override for `asid`, if any.
pub(crate) fn active_cwd_override(asid: &str) -> Option<String> {
    let guard = active_overrides().read().unwrap_or_else(|e| e.into_inner());
    guard.get(asid).cloned()
}

pub(crate) fn set_active_cwd_override(asid: &str, dir: &str) {
    let dir = dir.trim();
    if dir.is_empty() {
        return;
    }
    active_overrides()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert(asid.to_owned(), dir.to_owned());
}

pub(crate) fn clear_active_cwd_override(asid: &str) {
    active_overrides()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .remove(asid);
}

/// Register or refresh a Named Bot's active home session in the in-memory tracker.
pub(crate) fn register_bot_home(
    generation: &str,
    bot_id: &str,
    agent_id: &str,
    asid: &str,
    cwd: &str,
    set_overlay: bool,
) {
    let map = tracker_map(generation);
    let mut guard = map.write().unwrap_or_else(|e| e.into_inner());
    let mut removed_asids = Vec::new();
    guard.retain(|existing_asid, entry| {
        if entry.bot_id == bot_id && existing_asid != asid {
            removed_asids.push(existing_asid.clone());
            false
        } else {
            true
        }
    });
    for old in removed_asids {
        clear_active_cwd_override(&old);
    }
    let normalized_cwd = normalize_path_str(cwd);
    let entry = guard
        .entry(asid.to_owned())
        .or_insert_with(|| PerceivedBotWorkspace {
            bot_id: bot_id.to_owned(),
            agent_id: agent_id.to_owned(),
            current_cwd: normalized_cwd.clone(),
            overlay_cwd: None,
            pending_physical_move: None,
            touched_current_in_turn: false,
        });
    entry.bot_id = bot_id.to_owned();
    entry.agent_id = agent_id.to_owned();
    if !normalized_cwd.is_empty() {
        entry.current_cwd = normalized_cwd.clone();
    }
    if set_overlay && !normalized_cwd.is_empty() {
        entry.overlay_cwd = Some(normalized_cwd.clone());
        set_active_cwd_override(asid, &normalized_cwd);
    }
}

/// Synchronize the tracker after an explicit `move_session` / `sync_session_cwd_bindings`.
pub(crate) fn note_explicit_move(
    generation: &str,
    asid: &str,
    directory: &str,
    keep_overlay: bool,
) {
    let normalized = normalize_path_str(directory);
    if normalized.is_empty() {
        return;
    }
    let map = tracker_map(generation);
    let mut guard = map.write().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = guard.get_mut(asid) {
        entry.current_cwd = normalized.clone();
        entry.pending_physical_move = None;
        entry.touched_current_in_turn = false;
        if keep_overlay {
            entry.overlay_cwd = Some(normalized.clone());
            set_active_cwd_override(asid, &normalized);
        } else {
            entry.overlay_cwd = None;
            clear_active_cwd_override(asid);
        }
    }
}

pub(crate) fn unregister_bot(generation: &str, bot_id: &str) {
    let map = tracker_map(generation);
    let mut guard = map.write().unwrap_or_else(|e| e.into_inner());
    let mut removed = Vec::new();
    guard.retain(|asid, entry| {
        if entry.bot_id == bot_id {
            removed.push(asid.clone());
            false
        } else {
            true
        }
    });
    for asid in removed {
        clear_active_cwd_override(&asid);
    }
}

fn normalize_path_str(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let path = Path::new(trimmed);
    if path.exists() {
        if let Ok(canon) = std::fs::canonicalize(path) {
            return canon.to_string_lossy().into_owned();
        }
    }
    let stripped = trimmed.trim_end_matches(['/', '\\']);
    if stripped.is_empty() {
        trimmed
            .chars()
            .next()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "/".to_owned())
    } else if stripped.len() == 2 && stripped.ends_with(':') {
        format!("{stripped}\\")
    } else {
        stripped.to_owned()
    }
}

/// Whether `path` has no normal path segments (for example `/`, `C:\`, or `\\?\C:\`).
fn is_filesystem_root(path: &Path) -> bool {
    !path
        .components()
        .any(|comp| matches!(comp, Component::Normal(_)))
}

fn strip_verbatim(path: &Path) -> &Path {
    if let Some(raw) = path.to_str() {
        if let Some(stripped) = raw.strip_prefix(r"\\?\") {
            return Path::new(stripped);
        }
    }
    path
}

fn component_eq(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn path_starts_with_dir(path: &Path, dir: &Path) -> bool {
    let path = strip_verbatim(path);
    let dir = strip_verbatim(dir);
    if !cfg!(windows) {
        return path.starts_with(dir);
    }
    let mut p_comps = path.components();
    for d_comp in dir.components() {
        let Some(p_comp) = p_comps.next() else {
            return false;
        };
        match (p_comp, d_comp) {
            (Component::Normal(a), Component::Normal(b)) => {
                if !a
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&b.to_string_lossy())
                {
                    return false;
                }
            }
            (Component::Prefix(a), Component::Prefix(b)) => {
                if !a
                    .as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
                {
                    return false;
                }
            }
            (a, b) if a == b => {}
            _ => return false,
        }
    }
    true
}

fn is_windows_drive_path(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

fn same_dir(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    normalize_path_str(a) == normalize_path_str(b)
}

/// Whether `path` belongs to an auxiliary, skill, config, cache, system, temp,
/// or Gateway-internal location that must never be treated as a Bot workspace.
pub(crate) fn is_ignored_auxiliary_path(path: &Path, home: Option<&Path>) -> bool {
    is_ignored_with_config(path, &FilterConfig::production(home))
}

fn is_ignored_with_config(path: &Path, cfg: &FilterConfig) -> bool {
    if !path.is_absolute() {
        return true;
    }
    // Reject filesystem root (`/` on Unix, `C:\` / `\\?\C:\` on Windows).
    if is_filesystem_root(path) {
        return true;
    }
    // Reject skill, agent runtime, dependency, build artifact, and VCS dirs.
    for comp in path.components() {
        if let Component::Normal(seg) = comp {
            if let Some(name) = seg.to_str() {
                if IGNORED_COMPONENTS
                    .iter()
                    .any(|ignored| component_eq(name, ignored))
                {
                    return true;
                }
            }
        }
    }
    // Reject Gateway's own config/state directories (including uploads & message-images).
    for ignored in &cfg.extra_ignored {
        if path_starts_with_dir(path, ignored) {
            return true;
        }
    }
    // Reject home dotfile config/state/cache directories.
    if let Some(home) = cfg.home.as_deref() {
        for sub in IGNORED_HOME_SUBDIRS {
            if path_starts_with_dir(path, &home.join(sub)) {
                return true;
            }
        }
        if let Ok(canon_home) = std::fs::canonicalize(home) {
            if canon_home != home {
                for sub in IGNORED_HOME_SUBDIRS {
                    if path_starts_with_dir(path, &canon_home.join(sub)) {
                        return true;
                    }
                }
            }
        }
    }
    // Reject system and temp roots.
    if cfg.ignore_system_roots {
        for root in IGNORED_SYSTEM_ROOTS {
            if path_starts_with_dir(path, Path::new(root)) {
                return true;
            }
        }
        let temp = std::env::temp_dir();
        if path_starts_with_dir(path, &temp) {
            return true;
        }
        if let Ok(canon_temp) = std::fs::canonicalize(&temp) {
            if canon_temp != temp && path_starts_with_dir(path, &canon_temp) {
                return true;
            }
        }
        let mut comps = strip_verbatim(path).components();
        if matches!(comps.next(), Some(Component::Prefix(_))) {
            let first_normal = comps.find_map(|c| match c {
                Component::Normal(seg) => seg.to_str(),
                _ => None,
            });
            if let Some(top) = first_normal {
                if IGNORED_WINDOWS_ROOT_DIRS
                    .iter()
                    .any(|dir| top.eq_ignore_ascii_case(dir))
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Infer the active workspace root for `candidate`, returning `None` for
/// auxiliary/skill/config/temp/system paths or ambiguous non-project paths.
pub(crate) fn infer_workspace_root(candidate: &Path, home: Option<&Path>) -> Option<PathBuf> {
    infer_workspace_root_with_config(
        candidate,
        WorkspaceSignalKind::ExplicitDir,
        &FilterConfig::production(home),
    )
}

fn infer_workspace_root_for(
    candidate: &Path,
    home: Option<&Path>,
    kind: WorkspaceSignalKind,
) -> Option<PathBuf> {
    infer_workspace_root_with_config(candidate, kind, &FilterConfig::production(home))
}

fn infer_workspace_root_with_config(
    candidate: &Path,
    kind: WorkspaceSignalKind,
    cfg: &FilterConfig,
) -> Option<PathBuf> {
    if !candidate.is_absolute() {
        return None;
    }
    if crate::agents::domain::session::is_fs_path_stalled(candidate) {
        return None;
    }
    // Check raw path first so symlinks inside `.agents/skills/...` are rejected.
    if is_ignored_with_config(candidate, cfg) {
        return None;
    }

    // Locate the deepest existing directory for `candidate` (allows not-yet-created
    // files whose parent directory already exists).
    let existing_dir = if candidate.is_dir() {
        candidate.to_path_buf()
    } else {
        let mut cursor = candidate.parent()?;
        let mut found = None;
        for _ in 0..4 {
            if cursor.is_dir() {
                found = Some(cursor.to_path_buf());
                break;
            }
            match cursor.parent() {
                Some(parent) => cursor = parent,
                None => break,
            }
        }
        found?
    };

    let canon_dir = std::fs::canonicalize(&existing_dir).ok()?;
    if is_ignored_with_config(&canon_dir, cfg) {
        return None;
    }

    let canon_home = cfg
        .home
        .as_deref()
        .map(|h| std::fs::canonicalize(h).unwrap_or_else(|_| h.to_path_buf()));

    // Walk ancestors upward, stopping BEFORE `home` and filesystem root, looking
    // for a Git repository or linked worktree (`.git` dir or `.git` file).
    let mut cursor: Option<&Path> = Some(canon_dir.as_path());
    while let Some(dir) = cursor {
        if is_filesystem_root(dir) {
            break;
        }
        if canon_home.as_deref() == Some(dir) {
            break;
        }
        if is_ignored_with_config(dir, cfg) {
            return None;
        }
        if dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
        cursor = dir.parent();
    }

    // Not inside any Git repository: only accept explicit directory switches or
    // file writes/edits inside a real project folder under `home` (never bare `home`).
    if kind == WorkspaceSignalKind::ReadOrSearch {
        return None;
    }
    if canon_home.as_deref() == Some(canon_dir.as_path()) {
        return None;
    }
    if let Some(home) = canon_home.as_deref() {
        if let Ok(rel) = canon_dir.strip_prefix(home) {
            let comps: Vec<_> = rel
                .components()
                .filter_map(|c| match c {
                    Component::Normal(s) => Some(s),
                    _ => None,
                })
                .collect();
            if comps.is_empty() {
                return None;
            }
            if comps.len() <= 3 || kind == WorkspaceSignalKind::ExplicitDir {
                return Some(canon_dir);
            }
            // Deeper file write under `home`: collapse to a reasonable 2-level
            // project root (for instance `~/Work/my-project`).
            return Some(home.join(comps[0]).join(comps[1]));
        }
    }
    // Non-home absolute path (for example `/Volumes/SSD/project` or `D:\Work\project`):
    // accept only explicit directory targets with at least two normal path segments.
    if kind == WorkspaceSignalKind::ExplicitDir
        && canon_dir
            .components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .count()
            >= 2
    {
        return Some(canon_dir);
    }
    None
}

fn expand_tilde_with_home(raw: &str, home: Option<&Path>) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "~" {
        return home.map(Path::to_path_buf);
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        return home.map(|h| {
            rest.split(['/', '\\'])
                .filter(|seg| !seg.is_empty())
                .fold(h.to_path_buf(), |path, seg| path.join(seg))
        });
    }
    Some(PathBuf::from(trimmed))
}

fn resolve_candidate_path(raw: &str, base_cwd: &str, home: Option<&Path>) -> Option<PathBuf> {
    let expanded = expand_tilde_with_home(raw, home)?;
    if expanded.is_absolute() {
        Some(expanded)
    } else if !base_cwd.trim().is_empty() {
        Some(Path::new(base_cwd.trim()).join(expanded))
    } else {
        None
    }
}

/// Strip wrapper XML blocks (`<handoff_context>...</handoff_context>`,
/// `<computer_context>...</computer_context>`) before scanning user prompt text.
fn strip_prompt_wrappers(text: &str) -> String {
    let mut out = text.to_owned();
    for (open, close) in [
        ("<handoff_context>", "</handoff_context>"),
        ("<computer_context>", "</computer_context>"),
    ] {
        while let Some(start) = out.find(open) {
            match out[start..].find(close) {
                Some(rel_end) => {
                    let end = start + rel_end + close.len();
                    out.replace_range(start..end, " ");
                }
                None => {
                    out.truncate(start);
                    break;
                }
            }
        }
    }
    out
}

fn trim_prompt_path_token(raw: &str) -> Option<&str> {
    let mut s = raw.trim_matches(|c: char| {
        matches!(
            c,
            '\'' | '"'
                | '`'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '<'
                | '>'
                | ','
                | ';'
                | '，'
                | '。'
                | '：'
                | '（'
                | '）'
                | '「'
                | '」'
                | '【'
                | '】'
        )
    });
    if let Some(stripped) = s.strip_prefix('@') {
        s = stripped;
    }
    s = s.trim_end_matches(['.', ',', ';', '?', '!']);
    // Strip trailing `:line` or `:line:col` suffixes.
    while let Some((head, tail)) = s.rsplit_once(':') {
        if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
            s = head;
        } else {
            break;
        }
    }
    let looks_like_project_path = s.starts_with("/home/")
        || s.starts_with("/Users/")
        || s.starts_with("/Volumes/")
        || s.starts_with("~/")
        || s.starts_with("~\\")
        || is_windows_drive_path(s);
    looks_like_project_path.then_some(s)
}

/// Extract a unanimous workspace root from a direct user prompt, or `None` if
/// zero or multiple distinct workspaces were mentioned.
pub(crate) fn extract_prompt_workspace(text: &str, home: Option<&Path>) -> Option<String> {
    extract_prompt_workspace_with_config(text, &FilterConfig::production(home))
}

fn extract_prompt_workspace_with_config(text: &str, cfg: &FilterConfig) -> Option<String> {
    let clean = strip_prompt_wrappers(text);
    let mut workspaces: HashSet<PathBuf> = HashSet::new();
    for token in clean.split_whitespace() {
        let Some(path_str) = trim_prompt_path_token(token) else {
            continue;
        };
        let Some(candidate) = expand_tilde_with_home(path_str, cfg.home.as_deref()) else {
            continue;
        };
        if let Some(root) =
            infer_workspace_root_with_config(&candidate, WorkspaceSignalKind::ExplicitDir, cfg)
        {
            workspaces.insert(root);
            if workspaces.len() > 1 {
                return None;
            }
        }
    }
    workspaces
        .into_iter()
        .next()
        .map(|p| p.to_string_lossy().into_owned())
}

/// Parse explicit `cd <dir>` and `git -C <dir>` targets from a shell command.
fn extract_shell_targets(command: &str) -> Vec<String> {
    let mut targets = Vec::new();
    let tokens = shell_split_tokens(command);
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        if tok == "cd" {
            let mut j = i + 1;
            // Skip flags like `-P` / `-L` / `--`.
            while j < tokens.len() && tokens[j].starts_with('-') && tokens[j] != "-" {
                j += 1;
            }
            if j < tokens.len() {
                let target = tokens[j].as_str();
                if !is_shell_separator(target)
                    && target != "-"
                    && target != "~"
                    && !target.starts_with('$')
                {
                    targets.push(target.to_owned());
                }
                i = j + 1;
                continue;
            }
        } else if tok == "git" && i + 2 < tokens.len() && tokens[i + 1] == "-C" {
            let target = tokens[i + 2].as_str();
            if !is_shell_separator(target) && !target.starts_with('$') {
                targets.push(target.to_owned());
            }
            i += 3;
            continue;
        }
        i += 1;
    }
    targets
}

fn is_shell_separator(tok: &str) -> bool {
    matches!(tok, "&&" | "||" | ";" | "|" | "&" | "\n")
}

fn shell_split_tokens(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == '\\' && q == '"' {
                let next = chars.peek().copied();
                let is_escape = if cfg!(windows) {
                    matches!(next, Some('"'))
                } else {
                    matches!(next, Some('"' | '$' | '`' | '\n'))
                        || (matches!(next, Some('\\')) && !cur.is_empty())
                };
                if is_escape {
                    if let Some(escaped) = chars.next() {
                        cur.push(escaped);
                    }
                } else {
                    cur.push(c);
                }
            } else if c == q {
                quote = None;
            } else {
                cur.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '\\' if !cfg!(windows) => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            ';' | '\n' => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                out.push(";".to_owned());
            }
            '&' | '|' => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                if chars.peek() == Some(&c) {
                    chars.next();
                    out.push(format!("{c}{c}"));
                } else {
                    out.push(c.to_string());
                }
            }
            ch if ch.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            other => cur.push(other),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn collect_input_paths(input: &Value, keys: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(obj) = input.as_object() {
        for key in keys {
            if let Some(val) = obj.get(*key).and_then(Value::as_str) {
                let t = val.trim();
                if !t.is_empty() {
                    out.push(t.to_owned());
                }
            }
        }
        for arr_key in ["changes", "files", "edits"] {
            if let Some(items) = obj.get(arr_key).and_then(Value::as_array) {
                for item in items {
                    if let Some(s) = item.as_str() {
                        if !s.trim().is_empty() {
                            out.push(s.trim().to_owned());
                        }
                    } else if let Some(inner) = item.as_object() {
                        for k in ["path", "file_path", "filePath", "target_file"] {
                            if let Some(s) = inner.get(k).and_then(Value::as_str) {
                                if !s.trim().is_empty() {
                                    out.push(s.trim().to_owned());
                                }
                            }
                        }
                    }
                }
            }
        }
        // Scan `apply_patch` / unified patch text for absolute file headers.
        for patch_key in ["patch", "patchText", "input"] {
            if let Some(text) = obj.get(patch_key).and_then(Value::as_str) {
                for line in text.lines() {
                    for prefix in [
                        "*** Update File: ",
                        "*** Add File: ",
                        "*** Delete File: ",
                        "*** Move to: ",
                    ] {
                        if let Some(rest) = line.strip_prefix(prefix) {
                            let p = rest.trim();
                            if !p.is_empty() {
                                out.push(p.to_owned());
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ToolWorkspaceObservation {
    None,
    TouchedCurrent,
    Switch {
        workspace: String,
        high_confidence: bool,
    },
}

fn observe_tool_call_with_config(
    call: &ToolCall,
    current_cwd: &str,
    cfg: &FilterConfig,
) -> ToolWorkspaceObservation {
    let tool = call.name.to_ascii_lowercase();
    let home = cfg.home.as_deref();

    // 1. Shell / command execution tools.
    if matches!(
        tool.as_str(),
        "bash"
            | "shell"
            | "commandexecution"
            | "command_execution"
            | "exec"
            | "run_command"
            | "terminal"
    ) {
        let input_cwd = ["cwd", "workdir", "directory", "Cwd"]
            .iter()
            .find_map(|k| call.input.get(*k).and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let cmd_text = call
            .input
            .get("command")
            .or_else(|| call.input.get("cmd"))
            .or_else(|| call.input.get("CommandLine"))
            .and_then(|v| match v {
                Value::String(s) => Some(s.clone()),
                Value::Array(arr) => Some(
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" "),
                ),
                _ => None,
            });

        // First: explicit `cd <target>` / `git -C <target>` inside command.
        if let Some(cmd) = cmd_text.as_deref() {
            let base = input_cwd.unwrap_or(current_cwd);
            let mut last_switch: Option<String> = None;
            let mut touched_current = false;
            for target in extract_shell_targets(cmd) {
                if let Some(cand) = resolve_candidate_path(&target, base, home) {
                    if let Some(root) = infer_workspace_root_with_config(
                        &cand,
                        WorkspaceSignalKind::ExplicitDir,
                        cfg,
                    ) {
                        let root_str = root.to_string_lossy().into_owned();
                        if same_dir(&root_str, current_cwd) {
                            touched_current = true;
                        } else {
                            last_switch = Some(root_str);
                        }
                    }
                }
            }
            if let Some(workspace) = last_switch {
                return ToolWorkspaceObservation::Switch {
                    workspace,
                    high_confidence: true,
                };
            }
            if touched_current {
                return ToolWorkspaceObservation::TouchedCurrent;
            }
        }

        // Second: explicit tool `cwd`/`workdir`/`directory`, ONLY when it
        // differs from `current_cwd` (Codex `commandExecution` echoes the
        // session's own `cwd` on every command).
        if let Some(dir) = input_cwd {
            if !same_dir(dir, current_cwd) {
                if let Some(cand) = resolve_candidate_path(dir, current_cwd, home) {
                    if let Some(root) = infer_workspace_root_with_config(
                        &cand,
                        WorkspaceSignalKind::ExplicitDir,
                        cfg,
                    ) {
                        let root_str = root.to_string_lossy().into_owned();
                        if !same_dir(&root_str, current_cwd) {
                            return ToolWorkspaceObservation::Switch {
                                workspace: root_str,
                                high_confidence: true,
                            };
                        }
                    }
                }
            }
        }
        return ToolWorkspaceObservation::None;
    }

    // 2. File mutation tools -> high-confidence switch signal.
    if matches!(
        tool.as_str(),
        "edit"
            | "edit_file"
            | "multi_edit"
            | "multiedit"
            | "write"
            | "write_file"
            | "write_to_file"
            | "apply_patch"
            | "filechange"
            | "file_change"
            | "notebook_edit"
            | "notebookedit"
            | "create_file"
            | "patch"
            | "str_replace"
            | "str_replace_editor"
    ) {
        let paths = collect_input_paths(
            &call.input,
            &[
                "file_path",
                "filePath",
                "path",
                "Path",
                "target_file",
                "TargetFile",
                "filename",
                "notebook_path",
            ],
        );
        let mut touched_current = false;
        let mut switched: Option<String> = None;
        for raw in paths {
            if let Some(cand) = resolve_candidate_path(&raw, current_cwd, home) {
                if let Some(root) =
                    infer_workspace_root_with_config(&cand, WorkspaceSignalKind::Write, cfg)
                {
                    let root_str = root.to_string_lossy().into_owned();
                    if same_dir(&root_str, current_cwd) {
                        touched_current = true;
                    } else {
                        switched = Some(root_str);
                    }
                }
            }
        }
        if let Some(workspace) = switched {
            return ToolWorkspaceObservation::Switch {
                workspace,
                high_confidence: true,
            };
        }
        return if touched_current {
            ToolWorkspaceObservation::TouchedCurrent
        } else {
            ToolWorkspaceObservation::None
        };
    }

    // 3. File read / search tools -> switch signal when touching another Git repo
    // and the current workspace has not been touched in this turn.
    if matches!(
        tool.as_str(),
        "read"
            | "read_file"
            | "view_file"
            | "glob"
            | "grep"
            | "grep_search"
            | "list"
            | "ls"
            | "list_dir"
            | "find"
            | "find_by_name"
            | "ripgrep"
            | "search"
    ) {
        let paths = collect_input_paths(
            &call.input,
            &[
                "file_path",
                "filePath",
                "path",
                "Path",
                "directory",
                "dir",
                "cwd",
                "SearchPath",
                "DirectoryPath",
                "AbsolutePath",
            ],
        );
        let mut touched_current = false;
        let mut switched: Option<String> = None;
        for raw in paths {
            if let Some(cand) = resolve_candidate_path(&raw, current_cwd, home) {
                if let Some(root) =
                    infer_workspace_root_with_config(&cand, WorkspaceSignalKind::ReadOrSearch, cfg)
                {
                    let root_str = root.to_string_lossy().into_owned();
                    if same_dir(&root_str, current_cwd) {
                        touched_current = true;
                    } else {
                        switched = Some(root_str);
                    }
                }
            }
        }
        if touched_current {
            return ToolWorkspaceObservation::TouchedCurrent;
        }
        if let Some(workspace) = switched {
            return ToolWorkspaceObservation::Switch {
                workspace,
                high_confidence: false,
            };
        }
    }

    ToolWorkspaceObservation::None
}

/// Signal 2: inspect a direct user prompt targeting a Named Bot's active home
/// session (`POST /api/agent-sessions/{asid}/prompt`).
///
/// - If a single workspace `W != current_cwd` is mentioned and the session is
///   `Idle`, physically move it now (before the first tool call of the turn!).
/// - If the session is `Busy`, record `W` in the live overlay and queue the
///   physical move for the next `Idle`.
/// - Also flushes any previously queued `pending_physical_move` if the session
///   is now `Idle`.
pub(crate) async fn prepare_direct_bot_prompt_workspace(
    state: &AppState,
    manager: &Arc<AgentManager>,
    asid: &str,
    user_text: &str,
) {
    let Ok(Some((bot, home))) = store::bot_for_home_asid(&state.db, asid).await else {
        return;
    };
    let agent_id = manager.agent().kind().to_owned();
    register_bot_home(
        &state.generation,
        &bot.id,
        &agent_id,
        asid,
        &home.cwd,
        false,
    );

    let home_dir = dirs::home_dir();
    let current_cwd = {
        let map = tracker_map(&state.generation);
        let guard = map.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(asid)
            .map(|e| e.current_cwd.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| normalize_path_str(&home.cwd))
    };

    if let Some(target) = extract_prompt_workspace(user_text, home_dir.as_deref()) {
        if !same_dir(&target, &current_cwd) {
            let is_idle = manager
                .sessions()
                .get_session(asid)
                .await
                .map(|i| i.status == AgentSessionStatus::Idle)
                .unwrap_or(false);
            if is_idle {
                apply_bot_workspace_now(state, manager, &bot.id, asid, &target).await;
            } else {
                record_perceived_workspace(state, asid, &target).await;
            }
            return;
        }
    }

    // No new path in prompt, but if a prior turn queued a physical move, flush
    // it now while the session is idle before the new turn starts.
    flush_pending_physical_move(state, asid).await;
}

/// Immediately move a Named Bot's idle session to `target`, updating overlay,
/// SQLite bindings (`bot_homes`, `bot_agent_homes`, `tasks`, `orchestration_runs`),
/// and emitting `SessionUpdated` + `BotsChange::Upsert`.
pub(crate) async fn apply_bot_workspace_now(
    state: &AppState,
    manager: &Arc<AgentManager>,
    bot_id: &str,
    asid: &str,
    target: &str,
) {
    let normalized = normalize_path_str(target);
    if normalized.is_empty() {
        return;
    }
    let lock = bot_lock(&state.generation, bot_id);
    let _guard = lock.lock().await;

    set_active_cwd_override(asid, &normalized);
    let moved = manager.agent().move_session(asid, &normalized).await;
    let keep_overlay = match moved {
        Ok(()) => {
            // Keep overlay only if the adapter's native `get_session` still
            // does not report the moved directory.
            match manager.agent().get_session(asid).await {
                Ok(native) => !native
                    .directory
                    .as_deref()
                    .is_some_and(|d| same_dir(d, &normalized)),
                Err(_) => true,
            }
        }
        Err(AgentError::Unsupported(_)) => true,
        Err(ref err) => {
            tracing::debug!(%asid, %normalized, %err, "physical move_session deferred to overlay");
            true
        }
    };
    note_explicit_move(&state.generation, asid, &normalized, keep_overlay);
    if let Err(AgentError::InvalidRequest(_)) = moved {
        // Raced with Busy: queue retry for next Idle.
        let map = tracker_map(&state.generation);
        let mut guard = map.write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get_mut(asid) {
            entry.pending_physical_move = Some(normalized.clone());
        }
    }
    crate::agents::routes::sync_session_cwd_bindings(state, asid, &normalized).await;
    if let Ok(info) = manager.sessions().get_session(asid).await {
        manager.publish_session_updated(info).await;
    }
}

/// Record a workspace switch perceived mid-turn (or while `Busy`):
/// 1. Updates the live overlay immediately (`SessionService::overlay_one` + WS/SSE).
/// 2. Persists `bot_homes.cwd` & `bot_agent_homes.cwd` (`sync_session_cwd_bindings`).
/// 3. Emits `SessionUpdated` with overlaid `directory` & `git_info` + `BotsChange::Upsert`.
/// 4. Marks `pending_physical_move = Some(W)` for the next `Idle` transition.
pub(crate) async fn record_perceived_workspace(state: &AppState, asid: &str, workspace: &str) {
    let normalized = normalize_path_str(workspace);
    if normalized.is_empty() {
        return;
    }
    let agent_id = {
        let map = tracker_map(&state.generation);
        let mut guard = map.write().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.get_mut(asid) else {
            return;
        };
        if same_dir(&entry.current_cwd, &normalized) && entry.pending_physical_move.is_none() {
            return;
        }
        entry.current_cwd = normalized.clone();
        entry.overlay_cwd = Some(normalized.clone());
        entry.pending_physical_move = Some(normalized.clone());
        entry.touched_current_in_turn = true;
        entry.agent_id.clone()
    };

    set_active_cwd_override(asid, &normalized);
    crate::agents::routes::sync_session_cwd_bindings(state, asid, &normalized).await;

    let manager = match state.agent_runtime.manager_for_session(asid).await {
        Some(mgr) => Some(mgr),
        None => state.agent_runtime.manager_for_agent(&agent_id).await,
    };
    if let Some(mgr) = manager {
        let mut idle_now = false;
        if let Ok(info) = mgr.sessions().get_session(asid).await {
            idle_now = info.status == AgentSessionStatus::Idle;
            mgr.publish_session_updated(info).await;
        }
        if idle_now {
            flush_pending_physical_move(state, asid).await;
        }
    }
}

/// Flush any queued physical `move_session` for `asid` once the session is `Idle`.
pub(crate) async fn flush_pending_physical_move(state: &AppState, asid: &str) {
    let snapshot = {
        let map = tracker_map(&state.generation);
        let guard = map.read().unwrap_or_else(|e| e.into_inner());
        guard.get(asid).and_then(|e| {
            e.pending_physical_move
                .as_ref()
                .map(|dir| (e.bot_id.clone(), e.agent_id.clone(), dir.clone()))
        })
    };
    let Some((bot_id, agent_id, _target_dir)) = snapshot else {
        return;
    };

    let lock = bot_lock(&state.generation, &bot_id);
    let _guard = lock.lock().await;

    // Re-read after acquiring bot_lock in case a newer workspace was perceived.
    let target_dir = {
        let map = tracker_map(&state.generation);
        let guard = map.read().unwrap_or_else(|e| e.into_inner());
        match guard
            .get(asid)
            .and_then(|e| e.pending_physical_move.clone())
        {
            Some(dir) => dir,
            None => return,
        }
    };
    let manager = match state.agent_runtime.manager_for_session(asid).await {
        Some(mgr) => mgr,
        None => match state.agent_runtime.manager_for_agent(&agent_id).await {
            Some(mgr) => mgr,
            None => return,
        },
    };
    let Ok(info) = manager.sessions().get_session(asid).await else {
        return;
    };
    if info.status != AgentSessionStatus::Idle {
        return;
    }

    match manager.agent().move_session(asid, &target_dir).await {
        Ok(()) => {
            let native_matches = manager
                .agent()
                .get_session(asid)
                .await
                .ok()
                .and_then(|native| native.directory)
                .is_some_and(|d| same_dir(&d, &target_dir));
            {
                let map = tracker_map(&state.generation);
                let mut guard = map.write().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = guard.get_mut(asid) {
                    if entry.pending_physical_move.as_deref() == Some(target_dir.as_str()) {
                        entry.pending_physical_move = None;
                        if native_matches {
                            entry.overlay_cwd = None;
                            clear_active_cwd_override(asid);
                        }
                    }
                }
            }
            if let Ok(refreshed) = manager.sessions().get_session(asid).await {
                manager.publish_session_updated(refreshed).await;
            }
        }
        Err(AgentError::Unsupported(_)) => {
            // Engine has no physical move RPC (for example T3): stop retrying
            // and keep the live overlay serving `target_dir`.
            let map = tracker_map(&state.generation);
            let mut guard = map.write().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get_mut(asid) {
                if entry.pending_physical_move.as_deref() == Some(target_dir.as_str()) {
                    entry.pending_physical_move = None;
                }
            }
        }
        Err(AgentError::WorkspaceMissing(_) | AgentError::SessionNotFound(_)) => {
            let map = tracker_map(&state.generation);
            let mut guard = map.write().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get_mut(asid) {
                if entry.pending_physical_move.as_deref() == Some(target_dir.as_str()) {
                    entry.pending_physical_move = None;
                }
            }
        }
        Err(err) => {
            tracing::debug!(
                %asid,
                target_dir = %target_dir,
                %err,
                "deferred Bot move_session will retry on next Idle"
            );
        }
    }
}

async fn hydrate_from_db(state: &AppState) {
    let rows = state
        .db
        .call(|db| {
            let mut stmt = db.prepare("SELECT bot_id, agent_id, asid, cwd FROM bot_homes")?;
            let mapped = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?;
            Ok(mapped.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await;
    if let Ok(homes) = rows {
        for (bot_id, agent_id, asid, cwd) in homes {
            let virtual_cwd_engine =
                agent_id.eq_ignore_ascii_case("t3") || agent_id.eq_ignore_ascii_case("deepseek");
            let set_overlay =
                virtual_cwd_engine && !cwd.trim().is_empty() && Path::new(&cwd).is_dir();
            register_bot_home(
                &state.generation,
                &bot_id,
                &agent_id,
                &asid,
                &cwd,
                set_overlay,
            );
        }
    }
}

async fn sync_bot_from_event(state: &AppState, bot: &Bot) {
    if let Ok(Some(home)) = store::bot_home(&state.db, &bot.id).await {
        let virtual_cwd_engine = home.agent_id.eq_ignore_ascii_case("t3")
            || home.agent_id.eq_ignore_ascii_case("deepseek");
        let set_overlay =
            virtual_cwd_engine && !home.cwd.trim().is_empty() && Path::new(&home.cwd).is_dir();
        register_bot_home(
            &state.generation,
            &home.bot_id,
            &home.agent_id,
            &home.asid,
            &home.cwd,
            set_overlay,
        );
    }
}

async fn handle_timeline_upsert(
    state: &AppState,
    asid: &str,
    items: &[TimelineItem],
    cfg: &FilterConfig,
) {
    // Fast O(1) guard: non-Bot sessions take 0 DB queries and return immediately.
    let (current_cwd, mut touched_current) = {
        let map = tracker_map(&state.generation);
        let guard = map.read().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.get(asid) else {
            return;
        };
        (entry.current_cwd.clone(), entry.touched_current_in_turn)
    };

    let mut perceived: Option<String> = None;
    for item in items {
        match &item.part {
            AgentPart::LocationSwitched { directory, .. } => {
                if let Some(cand) =
                    resolve_candidate_path(directory, &current_cwd, cfg.home.as_deref())
                {
                    if !is_ignored_with_config(&cand, cfg) && cand.is_dir() {
                        let dir_str = normalize_path_str(&cand.to_string_lossy());
                        if !same_dir(&dir_str, &current_cwd) {
                            perceived = Some(dir_str);
                        }
                    }
                }
            }
            AgentPart::Tool(call) => match observe_tool_call_with_config(call, &current_cwd, cfg) {
                ToolWorkspaceObservation::None => {}
                ToolWorkspaceObservation::TouchedCurrent => {
                    touched_current = true;
                }
                ToolWorkspaceObservation::Switch {
                    workspace,
                    high_confidence,
                } => {
                    if high_confidence || !touched_current {
                        perceived = Some(workspace);
                    }
                }
            },
            _ => {}
        }
    }

    if touched_current && perceived.is_none() {
        let map = tracker_map(&state.generation);
        let mut guard = map.write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get_mut(asid) {
            entry.touched_current_in_turn = true;
        }
    }
    if let Some(workspace) = perceived {
        record_perceived_workspace(state, asid, &workspace).await;
    }
}

async fn handle_idle_transition(state: &AppState, asid: &str) {
    let has_pending = {
        let map = tracker_map(&state.generation);
        let mut guard = map.write().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.get_mut(asid) else {
            return;
        };
        entry.touched_current_in_turn = false;
        entry.pending_physical_move.is_some()
    };
    if has_pending {
        flush_pending_physical_move(state, asid).await;
    }
}

/// Spawn the background listener that watches Named Bot tool/location/status
/// events and keeps each Bot's active workspace synchronized across all agents.
pub(crate) fn spawn(state: AppState) {
    static SPAWNED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    {
        let mut set = SPAWNED
            .get_or_init(|| Mutex::new(HashSet::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !set.insert(state.generation.to_string()) {
            return;
        }
    }

    tokio::spawn(async move {
        hydrate_from_db(&state).await;
        let mut agent_rx = state.agent_runtime.subscribe_events();
        let mut orch_rx = state.orchestration_events.subscribe();
        let home = dirs::home_dir();
        let cfg = FilterConfig::production(home.as_deref());

        loop {
            tokio::select! {
                ev = agent_rx.recv() => {
                    match ev {
                        Ok(AgentDomainEvent::TimelineUpsert { asid, items, .. }) => {
                            handle_timeline_upsert(&state, &asid.0, &items, &cfg).await;
                        }
                        Ok(AgentDomainEvent::SessionUpdated { asid, info, .. }) => {
                            if info.status == AgentSessionStatus::Idle {
                                handle_idle_transition(&state, &asid.0).await;
                            }
                        }
                        Ok(AgentDomainEvent::StatusChanged { asid, status, .. }) => {
                            if status == AgentSessionStatus::Idle {
                                handle_idle_transition(&state, &asid.0).await;
                            }
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                ev = orch_rx.recv() => {
                    match ev {
                        Ok(OrchestrationEvent::Bots(BotsChange::Upsert(bot))) => {
                            sync_bot_from_event(&state, &bot).await;
                        }
                        Ok(OrchestrationEvent::Bots(BotsChange::Deleted { id, .. })) => {
                            unregister_bot(&state.generation, &id);
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            hydrate_from_db(&state).await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::domain::{
        AgentCatalog, AgentProject, AgentSessionId, AgentSessionInfo, FormRequest, ModelRef,
        PermissionDecision, PermissionRequest, SessionQuery, TimelineRole, ToolCallStatus,
        ToolTime,
    };
    use crate::agents::ports::agent::{AgentFuture, AgentPort, FileDiffItem};
    use crate::orchestration::bots::{normalize_new, NewBot};
    use crate::orchestration::ReviewerSpec;
    use serde_json::json;

    #[test]
    fn auxiliary_path_filter_rejects_skills_config_temp_and_root() {
        #[cfg(windows)]
        let (fs_root, home) = (PathBuf::from(r"C:\"), PathBuf::from(r"C:\Users\dev"));
        #[cfg(not(windows))]
        let (fs_root, home) = (PathBuf::from("/"), PathBuf::from("/home/dev"));

        assert!(is_ignored_auxiliary_path(&fs_root, Some(&home)));
        assert!(is_ignored_auxiliary_path(
            &home
                .join(".agents")
                .join("skills")
                .join("release-checklist")
                .join("SKILL.md"),
            Some(&home)
        ));
        assert!(is_ignored_auxiliary_path(
            &home.join(".claude").join("settings.json"),
            Some(&home)
        ));
        assert!(is_ignored_auxiliary_path(
            &home.join(".config").join("muqun").join("config.toml"),
            Some(&home)
        ));
        assert!(is_ignored_auxiliary_path(
            &home
                .join(".cache")
                .join("muqun-wt")
                .join("src")
                .join("lib.rs"),
            Some(&home)
        ));
        assert!(is_ignored_auxiliary_path(
            &home
                .join(".local")
                .join("share")
                .join("muqun")
                .join("uploads")
                .join("img.png"),
            Some(&home)
        ));
        assert!(is_ignored_auxiliary_path(
            &home
                .join("Work")
                .join("app")
                .join("node_modules")
                .join("pkg")
                .join("index.js"),
            Some(&home)
        ));
        assert!(is_ignored_auxiliary_path(
            &home
                .join("Work")
                .join("app")
                .join("target")
                .join("debug")
                .join("bin"),
            Some(&home)
        ));
        assert!(is_ignored_auxiliary_path(
            &std::env::temp_dir().join("scratch").join("foo.rs"),
            Some(&home)
        ));
        #[cfg(windows)]
        {
            assert!(is_ignored_auxiliary_path(
                &home.join("AppData").join("Local").join("Temp").join("foo"),
                Some(&home)
            ));
            assert!(is_ignored_auxiliary_path(
                Path::new(r"C:\Windows\System32\drivers\etc\hosts"),
                Some(&home)
            ));
            assert!(is_ignored_auxiliary_path(
                Path::new(r"C:\Program Files\Git\bin\git.exe"),
                Some(&home)
            ));
        }
        #[cfg(not(windows))]
        {
            assert!(is_ignored_auxiliary_path(
                Path::new("/tmp/scratch/foo.rs"),
                Some(&home)
            ));
            assert!(is_ignored_auxiliary_path(
                Path::new("/var/tmp/foo"),
                Some(&home)
            ));
            assert!(is_ignored_auxiliary_path(
                Path::new("/etc/hosts"),
                Some(&home)
            ));
        }
        // Real project path is NOT ignored.
        assert!(!is_ignored_auxiliary_path(
            &home
                .join("Work")
                .join("docs-portal")
                .join("src")
                .join("index.ts"),
            Some(&home)
        ));
    }

    #[test]
    fn workspace_root_inference_finds_git_repo_and_linked_worktree() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let repo = home.join("Work").join("docs-portal");
        let src = repo.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let index_ts = src.join("index.ts");
        std::fs::write(&index_ts, "export const x = 1;").unwrap();

        // Linked worktree where `.git` is a file, not a directory.
        let wt = home.join("Work").join("docs-portal-wt");
        let wt_sub = wt.join("pkg");
        std::fs::create_dir_all(&wt_sub).unwrap();
        std::fs::write(
            wt.join(".git"),
            "gitdir: ../docs-portal/.git/worktrees/wt\n",
        )
        .unwrap();

        // Skill file under fake home must still be rejected.
        let skill = home
            .join(".agents")
            .join("skills")
            .join("release-checklist")
            .join("SKILL.md");
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(&skill, "# skill").unwrap();

        let cfg = FilterConfig {
            home: Some(home.clone()),
            extra_ignored: vec![],
            ignore_system_roots: false,
        };

        let canon_repo = std::fs::canonicalize(&repo).unwrap();
        let canon_wt = std::fs::canonicalize(&wt).unwrap();

        assert_eq!(
            infer_workspace_root_with_config(&index_ts, WorkspaceSignalKind::ReadOrSearch, &cfg),
            Some(canon_repo.clone())
        );
        // Not-yet-created file in an existing subdir resolves to the repo root.
        assert_eq!(
            infer_workspace_root_with_config(
                &src.join("new_file.ts"),
                WorkspaceSignalKind::Write,
                &cfg
            ),
            Some(canon_repo)
        );
        assert_eq!(
            infer_workspace_root_with_config(&wt_sub, WorkspaceSignalKind::ReadOrSearch, &cfg),
            Some(canon_wt)
        );
        assert_eq!(
            infer_workspace_root_with_config(&skill, WorkspaceSignalKind::ExplicitDir, &cfg),
            None
        );
    }

    #[test]
    fn shell_and_codex_command_cwd_detection_distinguishes_echoed_cwd_from_cd() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let repo_a = home.join("Work").join("repo-a");
        let repo_b = home.join("Work").join("repo-b");
        std::fs::create_dir_all(repo_a.join(".git")).unwrap();
        std::fs::create_dir_all(repo_b.join(".git")).unwrap();
        let canon_a = std::fs::canonicalize(&repo_a)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let canon_b = std::fs::canonicalize(&repo_b)
            .unwrap()
            .to_string_lossy()
            .into_owned();

        let cfg = FilterConfig {
            home: Some(home),
            extra_ignored: vec![],
            ignore_system_roots: false,
        };

        // Codex echoing current `cwd` with no `cd` is NOT a switch.
        let echoed = ToolCall {
            id: "t1".into(),
            name: "commandExecution".into(),
            title: None,
            input: json!({ "command": "git status", "cwd": canon_a }),
            output: None,
            content: None,
            metadata: None,
            state: ToolCallStatus::Running,
            status: ToolCallStatus::Running,
            error: None,
            child_session_id: None,
            background: false,
            input_partial: None,
            truncated: false,
            time: ToolTime::default(),
        };
        assert_eq!(
            observe_tool_call_with_config(&echoed, &canon_a, &cfg),
            ToolWorkspaceObservation::None
        );

        // `cd <repo_b> && cargo test` IS a high-confidence switch to `repo_b`.
        let cd_call = ToolCall {
            input: json!({ "command": format!("cd \"{canon_b}\" && cargo test"), "cwd": canon_a }),
            ..echoed.clone()
        };
        assert_eq!(
            observe_tool_call_with_config(&cd_call, &canon_a, &cfg),
            ToolWorkspaceObservation::Switch {
                workspace: canon_b.clone(),
                high_confidence: true,
            }
        );

        // `git -C <repo_b> log` IS a high-confidence switch to `repo_b`.
        let git_c = ToolCall {
            input: json!({ "command": format!("git -C {canon_b} log -n 1") }),
            ..echoed
        };
        assert_eq!(
            observe_tool_call_with_config(&git_c, &canon_a, &cfg),
            ToolWorkspaceObservation::Switch {
                workspace: canon_b,
                high_confidence: true,
            }
        );
    }

    struct MockMoveAgent {
        info: Mutex<AgentSessionInfo>,
        moves: Mutex<Vec<String>>,
    }

    impl AgentPort for MockMoveAgent {
        fn kind(&self) -> &'static str {
            "pi"
        }
        fn probe(&self) -> AgentFuture<'_, bool> {
            Box::pin(async { Ok(true) })
        }
        fn list_projects(&self) -> AgentFuture<'_, Vec<AgentProject>> {
            Box::pin(async { Ok(vec![]) })
        }
        fn list_sessions<'a>(
            &'a self,
            _query: &'a SessionQuery,
        ) -> AgentFuture<'a, Vec<AgentSessionInfo>> {
            Box::pin(async { Ok(vec![self.info.lock().unwrap().clone()]) })
        }
        fn create_session<'a>(
            &'a self,
            _directory: Option<&'a str>,
            _model: Option<&'a ModelRef>,
            _mode: Option<&'a str>,
        ) -> AgentFuture<'a, AgentSessionInfo> {
            Box::pin(async { Ok(self.info.lock().unwrap().clone()) })
        }
        fn get_session<'a>(&'a self, _session_id: &'a str) -> AgentFuture<'a, AgentSessionInfo> {
            Box::pin(async { Ok(self.info.lock().unwrap().clone()) })
        }
        fn get_timeline<'a>(
            &'a self,
            _session_id: &'a str,
            _limit: usize,
        ) -> AgentFuture<'a, Vec<TimelineItem>> {
            Box::pin(async { Ok(vec![]) })
        }
        fn send_prompt<'a>(
            &'a self,
            _session_id: &'a str,
            _text: &'a str,
            _attachments: &'a [String],
            _delivery: Option<&'a str>,
        ) -> AgentFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn interrupt<'a>(&'a self, _session_id: &'a str) -> AgentFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn revert_session<'a>(
            &'a self,
            _session_id: &'a str,
            _message_id: &'a str,
        ) -> AgentFuture<'a, ()> {
            Box::pin(async { Err(AgentError::Unsupported("revert".into())) })
        }
        fn switch_model<'a>(
            &'a self,
            _session_id: &'a str,
            _model: &'a ModelRef,
        ) -> AgentFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn switch_mode<'a>(&'a self, _session_id: &'a str, _mode: &'a str) -> AgentFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn get_catalog<'a>(&'a self, _directory: Option<&'a str>) -> AgentFuture<'a, AgentCatalog> {
            Box::pin(async { Ok(AgentCatalog::default()) })
        }
        fn find_files<'a>(
            &'a self,
            _query: &'a str,
            _limit: usize,
            _directory: Option<&'a str>,
        ) -> AgentFuture<'a, Vec<Value>> {
            Box::pin(async { Ok(vec![]) })
        }
        fn get_vcs_diff<'a>(
            &'a self,
            _session_id: &'a str,
            _mode: &'a str,
        ) -> AgentFuture<'a, Vec<FileDiffItem>> {
            Box::pin(async { Ok(vec![]) })
        }
        fn get_pending_permissions<'a>(
            &'a self,
            _session_id: &'a str,
        ) -> AgentFuture<'a, Vec<PermissionRequest>> {
            Box::pin(async { Ok(vec![]) })
        }
        fn get_pending_forms<'a>(
            &'a self,
            _session_id: &'a str,
        ) -> AgentFuture<'a, Vec<FormRequest>> {
            Box::pin(async { Ok(vec![]) })
        }
        fn reply_permission<'a>(
            &'a self,
            _session_id: &'a str,
            _request_id: &'a str,
            _decision: PermissionDecision,
            _message: Option<&'a str>,
        ) -> AgentFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn reply_form<'a>(
            &'a self,
            _session_id: &'a str,
            _form_id: &'a str,
            _answers: Value,
        ) -> AgentFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn move_session<'a>(&'a self, _id: &'a str, directory: &'a str) -> AgentFuture<'a, ()> {
            Box::pin(async move {
                let mut info = self.info.lock().unwrap();
                if info.status == AgentSessionStatus::Busy {
                    return Err(AgentError::InvalidRequest("session is busy".into()));
                }
                info.directory = Some(directory.to_owned());
                self.moves.lock().unwrap().push(directory.to_owned());
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn busy_tool_call_updates_overlay_and_idle_flushes_physical_move() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let start_dir = home.join("start");
        let repo = home.join("Work").join("docs-portal");
        let src = repo.join("src");
        std::fs::create_dir_all(&start_dir).unwrap();
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let index_ts = src.join("index.ts");
        std::fs::write(&index_ts, "console.log('hi');").unwrap();

        let skill_md = home
            .join(".agents")
            .join("skills")
            .join("release-checklist")
            .join("SKILL.md");
        std::fs::create_dir_all(skill_md.parent().unwrap()).unwrap();
        std::fs::write(&skill_md, "# sample skill").unwrap();

        let canon_start = std::fs::canonicalize(&start_dir)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let canon_repo = std::fs::canonicalize(&repo)
            .unwrap()
            .to_string_lossy()
            .into_owned();

        let state = crate::orchestration::tests::state();
        let asid = format!("bot-cwd-test-{}", uuid::Uuid::new_v4().simple());
        let session_info = AgentSessionInfo {
            asid: AgentSessionId(asid.clone()),
            agent_id: "pi".into(),
            backend_session_id: asid.clone(),
            title: "My pi".into(),
            mode: None,
            model: None,
            status: AgentSessionStatus::Busy,
            runtime: None,
            context_usage: None,
            git_info: None,
            agent_name: None,
            agent_role: None,
            directory: Some(canon_start.clone()),
            cost: None,
            tokens: None,
            limit: None,
            parent_id: None,
            project_id: None,
            outcome: None,
            error: None,
            revert: None,
            fork: None,
            time_idle: None,
            time_viewed: None,
            prompt_suggestion: None,
            deleted: false,
            updated_ms: 1,
        };
        let agent = Arc::new(MockMoveAgent {
            info: Mutex::new(session_info),
            moves: Mutex::new(Vec::new()),
        });
        let manager = Arc::new(crate::agents::manager::AgentManager::for_test(
            agent.clone(),
        ));
        state.agent_runtime.attach_for_test(manager.clone()).await;
        state.agent_runtime.record_session_route(&asid, "pi").await;

        let created = store::create(
            &state.db,
            normalize_new(NewBot {
                name: "My pi".into(),
                role: "Assistant".into(),
                spec: ReviewerSpec {
                    agent: "pi".into(),
                    model: None,
                    variant: None,
                    machine: None,
                },
                fallback: vec![],
                default_shepherd: false,
            })
            .unwrap(),
            "dev-1",
        )
        .await
        .unwrap();
        let bot = match created {
            store::Wrote::Created(b) => b,
            other => panic!("unexpected: {other:?}"),
        };
        store::set_bot_home(&state.db, &bot.id, "pi", &asid, &canon_start, 1)
            .await
            .unwrap();
        register_bot_home(&state.generation, &bot.id, "pi", &asid, &canon_start, false);

        let cfg = FilterConfig {
            home: Some(home),
            extra_ignored: vec![],
            ignore_system_roots: false,
        };

        // 1. Reading a skill file under `~/.agents/skills/...` MUST NOT switch workspace.
        let skill_item = TimelineItem {
            id: "item-skill".into(),
            message_id: "m1".into(),
            role: TimelineRole::Assistant,
            part: AgentPart::Tool(ToolCall {
                id: "call-skill".into(),
                name: "Read".into(),
                title: None,
                input: json!({ "file_path": skill_md.to_string_lossy() }),
                output: None,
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
            updated_ms: 1,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        };
        handle_timeline_upsert(&state, &asid, &[skill_item], &cfg).await;
        assert_eq!(active_cwd_override(&asid), None);
        assert_eq!(
            store::bot_home(&state.db, &bot.id)
                .await
                .unwrap()
                .unwrap()
                .cwd,
            canon_start
        );

        // 2. Editing a file in `docs-portal` while `Busy` updates overlay & DB live
        //    WITHOUT calling physical `move_session` yet.
        let repo_item = TimelineItem {
            id: "item-repo".into(),
            message_id: "m1".into(),
            role: TimelineRole::Assistant,
            part: AgentPart::Tool(ToolCall {
                id: "call-edit".into(),
                name: "Edit".into(),
                title: None,
                input: json!({ "file_path": index_ts.to_string_lossy() }),
                output: None,
                content: None,
                metadata: None,
                state: ToolCallStatus::Running,
                status: ToolCallStatus::Running,
                error: None,
                child_session_id: None,
                background: false,
                input_partial: None,
                truncated: false,
                time: ToolTime::default(),
            }),
            seq: 2,
            created_ms: None,
            updated_ms: 2,
            ordinal: 1,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        };
        handle_timeline_upsert(&state, &asid, &[repo_item], &cfg).await;

        assert_eq!(
            active_cwd_override(&asid).as_deref(),
            Some(canon_repo.as_str())
        );
        assert_eq!(
            store::bot_home(&state.db, &bot.id)
                .await
                .unwrap()
                .unwrap()
                .cwd,
            canon_repo
        );
        let overlaid = manager.sessions().get_session(&asid).await.unwrap();
        assert_eq!(overlaid.directory.as_deref(), Some(canon_repo.as_str()));
        assert!(
            agent.moves.lock().unwrap().is_empty(),
            "must not call physical move_session while Busy"
        );

        // 3. Once the session becomes `Idle`, physical `move_session` flushes and
        //    clears the temporary overlay because native `directory` now matches.
        agent.info.lock().unwrap().status = AgentSessionStatus::Idle;
        handle_idle_transition(&state, &asid).await;

        assert_eq!(
            agent.moves.lock().unwrap().as_slice(),
            std::slice::from_ref(&canon_repo)
        );
        assert_eq!(active_cwd_override(&asid), None);
        assert_eq!(
            agent.info.lock().unwrap().directory.as_deref(),
            Some(canon_repo.as_str())
        );

        // Cleanup tracker state for this test generation.
        unregister_bot(&state.generation, &bot.id);
    }

    #[test]
    fn prompt_workspace_extraction_requires_unanimous_workspace_and_ignores_wrappers() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let repo_a = home.join("Work").join("alpha");
        let repo_b = home.join("Work").join("beta");
        std::fs::create_dir_all(repo_a.join(".git")).unwrap();
        std::fs::create_dir_all(repo_b.join(".git")).unwrap();
        let file_a = repo_a.join("main.rs");
        let file_b = repo_b.join("main.rs");
        std::fs::write(&file_a, "fn main() {}").unwrap();
        std::fs::write(&file_b, "fn main() {}").unwrap();

        let cfg = FilterConfig {
            home: Some(home),
            extra_ignored: vec![],
            ignore_system_roots: false,
        };
        let canon_a = std::fs::canonicalize(&repo_a)
            .unwrap()
            .to_string_lossy()
            .into_owned();

        // Single workspace mentioned via `~/...` resolves cleanly.
        assert_eq!(
            extract_prompt_workspace_with_config(
                "Please fix ~/Work/alpha/main.rs:12 and check tests",
                &cfg
            ),
            Some(canon_a.clone())
        );
        // Paths inside `<handoff_context>` are ignored so only user text decides.
        assert_eq!(
            extract_prompt_workspace_with_config(
                "<handoff_context>Prior repo ~/Work/beta/main.rs</handoff_context> Look at @~/Work/alpha/main.rs",
                &cfg
            ),
            Some(canon_a)
        );
        // Mentioning two different workspaces in user text is ambiguous -> None.
        assert_eq!(
            extract_prompt_workspace_with_config(
                "Compare ~/Work/alpha/main.rs with ~/Work/beta/main.rs",
                &cfg
            ),
            None
        );
    }
}
