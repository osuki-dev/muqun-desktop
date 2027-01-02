use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AgentSessionId(pub String);

impl std::fmt::Display for AgentSessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<String> for AgentSessionId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for AgentSessionId {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentSessionStatus {
    Idle,
    Busy,
    Retry,
    Failed,
    /// The run was aborted by the user (`session.execution.interrupted`).
    Interrupted,
    Unknown,
}

/// An error surfaced alongside a status change, from
/// `session.execution.failed`'s `Session.StructuredError`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentErrorInfo {
    pub name: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// Provider-supplied retry timing; older Apps may ignore this hint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRef {
    pub provider_id: String,
    pub model_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TokensUsage {
    pub input: u64,
    pub output: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<u64>,
    /// The part of these totals the session's subagents spent, where the
    /// agent records it apart (Claude Code). Already included above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagents: Option<Box<TokensUsage>>,
}

impl TokensUsage {
    /// These totals with what the session's subagents spent added, and
    /// that as the subagents' share.
    pub fn with_subagents(&self, subagents: &TokensUsage) -> TokensUsage {
        let mut total = self.moved_on(&TokensUsage::default(), subagents);
        total.subagents = Some(Box::new(subagents.clone()));
        total
    }

    /// These totals plus what was spent from `from` to `to`, counter by
    /// counter (a later sample of the same cumulative or per-call figure).
    pub fn moved_on(&self, from: &TokensUsage, to: &TokensUsage) -> TokensUsage {
        let part = |base: Option<u64>, from: Option<u64>, to: Option<u64>| {
            (base.is_some() || to.is_some()).then(|| {
                base.unwrap_or(0)
                    .saturating_add(to.unwrap_or(0).saturating_sub(from.unwrap_or(0)))
            })
        };
        TokensUsage {
            input: self
                .input
                .saturating_add(to.input.saturating_sub(from.input)),
            output: self
                .output
                .saturating_add(to.output.saturating_sub(from.output)),
            reasoning: part(self.reasoning, from.reasoning, to.reasoning),
            cache_read: part(self.cache_read, from.cache_read, to.cache_read),
            cache_write: part(self.cache_write, from.cache_write, to.cache_write),
            subagents: None,
        }
    }
}

/// Current context occupancy, separate from cumulative session token usage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionContextUsage {
    pub tokens: Option<TokensUsage>,
    pub total_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<serde_json::Value>,
}

/// Standardized repository & worktree identity for an agent session's checkout.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGitInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_worktree: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub detached: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_state: Option<String>,
}

/// Mount or privacy-protected folder prefix for filesystem stall isolation.
/// On macOS, a single denied or unanswered TCC prompt for `/Volumes/<disk>` or
/// `~/Documents` blocks every `open(2)` under that root in the kernel; sharing
/// one circuit-breaker key across the root stops sibling sessions from each
/// burning a probe wait or another background probe thread.
pub(crate) fn fs_probe_root_key(path: &std::path::Path) -> String {
    use std::path::Component;

    let mut comps = path.components();
    if matches!(comps.next(), Some(Component::RootDir)) {
        if let (Some(Component::Normal(first)), Some(Component::Normal(second))) =
            (comps.next(), comps.next())
        {
            let first_str = first.to_string_lossy();
            let second_str = second.to_string_lossy();
            if (first_str == "Volumes" || first_str == "mnt") && !second_str.is_empty() {
                return format!("/{first_str}/{second_str}");
            }
            if first_str == "media" && !second_str.is_empty() {
                if let Some(Component::Normal(third)) = comps.next() {
                    let third_str = third.to_string_lossy();
                    if !third_str.is_empty() {
                        return format!("/media/{second_str}/{third_str}");
                    }
                }
            }
        }
    }
    if let Some(home) = dirs::home_dir() {
        for protected in ["Documents", "Desktop", "Downloads"] {
            let folder = home.join(protected);
            if path.starts_with(&folder) {
                return folder.to_string_lossy().into_owned();
            }
        }
    }
    path.to_string_lossy().into_owned()
}

