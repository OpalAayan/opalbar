use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use futures_channel::mpsc::UnboundedSender;
use gtk4::glib;
use gtk4::prelude::*;
use libpulse_binding as pulse;
use pulse::callbacks::ListResult;
use pulse::context::subscribe::{Facility, InterestMaskSet};
use pulse::context::{Context, FlagSet as ContextFlagSet, State as ContextState};
use pulse::mainloop::threaded::Mainloop;
use pulse::proplist::Proplist;
use pulse::volume::{ChannelVolumes, Volume};

use crate::mpris::PlayerState;

const DRAG_SUPPRESS_MS: u64 = 420;
const APPLY_PACE_MS: u64 = 20;
const SUBSCRIBE_DEBOUNCE_MS: u64 = 40;

#[derive(Debug, Clone)]
pub struct SinkInput {
    pub index: u32,
    pub volume_pct: i32,
    pub channels: u8,
    pub muted: bool,
    pub corked: bool,
    pub app_name: String,
    pub binary: String,
    pub pid: Option<u32>,
    pub media_name: String,
    pub node_name: String,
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
        } else if !self.node_name.is_empty() {
            self.node_name.clone()
        } else {
            format!("Stream #{}", self.index)
        }
    }
}

fn volume_to_pct(vol: &ChannelVolumes) -> i32 {
    if vol.len() == 0 {
        return 100;
    }
    let avg = vol.avg().0 as f64;
    let norm = Volume::NORMAL.0 as f64;
    ((avg * 100.0) / norm).round().clamp(0.0, 150.0) as i32
}

fn pct_to_channel_volumes(channels: u8, pct: i32) -> ChannelVolumes {
    let clamped = pct.clamp(0, 150) as f64;
    let raw = ((clamped / 100.0) * Volume::NORMAL.0 as f64)
        .round()
        .max(0.0) as u32;
    let mut cv = ChannelVolumes::default();
    cv.set(channels.max(1), Volume(raw));
    cv
}

fn parent_pid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = stat.rfind(')')?;
    stat.get(rparen + 2..)?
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
    let de_low = player.desktop_entry.to_lowercase();
    let bin_low = s.binary.to_lowercase();
    let app_low = s.app_name.to_lowercase();
    let node_low = s.node_name.to_lowercase();
    let media_low = s.media_name.to_lowercase();

    if !slug.is_empty() && slug.len() >= 3 {
        if bin_low.contains(&slug)
            || app_low.contains(&slug)
            || node_low.contains(&slug)
            || media_low.contains(&slug)
        {
            return true;
        }
        if slug.contains("chrom")
            && (bin_low.contains("chrom")
                || app_low.contains("chrom")
                || node_low.contains("chrom"))
        {
            return true;
        }
    }
    if !id_low.is_empty()
        && id_low.len() >= 3
        && ((!app_low.is_empty()
            && app_low.len() >= 3
            && (id_low.contains(&app_low) || app_low.contains(&id_low)))
            || (!bin_low.is_empty() && bin_low.len() >= 3 && id_low.contains(&bin_low))
            || (!node_low.is_empty() && node_low.len() >= 3 && node_low.contains(&id_low)))
    {
        return true;
    }
    if !de_low.is_empty()
        && de_low.len() >= 3
        && (bin_low.contains(&de_low) || app_low.contains(&de_low) || node_low.contains(&de_low))
    {
        return true;
    }
    false
}

/// Maps each MPRIS player bus_name to its matching PipeWire `SinkInput`s and returns
/// any unmatched `SinkInput`s so non-MPRIS audio apps can also be mixed.
pub fn match_streams(
    players: &[PlayerState],
    streams: &[SinkInput],
) -> (
    std::collections::HashMap<String, Vec<SinkInput>>,
    Vec<SinkInput>,
) {
    let mut matched_by_bus: std::collections::HashMap<String, Vec<SinkInput>> =
        std::collections::HashMap::new();
    let mut claimed: HashSet<u32> = HashSet::new();

    // Pass 1: exact PID or ancestor PID match
    for p in players {
        let Some(p_pid) = p.pid else {
            continue;
        };
        for s in streams {
            if claimed.contains(&s.index) {
                continue;
            }
            if let Some(s_pid) = s.pid
                && is_pid_ancestor(s_pid, p_pid)
            {
                matched_by_bus
                    .entry(p.bus_name.clone())
                    .or_default()
                    .push(s.clone());
                claimed.insert(s.index);
            }
        }
    }

    // Pass 2: normalized application.name / node.name / binary / media.name match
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

    let mut unmatched: Vec<SinkInput> = streams
        .iter()
        .filter(|s| !claimed.contains(&s.index))
        .cloned()
        .collect();
    unmatched.sort_by_key(|s| (s.corked, s.index));

    (matched_by_bus, unmatched)
}

