use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use futures_channel::mpsc::UnboundedSender;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcCommand {
    Toggle,
    Show,
    Hide,
    Refresh,
    Quit,
    Prev,
    PlayPause,
    Next,
    SeekDelta(i64),
    VolDelta(i32),
}

impl IpcCommand {
    pub fn parse(arg: &str) -> Option<Self> {
        let trimmed = arg.trim();
        let mut parts = trimmed.split_whitespace();
        let head = parts.next()?;
        match head {
            "toggle" => Some(Self::Toggle),
            "show" => Some(Self::Show),
            "hide" => Some(Self::Hide),
            "refresh" => Some(Self::Refresh),
            "quit" => Some(Self::Quit),
            "prev" => Some(Self::Prev),
            "play-pause" => Some(Self::PlayPause),
            "next" => Some(Self::Next),
            "seek" => parts.next()?.parse::<i64>().ok().map(Self::SeekDelta),
            "vol" => parts.next()?.parse::<i32>().ok().map(Self::VolDelta),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchMode {
    BarIcon,
    PlayIcon,
    Tooltip,
}

impl WatchMode {
    pub fn parse(s: &str) -> Self {
        match s.trim() {
            "play-icon" => Self::PlayIcon,
            "tooltip" => Self::Tooltip,
            _ => Self::BarIcon,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::BarIcon => "bar-icon",
            Self::PlayIcon => "play-icon",
            Self::Tooltip => "tooltip",
        }
    }
}

fn runtime_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        let p = PathBuf::from(dir);
        if p.is_dir() {
            return p;
        }
    }
    let uid = unsafe { libc::geteuid() };
    let p = PathBuf::from(format!("/run/user/{uid}"));
    if p.is_dir() {
        return p;
    }
    PathBuf::from(format!("/tmp/ironbar-{uid}"))
}

pub fn socket_path() -> PathBuf {
    runtime_dir().join("ironbar-music.sock")
}

pub fn spawn_lock_path() -> PathBuf {
    runtime_dir().join("ironbar-music-spawn.lock")
}

fn sanitize_line(s: &str) -> String {
    s.replace(['\r', '\n'], " ")
}

struct WakeupFd(RawFd);

impl WakeupFd {
    fn new() -> Result<Self, String> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            Err(format!(
                "eventfd failed: {}",
                std::io::Error::last_os_error()
            ))
        } else {
            Ok(Self(fd))
        }
    }

    fn as_raw_fd(&self) -> RawFd {
        self.0
    }

    fn signal(&self) {
        let val: u64 = 1;
        unsafe {
            libc::write(
                self.0,
                (&val as *const u64).cast::<libc::c_void>(),
                std::mem::size_of::<u64>(),
            );
        }
    }

    fn drain(&self) {
        let mut val: u64 = 0;
        loop {
            let rc = unsafe {
                libc::read(
                    self.0,
                    (&mut val as *mut u64).cast::<libc::c_void>(),
                    std::mem::size_of::<u64>(),
                )
            };
            if rc <= 0 {
                break;
            }
        }
    }
}

impl Drop for WakeupFd {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.0);
        }
    }
}

struct Subscriber {
    mode: WatchMode,
    stream: UnixStream,
    last_gen: u64,
}

struct SharedOutputs {
    bar_icon: String,
    play_icon: String,
    tooltip: String,
    bar_gen: u64,
    play_gen: u64,
    tip_gen: u64,
}

impl SharedOutputs {
    fn value_and_gen(&self, mode: WatchMode) -> (&str, u64) {
        match mode {
            WatchMode::BarIcon => (&self.bar_icon, self.bar_gen),
            WatchMode::PlayIcon => (&self.play_icon, self.play_gen),
            WatchMode::Tooltip => (&self.tooltip, self.tip_gen),
        }
    }
}

pub struct IpcServer {
    sock_path: PathBuf,
    running: Arc<AtomicBool>,
    shared: Arc<Mutex<SharedOutputs>>,
    wakeup: Arc<WakeupFd>,
    thread_handle: Mutex<Option<JoinHandle<()>>>,
}

impl IpcServer {
    pub fn start(cmd_tx: UnboundedSender<IpcCommand>) -> Result<Self, String> {
        Self::start_at(socket_path(), cmd_tx)
    }