struct InFlightGitProbe {
    root_key: String,
    started_at: std::time::Instant,
    waiters: Vec<std::sync::mpsc::SyncSender<Option<SessionGitInfo>>>,
}

struct GitProbeState {
    cache: std::collections::HashMap<String, (std::time::Instant, Option<SessionGitInfo>)>,
    stalled_roots: std::collections::HashMap<String, std::time::Instant>,
    in_flight: std::collections::HashMap<String, InFlightGitProbe>,
    queue: std::collections::VecDeque<String>,
    live_threads: usize,
    idle_threads: usize,
}

struct GitProbePool {
    state: std::sync::Mutex<GitProbeState>,
    cv: std::sync::Condvar,
}

const GIT_INFO_TTL: std::time::Duration = std::time::Duration::from_secs(2);
const GIT_PROBE_WAIT: std::time::Duration = std::time::Duration::from_millis(200);
const GIT_STALL_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(60);
const GIT_CACHE_MAX_ENTRIES: usize = 512;
const GIT_PROBE_MAX_THREADS: usize = 6;
const GIT_PROBE_MAX_WAITERS: usize = 16;

fn git_probe_pool() -> &'static GitProbePool {
    static POOL: std::sync::OnceLock<GitProbePool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| GitProbePool {
        state: std::sync::Mutex::new(GitProbeState {
            cache: std::collections::HashMap::new(),
            stalled_roots: std::collections::HashMap::new(),
            in_flight: std::collections::HashMap::new(),
            queue: std::collections::VecDeque::new(),
            live_threads: 0,
            idle_threads: 0,
        }),
        cv: std::sync::Condvar::new(),
    })
}

fn state_marks_stalled(
    st: &GitProbeState,
    trimmed: &str,
    root_key: &str,
    now: std::time::Instant,
) -> bool {
    if st
        .stalled_roots
        .get(trimmed)
        .is_some_and(|at| now.saturating_duration_since(*at) < GIT_STALL_COOLDOWN)
        || st
            .stalled_roots
            .get(root_key)
            .is_some_and(|at| now.saturating_duration_since(*at) < GIT_STALL_COOLDOWN)
    {
        return true;
    }
    st.in_flight.iter().any(|(dir, entry)| {
        (dir == trimmed || entry.root_key == root_key)
            && now.saturating_duration_since(entry.started_at) >= GIT_PROBE_WAIT
    })
}

/// True when `path` (or its mount / privacy-protected root) recently timed out
/// or is currently blocked inside a filesystem probe (for example an unanswered
/// macOS TCC removable-volume prompt or a hung network mount).
pub(crate) fn is_fs_path_stalled(path: &std::path::Path) -> bool {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let root_key = fs_probe_root_key(std::path::Path::new(trimmed));
    let Ok(st) = git_probe_pool().state.lock() else {
        return false;
    };
    state_marks_stalled(&st, trimmed, &root_key, std::time::Instant::now())
}