// ── Single Daemon-Wide Native libpulse Backend ────────────────────────────────

#[derive(Default)]
struct AudioQueue {
    running: bool,
    refresh_at: Option<Instant>,
    pa_state_changed: bool,
    pending_volume: HashMap<u32, (u8, i32, bool)>,
    pending_mute: HashMap<u32, bool>,
}

/// Shared handle to the single `libpulse-binding` threaded mainloop backend.
/// Zero `pactl` subprocesses; non-blocking shutdown.
#[derive(Clone)]
pub struct AudioBackend {
    queue: Arc<(Mutex<AudioQueue>, Condvar)>,
}

impl AudioBackend {
    pub fn start(streams_tx: UnboundedSender<Vec<SinkInput>>) -> Self {
        let queue = Arc::new((
            Mutex::new(AudioQueue {
                running: true,
                refresh_at: None,
                pa_state_changed: false,
                pending_volume: HashMap::new(),
                pending_mute: HashMap::new(),
            }),
            Condvar::new(),
        ));

        let q_worker = queue.clone();
        if let Err(err) = std::thread::Builder::new()
            .name("music-audio-pa".to_string())
            .spawn(move || run_pulse_worker(q_worker, streams_tx))
        {
            eprintln!("music-widget: failed to spawn audio worker: {err}");
        }

        Self { queue }
    }

    pub fn request_refresh(&self) {
        let (lock, cvar) = &*self.queue;
        if let Ok(mut g) = lock.lock() {
            g.refresh_at = Some(Instant::now());
            cvar.notify_one();
        }
    }

    pub fn set_volume(&self, targets: Vec<(u32, u8)>, pct: i32, unmute: bool) {
        if targets.is_empty() {
            return;
        }
        let clamped = pct.clamp(0, 150);
        let (lock, cvar) = &*self.queue;
        if let Ok(mut g) = lock.lock() {
            for (idx, channels) in targets {
                g.pending_volume.insert(idx, (channels, clamped, unmute));
            }
            cvar.notify_one();
        }
    }

    pub fn set_mute(&self, ids: Vec<u32>, muted: bool) {
        if ids.is_empty() {
            return;
        }
        let (lock, cvar) = &*self.queue;
        if let Ok(mut g) = lock.lock() {
            for idx in ids {
                g.pending_mute.insert(idx, muted);
            }
            cvar.notify_one();
        }
    }

    pub fn stop(&self) {
        let (lock, cvar) = &*self.queue;
        if let Ok(mut g) = lock.lock() {
            g.running = false;
            cvar.notify_all();
        }
    }
}

