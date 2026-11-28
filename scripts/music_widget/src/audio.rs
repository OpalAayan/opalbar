use std::cell::RefCell;
use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use gtk4::glib;
use gtk4::prelude::*;

use crate::mpris::PlayerState;

const DRAG_SUPPRESS_MS: u64 = 420;
const APPLY_PACE_MS: u64 = 35;

#[derive(Debug, Clone)]
pub struct SinkInput {
    pub index: u32,
    pub volume_pct: i32,
    pub muted: bool,
    pub app_name: String,
    pub binary: String,
    pub pid: Option<u32>,
    pub media_name: String,
}

impl SinkInput {
    pub fn display_label(&self) -> String {
        let app = self.app_name.trim();
        let media = self.media_name.trim();
        if !media.is_empty()
            && !media.eq_ignore_ascii_case("playback")
            && !media.eq_ignore_ascii_case("audio stream")
            && !media.eq_ignore_ascii_case(app)
        {
            if app.is_empty() {
                media.to_string()
            } else {
                format!("{app} • {media}")
            }
        } else if !app.is_empty() {
            app.to_string()
        } else if !self.binary.is_empty() {
            self.binary.clone()
        } else {
            format!("Stream #{}", self.index)
        }
    }
}

pub fn list_sink_inputs_blocking() -> Vec<SinkInput> {
    let output = match Command::new("pactl")
        .args(["list", "sink-inputs"])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        Ok(o) if o.status.success() => o,
        _ => return Vec::new(),
    };

    let text = String::from_utf8_lossy(&output.stdout);
    let mut result = Vec::new();
    let mut cur: Option<SinkInput> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix("Sink Input #") {
            if let Some(prev) = cur.take() {
                result.push(prev);
            }
            if let Ok(idx) = rest.trim().parse::<u32>() {
                cur = Some(SinkInput {
                    index: idx,
                    volume_pct: 100,
                    muted: false,
                    app_name: String::new(),
                    binary: String::new(),
                    pid: None,
                    media_name: String::new(),
                });
            }
            continue;
        }
        let Some(item) = cur.as_mut() else {
            continue;
        };

        if let Some(val) = line.strip_prefix("Mute:") {
            item.muted = val.trim().eq_ignore_ascii_case("yes");
        } else if let Some(val) = line.strip_prefix("Volume:") {
            let mut sum = 0i32;
            let mut count = 0i32;
            for tok in val.split_whitespace() {
                if let Some(num_str) = tok.strip_suffix('%') {
                    if let Ok(pct) = num_str.parse::<i32>() {
                        sum += pct;
                        count += 1;
                    }
                }
            }
            if count > 0 {
                item.volume_pct = (sum / count).clamp(0, 150);
            }
        } else if let Some(val) = line.strip_prefix("application.name = ") {
            item.app_name = unquote_pa(val);
        } else if let Some(val) = line.strip_prefix("application.process.binary = ") {
            item.binary = unquote_pa(val);
        } else if let Some(val) = line.strip_prefix("application.process.id = ") {
            item.pid = unquote_pa(val).parse::<u32>().ok();
        } else if let Some(val) = line.strip_prefix("media.name = ") {
            item.media_name = unquote_pa(val);
        }
    }

    if let Some(last) = cur {
        result.push(last);
    }
    result
}

fn unquote_pa(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        trimmed.to_string()
    }
}

fn parent_pid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = stat.rfind(')')?;
    stat[rparen + 2..]
        .split_whitespace()
        .nth(1)?
        .parse::<u32>()
        .ok()
}

fn is_pid_ancestor(mut child_pid: u32, ancestor_pid: u32) -> bool {
    if child_pid == ancestor_pid {
        return true;
    }
    for _ in 0..6 {
        let Some(ppid) = parent_pid(child_pid) else {
            return false;
        };
        if ppid <= 1 {
            return false;
        }
        if ppid == ancestor_pid {
            return true;
        }
        child_pid = ppid;
    }
    false
}

fn bus_slug(bus_name: &str) -> String {
    bus_name
        .strip_prefix("org.mpris.MediaPlayer2.")
        .unwrap_or(bus_name)
        .split('.')
        .next()
        .unwrap_or("")
        .to_lowercase()
}