fn spawn_git_probe_worker(pool: &'static GitProbePool) {
    let spawned = std::thread::Builder::new()
        .name("muqun-git-probe".into())
        .spawn(move || {
            let mut guard = match pool.state.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            loop {
                if let Some(dir) = guard.queue.pop_front() {
                    drop(guard);
                    let computed = compute_session_git_info(&dir);
                    let finished_at = std::time::Instant::now();
                    guard = match pool.state.lock() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    if guard.cache.len() >= GIT_CACHE_MAX_ENTRIES {
                        guard.cache.retain(|_, (ts, _)| {
                            finished_at.saturating_duration_since(*ts) < GIT_INFO_TTL
                        });
                        if guard.cache.len() >= GIT_CACHE_MAX_ENTRIES {
                            guard.cache.clear();
                        }
                    }
                    guard
                        .cache
                        .insert(dir.clone(), (finished_at, computed.clone()));
                    if let Some(done) = guard.in_flight.remove(&dir) {
                        guard.stalled_roots.remove(&dir);
                        let other_stuck_same_root = guard.in_flight.values().any(|entry| {
                            entry.root_key == done.root_key
                                && finished_at.saturating_duration_since(entry.started_at)
                                    >= GIT_PROBE_WAIT
                        });
                        if !other_stuck_same_root {
                            guard.stalled_roots.remove(&done.root_key);
                        }
                        for tx in done.waiters {
                            let _ = tx.try_send(computed.clone());
                        }
                    }
                } else {
                    guard.idle_threads += 1;
                    let (mut next_guard, timeout) = match pool
                        .cv
                        .wait_timeout(guard, std::time::Duration::from_secs(30))
                    {
                        Ok(pair) => pair,
                        Err(p) => p.into_inner(),
                    };
                    next_guard.idle_threads = next_guard.idle_threads.saturating_sub(1);
                    if timeout.timed_out() && next_guard.queue.is_empty() {
                        next_guard.live_threads = next_guard.live_threads.saturating_sub(1);
                        break;
                    }
                    guard = next_guard;
                }
            }
        });
    if spawned.is_err() {
        if let Ok(mut guard) = pool.state.lock() {
            guard.live_threads = guard.live_threads.saturating_sub(1);
        }
    }
}

/// Fast zero-subprocess filesystem inspection of `.git` for `directory` (with a
/// 2s bounded in-memory cache). Runs off Tokio async worker threads on a bounded
/// probe pool with a mount-level stall circuit breaker so macOS TCC modal blocks
/// (e.g. `/Volumes/*`, `~/Documents`) or hung NFS/FUSE mounts can never starve
/// the Gateway HTTP/WebSocket runtime.
pub fn inspect_session_git_info(directory: &str) -> Option<SessionGitInfo> {
    let trimmed = directory.trim();
    if trimmed.is_empty() {
        return None;
    }
    let pool = git_probe_pool();
    let now = std::time::Instant::now();
    let root_key = fs_probe_root_key(std::path::Path::new(trimmed));

    let (rx, stale_cached) = {
        let Ok(mut st) = pool.state.lock() else {
            return None;
        };
        let mut stale = None;
        if let Some((ts, cached)) = st.cache.get(trimmed) {
            if now.saturating_duration_since(*ts) < GIT_INFO_TTL {
                return cached.clone();
            }
            stale = cached.clone();
        }
        if state_marks_stalled(&st, trimmed, &root_key, now) {
            return stale;
        }
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        if let Some(existing) = st.in_flight.get_mut(trimmed) {
            if existing.waiters.len() >= GIT_PROBE_MAX_WAITERS {
                return stale;
            }
            existing.waiters.push(tx);
        } else {
            let need_spawn = if st.idle_threads > 0 {
                false
            } else if st.live_threads < GIT_PROBE_MAX_THREADS {
                st.live_threads += 1;
                true
            } else {
                return stale;
            };
            st.in_flight.insert(
                trimmed.to_owned(),
                InFlightGitProbe {
                    root_key: root_key.clone(),
                    started_at: now,
                    waiters: vec![tx],
                },
            );
            st.queue.push_back(trimmed.to_owned());
            if need_spawn {
                drop(st);
                spawn_git_probe_worker(pool);
            } else {
                pool.cv.notify_one();
            }
        }
        (rx, stale)
    };

    // Wait directly on the bounded (<= 200ms on first hung mount, < 0.2ms on
    // healthy repos) probe channel without `tokio::task::block_in_place`.
    // In Tokio's multi-thread scheduler, `block_in_place` permanently converts
    // the calling core worker OS thread into an ephemeral blocking-pool thread
    // that exits after `thread_keep_alive` (10s), churning worker threads on
    // every 2s cache refresh and firing Linux thread-bound `PR_SET_PDEATHSIG`
    // in any child processes ever forked on that thread.
    let recv_res = rx.recv_timeout(GIT_PROBE_WAIT);

    match recv_res {
        Ok(res) => res,
        Err(_) => {
            if let Ok(mut st) = pool.state.lock() {
                let stalled_at = std::time::Instant::now();
                st.stalled_roots.insert(trimmed.to_owned(), stalled_at);
                st.stalled_roots.insert(root_key, stalled_at);
            }
            stale_cached
        }
    }
}