fn run_pulse_worker(
    queue: Arc<(Mutex<AudioQueue>, Condvar)>,
    streams_tx: UnboundedSender<Vec<SinkInput>>,
) {
    let mut backoff_ms = 500u64;

    loop {
        if !is_running(&queue) {
            return;
        }

        let Some(mut ml) = Mainloop::new() else {
            if !sleep_or_stop(&queue, Duration::from_millis(backoff_ms)) {
                return;
            }
            backoff_ms = (backoff_ms * 2).min(5000);
            continue;
        };

        let Some(mut proplist) = Proplist::new() else {
            if !sleep_or_stop(&queue, Duration::from_millis(backoff_ms)) {
                return;
            }
            backoff_ms = (backoff_ms * 2).min(5000);
            continue;
        };
        let _ = proplist.set_str(
            pulse::proplist::properties::APPLICATION_NAME,
            "ironbar-music",
        );
        let _ = proplist.set_str(
            pulse::proplist::properties::APPLICATION_ID,
            "dev.ironbar.music",
        );

        let Some(mut ctx) = Context::new_with_proplist(&ml, "ironbar-music", &proplist) else {
            if !sleep_or_stop(&queue, Duration::from_millis(backoff_ms)) {
                return;
            }
            backoff_ms = (backoff_ms * 2).min(5000);
            continue;
        };

        // Never call ml.lock() inside PA callbacks; only push lightweight wakeups.
        {
            let q_cb = queue.clone();
            ctx.set_state_callback(Some(Box::new(move || {
                let (lock, cvar) = &*q_cb;
                if let Ok(mut g) = lock.lock() {
                    g.pa_state_changed = true;
                    cvar.notify_one();
                }
            })));
        }

        if ml.start().is_err() {
            if !sleep_or_stop(&queue, Duration::from_millis(backoff_ms)) {
                return;
            }
            backoff_ms = (backoff_ms * 2).min(5000);
            continue;
        }

        ml.lock();
        let conn_res = ctx.connect(None, ContextFlagSet::NOFLAGS, None);
        ml.unlock();

        if conn_res.is_err() {
            ml.lock();
            ctx.set_state_callback(None);
            ml.unlock();
            ml.stop();
            if !sleep_or_stop(&queue, Duration::from_millis(backoff_ms)) {
                return;
            }
            backoff_ms = (backoff_ms * 2).min(5000);
            continue;
        }

        let mut subscribed = false;
        let mut needs_reconnect = false;
        let mut last_vol_sent: Option<Instant> = None;

        'connected: while is_running(&queue) && !needs_reconnect {
            // 1. Check PA context state cleanly without holding `queue` lock
            ml.lock();
            let state = ctx.get_state();
            if state == ContextState::Ready && !subscribed {
                subscribed = true;
                backoff_ms = 500;
                let q_sub = queue.clone();
                ctx.set_subscribe_callback(Some(Box::new(move |fac, _op, _idx| {
                    if matches!(fac, Some(Facility::SinkInput) | Some(Facility::Server)) {
                        let (lock, cvar) = &*q_sub;
                        if let Ok(mut g) = lock.lock() {
                            g.refresh_at =
                                Some(Instant::now() + Duration::from_millis(SUBSCRIBE_DEBOUNCE_MS));
                            cvar.notify_one();
                        }
                    }
                })));
                ctx.subscribe(
                    InterestMaskSet::SINK_INPUT | InterestMaskSet::SERVER,
                    |_| {},
                );
                trigger_sink_input_list(&ctx, &streams_tx);
            } else if matches!(state, ContextState::Failed | ContextState::Terminated) {
                needs_reconnect = true;
            }
            ml.unlock();

            if needs_reconnect {
                break;
            }

            // 2. Pop pending work from queue (release mutex BEFORE calling ml.lock()!)
            let (vol_jobs, mute_jobs, do_refresh) = {
                let (lock, cvar) = &*queue;
                let Ok(mut g) = lock.lock() else {
                    break 'connected;
                };
                loop {
                    if !g.running {
                        break 'connected;
                    }
                    if g.pa_state_changed {
                        g.pa_state_changed = false;
                        break (HashMap::new(), HashMap::new(), false);
                    }
                    let now = Instant::now();
                    let refresh_due = g.refresh_at.is_some_and(|t| now >= t);
                    let vol_ready = !g.pending_volume.is_empty()
                        && last_vol_sent.is_none_or(|t| {
                            now.duration_since(t) >= Duration::from_millis(APPLY_PACE_MS)
                        });
                    let mute_ready = !g.pending_mute.is_empty();

                    if vol_ready || mute_ready || refresh_due {
                        let v = if vol_ready {
                            std::mem::take(&mut g.pending_volume)
                        } else {
                            HashMap::new()
                        };
                        let m = std::mem::take(&mut g.pending_mute);
                        let r = if refresh_due {
                            g.refresh_at = None;
                            true
                        } else {
                            false
                        };
                        break (v, m, r);
                    }

                    let mut next_wake: Option<Duration> = None;
                    if let Some(t) = g.refresh_at {
                        next_wake = Some(t.saturating_duration_since(now));
                    }
                    if !g.pending_volume.is_empty()
                        && let Some(last) = last_vol_sent
                    {
                        let rem = Duration::from_millis(APPLY_PACE_MS)
                            .saturating_sub(now.duration_since(last));
                        next_wake = Some(next_wake.map_or(rem, |w| w.min(rem)));
                    }
                    g = match next_wake {
                        Some(dur) => {
                            let Ok((next_g, _)) =
                                cvar.wait_timeout(g, dur.max(Duration::from_millis(2)))
                            else {
                                break 'connected;
                            };
                            next_g
                        }
                        None => {
                            let Ok(next_g) = cvar.wait(g) else {
                                break 'connected;
                            };
                            next_g
                        }
                    };
                }
            };

            if !subscribed {
                continue;
            }

            if !vol_jobs.is_empty() || !mute_jobs.is_empty() || do_refresh {
                ml.lock();
                if ctx.get_state() == ContextState::Ready {
                    let mut intro = ctx.introspect();
                    if !vol_jobs.is_empty() {
                        for (idx, (channels, pct, unmute)) in vol_jobs {
                            if unmute {
                                intro.set_sink_input_mute(idx, false, None);
                            }
                            let cv = pct_to_channel_volumes(channels, pct);
                            intro.set_sink_input_volume(idx, &cv, None);
                        }
                        last_vol_sent = Some(Instant::now());
                    }
                    for (idx, muted) in mute_jobs {
                        intro.set_sink_input_mute(idx, muted, None);
                    }
                    if do_refresh {
                        trigger_sink_input_list(&ctx, &streams_tx);
                    }
                }
                ml.unlock();
            }
        }

        ml.lock();
        ctx.set_state_callback(None);
        ctx.set_subscribe_callback(None);
        ctx.disconnect();
        ml.unlock();
        ml.stop();

        if !is_running(&queue) {
            return;
        }
        let _ = streams_tx.unbounded_send(Vec::new());
        if !sleep_or_stop(&queue, Duration::from_millis(backoff_ms)) {
            return;
        }
        backoff_ms = (backoff_ms * 2).min(5000);
    }
}