fn stream_matches_player_by_name(player: &PlayerState, s: &SinkInput) -> bool {
    let slug = bus_slug(&player.bus_name);
    let id_low = player.identity.to_lowercase();
    let bin_low = s.binary.to_lowercase();
    let app_low = s.app_name.to_lowercase();

    if !slug.is_empty() && slug.len() >= 3 {
        if bin_low.contains(&slug) || app_low.contains(&slug) {
            return true;
        }
        if slug.contains("chrom") && (bin_low.contains("chrom") || app_low.contains("chrom")) {
            return true;
        }
    }
    if !app_low.is_empty() && app_low.len() >= 3 && id_low.contains(&app_low) {
        return true;
    }
    if !bin_low.is_empty() && bin_low.len() >= 3 && id_low.contains(&bin_low) {
        return true;
    }
    false
}

/// Maps each MPRIS player bus_name to its matching PipeWire `SinkInput`s and returns
/// any unmatched `SinkInput`s so non-MPRIS audio apps can also be mixed.
pub fn match_streams(
    players: &[PlayerState],
    streams: &[SinkInput],
) -> (std::collections::HashMap<String, Vec<SinkInput>>, Vec<SinkInput>) {
    let mut matched_by_bus: std::collections::HashMap<String, Vec<SinkInput>> =
        std::collections::HashMap::new();
    let mut claimed: HashSet<u32> = HashSet::new();

    // Pass 1: exact PID or ancestor PID match (highest accuracy)
    for p in players {
        let Some(p_pid) = p.pid else {
            continue;
        };
        for s in streams {
            if claimed.contains(&s.index) {
                continue;
            }
            if let Some(s_pid) = s.pid {
                if is_pid_ancestor(s_pid, p_pid) {
                    matched_by_bus
                        .entry(p.bus_name.clone())
                        .or_default()
                        .push(s.clone());
                    claimed.insert(s.index);
                }
            }
        }
    }

    // Pass 2: normalized binary/app-name match for players whose audio runs in a detached daemon/sandbox
    for p in players {
        if matched_by_bus.contains_key(&p.bus_name) {
            continue;
        }
        for s in streams {
            if claimed.contains(&s.index) {
                continue;
            }
            if stream_matches_player_by_name(p, s) {
                matched_by_bus
                    .entry(p.bus_name.clone())
                    .or_default()
                    .push(s.clone());
                claimed.insert(s.index);
            }
        }
    }

    let unmatched = streams
        .iter()
        .filter(|s| !claimed.contains(&s.index))
        .cloned()
        .collect();

    (matched_by_bus, unmatched)
}

fn vol_glyph(pct: i32, muted: bool) -> &'static str {
    if muted || pct == 0 {
        "󰖁"
    } else if pct >= 60 {
        ""
    } else if pct >= 25 {
        ""
    } else {
        ""
    }
}

struct VolWorkerState {
    running: bool,
    target: Option<(Vec<u32>, i32, bool)>,
}

struct VolUiState {
    updating_ui: bool,
    stream_ids: Vec<u32>,
    muted: bool,
    suppress_until: Option<Instant>,
    reconcile_timer: Option<glib::SourceId>,
    pending_sys: Option<(i32, bool)>,
}

/// Compact, coalesced per-app PipeWire volume row (Mute button + M3 slider + `%` readout).
#[derive(Clone)]
pub struct VolumeRow {
    pub container: gtk4::Box,
    mute_btn: gtk4::Button,
    scale: gtk4::Scale,
    pct_lbl: gtk4::Label,
    ui_state: Rc<RefCell<VolUiState>>,
    worker_state: Arc<(Mutex<VolWorkerState>, Condvar)>,
}