fn compute_session_git_info(trimmed: &str) -> Option<SessionGitInfo> {
    use std::path::{Path, PathBuf};

    let start = Path::new(trimmed);
    if !start.exists() {
        return None;
    }

    fn resolve_git_layout(start: &Path) -> Option<(PathBuf, PathBuf, PathBuf, bool)> {
        let mut cur = start;
        loop {
            let dot = cur.join(".git");
            if dot.is_dir() {
                return Some((cur.to_path_buf(), dot.clone(), dot, false));
            }
            if dot.is_file() {
                let raw = std::fs::read_to_string(&dot).ok()?;
                let rel = raw.trim().strip_prefix("gitdir:")?.trim();
                let git_dir = {
                    let p = PathBuf::from(rel);
                    if p.is_absolute() {
                        p
                    } else {
                        cur.join(p)
                    }
                };
                let common_dir = std::fs::read_to_string(git_dir.join("commondir"))
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .map(|c| {
                        let p = PathBuf::from(c);
                        if p.is_absolute() {
                            p
                        } else {
                            git_dir.join(p)
                        }
                    })
                    .unwrap_or_else(|| git_dir.clone());
                let git_dir = std::fs::canonicalize(&git_dir).unwrap_or(git_dir);
                let common_dir = std::fs::canonicalize(&common_dir).unwrap_or(common_dir);
                let is_wt = git_dir != common_dir;
                return Some((cur.to_path_buf(), git_dir, common_dir, is_wt));
            }
            cur = cur.parent()?;
        }
    }

    fn read_ref_sha(git_dir: &Path, common_dir: &Path, ref_name: &str) -> Option<String> {
        for base in [git_dir, common_dir] {
            if let Ok(raw) = std::fs::read_to_string(base.join(ref_name)) {
                let sha = raw.trim();
                if !sha.is_empty() {
                    return Some(sha.to_owned());
                }
            }
        }
        if let Ok(packed) = std::fs::read_to_string(common_dir.join("packed-refs")) {
            for line in packed.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
                    continue;
                }
                let mut parts = line.split_whitespace();
                if let (Some(sha), Some(name)) = (parts.next(), parts.next()) {
                    if name == ref_name {
                        return Some(sha.to_owned());
                    }
                }
            }
        }
        None
    }

    fn read_origin_url(common_dir: &Path, git_dir: &Path) -> Option<String> {
        for dir in [common_dir, git_dir] {
            let Ok(cfg) = std::fs::read_to_string(dir.join("config")) else {
                continue;
            };
            let mut in_origin = false;
            for line in cfg.lines() {
                let line = line.trim();
                if line.starts_with('[') {
                    in_origin = line.eq_ignore_ascii_case(r#"[remote "origin"]"#);
                } else if in_origin && line.starts_with("url") {
                    if let Some((_, val)) = line.split_once('=') {
                        let v = val.trim();
                        if !v.is_empty() {
                            return Some(v.to_owned());
                        }
                    }
                }
            }
        }
        None
    }

    fn normalize_web_url(raw: &str) -> Option<(String, String)> {
        let url = raw.trim();
        let (scheme, host_and_path) = if let Some(rest) = url.strip_prefix("git@") {
            let (host, path) = rest.split_once(':')?;
            (
                "https://",
                format!("{host}/{}", path.trim_start_matches('/')),
            )
        } else if let Some(rest) = url.strip_prefix("ssh://") {
            let rest = rest.rsplit('@').next().unwrap_or(rest);
            let (host_port, path) = rest.split_once('/')?;
            let host = host_port.split(':').next().unwrap_or(host_port);
            ("https://", format!("{host}/{path}"))
        } else if let Some(rest) = url.strip_prefix("https://") {
            let clean = match rest.split_once('/') {
                Some((auth, path)) => format!("{}/{path}", auth.rsplit('@').next().unwrap_or(auth)),
                None => rest.to_owned(),
            };
            ("https://", clean)
        } else {
            let rest = url.strip_prefix("http://")?;
            let clean = match rest.split_once('/') {
                Some((auth, path)) => format!("{}/{path}", auth.rsplit('@').next().unwrap_or(auth)),
                None => rest.to_owned(),
            };
            ("http://", clean)
        };
        let clean = host_and_path.trim_end_matches('/').trim_end_matches(".git");
        let host_domain = clean.split('/').next().unwrap_or("").to_ascii_lowercase();
        if host_domain.is_empty() || !clean.contains('/') {
            return None;
        }
        let host_kind = if host_domain.contains("github") {
            "github"
        } else if host_domain.contains("gitlab") {
            "gitlab"
        } else if host_domain.contains("bitbucket") {
            "bitbucket"
        } else {
            "gitea"
        };
        Some((format!("{scheme}{clean}"), host_kind.to_owned()))
    }

    let (toplevel, git_dir, common_dir, is_worktree) = resolve_git_layout(start)?;
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    let (branch, detached, sha) = if let Some(ref_path) = head.strip_prefix("ref: ") {
        let ref_path = ref_path.trim();
        let branch_name = ref_path
            .strip_prefix("refs/heads/")
            .unwrap_or(ref_path)
            .to_owned();
        let resolved_sha = read_ref_sha(&git_dir, &common_dir, ref_path);
        (Some(branch_name), false, resolved_sha)
    } else if !head.is_empty() {
        (None, true, Some(head.to_owned()))
    } else {
        (None, false, None)
    };

    let main_repo_root = if common_dir.file_name().and_then(|n| n.to_str()) == Some(".git") {
        common_dir.parent().unwrap_or(&toplevel)
    } else {
        &toplevel
    };
    let repo_name = main_repo_root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty());
    let worktree = is_worktree.then(|| {
        toplevel
            .file_name()
            .or_else(|| git_dir.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| toplevel.to_string_lossy().into_owned())
    });
    let raw_origin = read_origin_url(&common_dir, &git_dir);
    let web = raw_origin.as_deref().and_then(normalize_web_url);
    let origin_url = web.as_ref().map(|(u, _)| u.clone()).or(raw_origin);
    let host = web.as_ref().map(|(_, h)| h.clone());

    let (mut pr_number, mut pr_url, mut pr_state) = (None, None, None);
    if let Some(ref br) = branch {
        if let Some(pr) =
            crate::platform::git_prs::cached_pr_for_branch(&toplevel, origin_url.as_deref(), br)
        {
            pr_number = Some(pr.number);
            pr_url = Some(pr.url);
            pr_state = Some(if pr.draft { "draft".into() } else { pr.state });
        } else if let Some(num) = crate::platform::git_prs::pr_number_from_branch_name(br) {
            pr_number = Some(num);
            if let (Some(base), Some(h)) = (origin_url.as_deref(), host.as_deref()) {
                pr_url = Some(match h {
                    "gitlab" => format!("{base}/-/merge_requests/{num}"),
                    "bitbucket" => format!("{base}/pull-requests/{num}"),
                    "gitea" => format!("{base}/pulls/{num}"),
                    _ => format!("{base}/pull/{num}"),
                });
            }
        }
    }

    Some(SessionGitInfo {
        sha,
        branch,
        origin_url,
        repo_root: Some(toplevel.to_string_lossy().into_owned()),
        repo_name,
        worktree,
        is_worktree,
        detached,
        host,
        pr_number,
        pr_url,
        pr_state,
    })
}