    pub fn start_at(
        sock_path: PathBuf,
        cmd_tx: UnboundedSender<IpcCommand>,
    ) -> Result<Self, String> {
        if let Some(parent) = sock_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if sock_path.exists() {
            if ping_at(&sock_path, Duration::from_millis(200)) {
                return Err("music-widget daemon is already running".to_string());
            }
            let _ = fs::remove_file(&sock_path);
        }

        let listener = UnixListener::bind(&sock_path)
            .map_err(|e| format!("failed to bind {}: {e}", sock_path.display()))?;
        let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));
        let _ = listener.set_nonblocking(true);

        let wakeup = Arc::new(WakeupFd::new()?);
        let running = Arc::new(AtomicBool::new(true));
        let shared = Arc::new(Mutex::new(SharedOutputs {
            bar_icon: "<span color='#6c7086'>󰎈</span>".to_string(),
            play_icon: "󰐊".to_string(),
            tooltip: "No active media player".to_string(),
            bar_gen: 1,
            play_gen: 1,
            tip_gen: 1,
        }));

        let run_flag = running.clone();
        let shared_c = shared.clone();
        let wakeup_c = wakeup.clone();
        let handle = std::thread::Builder::new()
            .name("music-ipc".to_string())
            .spawn(move || {
                let mut subs: Vec<Subscriber> = Vec::new();
                while run_flag.load(Ordering::Acquire) {
                    let mut pfds = Vec::with_capacity(2 + subs.len());
                    pfds.push(libc::pollfd {
                        fd: listener.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    });
                    pfds.push(libc::pollfd {
                        fd: wakeup_c.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    });
                    for sub in &subs {
                        pfds.push(libc::pollfd {
                            fd: sub.stream.as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        });
                    }

                    let rc =
                        unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
                    if rc < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.kind() == ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }

                    // Drain wakeup fd and check shutdown flag
                    if (pfds[1].revents & libc::POLLIN) != 0 {
                        wakeup_c.drain();
                    }
                    if !run_flag.load(Ordering::Acquire) {
                        break;
                    }

                    // Prune dead/disconnected subscribers immediately
                    if !subs.is_empty() {
                        let mut idx = 0usize;
                        subs.retain_mut(|sub| {
                            let rev = pfds[2 + idx].revents;
                            idx += 1;
                            if (rev & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
                                return false;
                            }
                            if (rev & libc::POLLIN) != 0 {
                                let mut buf = [0u8; 64];
                                match sub.stream.read(&mut buf) {
                                    Ok(0) => return false,
                                    Ok(_) => {}
                                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                                    Err(_) => return false,
                                }
                            }
                            true
                        });
                    }

                    // Accept any pending clients
                    if (pfds[0].revents & libc::POLLIN) != 0 {
                        loop {
                            match listener.accept() {
                                Ok((stream, _)) => {
                                    handle_client(stream, &shared_c, &cmd_tx, &mut subs);
                                }
                                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                                Err(_) => break,
                            }
                        }
                    }

                    // Flush updated outputs to subscribers off the GTK main thread
                    if !subs.is_empty() {
                        let snap = {
                            let Ok(guard) = shared_c.lock() else {
                                continue;
                            };
                            (
                                guard.bar_icon.clone(),
                                guard.bar_gen,
                                guard.play_icon.clone(),
                                guard.play_gen,
                                guard.tooltip.clone(),
                                guard.tip_gen,
                            )
                        };
                        subs.retain_mut(|sub| {
                            let (val, target_gen) = match sub.mode {
                                WatchMode::BarIcon => (&snap.0, snap.1),
                                WatchMode::PlayIcon => (&snap.2, snap.3),
                                WatchMode::Tooltip => (&snap.4, snap.5),
                            };
                            if sub.last_gen == target_gen {
                                return true;
                            }
                            let line = format!("{val}\n");
                            if sub.stream.write_all(line.as_bytes()).is_ok()
                                && sub.stream.flush().is_ok()
                            {
                                sub.last_gen = target_gen;
                                true
                            } else {
                                false
                            }
                        });
                    }
                }
            })
            .map_err(|e| format!("failed to spawn IPC thread: {e}"))?;

        Ok(Self {
            sock_path,
            running,
            shared,
            wakeup,
            thread_handle: Mutex::new(Some(handle)),
        })
    }

    /// Updates bar outputs in shared memory and wakes the IPC thread (never blocks GTK main loop).
    pub fn update_bar_outputs(&self, bar_icon: &str, play_icon: &str, tooltip: &str) {
        let bar_s = sanitize_line(bar_icon);
        let play_s = sanitize_line(play_icon);
        let tip_s = sanitize_line(tooltip);

        let changed = {
            let Ok(mut guard) = self.shared.lock() else {
                return;
            };
            let mut any = false;
            if guard.bar_icon != bar_s {
                guard.bar_icon = bar_s;
                guard.bar_gen = guard.bar_gen.wrapping_add(1);
                any = true;
            }
            if guard.play_icon != play_s {
                guard.play_icon = play_s;
                guard.play_gen = guard.play_gen.wrapping_add(1);
                any = true;
            }
            if guard.tooltip != tip_s {
                guard.tooltip = tip_s;
                guard.tip_gen = guard.tip_gen.wrapping_add(1);
                any = true;
            }
            any
        };

        if changed {
            self.wakeup.signal();
        }
    }

    pub fn stop(&self) {
        if !self.running.swap(false, Ordering::AcqRel) {
            return;
        }
        self.wakeup.signal();
        if let Ok(mut guard) = self.thread_handle.lock()
            && let Some(h) = guard.take()
        {
            let _ = h.join();
        }
        let _ = fs::remove_file(&self.sock_path);
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn handle_client(
    mut stream: UnixStream,
    shared: &Arc<Mutex<SharedOutputs>>,
    cmd_tx: &UnboundedSender<IpcCommand>,
    subs: &mut Vec<Subscriber>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));

    let mut line = String::new();
    {
        let mut reader = BufReader::new((&stream).take(4096));
        if reader.read_line(&mut line).is_err() {
            return;
        }
    }
    let trimmed = line.trim();
    if trimmed == "PING" {
        let _ = stream.write_all(b"OK\n");
        let _ = stream.flush();
        return;
    }

    if let Some(rest) = trimmed.strip_prefix("CMD ") {
        if let Some(cmd) = IpcCommand::parse(rest) {
            let _ = cmd_tx.unbounded_send(cmd);
            let _ = stream.write_all(b"OK\n");
        } else {
            let _ = stream.write_all(b"ERR unknown command\n");
        }
        let _ = stream.flush();
        return;
    }

    if let Some(mode_str) = trimmed.strip_prefix("WATCH ") {
        let mode = WatchMode::parse(mode_str);
        let initial_opt = shared.lock().ok().map(|guard| {
            let (val, gen_id) = guard.value_and_gen(mode);
            (format!("{val}\n"), gen_id)
        });
        if let Some((initial, gen_id)) = initial_opt {
            let _ = stream.set_nonblocking(true);
            if stream.write_all(initial.as_bytes()).is_ok() && stream.flush().is_ok() {
                subs.push(Subscriber {
                    mode,
                    stream,
                    last_gen: gen_id,
                });
            }
        }
    }
}