fn trigger_sink_input_list(ctx: &Context, streams_tx: &UnboundedSender<Vec<SinkInput>>) {
    let items: Rc<RefCell<Vec<SinkInput>>> = Rc::new(RefCell::new(Vec::new()));
    let tx = streams_tx.clone();
    ctx.introspect()
        .get_sink_input_info_list(move |res| match res {
            ListResult::Item(info) => {
                let app_name = info
                    .proplist
                    .get_str("application.name")
                    .unwrap_or_default();
                let binary = info
                    .proplist
                    .get_str("application.process.binary")
                    .unwrap_or_default();
                let pid = info
                    .proplist
                    .get_str("application.process.id")
                    .and_then(|s| s.trim().parse::<u32>().ok());
                let media_name = info.proplist.get_str("media.name").unwrap_or_default();
                let node_name = info.proplist.get_str("node.name").unwrap_or_default();
                items.borrow_mut().push(SinkInput {
                    index: info.index,
                    volume_pct: volume_to_pct(&info.volume),
                    channels: info.volume.len().max(1),
                    muted: info.mute,
                    corked: info.corked,
                    app_name,
                    binary,
                    pid,
                    media_name,
                    node_name,
                });
            }
            ListResult::End => {
                let list = std::mem::take(&mut *items.borrow_mut());
                let _ = tx.unbounded_send(list);
            }
            ListResult::Error => {}
        });
}

fn is_running(queue: &Arc<(Mutex<AudioQueue>, Condvar)>) -> bool {
    queue.0.lock().map(|g| g.running).unwrap_or(false)
}

fn sleep_or_stop(queue: &Arc<(Mutex<AudioQueue>, Condvar)>, dur: Duration) -> bool {
    let (lock, cvar) = &**queue;
    let Ok(g) = lock.lock() else {
        return false;
    };
    if !g.running {
        return false;
    }
    let Ok((g2, _)) = cvar.wait_timeout(g, dur) else {
        return false;
    };
    g2.running
}

// ── VolumeRow Widget (PipeWire primary + MPRIS Volume fallback) ──────────────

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

#[derive(Clone, PartialEq, Eq)]
pub enum VolumeTarget {
    None,
    PipeWire(Vec<(u32, u8)>),
    Mpris(String),
}

struct VolUiState {
    updating_ui: bool,
    target: VolumeTarget,
    muted: bool,
    suppress_until: Option<Instant>,
    reconcile_timer: Option<glib::SourceId>,
    pending_sys: Option<(i32, bool)>,
}