impl VolumeRow {
    pub fn new() -> Self {
        let container = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        container.set_valign(gtk4::Align::Center);
        container.add_css_class("music-vol-row");

        let mute_btn = gtk4::Button::with_label("");
        mute_btn.add_css_class("music-vol-btn");
        mute_btn.set_valign(gtk4::Align::Center);
        mute_btn.set_tooltip_text(Some("Mute / Unmute app"));
        container.append(&mute_btn);

        let scale = gtk4::Scale::with_range(gtk4::Orientation::Horizontal, 0.0, 150.0, 2.0);
        scale.add_css_class("music-vol-scale");
        scale.set_draw_value(false);
        scale.set_hexpand(true);
        scale.set_valign(gtk4::Align::Center);
        container.append(&scale);

        let pct_lbl = gtk4::Label::new(Some("100%"));
        pct_lbl.add_css_class("music-vol-pct");
        pct_lbl.set_xalign(1.0);
        pct_lbl.set_valign(gtk4::Align::Center);
        container.append(&pct_lbl);

        let ui_state = Rc::new(RefCell::new(VolUiState {
            updating_ui: false,
            stream_ids: Vec::new(),
            muted: false,
            suppress_until: None,
            reconcile_timer: None,
            pending_sys: None,
        }));

        let worker_state = Arc::new((
            Mutex::new(VolWorkerState {
                running: true,
                target: None,
            }),
            Condvar::new(),
        ));

        // Coalescing worker thread: applies latest volume smoothly without spawning process storms
        {
            let ws = worker_state.clone();
            std::thread::spawn(move || {
                let (lock, cvar) = &*ws;
                loop {
                    let job = {
                        let mut guard = lock.lock().unwrap();
                        while guard.running && guard.target.is_none() {
                            guard = cvar.wait(guard).unwrap();
                        }
                        if !guard.running {
                            return;
                        }
                        guard.target.take()
                    };
                    if let Some((ids, pct, unmute)) = job {
                        let pct_arg = format!("{}%", pct.clamp(0, 150));
                        for id in ids {
                            let id_s = id.to_string();
                            if unmute {
                                let _ = Command::new("pactl")
                                    .args(["set-sink-input-mute", &id_s, "0"])
                                    .stdin(Stdio::null())
                                    .stdout(Stdio::null())
                                    .stderr(Stdio::null())
                                    .status();
                            }
                            let _ = Command::new("pactl")
                                .args(["set-sink-input-volume", &id_s, &pct_arg])
                                .stdin(Stdio::null())
                                .stdout(Stdio::null())
                                .stderr(Stdio::null())
                                .status();
                        }
                        std::thread::sleep(Duration::from_millis(APPLY_PACE_MS));
                    }
                }
            });
        }

        // Slider value-changed handler
        {
            let st = ui_state.clone();
            let ws = worker_state.clone();
            let pct_lbl_c = pct_lbl.clone();
            let mute_btn_c = mute_btn.clone();
            let scale_c = scale.clone();
            scale.connect_value_changed(move |sc| {
                let (ids, was_muted, pct) = {
                    let mut s = st.borrow_mut();
                    if s.updating_ui || s.stream_ids.is_empty() {
                        return;
                    }
                    let pct = sc.value().round() as i32;
                    let unmute = s.muted && pct > 0;
                    if unmute {
                        s.muted = false;
                    }
                    s.suppress_until = Some(Instant::now() + Duration::from_millis(DRAG_SUPPRESS_MS));
                    (s.stream_ids.clone(), unmute, pct)
                };
                pct_lbl_c.set_text(&format!("{pct}%"));
                if was_muted {
                    mute_btn_c.remove_css_class("muted");
                    scale_c.remove_css_class("muted");
                    pct_lbl_c.remove_css_class("muted");
                }
                let muted_now = st.borrow().muted;
                mute_btn_c.set_label(vol_glyph(pct, muted_now));

                let (lock, cvar) = &*ws;
                if let Ok(mut guard) = lock.lock() {
                    guard.target = Some((ids, pct, was_muted));
                    cvar.notify_one();
                }
            });
        }

        // Mute button handler
        {
            let st = ui_state.clone();
            let mute_btn_c = mute_btn.clone();
            let scale_c = scale.clone();
            let pct_lbl_c = pct_lbl.clone();
            mute_btn.connect_clicked(move |_| {
                let (ids, next_muted, cur_pct) = {
                    let mut s = st.borrow_mut();
                    if s.stream_ids.is_empty() {
                        return;
                    }
                    s.muted = !s.muted;
                    (s.stream_ids.clone(), s.muted, scale_c.value().round() as i32)
                };
                apply_mute_classes(&mute_btn_c, &scale_c, &pct_lbl_c, cur_pct, next_muted);
                let flag = if next_muted { "1" } else { "0" };
                std::thread::spawn(move || {
                    for id in ids {
                        let _ = Command::new("pactl")
                            .args(["set-sink-input-mute", &id.to_string(), flag])
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                    }
                });
            });
        }

        Self {
            container,
            mute_btn,
            scale,
            pct_lbl,
            ui_state,
            worker_state,
        }
    }