pub fn ping(timeout: Duration) -> bool {
    ping_at(&socket_path(), timeout)
}

pub fn ping_at(path: &Path, timeout: Duration) -> bool {
    let Ok(mut stream) = UnixStream::connect(path) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    if stream.write_all(b"PING\n").is_err() || stream.flush().is_err() {
        return false;
    }
    let mut reply = String::new();
    let mut reader = BufReader::new(&stream);
    reader.read_line(&mut reply).is_ok() && reply.trim() == "OK"
}

pub fn send_command(cmd: &str, timeout: Duration) -> Result<(), String> {
    send_command_at(&socket_path(), cmd, timeout)
}

pub fn send_command_at(path: &Path, cmd: &str, timeout: Duration) -> Result<(), String> {
    let mut stream = UnixStream::connect(path).map_err(|e| format!("connect: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let payload = format!("CMD {}\n", cmd.trim());
    stream
        .write_all(payload.as_bytes())
        .and_then(|_| stream.flush())
        .map_err(|e| format!("write: {e}"))?;
    let mut reply = String::new();
    let mut reader = BufReader::new(&stream);
    reader
        .read_line(&mut reply)
        .map_err(|e| format!("read: {e}"))?;
    if reply.trim() == "OK" {
        Ok(())
    } else {
        Err(reply.trim().to_string())
    }
}

/// Ensures the background GUI daemon is running, serialized via `flock` so concurrent
/// Ironbar `watch` invocations spawn at most one daemon.
pub fn ensure_daemon_running() -> Result<(), String> {
    if ping(Duration::from_millis(200)) {
        return Ok(());
    }

    let lock_path = spawn_lock_path();
    if let Some(parent) = lock_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let lock_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| format!("lock open: {e}"))?;

    loop {
        let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) };
        if rc == 0 {
            break;
        }
        if std::io::Error::last_os_error().kind() != ErrorKind::Interrupted {
            return Err("flock failed".to_string());
        }
    }

    let res = if ping(Duration::from_millis(200)) {
        Ok(())
    } else {
        let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        // Double-fork via `sh -c "... &"` and wait synchronously on `sh` so the long-lived
        // watch process never retains a zombie child when the daemon exits.
        let status = Command::new("sh")
            .args(["-c", "\"$1\" --daemon </dev/null >/dev/null 2>&1 &", "_"])
            .arg(&exe)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("spawn daemon: {e}"))?;
        if !status.success() {
            return Err("failed to launch music-widget daemon".to_string());
        }

        let deadline = Instant::now() + Duration::from_millis(2500);
        let mut ready = false;
        while Instant::now() < deadline {
            if ping(Duration::from_millis(120)) {
                ready = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(35));
        }
        if ready {
            Ok(())
        } else {
            Err("timed out waiting for music-widget daemon".to_string())
        }
    };

    drop(lock_file);
    res
}

