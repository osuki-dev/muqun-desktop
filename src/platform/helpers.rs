//! Gateway-owned helper process groups that must not outlive the gateway.
//!
//! ACP adapters, Pi and the private Codex app-server each run in their own
//! process group, and the gateway's shutdown kills those groups. A gateway that
//! crashes or is SIGKILLed cannot. Under the systemd user unit the unit's
//! cgroup is killed instead; launchd (macOS) and Linux without systemd have no
//! such net, so each group is recorded in `<state>/helper-groups` while it
//! runs, and the next gateway kills what a previous run left behind before it
//! starts anything ([`reap_recorded`]).
//!
//! A record is the group id and the leader's start time, so a recycled pid is
//! never mistaken for a helper: a group is killed only while its leader is the
//! very process that was recorded, or, once the leader is gone, only members
//! started after it that are still in that group.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

const FILE: &str = "helper-groups";

static RECORDS: Mutex<Vec<(i32, u64)>> = Mutex::new(Vec::new());

/// Keeps one helper group recorded until dropped, which the owner does once
/// it has killed and reaped the group.
pub(crate) struct Recorded(Option<(i32, u64)>);

impl Recorded {
    /// Record the group led by `pid` (a child spawned with `process_group(0)`).
    pub(crate) fn new(pid: Option<u32>) -> Self {
        let record = pid
            .and_then(|pid| i32::try_from(pid).ok())
            .and_then(|pid| process(pid).map(|info| (pid, info.start)));
        if let Some(record) = record {
            let mut records = RECORDS.lock().unwrap_or_else(|e| e.into_inner());
            records.push(record);
            persist(&records);
        }
        Self(record)
    }
}

impl Drop for Recorded {
    fn drop(&mut self) {
        if let Some(record) = self.0.take() {
            let mut records = RECORDS.lock().unwrap_or_else(|e| e.into_inner());
            records.retain(|entry| *entry != record);
            persist(&records);
        }
    }
}

fn path() -> Option<PathBuf> {
    crate::state_dir().ok().map(|dir| dir.join(FILE))
}

fn persist(records: &[(i32, u64)]) {
    let Some(path) = path() else { return };
    let text: String = records
        .iter()
        .map(|(pgid, start)| format!("{pgid} {start}\n"))
        .collect();
    let _ = crate::write_secret_file(&path, text.as_bytes());
}

/// Kill the helper groups a previous gateway run recorded and did not reap,
/// then clear the record. Call once at startup, before any helper starts.
pub(crate) fn reap_recorded() {
    let Some(path) = path() else { return };
    let killed = reap_from(&path);
    if killed > 0 {
        tracing::info!("stopped {killed} helper process(es) a previous gateway run left behind");
    }
}

/// [`reap_recorded`] for the record at `path`; returns how many processes it
/// signalled.
pub(crate) fn reap_from(path: &Path) -> usize {
    let Ok(text) = std::fs::read_to_string(path) else {
        return 0;
    };
    let records: Vec<(i32, u64)> = text
        .lines()
        .filter_map(|line| {
            let (pgid, start) = line.split_once(' ')?;
            Some((pgid.parse().ok()?, start.parse().ok()?))
        })
        .filter(|(pgid, _)| *pgid > 1)
        .collect();
    let _ = std::fs::remove_file(path);
    if records.is_empty() {
        return 0;
    }
    let all = processes();
    let mut killed = 0;
    for (pgid, start) in records {
        let members: Vec<&Info> = all.iter().filter(|info| info.pgid == pgid).collect();
        match members.iter().find(|info| info.pid == pgid) {
            Some(leader) if leader.start == start => {
                if signal_group(pgid) {
                    killed += members.len();
                }
            }
            Some(_) => {} // The id was recycled for another group.
            None => {
                for member in members.iter().filter(|info| info.start >= start) {
                    if signal_pid(member.pid) {
                        killed += 1;
                    }
                }
            }
        }
    }
    killed
}

/// SIGKILL every process in the group `pgid`; true when the group was signalled.
#[cfg(unix)]
fn signal_group(pgid: i32) -> bool {
    // SAFETY: signalling a process group; no memory is shared.
    unsafe { libc::killpg(pgid, libc::SIGKILL) == 0 }
}

/// Helper groups are recorded only where `processes` can see them (Linux and
/// macOS); elsewhere nothing is ever signalled.
#[cfg(not(unix))]
fn signal_group(_pgid: i32) -> bool {
    false
}

/// SIGKILL one process; true when it was signalled.
#[cfg(unix)]
fn signal_pid(pid: i32) -> bool {
    // SAFETY: signalling one process; no memory is shared.
    unsafe { libc::kill(pid, libc::SIGKILL) == 0 }
}