/// The filters `GET /api/session` accepts, in the gateway's own vocabulary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionQuery {
    pub directory: Option<String>,
    /// A session id to list the children of, or `Some("null")` for top-level
    /// sessions only. OpenCode takes the literal string `null` for that.
    pub parent_id: Option<String>,
    pub limit: Option<usize>,
    /// `asc` or `desc`.
    pub order: Option<String>,
    pub search: Option<String>,
    pub cursor: Option<String>,
}

impl SessionQuery {
    /// Whether a session whose own parent is `parent` passes the `parent_id`
    /// filter. For adapters that list everything they hold and filter locally.
    pub fn keeps_parent(&self, parent: Option<&str>) -> bool {
        match self.parent_id.as_deref() {
            None => true,
            Some("null") => parent.is_none(),
            Some(wanted) => parent == Some(wanted),
        }
    }
}

/// One provider page, retaining the provider's order and opaque cursors.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionPage {
    pub data: Vec<AgentSessionInfo>,
    pub cursor: SessionCursor,
}

/// Missing directions serialize as explicit nulls, not omitted fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCursor {
    pub next: Option<String>,
    pub previous: Option<String>,
}

/// `Session.Info.revert`: a staged rollback the user can still cancel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionRevertInfo {
    pub message_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub part_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    /// `FileDiff.Info[]` verbatim, when the stage carried file changes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<serde_json::Value>,
}