/// Compact, coalesced per-app volume row backed by the single `AudioBackend`
/// (with automatic MPRIS `Volume` fallback when no PipeWire stream is present).
#[derive(Clone)]
pub struct VolumeRow {
    pub container: gtk4::Box,
    mute_btn: gtk4::Button,
    scale: gtk4::Scale,
    pct_lbl: gtk4::Label,
    ui_state: Rc<RefCell<VolUiState>>,
    backend: AudioBackend,
    on_mpris_vol: Option<Rc<dyn Fn(String, f64)>>,
}

impl VolumeRow {
    pub fn new(backend: AudioBackend, on_mpris_vol: Option<Rc<dyn Fn(String, f64)>>) -> Self {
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
            target: VolumeTarget::None,
            muted: false,
            suppress_until: None,
            reconcile_timer: None,
            pending_sys: None,
        }));

        // Slider value-changed handler (weak widget refs prevent GObject ref cycles)
        {
            let st = ui_state.clone();
            let be = backend.clone();
            let mpris_cb = on_mpris_vol.clone();
            let pct_lbl_w = pct_lbl.downgrade();
            let mute_btn_w = mute_btn.downgrade();
            scale.connect_value_changed(move |sc| {
                let (target, unmute, pct, muted_now) = {
                    let mut s = st.borrow_mut();
                    if s.updating_ui || s.target == VolumeTarget::None {
                        return;
                    }
                    let max_pct = match s.target {
                        VolumeTarget::Mpris(_) => 100,
                        _ => 150,
                    };
                    let pct = (sc.value().round() as i32).clamp(0, max_pct);
                    let unmute = s.muted && pct > 0;
                    if unmute {
                        s.muted = false;
                    }
                    s.suppress_until =
                        Some(Instant::now() + Duration::from_millis(DRAG_SUPPRESS_MS));
                    (s.target.clone(), unmute, pct, s.muted)
                };
                if let Some(pct_lbl) = pct_lbl_w.upgrade() {
                    pct_lbl.set_text(&format!("{pct}%"));
                    if unmute {
                        pct_lbl.remove_css_class("muted");
                    }
                }
                if unmute {
                    sc.remove_css_class("muted");
                }
                if let Some(mute_btn) = mute_btn_w.upgrade() {
                    if unmute {
                        mute_btn.remove_css_class("muted");
                    }
                    mute_btn.set_label(vol_glyph(pct, muted_now));
                }

                match target {
                    VolumeTarget::PipeWire(targets) => be.set_volume(targets, pct, unmute),
                    VolumeTarget::Mpris(bus) => {
                        if let Some(cb) = &mpris_cb {
                            cb(bus, f64::from(pct) / 100.0);
                        }
                    }
                    VolumeTarget::None => {}
                }
            });
        }

        // Mute button handler (weak widget refs prevent GObject ref cycles)
        {
            let st = ui_state.clone();
            let be = backend.clone();
            let mpris_cb = on_mpris_vol.clone();
            let scale_w = scale.downgrade();
            let pct_lbl_w = pct_lbl.downgrade();
            mute_btn.connect_clicked(move |btn| {
                let Some(scale) = scale_w.upgrade() else {
                    return;
                };
                let (target, next_muted, cur_pct) = {
                    let mut s = st.borrow_mut();
                    if s.target == VolumeTarget::None {
                        return;
                    }
                    s.muted = !s.muted;
                    s.suppress_until =
                        Some(Instant::now() + Duration::from_millis(DRAG_SUPPRESS_MS));
                    (s.target.clone(), s.muted, scale.value().round() as i32)
                };
                if let Some(pct_lbl) = pct_lbl_w.upgrade() {
                    apply_mute_classes(btn, &scale, &pct_lbl, cur_pct, next_muted);
                }
                match target {
                    VolumeTarget::PipeWire(targets) => {
                        let ids: Vec<u32> = targets.into_iter().map(|(id, _)| id).collect();
                        be.set_mute(ids, next_muted);
                    }
                    VolumeTarget::Mpris(bus) => {
                        if let Some(cb) = &mpris_cb {
                            cb(
                                bus,
                                if next_muted {
                                    0.0
                                } else {
                                    f64::from(cur_pct) / 100.0
                                },
                            );
                        }
                    }
                    VolumeTarget::None => {}
                }
            });
        }

        // Mouse wheel scroll on the volume row adjusts volume +-5% (weak widget refs)
        {
            let st = ui_state.clone();
            let be = backend.clone();
            let mpris_cb = on_mpris_vol.clone();
            let mute_btn_w = mute_btn.downgrade();
            let scale_w = scale.downgrade();
            let pct_lbl_w = pct_lbl.downgrade();
            let scroll =
                gtk4::EventControllerScroll::new(gtk4::EventControllerScrollFlags::VERTICAL);
            scroll.connect_scroll(move |_ctrl, _dx, dy| {
                let delta = if dy < 0.0 { 5 } else { -5 };
                if let (Some(mute_btn), Some(scale), Some(pct_lbl)) =
                    (mute_btn_w.upgrade(), scale_w.upgrade(), pct_lbl_w.upgrade())
                {
                    adjust_volume_impl(&st, &be, &mpris_cb, &mute_btn, &scale, &pct_lbl, delta);
                }
                glib::Propagation::Stop
            });
            container.add_controller(scroll);
        }

        Self {
            container,
            mute_btn,
            scale,
            pct_lbl,
            ui_state,
            backend,
            on_mpris_vol,
        }
    }

    pub fn adjust_by(&self, delta_pct: i32) {
        adjust_volume_impl(
            &self.ui_state,
            &self.backend,
            &self.on_mpris_vol,
            &self.mute_btn,
            &self.scale,
            &self.pct_lbl,
            delta_pct,
        );
    }

    pub fn toggle_mute(&self) {
        self.mute_btn.emit_clicked();
    }

    pub fn sync_streams(&self, streams: &[SinkInput]) {
        self.sync_streams_or_mpris(streams, None);
    }

    /// Syncs PipeWire streams (preferred, 0..=150%) or falls back to MPRIS `Volume` (0..=100%).
    pub fn sync_streams_or_mpris(
        &self,
        streams: &[SinkInput],
        mpris_fallback: Option<(&str, f64)>,
    ) -> bool {
        if !streams.is_empty() {
            self.container.set_visible(true);
            let targets: Vec<(u32, u8)> = streams.iter().map(|s| (s.index, s.channels)).collect();
            let avg_pct = (streams.iter().map(|s| s.volume_pct).sum::<i32>()
                / streams.len() as i32)
                .clamp(0, 150);
            let all_muted = streams.iter().all(|s| s.muted);
            let target = VolumeTarget::PipeWire(targets);
            {
                let mut s = self.ui_state.borrow_mut();
                s.target = target.clone();
                s.updating_ui = true;
            }
            self.scale.set_range(0.0, 150.0);
            self.ui_state.borrow_mut().updating_ui = false;
            self.sync_target_value(target, avg_pct, all_muted);
            return true;
        }

        if let Some((bus_name, mpris_vol)) = mpris_fallback {
            self.container.set_visible(true);
            let pct = (mpris_vol * 100.0).round().clamp(0.0, 100.0) as i32;
            let target = VolumeTarget::Mpris(bus_name.to_string());
            {
                let mut s = self.ui_state.borrow_mut();
                s.target = target.clone();
                s.updating_ui = true;
            }
            self.scale.set_range(0.0, 100.0);
            self.ui_state.borrow_mut().updating_ui = false;
            self.sync_target_value(target, pct, pct == 0);
            return true;
        }

        self.container.set_visible(false);
        self.ui_state.borrow_mut().target = VolumeTarget::None;
        false
    }

    fn sync_target_value(&self, target: VolumeTarget, pct: i32, muted: bool) {
        let suppressed_delay = {
            let mut s = self.ui_state.borrow_mut();
            s.target = target;
            if let Some(until) = s.suppress_until {
                let now = Instant::now();
                if now < until {
                    s.pending_sys = Some((pct, muted));
                    Some(until.duration_since(now) + Duration::from_millis(35))
                } else {
                    s.suppress_until = None;
                    None
                }
            } else {
                None
            }
        };

        if let Some(delay) = suppressed_delay {
            self.schedule_reconcile(delay);
            return;
        }

        self.apply_ui_value(pct, muted);
    }

    fn schedule_reconcile(&self, delay: Duration) {
        if self.ui_state.borrow().reconcile_timer.is_some() {
            return;
        }
        let me = self.clone();
        let id = glib::timeout_add_local(delay.max(Duration::from_millis(40)), move || {
            let (pending, reschedule) = {
                let mut s = me.ui_state.borrow_mut();
                s.reconcile_timer = None;
                if let Some(until) = s.suppress_until {
                    let now = Instant::now();
                    if now < until {
                        (
                            None,
                            Some(until.duration_since(now) + Duration::from_millis(35)),
                        )
                    } else {
                        s.suppress_until = None;
                        (s.pending_sys.take(), None)
                    }
                } else {
                    (s.pending_sys.take(), None)
                }
            };
            if let Some(next_delay) = reschedule {
                me.schedule_reconcile(next_delay);
            } else if let Some((pct, muted)) = pending {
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
    }
}

fn adjust_volume_impl(
    ui_state: &Rc<RefCell<VolUiState>>,
    backend: &AudioBackend,
    on_mpris_vol: &Option<Rc<dyn Fn(String, f64)>>,
    mute_btn: &gtk4::Button,
    scale: &gtk4::Scale,
    pct_lbl: &gtk4::Label,
    delta_pct: i32,
) {
    let (target, next_pct, unmute, muted_now) = {
        let mut s = ui_state.borrow_mut();
        if s.target == VolumeTarget::None {
            return;
        }
        let max_pct = match s.target {
            VolumeTarget::Mpris(_) => 100,
            _ => 150,
        };
        let cur = scale.value().round() as i32;
        let next_pct = cur.saturating_add(delta_pct).clamp(0, max_pct);
        let unmute = s.muted && next_pct > 0;
        if unmute {
            s.muted = false;
        }
        s.suppress_until = Some(Instant::now() + Duration::from_millis(DRAG_SUPPRESS_MS));
        s.updating_ui = true;
        (s.target.clone(), next_pct, unmute, s.muted)
    };

    scale.set_value(f64::from(next_pct));
    pct_lbl.set_text(&format!("{next_pct}%"));
    apply_mute_classes(mute_btn, scale, pct_lbl, next_pct, muted_now);
    ui_state.borrow_mut().updating_ui = false;

    match target {
        VolumeTarget::PipeWire(targets) => backend.set_volume(targets, next_pct, unmute),
        VolumeTarget::Mpris(bus) => {
            if let Some(cb) = on_mpris_vol {
                cb(bus, f64::from(next_pct) / 100.0);
            }
        }
        VolumeTarget::None => {}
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

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_player(bus: &str, id: &str, pid: Option<u32>) -> PlayerState {
        let mut p = PlayerState::new(bus.to_string());
        p.identity = id.to_string();
        p.pid = pid;
        p
    }

    fn dummy_stream(index: u32, app: &str, node: &str, bin: &str, pid: Option<u32>) -> SinkInput {
        SinkInput {
            index,
            volume_pct: 73,
            channels: 2,
            muted: false,
            corked: false,
            app_name: app.to_string(),
            binary: bin.to_string(),
            pid,
            media_name: app.to_string(),
            node_name: node.to_string(),
        }
    }

    #[test]
    fn match_streams_matches_metrolist_via_node_and_app_without_pid() {
        let players = vec![dummy_player(
            "org.mpris.MediaPlayer2.metrolist",
            "Metrolist",
            None,
        )];
        let streams = vec![
            dummy_stream(1240, "Metrolist", "metrolist-audio", "", None),
            dummy_stream(1241, "Discord", "WEBRTC VoiceEngine", "Discord", None),
        ];
        let (matched, unmatched) = match_streams(&players, &streams);
        assert_eq!(
            matched
                .get("org.mpris.MediaPlayer2.metrolist")
                .map(|v| v.len()),
            Some(1)
        );
        assert_eq!(matched["org.mpris.MediaPlayer2.metrolist"][0].index, 1240);
        assert_eq!(unmatched.len(), 1);
        assert_eq!(unmatched[0].index, 1241);
    }

    #[test]
    fn match_streams_prefers_pid_match() {
        let my_pid = std::process::id();
        let players = vec![dummy_player(
            "org.mpris.MediaPlayer2.mpv",
            "mpv",
            Some(my_pid),
        )];
        let streams = vec![dummy_stream(
            99,
            "Custom",
            "pipewire-node",
            "",
            Some(my_pid),
        )];
        let (matched, unmatched) = match_streams(&players, &streams);
        assert_eq!(matched["org.mpris.MediaPlayer2.mpv"].len(), 1);
        assert!(unmatched.is_empty());
    }
}