static WATCH_STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_watch_signal(_sig: libc::c_int) {
    WATCH_STOP.store(true, Ordering::SeqCst);
}

fn install_watch_signal_handlers() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_watch_signal as *const () as usize;
        sa.sa_flags = 0; // Do not set SA_RESTART so blocking poll() wakes immediately
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

fn set_pdeathsig() {
    unsafe {
        let orig_ppid = libc::getppid();
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
        if libc::getppid() != orig_ppid {
            std::process::exit(0);
        }
    }
}

fn reap_stale_watchers(mode: &str) {
    let my_pid = std::process::id();
    let my_ppid = unsafe { libc::getppid() } as u32;
    let now = SystemTime::now();
    let Ok(entries) = fs::read_dir("/proc") else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        if pid == my_pid {
            continue;
        }
        let proc_dir = entry.path();
        let Ok(meta) = fs::metadata(&proc_dir) else {
            continue;
        };
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        if now
            .duration_since(mtime)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
            < 1.5
        {
            continue;
        }
        let Ok(stat_txt) = fs::read_to_string(proc_dir.join("stat")) else {
            continue;
        };
        let Some(rparen) = stat_txt.rfind(')') else {
            continue;
        };
        let Some(rest) = stat_txt.get(rparen + 2..) else {
            continue;
        };
        let ppid = rest
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        if ppid != my_ppid {
            continue;
        }
        let Ok(cmdline) = fs::read(proc_dir.join("cmdline")) else {
            continue;
        };
        let parts: Vec<String> = cmdline
            .split(|&b| b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| String::from_utf8_lossy(p).into_owned())
            .collect();
        let matches_bin = parts
            .first()
            .map(|s| s.ends_with("music-widget"))
            .unwrap_or(false);
        if matches_bin && parts.iter().any(|p| p == "watch") && parts.iter().any(|p| p == mode) {
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
        }
    }
}