/// Where a rollback stands, as `agent.revert.changed` reports it.
///
/// `staged` is a boundary the user can still cancel, `cleared` is that
/// cancellation -- redo -- and `committed` is the rollback applied, after
/// which the session has no staged revert at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevertState {
    Staged,
    Committed,
    Cleared,
}

/// What happened to a project's worktrees, as `agent.worktree.changed`
/// reports it.
///
/// There is no `creating`: nothing in 2.0.1 announces a creation starting.
/// `POST /api/worktree` blocks until the worktree exists and then the
/// inventory changes, which is `updated`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeState {
    /// `worktree.updated`: the project's inventory changed -- something was
    /// created or removed. Re-list it.
    Updated,
    /// `worktree.resolved`: a location resolved to this worktree directory.
    Resolved,
    /// `worktree.ready` / `workspace.ready`.
    Ready,
    /// `worktree.failed` / `workspace.failed`; `error` carries the message.
    Failed,
}

/// `Session.Info.fork`: where a forked session was copied from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionForkInfo {
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boundary_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
}

/// Observation and control ownership are independent of stored conversation history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRuntime {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<TranscriptSource>,
    pub source: RuntimeSource,
    pub interaction: RuntimeInteraction,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<TerminalRuntimeStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal: Option<RuntimeTerminal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<RuntimeReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptSource {
    Live,
    Persisted,
    Snapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeSource {
    Native,
    Terminal,
    Unobserved,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeInteraction {
    Native,
    Terminal,
    Unavailable,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeReason {
    NotLoaded,
    AmbiguousTerminal,
    TerminalUnavailable,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalRuntimeStatus {
    Idle,
    Working,
    Blocked,
    Starting,
    Completed,
    Unknown,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeTerminal {
    pub session_id: String,
    pub pane_id: String,
    /// Opaque observed terminal/conversation binding; compare only, never decode.
    /// It is not necessarily proof of a distinct process launch.
    pub instance_id: String,
}

impl SessionRuntime {
    pub fn apply(self, info: &mut AgentSessionInfo) {
        if self.source == RuntimeSource::Terminal {
            info.status = match self.status {
                Some(TerminalRuntimeStatus::Working | TerminalRuntimeStatus::Starting) => {
                    AgentSessionStatus::Busy
                }
                Some(TerminalRuntimeStatus::Idle) => AgentSessionStatus::Idle,
                _ => AgentSessionStatus::Unknown,
            };
        } else if self.source == RuntimeSource::Unobserved {
            info.status = AgentSessionStatus::Unknown;
        }
        info.runtime = Some(self);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentSessionInfo {
    pub asid: AgentSessionId,
    /// The agent that owns this session: its `kind()`
    /// (`opencode`, `deepseek`). Stamped by the manager layer -- the session
    /// service and the mirror -- never by an adapter or a route. Empty only on
    /// a value that has not passed through one.
    #[serde(default)]
    pub agent_id: String,
    /// The agent's own id for this session.
    ///
    /// Omitted when it is the same string as `asid`, which on OpenCode it
    /// always is -- the gateway mints no ids of its own. It was 1.6 kB of
    /// every 21.5 kB list. A client that reads it should fall back to `asid`
    /// when it is absent, which is the rule that was already true in practice.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub backend_session_id: String,
    pub title: String,
    /// The mode (persona) the session runs in, such as OpenCode's `build`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelRef>,
    pub status: AgentSessionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<SessionRuntime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_usage: Option<SessionContextUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_info: Option<SessionGitInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<TokensUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// `Session.Info.outcome`: `succeeded`, `failed` or `interrupted`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// The error behind a `failed` status, when one was reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<AgentErrorInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revert: Option<SessionRevertInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork: Option<SessionForkInfo>,
    /// `time.idle`: when the session last went idle. With `time_viewed`, this
    /// is the unread rule -- unread when `time_idle > time_viewed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_idle: Option<u64>,
    /// `time.viewed`: when the user last acknowledged the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_viewed: Option<u64>,
    /// Predicted next-step user prompt (`agent_prompt_suggestions_v1`), cleared
    /// when a prompt is submitted or when the agent withdraws its prediction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_suggestion: Option<String>,
    /// Set once OpenCode reports the session gone, so a client holding it open
    /// is told rather than left polling a 404.
    #[serde(default, skip_serializing_if = "is_false")]
    pub deleted: bool,
    pub updated_ms: u64,
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentProject {
    pub id: String,
    pub canonical: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vcs: Option<String>,
    #[serde(default)]
    pub sandboxes: Vec<String>,
    /// The project's directory is not on this host any more.
    ///
    /// OpenCode keeps a project entry for ever -- there is no remove or
    /// archive in its API -- so a throwaway checkout that has been deleted
    /// stays in the list and the app drew it as a workspace the user could
    /// open. Omitted while the directory is there, so an ordinary list is
    /// unchanged.
    #[serde(default, skip_serializing_if = "is_not_missing")]
    pub missing: bool,
}

fn is_not_missing(missing: &bool) -> bool {
    !*missing
}

#[cfg(test)]
mod git_info_tests {
    use super::*;

    #[test]
    fn inspect_session_git_info_distinguishes_non_repos_main_repos_and_linked_worktrees() {
        let tmp = tempfile::tempdir().unwrap();
        let plain = tmp.path().join("plain-folder");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(
            inspect_session_git_info(&plain.to_string_lossy()),
            None,
            "non-git folders must never report fake git metadata"
        );

        let main_repo = tmp.path().join("gateway-desktop");
        let git_dir = main_repo.join(".git");
        std::fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
        std::fs::create_dir_all(git_dir.join("worktrees/feat-wt")).unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            git_dir.join("refs/heads/main"),
            "1111111111111111111111111111111111111111\n",
        )
        .unwrap();
        std::fs::write(
            git_dir.join("refs/heads/pr-128"),
            "2222222222222222222222222222222222222222\n",
        )
        .unwrap();
        std::fs::write(
            git_dir.join("config"),
            "[remote \"origin\"]\n\turl = git@github.com:muqun/gateway-desktop.git\n",
        )
        .unwrap();

        let main_info = inspect_session_git_info(&main_repo.to_string_lossy()).expect("main repo");
        assert_eq!(main_info.repo_name.as_deref(), Some("gateway-desktop"));
        assert_eq!(main_info.branch.as_deref(), Some("main"));
        assert!(!main_info.is_worktree);
        assert_eq!(main_info.worktree, None);
        assert_eq!(
            main_info.origin_url.as_deref(),
            Some("https://github.com/muqun/gateway-desktop")
        );
        assert_eq!(main_info.host.as_deref(), Some("github"));

        // Linked worktree checked out on `pr-128` must report its OWN branch + worktree + #128 PR URL,
        // while keeping `repo_name == "gateway-desktop"` rather than the worktree directory name.
        let wt_dir = tmp.path().join("wt-checkout");
        std::fs::create_dir_all(&wt_dir).unwrap();
        let wt_git = git_dir.join("worktrees/feat-wt");
        std::fs::write(
            wt_dir.join(".git"),
            format!("gitdir: {}\n", wt_git.display()),
        )
        .unwrap();
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        std::fs::write(wt_git.join("HEAD"), "ref: refs/heads/pr-128\n").unwrap();

        let wt_info = inspect_session_git_info(&wt_dir.to_string_lossy()).expect("linked worktree");
        assert_eq!(wt_info.repo_name.as_deref(), Some("gateway-desktop"));
        assert_eq!(wt_info.branch.as_deref(), Some("pr-128"));
        assert!(wt_info.is_worktree);
        assert_eq!(wt_info.worktree.as_deref(), Some("wt-checkout"));
        assert_eq!(wt_info.pr_number, Some(128));
        assert_eq!(
            wt_info.pr_url.as_deref(),
            Some("https://github.com/muqun/gateway-desktop/pull/128")
        );
    }

    #[test]
    fn fs_probe_root_key_groups_mounted_volumes_and_protected_home_folders() {
        assert_eq!(
            fs_probe_root_key(std::path::Path::new("/Volumes/T7/Dev/muqun")),
            "/Volumes/T7"
        );
        assert_eq!(
            fs_probe_root_key(std::path::Path::new("/mnt/nas/repos/app")),
            "/mnt/nas"
        );
        assert_eq!(
            fs_probe_root_key(std::path::Path::new("/media/dev/usb/proj")),
            "/media/dev/usb"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn inspect_session_git_info_isolates_kernel_blocked_open_without_starving_tokio() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::OpenOptionsExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let stalled_repo = tmp.path().join("stalled-repo");
        let stalled_git = stalled_repo.join(".git");
        std::fs::create_dir_all(&stalled_git).unwrap();
        let fifo_head = stalled_git.join("HEAD");
        let c_fifo = CString::new(fifo_head.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

        let healthy_repo = tmp.path().join("healthy-repo");
        let healthy_git = healthy_repo.join(".git");
        std::fs::create_dir_all(healthy_git.join("refs/heads")).unwrap();
        std::fs::write(healthy_git.join("HEAD"), "ref: refs/heads/feat-live\n").unwrap();
        std::fs::write(
            healthy_git.join("refs/heads/feat-live"),
            "3333333333333333333333333333333333333333\n",
        )
        .unwrap();

        // First call on the kernel-blocked `.git/HEAD` times out cleanly instead of hanging.
        let t0 = std::time::Instant::now();
        let res = inspect_session_git_info(&stalled_repo.to_string_lossy());
        assert_eq!(res, None);
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(2),
            "blocked open must time out promptly, took {:?}",
            t0.elapsed()
        );
        assert!(is_fs_path_stalled(&stalled_repo));

        // Repeat call hits the stall circuit breaker immediately without waiting again.
        let t1 = std::time::Instant::now();
        assert_eq!(
            inspect_session_git_info(&stalled_repo.to_string_lossy()),
            None
        );
        assert!(
            t1.elapsed() < std::time::Duration::from_millis(30),
            "stalled circuit breaker should short-circuit immediately, took {:?}",
            t1.elapsed()
        );

        // Healthy local repo continues to resolve immediately even while the FIFO worker is blocked.
        let healthy =
            inspect_session_git_info(&healthy_repo.to_string_lossy()).expect("healthy repo");
        assert_eq!(healthy.branch.as_deref(), Some("feat-live"));

        // Release the blocked background probe thread cleanly before TempDir drops.
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo_head);
    }
}