#[cfg(not(unix))]
fn signal_pid(_pid: i32) -> bool {
    false
}

#[derive(Debug, Clone, Copy)]
struct Info {
    pid: i32,
    pgid: i32,
    /// Start time in the platform's own unit (clock ticks since boot on
    /// Linux, microseconds since the epoch on macOS); only compared.
    start: u64,
}

#[cfg(target_os = "linux")]
fn process(pid: i32) -> Option<Info> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // `comm` is parenthesised and may contain spaces; fields follow the last ')'.
    let fields: Vec<&str> = stat.get(stat.rfind(')')? + 2..)?.split(' ').collect();
    Some(Info {
        pid,
        pgid: fields.get(2)?.parse().ok()?,
        start: fields.get(19)?.parse().ok()?,
    })
}

#[cfg(target_os = "linux")]
fn processes() -> Vec<Info> {
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<i32>().ok())
        .filter_map(process)
        .collect()
}

#[cfg(target_os = "macos")]
fn process(pid: i32) -> Option<Info> {
    // SAFETY: an all-zero proc_bsdinfo is valid; proc_pidinfo fills it and
    // reports how many bytes it wrote.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    (written == size).then(|| Info {
        pid,
        pgid: info.pbi_pgid as i32,
        start: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
    })
}

#[cfg(target_os = "macos")]
fn processes() -> Vec<Info> {
    let mut pids = vec![0 as libc::pid_t; 8192];
    // SAFETY: the buffer is writable for the advertised byte size.
    let count = unsafe {
        libc::proc_listallpids(
            pids.as_mut_ptr().cast(),
            (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int,
        )
    };
    pids.truncate(usize::try_from(count).unwrap_or(0));
    pids.into_iter()
        .filter(|pid| *pid > 0)
        .filter_map(process)
        .collect()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process(_pid: i32) -> Option<Info> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn processes() -> Vec<Info> {
    Vec::new()
}

fn spawn_command_with_etxtbsy_retry(
    mut command: tokio::process::Command,
) -> std::io::Result<tokio::process::Child> {
    let mut last_err = None;
    for attempt in 0..5 {
        match command.spawn() {
            Ok(child) => return Ok(child),
            // Multi-threaded binaries on Unix can briefly race `fork()` against
            // closing a freshly written executable script fd (`ETXTBSY = 26`).
            #[cfg(unix)]
            Err(err) if err.raw_os_error() == Some(libc::ETXTBSY) && attempt < 4 => {
                std::thread::sleep(std::time::Duration::from_millis(10));
                last_err = Some(err);
            }
            Err(err) => {
                let _ = attempt;
                return Err(err);
            }
        }
    }
    Err(last_err.expect("ETXTBSY retry loop must record last error"))
}

/// Spawns a [`tokio::process::Child`] from a process-lifetime OS thread on Linux.
///
/// Linux `prctl(PR_SET_PDEATHSIG, sig)` (used by CLIs such as Grok Build's
/// `agent-host`, which binds `PR_SET_PDEATHSIG` to `SIGUSR2` and exits 143)
/// fires when the *specific OS thread* (`TID`) that called `fork()`/`clone()`
/// terminates—not when the parent process (`TGID`) exits. Forking from one
/// immortal `"muqun-child-spawner"` thread while entering the caller's Tokio
/// runtime [`tokio::runtime::Handle`] keeps I/O and `SIGCHLD` registration on
/// the caller's runtime without retaining the handle, and ensures
/// `PR_SET_PDEATHSIG` fires if and only if the Gateway/Desktop process exits.
#[cfg(target_os = "linux")]
pub(crate) fn spawn_tokio_child(
    command: tokio::process::Command,
) -> std::io::Result<tokio::process::Child> {
    struct SpawnRequest {
        handle: tokio::runtime::Handle,
        command: tokio::process::Command,
        reply: std::sync::mpsc::SyncSender<std::io::Result<tokio::process::Child>>,
    }

    static SPAWNER: std::sync::OnceLock<Result<std::sync::mpsc::Sender<SpawnRequest>, String>> =
        std::sync::OnceLock::new();

    let handle = tokio::runtime::Handle::try_current().map_err(|err| {
        std::io::Error::other(format!(
            "spawn_tokio_child requires an active Tokio runtime: {err}"
        ))
    })?;
    let tx = SPAWNER
        .get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel::<SpawnRequest>();
            std::thread::Builder::new()
                .name("muqun-child-spawner".into())
                .spawn(move || {
                    while let Ok(req) = rx.recv() {
                        let result = {
                            let _enter = req.handle.enter();
                            spawn_command_with_etxtbsy_retry(req.command)
                        };
                        let _ = req.reply.send(result);
                    }
                })
                .map(|_| tx)
                .map_err(|err| err.to_string())
        })
        .as_ref()
        .map_err(|msg| std::io::Error::other(msg.clone()))?;

    let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
    tx.send(SpawnRequest {
        handle,
        command,
        reply: reply_tx,
    })
    .map_err(|_| std::io::Error::other("muqun-child-spawner thread stopped"))?;
    reply_rx
        .recv()
        .map_err(|_| std::io::Error::other("muqun-child-spawner dropped reply"))?
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn spawn_tokio_child(
    command: tokio::process::Command,
) -> std::io::Result<tokio::process::Child> {
    spawn_command_with_etxtbsy_retry(command)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt as _;

    fn group() -> std::process::Child {
        // A leader and a member that outlives it, like an ACP adapter and the
        // agent CLI it started.
        std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 60 & sleep 60"])
            .process_group(0)
            .spawn()
            .unwrap()
    }

    fn alive(pid: i32) -> bool {
        // SAFETY: signal 0 only checks for existence.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[test]
    fn a_left_behind_helper_group_is_killed_and_a_recycled_id_is_not() {
        let dir = crate::test_state_dir().join(format!("helpers-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let record = dir.join(FILE);

        let mut left = group();
        let mut other = group();
        std::thread::sleep(std::time::Duration::from_millis(200));
        let left_pid = left.id() as i32;
        let other_pid = other.id() as i32;
        let left_start = process(left_pid).unwrap().start;
        let other_start = process(other_pid).unwrap().start;
        let members = |pgid| {
            processes()
                .into_iter()
                .filter(|info| info.pgid == pgid)
                .count()
        };
        let left_members = members(left_pid);
        assert!(left_members >= 2, "{left_members}");
        // `other` stands for a recycled id: recorded with another start time.
        std::fs::write(
            &record,
            format!("{left_pid} {left_start}\n{other_pid} {}\n", other_start + 1),
        )
        .unwrap();

        assert_eq!(reap_from(&record), left_members);
        left.wait().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(members(left_pid), 0, "the whole group is gone");
        assert!(
            alive(other_pid),
            "a group that is not the recorded one is kept"
        );
        assert!(!record.exists());

        // SAFETY: the test's own group.
        unsafe { libc::killpg(other_pid, libc::SIGKILL) };
        other.wait().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawn_tokio_child_protects_pr_set_pdeathsig_children_when_caller_thread_exits() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        let handle = tokio::runtime::Handle::current();
        // Spawn the child from an ephemeral OS thread that exits immediately
        // after spawning—matching a Tokio worker thread retired after
        // `block_in_place` or a `spawn_blocking` thread expiring after keepalive.
        let mut child = std::thread::spawn(move || {
            let _enter = handle.enter();
            let mut cmd = tokio::process::Command::new("python3");
            cmd.args([
                "-u",
                "-c",
                concat!(
                    "import ctypes, os, signal, sys\n",
                    "libc = ctypes.CDLL('libc.so.6')\n",
                    "signal.signal(signal.SIGUSR2, lambda *_: sys.exit(143))\n",
                    "assert libc.prctl(1, int(signal.SIGUSR2), 0, 0, 0) == 0\n",
                    "if os.getppid() == 1:\n",
                    "    sys.exit(143)\n",
                    "sys.stdout.write('armed\\n')\n",
                    "sys.stdout.flush()\n",
                    "for line in sys.stdin:\n",
                    "    sys.stdout.write('echo:' + line)\n",
                    "    sys.stdout.flush()\n",
                ),
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
            spawn_tokio_child(cmd).expect("spawn child via immortal spawner thread")
        })
        .join()
        .expect("join ephemeral caller thread");

        let mut stdin = child.stdin.take().expect("child stdin");
        let mut stdout = BufReader::new(child.stdout.take().expect("child stdout"));
        let mut line = String::new();
        stdout.read_line(&mut line).await.expect("read armed line");
        assert_eq!(line.trim(), "armed");

        // The caller thread has already exited (`join()` completed above). Give
        // the kernel ample time and verify `PR_SET_PDEATHSIG` did NOT fire.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        stdin.write_all(b"ping\n").await.expect("write ping");
        stdin.flush().await.expect("flush ping");
        line.clear();
        stdout.read_line(&mut line).await.expect("read echo");
        assert_eq!(line.trim(), "echo:ping");

        // Closing stdin cleanly finishes the child with exit code 0 (not 143).
        drop(stdin);
        let status = child.wait().await.expect("wait child");
        assert_eq!(status.code(), Some(0));
    }
}