    pub fn sync_streams(&self, streams: &[SinkInput]) {
        if streams.is_empty() {
            self.container.set_visible(false);
            self.ui_state.borrow_mut().stream_ids.clear();
            return;
        }
        self.container.set_visible(true);

        let ids: Vec<u32> = streams.iter().map(|s| s.index).collect();
        let avg_pct = (streams.iter().map(|s| s.volume_pct).sum::<i32>() / streams.len() as i32)
            .clamp(0, 150);
        let all_muted = streams.iter().all(|s| s.muted);

        let suppressed = {
            let mut s = self.ui_state.borrow_mut();
            s.stream_ids = ids;
            if let Some(until) = s.suppress_until {
                if Instant::now() < until {
                    s.pending_sys = Some((avg_pct, all_muted));
                    true
                } else {
                    s.suppress_until = None;
                    false
                }
            } else {
                false
            }
        };

        if suppressed {
            self.schedule_reconcile();
            return;
        }

        self.apply_ui_value(avg_pct, all_muted);
    }

    fn schedule_reconcile(&self) {
        if self.ui_state.borrow().reconcile_timer.is_some() {
            return;
        }
        let me = self.clone();
        let id = glib::timeout_add_local(Duration::from_millis(DRAG_SUPPRESS_MS + 40), move || {
            let pending = {
                let mut s = me.ui_state.borrow_mut();
                s.reconcile_timer = None;
                if let Some(until) = s.suppress_until {
                    if Instant::now() < until {
                        return glib::ControlFlow::Continue;
                    }
                    s.suppress_until = None;
                }
                s.pending_sys.take()
            };
            if let Some((pct, muted)) = pending {
                me.apply_ui_value(pct, muted);
            }
            glib::ControlFlow::Break
        });
        self.ui_state.borrow_mut().reconcile_timer = Some(id);
    }

    fn apply_ui_value(&self, pct: i32, muted: bool) {
        {
            let mut s = self.ui_state.borrow_mut();
            s.updating_ui = true;
            s.muted = muted;
        }
        self.scale.set_value(f64::from(pct));
        self.pct_lbl.set_text(&format!("{pct}%"));
        apply_mute_classes(&self.mute_btn, &self.scale, &self.pct_lbl, pct, muted);
        self.ui_state.borrow_mut().updating_ui = false;
    }

    pub fn stop(&self) {
        if let Some(id) = self.ui_state.borrow_mut().reconcile_timer.take() {
            id.remove();
        }
        let (lock, cvar) = &*self.worker_state;
        if let Ok(mut guard) = lock.lock() {
            guard.running = false;
            cvar.notify_all();
        }
    }
}

fn apply_mute_classes(
    mute_btn: &gtk4::Button,
    scale: &gtk4::Scale,
    pct_lbl: &gtk4::Label,
    pct: i32,
    muted: bool,
) {
    mute_btn.set_label(vol_glyph(pct, muted));
    if muted {
        mute_btn.add_css_class("muted");
        scale.add_css_class("muted");
        pct_lbl.add_css_class("muted");
    } else {
        mute_btn.remove_css_class("muted");
        scale.remove_css_class("muted");
        pct_lbl.remove_css_class("muted");
    }
}

/// Zero-idle-CPU PipeWire event watcher: spawns `pactl subscribe` ONLY while the popup is visible
/// and terminates it cleanly when hidden or on quit.
pub struct PactlWatcher {
    stop_flag: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

impl PactlWatcher {
    pub fn start<F>(on_change: F) -> Self
    where
        F: Fn() + Send + 'static,
    {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let child_slot: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));

        let stop_t = stop_flag.clone();
        let child_t = child_slot.clone();
        std::thread::spawn(move || {
            let mut proc = match Command::new("pactl")
                .arg("subscribe")
                .env("LC_ALL", "C")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(p) => p,
                Err(_) => return,
            };
            let Some(stdout) = proc.stdout.take() else {
                let _ = proc.kill();
                let _ = proc.wait();
                return;
            };
            if let Ok(mut g) = child_t.lock() {
                *g = Some(proc);
            }

            let reader = BufReader::new(stdout);
            for line_res in reader.lines() {
                if stop_t.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(line) = line_res else {
                    break;
                };
                let low = line.to_lowercase();
                if low.contains(" on sink-input") || low.contains(" on server") {
                    on_change();
                }
            }

            if let Ok(mut g) = child_t.lock() {
                if let Some(mut c) = g.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
        });

        Self {
            stop_flag,
            child: child_slot,
        }
    }

    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Ok(mut g) = self.child.lock() {
            if let Some(mut c) = g.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
}

impl Drop for PactlWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}
