use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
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

pub fn socket_path() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        let p = PathBuf::from(dir);
        if p.is_dir() {
            return p.join("ironbar-music.sock");
        }
    }
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/tmp/ironbar-music-{uid}.sock"))
}

pub fn spawn_lock_path() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        let p = PathBuf::from(dir);
        if p.is_dir() {
            return p.join("ironbar-music-spawn.lock");
        }
    }
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/tmp/ironbar-music-spawn-{uid}.lock"))
}

fn sanitize_line(s: &str) -> String {
    s.replace(['\r', '\n'], " ")
}

struct Subscriber {
    mode: WatchMode,
    stream: UnixStream,
}

struct SharedOutputs {
    bar_icon: String,
    play_icon: String,
    tooltip: String,
    subscribers: Vec<Subscriber>,
}

impl SharedOutputs {
    fn value_for(&self, mode: WatchMode) -> &str {
        match mode {
            WatchMode::BarIcon => &self.bar_icon,
            WatchMode::PlayIcon => &self.play_icon,
            WatchMode::Tooltip => &self.tooltip,
        }
    }
}

pub struct IpcServer {
    sock_path: PathBuf,
    running: Arc<AtomicBool>,
    shared: Arc<Mutex<SharedOutputs>>,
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

        let running = Arc::new(AtomicBool::new(true));
        let shared = Arc::new(Mutex::new(SharedOutputs {
            bar_icon: "<span color='#6c7086'>󰎈</span>".to_string(),
            play_icon: "󰐊".to_string(),
            tooltip: "No active media player".to_string(),
            subscribers: Vec::new(),
        }));

        let run_flag = running.clone();
        let shared_c = shared.clone();
        std::thread::Builder::new()
            .name("music-ipc".to_string())
            .spawn(move || {
                while run_flag.load(Ordering::Relaxed) {
                    let mut pfd = libc::pollfd {
                        fd: listener.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let rc = unsafe { libc::poll(&mut pfd, 1, 250) };
                    if !run_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    if rc <= 0 {
                        continue;
                    }
                    loop {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                handle_client(stream, &shared_c, &cmd_tx);
                            }
                            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                            Err(_) => break,
                        }
                    }
                }
            })
            .map_err(|e| format!("failed to spawn IPC thread: {e}"))?;

        Ok(Self {
            sock_path,
            running,
            shared,
        })
    }

    pub fn update_bar_outputs(&self, bar_icon: &str, play_icon: &str, tooltip: &str) {
        let bar_s = sanitize_line(bar_icon);
        let play_s = sanitize_line(play_icon);
        let tip_s = sanitize_line(tooltip);

        let Ok(mut guard) = self.shared.lock() else {
            return;
        };

        let bar_changed = guard.bar_icon != bar_s;
        let play_changed = guard.play_icon != play_s;
        let tip_changed = guard.tooltip != tip_s;

        if !bar_changed && !play_changed && !tip_changed {
            return;
        }

        if bar_changed {
            guard.bar_icon = bar_s;
        }
        if play_changed {
            guard.play_icon = play_s;
        }
        if tip_changed {
            guard.tooltip = tip_s;
        }

        let bar_out = format!("{}\n", guard.bar_icon);
        let play_out = format!("{}\n", guard.play_icon);
        let tip_out = format!("{}\n", guard.tooltip);

        let mut subs = std::mem::take(&mut guard.subscribers);
        subs.retain_mut(|sub| {
            let (changed, payload) = match sub.mode {
                WatchMode::BarIcon => (bar_changed, bar_out.as_bytes()),
                WatchMode::PlayIcon => (play_changed, play_out.as_bytes()),
                WatchMode::Tooltip => (tip_changed, tip_out.as_bytes()),
            };
            if !changed {
                return true;
            }
            sub.stream.write_all(payload).is_ok() && sub.stream.flush().is_ok()
        });
        guard.subscribers = subs;
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
        let _ = UnixStream::connect(&self.sock_path);
        let _ = fs::remove_file(&self.sock_path);
        if let Ok(mut guard) = self.shared.lock() {
            guard.subscribers.clear();
        }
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
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));

    let mut line = String::new();
    {
        let mut reader = BufReader::new(&stream);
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
        let _ = stream.set_read_timeout(None);
        if let Ok(mut guard) = shared.lock() {
            let initial = format!("{}\n", guard.value_for(mode));
            if stream.write_all(initial.as_bytes()).is_ok() && stream.flush().is_ok() {
                guard.subscribers.push(Subscriber { mode, stream });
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
    let lock_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| format!("lock open: {e}"))?;

    unsafe {
        libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX);
    }

    let res = if ping(Duration::from_millis(200)) {
        Ok(())
    } else {
        let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        let mut cmd = Command::new(exe);
        cmd.arg("--daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        cmd.spawn().map_err(|e| format!("spawn daemon: {e}"))?;

        let deadline = Instant::now() + Duration::from_millis(2500);
        while Instant::now() < deadline {
            if ping(Duration::from_millis(120)) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(35));
        }
        Err("timed out waiting for music-widget daemon".to_string())
    };

    drop(lock_file);
    res
}

static WATCH_STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_watch_signal(_sig: libc::c_int) {
    WATCH_STOP.store(true, Ordering::SeqCst);
}

fn set_pdeathsig() {
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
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
        let ppid = stat_txt[rparen + 2..]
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

/// Thin socket subscriber for Ironbar `watch` scripts: zero GTK, zero D-Bus.
pub fn run_socket_watch(mode_str: &str) -> i32 {
    set_pdeathsig();
    reap_stale_watchers(mode_str);

    WATCH_STOP.store(false, Ordering::SeqCst);
    unsafe {
        libc::signal(libc::SIGTERM, handle_watch_signal as *const () as usize);
        libc::signal(libc::SIGINT, handle_watch_signal as *const () as usize);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }

    let mode = WatchMode::parse(mode_str);
    let mut last_line: Option<String> = None;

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
        let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));

        let req = format!("WATCH {}\n", mode.as_str());
        if stream.write_all(req.as_bytes()).is_err() || stream.flush().is_err() {
            std::thread::sleep(Duration::from_millis(150));
            continue;
        }

        let mut reader = BufReader::new(stream);
        loop {
            if WATCH_STOP.load(Ordering::Relaxed) || stdout_broken() {
                return 0;
            }
            let mut line = String::new();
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
                Err(e)
                    if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut =>
                {
                    continue;
                }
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
        let _ = fs::remove_file(&sock);
    }
}
