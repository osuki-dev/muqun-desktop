//! Finishing the job when OpenCode's `DELETE /api/shell/{id}` leaves a child
//! process running.
//!
//! OpenCode 2.5+ runs local background commands through `opencode-pty daemon`
//! (a child of `opencode serve --service`) and removes the shell record on
//! `DELETE /api/shell/{id}`. If the command process or its dedicated process
//! group survives `DELETE`, the Gateway shares the host and terminates it --
//! strictly after proving ancestry (multi-hop under the OpenCode service) or
//! command identity, and pinning the process start token so a reused PID is
//! never signalled.

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    Term,
    Kill,
}

/// Live OS facts about a candidate shell process. Zombie (`Z`) and dead (`X`)
/// entries are treated as already exited (`None`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcInfo {
    pub ppid: u32,
    /// `/proc/<pid>/cmdline` (or `pbi_comm` on macOS) with NULs turned into spaces.
    pub cmdline: String,
    /// Kernel start-time token (`starttime` ticks on Linux, `pbi_start_tvsec`
    /// on macOS) used to detect PID reuse between checks.
    pub start_token: Option<u64>,
}

pub fn shell_pid(shell: &Value) -> Option<u32> {
    shell
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|p| u32::try_from(p).ok())
        .filter(|p| *p > 1 && i32::try_from(*p).is_ok())
}

pub fn is_running(shell: &Value) -> bool {
    shell.get("status").and_then(Value::as_str) == Some("running")
}