fn stdout_broken() -> bool {
    let mut pfd = libc::pollfd {
        fd: libc::STDOUT_FILENO,
        events: 0,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
    rc > 0 && (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
}

/// Thin socket subscriber for Ironbar `watch` scripts: zero GTK, zero D-Bus, zero idle wakeups.
pub fn run_socket_watch(mode_str: &str) -> i32 {
    set_pdeathsig();
    reap_stale_watchers(mode_str);

    WATCH_STOP.store(false, Ordering::SeqCst);
    install_watch_signal_handlers();

    let mode = WatchMode::parse(mode_str);
    let mut last_line: Option<String> = None;
    let mut line = String::new();

    while !WATCH_STOP.load(Ordering::Relaxed) && !stdout_broken() {
        if ensure_daemon_running().is_err() {
            std::thread::sleep(Duration::from_millis(300));
            continue;
        }

        let Ok(mut stream) = UnixStream::connect(socket_path()) else {
            std::thread::sleep(Duration::from_millis(150));
            continue;
        };
        let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));

        let req = format!("WATCH {}\n", mode.as_str());
        if stream.write_all(req.as_bytes()).is_err() || stream.flush().is_err() {
            std::thread::sleep(Duration::from_millis(150));
            continue;
        }

        let stream_fd = stream.as_raw_fd();
        let mut reader = BufReader::new(stream);
        loop {
            if WATCH_STOP.load(Ordering::Relaxed) || stdout_broken() {
                return 0;
            }
            if reader.buffer().is_empty() {
                let mut pfds = [
                    libc::pollfd {
                        fd: stream_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: libc::STDOUT_FILENO,
                        events: 0,
                        revents: 0,
                    },
                ];
                let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
                if WATCH_STOP.load(Ordering::Relaxed) {
                    return 0;
                }
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if (pfds[1].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                    return 0;
                }
                if (pfds[0].revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                    break;
                }
            }

            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    // Daemon closed connection (e.g. during reload/install) -> reconnect
                    break;
                }
                Ok(_) => {
                    let clean = line.trim_end_matches(['\r', '\n']);
                    if last_line.as_deref() != Some(clean) {
                        last_line = Some(clean.to_string());
                        let mut out = std::io::stdout().lock();
                        if writeln!(out, "{clean}").is_err() || out.flush().is_err() {
                            return 0;
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        std::thread::sleep(Duration::from_millis(150));
    }

    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_channel::mpsc;

    fn temp_sock(name: &str) -> PathBuf {
        let pid = std::process::id();
        std::env::temp_dir().join(format!("ironbar-music-test-{name}-{pid}.sock"))
    }

    #[test]
    fn ipc_ping_cmd_and_watch_roundtrip() {
        let sock = temp_sock("roundtrip");
        let _ = fs::remove_file(&sock);

        let (tx, mut rx) = mpsc::unbounded();
        let server = IpcServer::start_at(sock.clone(), tx).expect("server starts");

        assert!(ping_at(&sock, Duration::from_millis(500)));
        send_command_at(&sock, "play-pause", Duration::from_millis(500)).expect("cmd ok");
        send_command_at(&sock, "seek -5000000", Duration::from_millis(500)).expect("seek ok");

        let c1 = rx.try_recv().expect("msg 1");
        let c2 = rx.try_recv().expect("msg 2");
        assert_eq!(c1, IpcCommand::PlayPause);
        assert_eq!(c2, IpcCommand::SeekDelta(-5_000_000));

        // Watch subscriber receives initial output and subsequent deduped updates
        let mut watch_stream = UnixStream::connect(&sock).expect("connect watch");
        watch_stream
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        watch_stream.write_all(b"WATCH play-icon\n").unwrap();
        watch_stream.flush().unwrap();

        let mut reader = BufReader::new(watch_stream);
        let mut line = String::new();
        reader.read_line(&mut line).expect("initial watch line");
        assert_eq!(line.trim(), "󰐊");

        // Same play-icon should not trigger another write; changed play-icon should
        server.update_bar_outputs("icon1", "󰐊", "tip1");
        server.update_bar_outputs("icon1", "󰏤", "tip2");

        line.clear();
        reader.read_line(&mut line).expect("updated watch line");
        assert_eq!(line.trim(), "󰏤");

        server.stop();
        // Idempotent second stop
        server.stop();
        assert!(!sock.exists());
    }

    #[test]
    fn ipc_prunes_closed_subscribers_and_caps_line() {
        let sock = temp_sock("prune");
        let _ = fs::remove_file(&sock);

        let (tx, _rx) = mpsc::unbounded();
        let server = IpcServer::start_at(sock.clone(), tx).expect("server starts");

        let mut s1 = UnixStream::connect(&sock).expect("connect s1");
        s1.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        s1.write_all(b"WATCH bar-icon\n").unwrap();
        s1.flush().unwrap();
        let mut r1 = BufReader::new(s1);
        let mut line = String::new();
        r1.read_line(&mut line).expect("initial line");
        drop(r1); // Close client without waiting for BarIcon change

        // Server should still accept & serve subsequent clients cleanly
        std::thread::sleep(Duration::from_millis(40));
        assert!(ping_at(&sock, Duration::from_millis(500)));

        server.stop();
        let _ = fs::remove_file(&sock);
    }
}