/// Extract the owning OpenCode session ID from a `Shell.Info` payload across
/// OpenCode 2.5+ (`metadata.sessionID` / `toolCall.sessionID`) and legacy
/// top-level `sessionID` spellings.
pub fn shell_session_id(shell: &Value) -> Option<&str> {
    shell
        .pointer("/metadata/sessionID")
        .or_else(|| shell.pointer("/metadata/sessionId"))
        .or_else(|| shell.pointer("/toolCall/sessionID"))
        .or_else(|| shell.get("sessionID"))
        .or_else(|| shell.get("sessionId"))
        .or_else(|| shell.get("session_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Never treat OpenCode's own server or persistent PTY daemon as a user shell.
pub fn is_internal_opencode_process(cmdline: &str) -> bool {
    let lower = cmdline.to_ascii_lowercase();
    lower.contains("opencode-pty")
        || (lower.contains("opencode") && lower.contains(" serve"))
        || lower.starts_with("opencode serve")
}

fn command_line_matches(command: &str, cmdline: &str) -> bool {
    let command = command.trim();
    let cmdline = cmdline.trim();
    if command.is_empty() || cmdline.is_empty() {
        return false;
    }
    if cmdline.starts_with(command) || command.starts_with(cmdline) {
        return true;
    }
    // `opencode-pty` frequently wraps commands as `/bin/bash -c <command>` or
    // `/bin/sh -lc <command>`.
    if let Some((_, after_flag)) = cmdline
        .split_once(" -c ")
        .or_else(|| cmdline.split_once(" -lc "))
    {
        let after_flag = after_flag.trim();
        if !after_flag.is_empty()
            && (after_flag.starts_with(command) || command.starts_with(after_flag))
        {
            return true;
        }
    }
    false
}

/// Decide whether a shell that survived `DELETE` should be signalled, using an
/// explicit multi-hop ancestry boolean (so unit tests can exercise multi-hop
/// `opencode serve -> opencode-pty -> shell` hierarchies deterministically).
pub fn should_force_kill_with_ancestry(
    shell_after_delete: &Value,
    service_pid: Option<u32>,
    proc_info: Option<&ProcInfo>,
    descends_from_service: bool,
) -> Option<Signal> {
    if !is_running(shell_after_delete) {
        return None;
    }
    let pid = shell_pid(shell_after_delete)?;
    if pid == std::process::id() || service_pid == Some(pid) {
        return None;
    }
    let info = proc_info?;
    if is_internal_opencode_process(&info.cmdline) {
        return None;
    }
    let parent_matches = service_pid.is_some_and(|s| s == info.ppid) || descends_from_service;
    let command = shell_after_delete
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let cmd_matches = command_line_matches(command, &info.cmdline);
    (parent_matches || cmd_matches).then_some(Signal::Term)
}

/// Decide whether a shell that survived `DELETE` should be signalled.
///
/// `Some(Signal::Term)` only when the shell is still `running`, has a numeric
/// pid, is not OpenCode's server or `opencode-pty` daemon itself, and either
/// descends from the OpenCode service (including via `opencode-pty daemon`) or
/// matches the shell's `command`.
pub fn should_force_kill(
    shell_after_delete: &Value,
    service_pid: Option<u32>,
    proc_info: Option<&ProcInfo>,
) -> Option<Signal> {
    let pid = shell_pid(shell_after_delete);
    let descends = match (pid, service_pid) {
        (Some(p), Some(svc)) if p != svc && p != std::process::id() => {
            crate::terminal::backend::descends_from(p, svc)
        }
        _ => false,
    };
    should_force_kill_with_ancestry(shell_after_delete, service_pid, proc_info, descends)
}

#[cfg(target_os = "linux")]
pub fn read_proc_info(pid: u32) -> Option<ProcInfo> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // `pid (comm) state ppid ...`; comm may contain spaces and parens, so
    // split after the last `)`.
    let rest = stat.rsplit_once(')')?.1;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?;
    if matches!(state, "Z" | "X") {
        return None;
    }
    let ppid = fields.next()?.parse().ok()?;
    // `starttime` is field 22 in `/proc/<pid>/stat`, i.e. index 17 after `ppid`.
    let start_token = fields.nth(17).and_then(|s| s.parse::<u64>().ok());
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let mut cmdline = String::from_utf8_lossy(&raw)
        .split('\0')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if cmdline.is_empty() {
        if let Some(open) = stat.find('(') {
            if let Some(close) = stat.rfind(')') {
                if close > open + 1 {
                    cmdline = stat[open + 1..close].to_string();
                }
            }
        }
    }
    Some(ProcInfo {
        ppid,
        cmdline,
        start_token,
    })
}

#[cfg(target_os = "macos")]
pub fn read_proc_info(pid: u32) -> Option<ProcInfo> {
    let pid_i32 = i32::try_from(pid).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: `info` is an exact-sized `proc_bsdinfo` output buffer read only
    // after `proc_pidinfo` reports a full struct write.
    if unsafe {
        libc::proc_pidinfo(
            pid_i32,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    } != size
    {
        return None;
    }
    // SAFETY: `proc_pidinfo` returned `size`, initializing `info`.
    let info = unsafe { info.assume_init() };
    // SAFETY: `geteuid` takes no arguments and touches no shared memory.
    if info.pbi_uid != unsafe { libc::geteuid() } || info.pbi_status == libc::SZOMB {
        return None;
    }
    let comm_bytes: Vec<u8> = info
        .pbi_comm
        .iter()
        .map(|&c| c as u8)
        .take_while(|&b| b != 0)
        .collect();
    let cmdline = String::from_utf8_lossy(&comm_bytes).into_owned();
    Some(ProcInfo {
        ppid: info.pbi_ppid,
        cmdline,
        start_token: Some(info.pbi_start_tvsec),
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn read_proc_info(_pid: u32) -> Option<ProcInfo> {
    None
}

/// Returns `Some(pid)` when `pid` is the leader of its own dedicated process
/// group distinct from the Gateway, the OpenCode server, and its parent
/// (`opencode-pty daemon`), so signalling `-pid` cleanly stops sub-processes
/// spawned by the shell without touching any daemon.
#[cfg(unix)]
pub fn dedicated_process_group(pid: u32, service_pid: Option<u32>, ppid: u32) -> Option<u32> {
    if pid <= 1 || pid == std::process::id() || service_pid == Some(pid) {
        return None;
    }
    let pid_i32 = i32::try_from(pid).ok()?;
    // SAFETY: `getpgid` takes a scalar pid and has no memory-safety contract.
    let pgid = unsafe { libc::getpgid(pid_i32) };
    if pgid != pid_i32 || pgid <= 1 {
        return None;
    }
    let own_pgid = unsafe { libc::getpgid(0) };
    if pgid == own_pgid {
        return None;
    }
    if let Some(svc_i32) = service_pid.and_then(|s| i32::try_from(s).ok()) {
        if pgid == unsafe { libc::getpgid(svc_i32) } {
            return None;
        }
    }
    if ppid > 1 {
        if let Ok(ppid_i32) = i32::try_from(ppid) {
            if pgid == unsafe { libc::getpgid(ppid_i32) } {
                return None;
            }
        }
    }
    Some(pid)
}

#[cfg(not(unix))]
pub fn dedicated_process_group(_pid: u32, _service_pid: Option<u32>, _ppid: u32) -> Option<u32> {
    None
}

/// Check whether the same process incarnation (`pid` + optional `start_token`)
/// is still alive (non-zombie).
pub fn same_process_alive(pid: u32, expected_start_token: Option<u64>) -> bool {
    let Some(info) = read_proc_info(pid) else {
        return false;
    };
    match (expected_start_token, info.start_token) {
        (Some(expected), Some(actual)) => expected == actual,
        _ => true,
    }
}

#[cfg(not(unix))]
pub fn send_signal(_pid: u32, _signal: Signal) -> bool {
    false
}

#[cfg(unix)]
pub fn send_signal(pid: u32, signal: Signal) -> bool {
    let sig = match signal {
        Signal::Term => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
    };
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: kill(2) takes plain integers and has no memory-safety contract.
    unsafe { libc::kill(pid, sig) == 0 }
}

#[cfg(not(unix))]
pub fn send_group_signal(_pgid: u32, _signal: Signal) -> bool {
    false
}

#[cfg(unix)]
pub fn send_group_signal(pgid: u32, signal: Signal) -> bool {
    if pgid <= 1 {
        return false;
    }
    let sig = match signal {
        Signal::Term => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
    };
    let Ok(pgid) = i32::try_from(pgid) else {
        return false;
    };
    // SAFETY: killpg(2) takes plain integers and has no memory-safety contract.
    unsafe { libc::killpg(pgid, sig) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn running() -> Value {
        json!({"id": "shl_1", "status": "running", "pid": 3000714,
               "command": "mkdir x; bun -e 'Bun.serve({})'"})
    }

    fn info(ppid: u32, cmdline: &str) -> ProcInfo {
        ProcInfo {
            ppid,
            cmdline: cmdline.into(),
            start_token: Some(42),
        }
    }

    #[test]
    fn running_child_of_the_service_is_terminated() {
        let got = should_force_kill(&running(), Some(1234), Some(&info(1234, "bun -e x")));
        assert_eq!(got, Some(Signal::Term));
    }

    #[test]
    fn grandchild_under_opencode_pty_daemon_is_terminated() {
        // `opencode serve --service` (1234) -> `opencode-pty daemon` (5678) -> `sleep 300` (3000714)
        let shell = json!({
            "id": "sh_2",
            "status": "running",
            "pid": 3000714,
            "command": "cd sub && sleep 300"
        });
        let got = should_force_kill_with_ancestry(
            &shell,
            Some(1234),
            Some(&info(5678, "sleep 300")),
            true,
        );
        assert_eq!(got, Some(Signal::Term));
    }

    #[test]
    fn opencode_pty_daemon_and_server_are_never_killed_even_if_pid_collides() {
        let pty = json!({"status": "running", "pid": 5678, "command": "opencode-pty daemon"});
        assert_eq!(
            should_force_kill_with_ancestry(
                &pty,
                Some(1234),
                Some(&info(1234, "/home/dev/.opencode/bin/opencode-pty daemon")),
                true,
            ),
            None
        );
        let srv = json!({"status": "running", "pid": 5679, "command": "opencode serve"});
        assert_eq!(
            should_force_kill_with_ancestry(
                &srv,
                Some(1234),
                Some(&info(1, "/home/dev/.opencode/bin/opencode serve --service")),
                false,
            ),
            None
        );
    }

    #[test]
    fn matching_command_line_or_shell_c_wrapper_is_enough_without_a_service_pid() {
        let got = should_force_kill(
            &running(),
            None,
            Some(&info(77, "mkdir x; bun -e 'Bun.serve({})'")),
        );
        assert_eq!(got, Some(Signal::Term));

        let wrapped = json!({
            "id": "sh_3",
            "status": "running",
            "pid": 3000715,
            "command": "sleep 300"
        });
        assert_eq!(
            should_force_kill(&wrapped, None, Some(&info(77, "/bin/bash -c sleep 300"))),
            Some(Signal::Term)
        );
    }

    #[test]
    fn exited_shell_is_left_alone() {
        let mut shell = running();
        shell["status"] = json!("exited");
        assert_eq!(
            should_force_kill(&shell, Some(1234), Some(&info(1234, "bun"))),
            None
        );
    }

    #[test]
    fn foreign_parent_and_unrelated_command_is_never_killed() {
        let got = should_force_kill(&running(), Some(1234), Some(&info(999, "nginx -g daemon")));
        assert_eq!(got, None);
    }

    #[test]
    fn missing_pid_or_proc_info_is_never_killed() {
        let mut shell = running();
        shell.as_object_mut().unwrap().remove("pid");
        assert_eq!(
            should_force_kill(&shell, Some(1234), Some(&info(1234, "bun"))),
            None
        );
        assert_eq!(should_force_kill(&running(), Some(1234), None), None);
    }

    #[test]
    fn the_service_itself_and_pid_one_are_refused() {
        let svc = json!({"status": "running", "pid": 1234, "command": "x"});
        assert_eq!(
            should_force_kill(&svc, Some(1234), Some(&info(1234, "x"))),
            None
        );
        let init = json!({"status": "running", "pid": 1, "command": "x"});
        assert_eq!(should_force_kill(&init, None, Some(&info(1, "x"))), None);
    }

    #[test]
    fn shell_session_id_extracts_opencode_2_5_metadata_and_legacy_spellings() {
        assert_eq!(
            shell_session_id(&json!({"id": "sh_1", "metadata": {"sessionID": "ses_v25"}})),
            Some("ses_v25")
        );
        assert_eq!(
            shell_session_id(&json!({"id": "sh_2", "toolCall": {"sessionID": "ses_tool"}})),
            Some("ses_tool")
        );
        assert_eq!(
            shell_session_id(&json!({"id": "sh_3", "sessionID": "ses_legacy"})),
            Some("ses_legacy")
        );
        assert_eq!(
            shell_session_id(&json!({"id": "sh_4", "metadata": {"sessionID": "   "}})),
            None
        );
    }
}
