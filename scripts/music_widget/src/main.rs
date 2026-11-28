mod art;
mod audio;
mod mpris;
mod wavy_seek;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime};

use futures_util::StreamExt;
use gtk4::gdk;
use gtk4::gio;
use gtk4::glib;
use gtk4::graphene;
use gtk4::pango;
use gtk4::prelude::*;
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use zbus::Connection;
use zbus::zvariant::Value;

use crate::art::{ArtCache, compute_cache_key, load_art_blocking, local_path_from_url};
use crate::audio::{
    PactlWatcher, SinkInput, VolumeRow, list_sink_inputs_blocking, match_streams,
};
use crate::mpris::{
    MprisEvent, MprisStore, PlaybackStatus, PlayerState, call_player_method, call_seek_delta,
    discover_all_players, fetch_player_state, format_bar_icon, format_play_icon, format_tooltip,
    seek_player_to, set_player_property, start_signal_listeners,
};
use crate::wavy_seek::WavySeekBar;

const APP_ID: &str = "dev.ironbar.music";

fn set_pdeathsig() {
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
    }
}

fn reap_stale_watchers(mode: &str) {
    let my_pid = std::process::id();
    let my_ppid = unsafe { libc::getppid() } as u32;
    let now = SystemTime::now();
    let Ok(entries) = std::fs::read_dir("/proc") else {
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
        let Ok(meta) = std::fs::metadata(&proc_dir) else {
            continue;
        };
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        if now.duration_since(mtime).map(|d| d.as_secs_f64()).unwrap_or(0.0) < 1.5 {
            continue;
        }
        let Ok(stat_txt) = std::fs::read_to_string(proc_dir.join("stat")) else {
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
        let Ok(cmdline) = std::fs::read(proc_dir.join("cmdline")) else {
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

fn css_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(p) = exe.parent().and_then(|p| p.parent()).and_then(|p| p.parent()) {
            let candidate = p.join("music_widget.css");
            if candidate.exists() {
                return candidate;
            }
        }
        if let Some(p) = exe.parent() {
            let candidate = p.join("music_widget.css");
            if candidate.exists() {
                return candidate;
            }
        }
    }
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join(".config/ironbar/scripts/music_widget/music_widget.css")
}

// ── Headless CLI Modes (zero GTK overhead) ───────────────────────────────────

fn run_watch_mode(mode: &str) -> i32 {
    set_pdeathsig();
    reap_stale_watchers(mode);

    let mode_owned = mode.to_string();
    let main_loop = glib::MainLoop::new(None, false);

    let loop_for_pipe = main_loop.clone();
    let _pipe_source = glib::unix_fd_add_local(
        1,
        glib::IOCondition::ERR | glib::IOCondition::HUP | glib::IOCondition::NVAL,
        move |_fd, _cond| {
            loop_for_pipe.quit();
            glib::ControlFlow::Break
        },
    );

    let loop_sig1 = main_loop.clone();
    glib::unix_signal_add_local(libc::SIGTERM, move || {
        loop_sig1.quit();
        glib::ControlFlow::Break
    });
    let loop_sig2 = main_loop.clone();
    glib::unix_signal_add_local(libc::SIGINT, move || {
        loop_sig2.quit();
        glib::ControlFlow::Break
    });

    let store = Rc::new(RefCell::new(MprisStore::new()));
    let last_line = Rc::new(RefCell::new(Option::<String>::None));

    let emit = {
        let store = store.clone();
        let last_line = last_line.clone();
        let mode_str = mode_owned.clone();
        let ml = main_loop.clone();
        move || {
            let s = store.borrow();
            let text = match mode_str.as_str() {
                "bar-icon" => format_bar_icon(&s),
                "play-icon" => format_play_icon(&s),
                "tooltip" => format_tooltip(&s),
                _ => format_bar_icon(&s),
            };
            let mut prev = last_line.borrow_mut();
            if prev.as_deref() != Some(text.as_str()) {
                *prev = Some(text.clone());
                let mut out = std::io::stdout().lock();
                if writeln!(out, "{text}").is_err() || out.flush().is_err() {
                    ml.quit();
                }
            }
        }
    };

    let loop_err = main_loop.clone();
    glib::MainContext::default().spawn_local(async move {
        let Ok(conn) = Connection::session().await else {
            emit();
            loop_err.quit();
            return;
        };
        {
            let mut s = store.borrow_mut();
            discover_all_players(&conn, &mut s).await;
        }
        emit();

        let conn_ev = conn.clone();
        let store_ev = store.clone();
        let emit_ev = emit.clone();
        start_signal_listeners(conn, move |event| {
            let conn = conn_ev.clone();
            let store = store_ev.clone();
            let emit = emit_ev.clone();
            glib::MainContext::default().spawn_local(async move {
                apply_mpris_event(&conn, &store, event).await;
                emit();
            });
        })
        .await;
    });

    main_loop.run();
    0
}

fn run_control_command(method: &str) -> i32 {
    let m = method.to_string();
    glib::MainContext::default().block_on(async move {
        let Ok(conn) = Connection::session().await else {
            return 1;
        };
        let mut store = MprisStore::new();
        discover_all_players(&conn, &mut store).await;
        let Some(active) = store.active_player() else {
            return 0;
        };
        call_player_method(&conn, &active.bus_name, &m).await;
        0
    })
}

struct EventOutcome {
    changed: bool,
    track_changed: bool,
    needs_length_retry: bool,
    bus_name: Option<String>,
}

async fn apply_mpris_event(
    conn: &Connection,
    store: &Rc<RefCell<MprisStore>>,
    event: MprisEvent,
) -> EventOutcome {
    match event {
        MprisEvent::NameOwnerChanged { name, new_owner } => {
            if new_owner.is_empty() {
                store.borrow_mut().remove_player(&name);
                return EventOutcome {
                    changed: true,
                    track_changed: true,
                    needs_length_retry: false,
                    bus_name: Some(name),
                };
            }
            if let Some(ps) = fetch_player_state(conn, &name).await {
                let needs_len = ps.status == PlaybackStatus::Playing && ps.length_us <= 0;
                store.borrow_mut().upsert_player(ps, Some(new_owner));
                return EventOutcome {
                    changed: true,
                    track_changed: true,
                    needs_length_retry: needs_len,
                    bus_name: Some(name),
                };
            }
            EventOutcome {
                changed: false,
                track_changed: false,
                needs_length_retry: false,
                bus_name: None,
            }
        }
        MprisEvent::PropertiesChanged {
            sender,
            iface,
            changed,
        } => {
            let bus_opt = store.borrow().resolve_bus_name(&sender);
            let Some(bus_name) = bus_opt else {
                return EventOutcome {
                    changed: false,
                    track_changed: false,
                    needs_length_retry: false,
                    bus_name: None,
                };
            };
            if iface != mpris::MPRIS_PLAYER_IFACE {
                return EventOutcome {
                    changed: false,
                    track_changed: false,
                    needs_length_retry: false,
                    bus_name: None,
                };
            }

            let track_changed;
            let status_changed;
            let mut became_playing = false;
            let mut needs_length_retry;

            {
                let mut s = store.borrow_mut();
                if let Some(p) = s.players.iter_mut().find(|p| p.bus_name == bus_name) {
                    let prev_status = p.status;
                    track_changed = p.apply_properties(&changed);
                    status_changed = p.status != prev_status;
                    if p.status == PlaybackStatus::Playing && prev_status != PlaybackStatus::Playing
                    {
                        became_playing = true;
                    }
                    needs_length_retry =
                        p.length_us <= 0 && (p.status == PlaybackStatus::Playing || track_changed);
                } else {
                    return EventOutcome {
                        changed: false,
                        track_changed: false,
                        needs_length_retry: false,
                        bus_name: None,
                    };
                }
                if became_playing {
                    s.selected_bus = Some(bus_name.clone());
                }
            }

            if track_changed || status_changed {
                if let Some(fresh) = fetch_player_state(conn, &bus_name).await {
                    let mut s = store.borrow_mut();
                    if let Some(p) = s.players.iter_mut().find(|p| p.bus_name == bus_name) {
                        p.merge_fresh(fresh);
                        needs_length_retry = p.length_us <= 0
                            && (p.status == PlaybackStatus::Playing || track_changed);
                    }
                }
            }

            EventOutcome {
                changed: true,
                track_changed,
                needs_length_retry,
                bus_name: Some(bus_name),
            }
        }
        MprisEvent::Seeked {
            sender,
            position_us,
        } => {
            let mut s = store.borrow_mut();
            let Some(bus_name) = s.resolve_bus_name(&sender) else {
                return EventOutcome {
                    changed: false,
                    track_changed: false,
                    needs_length_retry: false,
                    bus_name: None,
                };
            };
            if let Some(p) = s.players.iter_mut().find(|p| p.bus_name == bus_name) {
                p.base_position_us = position_us;
                p.position_updated_at = Instant::now();
                p.last_dbus_pos_us = Some(position_us);
                return EventOutcome {
                    changed: true,
                    track_changed: false,
                    needs_length_retry: false,
                    bus_name: Some(bus_name),
                };
            }
            EventOutcome {
                changed: false,
                track_changed: false,
                needs_length_retry: false,
                bus_name: None,
            }
        }
    }
}

// ── Per-Player Stacked Card Component ────────────────────────────────────────

struct PlayerCard {
    root: gtk4::Box,
    player_pill: gtk4::Label,
    status_badge: gtk4::Label,
    art_frame: gtk4::Box,
    art_picture: gtk4::Picture,
    title_lbl: gtk4::Label,
    subtitle_lbl: gtk4::Label,
    seek_bar: WavySeekBar,
    shuffle_btn: gtk4::Button,
    prev_btn: gtk4::Button,
    play_btn: gtk4::Button,
    next_btn: gtk4::Button,
    loop_btn: gtk4::Button,
    vol_divider: gtk4::Box,
    vol_row: VolumeRow,
    art_req_id: Rc<RefCell<u64>>,
    current_art_key: Rc<RefCell<String>>,
    art_loading_key: Rc<RefCell<Option<String>>>,
}

impl PlayerCard {
    fn new(bus_name: String, ui: &Rc<MusicUi>) -> Rc<Self> {
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        root.add_css_class("music-card");

        // Top mini row: Player identity pill + Playing/Paused badge
        let top_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        top_row.set_valign(gtk4::Align::Center);

        let player_pill = gtk4::Label::new(Some(""));
        player_pill.add_css_class("music-player-pill");
        player_pill.set_xalign(0.0);
        player_pill.set_ellipsize(pango::EllipsizeMode::End);
        player_pill.set_max_width_chars(24);
        top_row.append(&player_pill);

        let spacer = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        top_row.append(&spacer);

        let status_badge = gtk4::Label::new(Some("Paused"));
        status_badge.add_css_class("music-status-badge");
        top_row.append(&status_badge);
        root.append(&top_row);

        // Hero Row: Album Art + Track Info
        let hero_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        hero_row.set_valign(gtk4::Align::Center);

        let art_frame = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        art_frame.add_css_class("music-art-frame");
        art_frame.set_overflow(gtk4::Overflow::Hidden);
        art_frame.set_size_request(70, 70);
        art_frame.set_valign(gtk4::Align::Center);
        art_frame.set_visible(false);

        let art_picture = gtk4::Picture::new();
        art_picture.set_size_request(70, 70);
        art_picture.set_content_fit(gtk4::ContentFit::Cover);
        art_picture.set_can_shrink(true);
        art_frame.append(&art_picture);
        hero_row.append(&art_frame);

        let info_col = gtk4::Box::new(gtk4::Orientation::Vertical, 3);
        info_col.set_hexpand(true);
        info_col.set_valign(gtk4::Align::Center);

        let title_lbl = gtk4::Label::new(Some(""));
        title_lbl.add_css_class("music-title");
        title_lbl.set_xalign(0.0);
        title_lbl.set_ellipsize(pango::EllipsizeMode::End);
        title_lbl.set_max_width_chars(28);
        info_col.append(&title_lbl);

        let subtitle_lbl = gtk4::Label::new(Some(""));
        subtitle_lbl.add_css_class("music-subtitle");
        subtitle_lbl.set_xalign(0.0);
        subtitle_lbl.set_ellipsize(pango::EllipsizeMode::End);
        subtitle_lbl.set_max_width_chars(32);
        info_col.append(&subtitle_lbl);

        hero_row.append(&info_col);
        root.append(&hero_row);

        // Material 3 Expressive Wavy Seek Bar
        let seek_bar = {
            let ui_weak = Rc::downgrade(ui);
            let bn = bus_name.clone();
            WavySeekBar::new(move |pos_us| {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.perform_seek(&bn, pos_us);
                }
            })
        };
        root.append(&seek_bar.container);

        // Controls Row
        let controls = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        controls.set_halign(gtk4::Align::Center);
        controls.set_valign(gtk4::Align::Center);

        let shuffle_btn = gtk4::Button::with_label("󰒟");
        shuffle_btn.add_css_class("music-ctrl-subtle");
        shuffle_btn.set_tooltip_text(Some("Toggle Shuffle"));
        shuffle_btn.set_visible(false);
        controls.append(&shuffle_btn);

        let prev_btn = gtk4::Button::with_label("󰒮");
        prev_btn.add_css_class("music-ctrl-btn");
        prev_btn.set_tooltip_text(Some("Previous"));
        controls.append(&prev_btn);

        let play_btn = gtk4::Button::with_label("󰐊");
        play_btn.add_css_class("music-play-btn");
        play_btn.add_css_class("paused");
        play_btn.set_tooltip_text(Some("Play / Pause"));
        controls.append(&play_btn);

        let next_btn = gtk4::Button::with_label("󰒭");
        next_btn.add_css_class("music-ctrl-btn");
        next_btn.set_tooltip_text(Some("Next"));
        controls.append(&next_btn);

        let loop_btn = gtk4::Button::with_label("󰑖");
        loop_btn.add_css_class("music-ctrl-subtle");
        loop_btn.set_tooltip_text(Some("Cycle Loop Mode"));
        loop_btn.set_visible(false);
        controls.append(&loop_btn);
        root.append(&controls);

        // Per-App Volume Mixer Row (auto-shown when PipeWire sink-input is active)
        let vol_divider = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        vol_divider.add_css_class("music-divider");
        vol_divider.set_visible(false);
        root.append(&vol_divider);

        let vol_row = VolumeRow::new();
        vol_row.container.set_visible(false);
        root.append(&vol_row.container);

        // Wire buttons to exact bus_name
        {
            let ui_w = Rc::downgrade(ui);
            let bn = bus_name.clone();
            prev_btn.connect_clicked(move |_| {
                if let Some(ui) = ui_w.upgrade() {
                    ui.invoke_player(&bn, "Previous", true);
                }
            });
        }
        {
            let ui_w = Rc::downgrade(ui);
            let bn = bus_name.clone();
            play_btn.connect_clicked(move |_| {
                if let Some(ui) = ui_w.upgrade() {
                    ui.invoke_player(&bn, "PlayPause", false);
                }
            });
        }
        {
            let ui_w = Rc::downgrade(ui);
            let bn = bus_name.clone();
            next_btn.connect_clicked(move |_| {
                if let Some(ui) = ui_w.upgrade() {
                    ui.invoke_player(&bn, "Next", true);
                }
            });
        }
        {
            let ui_w = Rc::downgrade(ui);
            let bn = bus_name.clone();
            shuffle_btn.connect_clicked(move |_| {
                let Some(ui) = ui_w.upgrade() else {
                    return;
                };
                let next_sh = {
                    let s = ui.store.borrow();
                    s.players
                        .iter()
                        .find(|p| p.bus_name == bn)
                        .and_then(|p| p.shuffle.map(|v| !v))
                };
                if let (Some(sh), Some(c)) = (next_sh, ui.conn.borrow().clone()) {
                    let bn_c = bn.clone();
                    glib::MainContext::default().spawn_local(async move {
                        set_player_property(&c, &bn_c, "Shuffle", Value::from(sh)).await;
                    });
                }
            });
        }
        {
            let ui_w = Rc::downgrade(ui);
            let bn = bus_name;
            loop_btn.connect_clicked(move |_| {
                let Some(ui) = ui_w.upgrade() else {
                    return;
                };
                let next_lp = {
                    let s = ui.store.borrow();
                    s.players
                        .iter()
                        .find(|p| p.bus_name == bn)
                        .and_then(|p| {
                            p.loop_status.as_deref().map(|st| match st {
                                "None" => "Playlist".to_string(),
                                "Playlist" => "Track".to_string(),
                                _ => "None".to_string(),
                            })
                        })
                };
                if let (Some(lp), Some(c)) = (next_lp, ui.conn.borrow().clone()) {
                    let bn_c = bn.clone();
                    glib::MainContext::default().spawn_local(async move {
                        set_player_property(&c, &bn_c, "LoopStatus", Value::from(lp.as_str()))
                            .await;
                    });
                }
            });
        }

        Rc::new(Self {
            root,
            player_pill,
            status_badge,
            art_frame,
            art_picture,
            title_lbl,
            subtitle_lbl,
            seek_bar,
            shuffle_btn,
            prev_btn,
            play_btn,
            next_btn,
            loop_btn,
            vol_divider,
            vol_row,
            art_req_id: Rc::new(RefCell::new(0)),
            current_art_key: Rc::new(RefCell::new(String::new())),
            art_loading_key: Rc::new(RefCell::new(None)),
        })
    }

    fn update(
        self: &Rc<Self>,
        p: &PlayerState,
        matched_streams: &[SinkInput],
        art_cache: &Rc<RefCell<ArtCache>>,
    ) {
        self.player_pill
            .set_text(&format!("{}  {}", p.player_icon(), p.identity));
        self.title_lbl.set_text(&p.display_title());
        self.subtitle_lbl.set_text(&p.display_subtitle());

        let is_playing = p.status == PlaybackStatus::Playing;
        if is_playing {
            self.status_badge.set_text("Playing");
            self.status_badge.add_css_class("playing");
            self.play_btn.set_label("󰏤");
            self.play_btn.remove_css_class("paused");
        } else {
            self.status_badge
                .set_text(if p.status == PlaybackStatus::Paused {
                    "Paused"
                } else {
                    "Stopped"
                });
            self.status_badge.remove_css_class("playing");
            self.play_btn.set_label("󰐊");
            self.play_btn.add_css_class("paused");
        }

        self.prev_btn.set_sensitive(p.can_go_previous);
        self.next_btn.set_sensitive(p.can_go_next);
        self.play_btn.set_sensitive(p.can_play || p.can_pause);

        if let Some(sh) = p.shuffle {
            self.shuffle_btn.set_visible(true);
            if sh {
                self.shuffle_btn.add_css_class("active");
            } else {
                self.shuffle_btn.remove_css_class("active");
            }
        } else {
            self.shuffle_btn.set_visible(false);
        }

        if let Some(lp) = &p.loop_status {
            self.loop_btn.set_visible(true);
            match lp.as_str() {
                "Track" => {
                    self.loop_btn.set_label("󰑘");
                    self.loop_btn.add_css_class("active");
                }
                "Playlist" => {
                    self.loop_btn.set_label("󰑖");
                    self.loop_btn.add_css_class("active");
                }
                _ => {
                    self.loop_btn.set_label("󰑖");
                    self.loop_btn.remove_css_class("active");
                }
            }
        } else {
            self.loop_btn.set_visible(false);
        }

        self.seek_bar.update_track(
            is_playing,
            p.can_seek,
            p.length_us,
            p.current_position_us(),
            p.rate,
        );

        let has_audio = !matched_streams.is_empty();
        self.vol_divider.set_visible(has_audio);
        self.vol_row.sync_streams(matched_streams);

        self.update_album_art(&p.art_url, art_cache);
    }

    fn invalidate_art(&self) {
        *self.current_art_key.borrow_mut() = String::new();
        *self.art_loading_key.borrow_mut() = None;
        *self.art_req_id.borrow_mut() += 1;
    }

    fn update_album_art(self: &Rc<Self>, url: &str, art_cache: &Rc<RefCell<ArtCache>>) {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            *self.current_art_key.borrow_mut() = String::new();
            *self.art_loading_key.borrow_mut() = None;
            *self.art_req_id.borrow_mut() += 1;
            self.art_picture.set_paintable(Option::<&gdk::Texture>::None);
            self.art_frame.set_visible(false);
            return;
        }

        let Some(cache_key) = compute_cache_key(trimmed) else {
            *self.current_art_key.borrow_mut() = String::new();
            *self.art_loading_key.borrow_mut() = None;
            *self.art_req_id.borrow_mut() += 1;
            self.art_picture.set_paintable(Option::<&gdk::Texture>::None);
            self.art_frame.set_visible(false);
            return;
        };

        if self.current_art_key.borrow().as_str() == cache_key && self.art_frame.is_visible() {
            return;
        }
        if self.art_loading_key.borrow().as_deref() == Some(cache_key.as_str()) {
            return;
        }

        if let Some(cached) = art_cache.borrow_mut().get(&cache_key) {
            *self.art_loading_key.borrow_mut() = None;
            *self.current_art_key.borrow_mut() = cache_key;
            self.art_picture.set_paintable(Some(&cached));
            self.art_frame.set_visible(true);
            return;
        }

        *self.current_art_key.borrow_mut() = cache_key.clone();
        *self.art_loading_key.borrow_mut() = Some(cache_key);

        let req_id = {
            let mut id = self.art_req_id.borrow_mut();
            *id += 1;
            *id
        };

        let url_owned = trimmed.to_string();
        let (tx, rx) = futures_channel::oneshot::channel();
        std::thread::spawn(move || {
            let mut decoded = load_art_blocking(&url_owned);
            if decoded.is_none() && local_path_from_url(&url_owned).is_some() {
                std::thread::sleep(Duration::from_millis(300));
                decoded = load_art_blocking(&url_owned);
            }
            let _ = tx.send(decoded);
        });

        let card_c = self.clone();
        let cache_c = art_cache.clone();
        glib::MainContext::default().spawn_local(async move {
            let result = rx.await.ok().flatten();
            if *card_c.art_req_id.borrow() != req_id {
                return;
            }
            *card_c.art_loading_key.borrow_mut() = None;
            match result {
                Some(decoded) => {
                    let key = decoded.cache_key.clone();
                    let tex: gdk::Texture = decoded.into_texture().upcast();
                    cache_c.borrow_mut().insert(key.clone(), tex.clone());
                    *card_c.current_art_key.borrow_mut() = key;
                    card_c.art_picture.set_paintable(Some(&tex));
                    card_c.art_frame.set_visible(true);
                }
                None => {
                    *card_c.current_art_key.borrow_mut() = String::new();
                    card_c.art_picture.set_paintable(Option::<&gdk::Texture>::None);
                    card_c.art_frame.set_visible(false);
                }
            }
        });
    }

    fn set_popup_visible(&self, visible: bool) {
        self.seek_bar.set_popup_visible(visible);
    }

    fn stop(&self) {
        self.seek_bar.set_popup_visible(false);
        self.vol_row.stop();
    }
}

struct OtherAudioRow {
    root: gtk4::Box,
    title_lbl: gtk4::Label,
    vol_row: VolumeRow,
}

impl OtherAudioRow {
    fn new() -> Rc<Self> {
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
        let title_lbl = gtk4::Label::new(Some(""));
        title_lbl.add_css_class("music-title");
        title_lbl.set_xalign(0.0);
        title_lbl.set_ellipsize(pango::EllipsizeMode::End);
        title_lbl.set_max_width_chars(32);
        root.append(&title_lbl);

        let vol_row = VolumeRow::new();
        root.append(&vol_row.container);

        Rc::new(Self {
            root,
            title_lbl,
            vol_row,
        })
    }

    fn update(&self, s: &SinkInput) {
        self.title_lbl.set_text(&s.display_label());
        self.vol_row.sync_streams(std::slice::from_ref(s));
    }

    fn stop(&self) {
        self.vol_row.stop();
    }
}

// ── Main GTK4 + Layer-Shell Popup UI ─────────────────────────────────────────

struct MusicUi {
    window: gtk4::ApplicationWindow,
    header_count: gtk4::Label,
    refresh_btn: gtk4::Button,
    empty_box: gtk4::Box,
    scroll_win: gtk4::ScrolledWindow,
    players_box: gtk4::Box,
    other_section_lbl: gtk4::Label,
    other_card: gtk4::Box,
    other_list_box: gtk4::Box,
    store: Rc<RefCell<MprisStore>>,
    conn: Rc<RefCell<Option<Connection>>>,
    art_cache: Rc<RefCell<ArtCache>>,
    streams: Rc<RefCell<Vec<SinkInput>>>,
    player_cards: Rc<RefCell<HashMap<String, Rc<PlayerCard>>>>,
    player_order: Rc<RefCell<Vec<String>>>,
    other_rows: Rc<RefCell<HashMap<u32, Rc<OtherAudioRow>>>>,
    other_order: Rc<RefCell<Vec<u32>>>,
    pactl_watcher: Rc<RefCell<Option<PactlWatcher>>>,
    pactl_debounce: Rc<RefCell<Option<glib::SourceId>>>,
    visible_sync_timer: Rc<RefCell<Option<glib::SourceId>>>,
    retry_gens: Rc<RefCell<HashMap<String, u64>>>,
    refresh_gen: Rc<RefCell<u64>>,
    nudging_players: Rc<RefCell<bool>>,
}

impl MusicUi {
    fn build(app: &gtk4::Application) -> Rc<Self> {
        let window = gtk4::ApplicationWindow::builder()
            .application(app)
            .title("Media & Audio")
            .build();
        window.add_css_class("music-window");

        window.init_layer_shell();
        window.set_namespace(Some("ironbar-music"));
        window.set_layer(Layer::Overlay);
        window.set_exclusive_zone(-1);
        window.set_anchor(Edge::Top, true);
        window.set_anchor(Edge::Bottom, true);
        window.set_anchor(Edge::Left, true);
        window.set_anchor(Edge::Right, true);
        window.set_keyboard_mode(KeyboardMode::OnDemand);

        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        root.set_hexpand(true);
        root.set_vexpand(true);
        root.add_css_class("music-backdrop");

        let card = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        card.set_halign(gtk4::Align::Start);
        card.set_valign(gtk4::Align::Start);
        card.set_margin_top(40);
        card.set_margin_start(180);
        card.set_size_request(406, -1);
        card.add_css_class("music-popup");

        root.append(&card);
        window.set_child(Some(&root));

        // Header Row
        let header = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        header.add_css_class("music-header");
        header.set_valign(gtk4::Align::Center);

        let hdr_title = gtk4::Label::new(Some("󰎈  Media & Audio"));
        hdr_title.add_css_class("music-header-title");
        hdr_title.set_xalign(0.0);
        header.append(&hdr_title);

        let header_count = gtk4::Label::new(Some(""));
        header_count.add_css_class("music-header-count");
        header_count.set_visible(false);
        header.append(&header_count);

        let spacer = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        header.append(&spacer);

        let refresh_btn = gtk4::Button::with_label("󰑐");
        refresh_btn.add_css_class("music-icon-btn");
        refresh_btn.set_tooltip_text(Some("Refresh players, album art & audio (F5 / Ctrl+R)"));
        header.append(&refresh_btn);

        let pavu_btn = gtk4::Button::with_label("󰒓");
        pavu_btn.add_css_class("music-icon-btn");
        pavu_btn.set_tooltip_text(Some("Open Sound Settings (pavucontrol)"));
        header.append(&pavu_btn);
        card.append(&header);

        // Empty State Card
        let empty_box = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        empty_box.add_css_class("music-card");
        let empty_icon = gtk4::Label::new(Some("󰝚"));
        empty_icon.add_css_class("music-empty-icon");
        empty_icon.set_halign(gtk4::Align::Center);
        empty_box.append(&empty_icon);
        let empty_title = gtk4::Label::new(Some("No active media"));
        empty_title.add_css_class("music-title");
        empty_title.set_halign(gtk4::Align::Center);
        empty_box.append(&empty_title);
        let empty_sub = gtk4::Label::new(Some("Play music or video in any app"));
        empty_sub.add_css_class("music-subtitle");
        empty_sub.set_halign(gtk4::Align::Center);
        empty_box.append(&empty_sub);
        card.append(&empty_box);

        // Scrollable Multi-Source Body (wheel-scrollable without visible scrollbar)
        let scroll_win = gtk4::ScrolledWindow::new();
        scroll_win.add_css_class("music-scroll");
        scroll_win.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::External);
        scroll_win.set_max_content_height(560);
        scroll_win.set_propagate_natural_height(true);
        scroll_win.set_visible(false);

        let stack_body = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        stack_body.set_margin_bottom(2);

        let players_box = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        stack_body.append(&players_box);

        let other_section_lbl = gtk4::Label::new(Some("OTHER AUDIO"));
        other_section_lbl.add_css_class("music-section-title");
        other_section_lbl.set_xalign(0.0);
        other_section_lbl.set_visible(false);
        stack_body.append(&other_section_lbl);

        let other_card = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        other_card.add_css_class("music-card");
        other_card.set_visible(false);
        let other_list_box = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        other_card.append(&other_list_box);
        stack_body.append(&other_card);

        scroll_win.set_child(Some(&stack_body));
        card.append(&scroll_win);

        let ui = Rc::new(Self {
            window,
            header_count,
            refresh_btn: refresh_btn.clone(),
            empty_box,
            scroll_win,
            players_box,
            other_section_lbl,
            other_card,
            other_list_box,
            store: Rc::new(RefCell::new(MprisStore::new())),
            conn: Rc::new(RefCell::new(None)),
            art_cache: Rc::new(RefCell::new(ArtCache::new())),
            streams: Rc::new(RefCell::new(Vec::new())),
            player_cards: Rc::new(RefCell::new(HashMap::new())),
            player_order: Rc::new(RefCell::new(Vec::new())),
            other_rows: Rc::new(RefCell::new(HashMap::new())),
            other_order: Rc::new(RefCell::new(Vec::new())),
            pactl_watcher: Rc::new(RefCell::new(None)),
            pactl_debounce: Rc::new(RefCell::new(None)),
            visible_sync_timer: Rc::new(RefCell::new(None)),
            retry_gens: Rc::new(RefCell::new(HashMap::new())),
            refresh_gen: Rc::new(RefCell::new(0)),
            nudging_players: Rc::new(RefCell::new(false)),
        });

        // Manual refresh (purge caches, re-discover MPRIS & PipeWire streams, reload art)
        {
            let ui_ref = ui.clone();
            refresh_btn.connect_clicked(move |_| {
                ui_ref.force_refresh();
            });
        }

        // Open pavucontrol
        {
            let ui_pavu = ui.clone();
            pavu_btn.connect_clicked(move |_| {
                ui_pavu.hide_popup();
                let _ = Command::new("pavucontrol")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
            });
        }

        // Click outside card -> hide
        {
            let ui_click = ui.clone();
            let card_ref = card.clone();
            let root_ref = root.clone();
            let click = gtk4::GestureClick::new();
            click.set_button(0);
            click.connect_pressed(move |_g, _n, x, y| {
                if let Some(bounds) = card_ref.compute_bounds(&root_ref) {
                    let pt = graphene::Point::new(x as f32, y as f32);
                    if !bounds.contains_point(&pt) {
                        ui_click.hide_popup();
                    }
                }
            });
            root.add_controller(click);
        }

        // Escape -> hide; F5 / Ctrl+R -> manual refresh
        {
            let ui_key = ui.clone();
            let key_ctrl = gtk4::EventControllerKey::new();
            key_ctrl.connect_key_pressed(move |_c, keyval, _code, state| {
                if keyval == gdk::Key::Escape {
                    ui_key.hide_popup();
                    return glib::Propagation::Stop;
                }
                if keyval == gdk::Key::F5
                    || (state.contains(gdk::ModifierType::CONTROL_MASK)
                        && (keyval == gdk::Key::r || keyval == gdk::Key::R))
                {
                    ui_key.force_refresh();
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
            ui.window.add_controller(key_ctrl);
        }

        ui
    }

    fn attach_dbus_listeners(self: &Rc<Self>, c: Connection) {
        let ui_ev = self.clone();
        let c_ev = c.clone();
        glib::MainContext::default().spawn_local(async move {
            start_signal_listeners(c, move |event| {
                let ui_inner = ui_ev.clone();
                let c_inner = c_ev.clone();
                glib::MainContext::default().spawn_local(async move {
                    let outcome = apply_mpris_event(&c_inner, &ui_inner.store, event).await;
                    if outcome.changed {
                        if outcome.track_changed {
                            if let Some(bn) = &outcome.bus_name {
                                if let Some(card) = ui_inner.player_cards.borrow().get(bn) {
                                    card.seek_bar.clear_seek_suppression();
                                }
                            }
                        }
                        ui_inner.render(false);
                        if ui_inner.window.is_visible() {
                            if let Some(bn) = outcome.bus_name {
                                if outcome.track_changed || outcome.needs_length_retry {
                                    ui_inner.schedule_settle_refreshes(bn);
                                }
                            }
                        }
                    }
                });
            })
            .await;
        });
    }

    fn start_dbus(self: &Rc<Self>) {
        let ui = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let Ok(c) = Connection::session().await else {
                ui.render(false);
                return;
            };
            *ui.conn.borrow_mut() = Some(c.clone());
            {
                let mut s = ui.store.borrow_mut();
                discover_all_players(&c, &mut s).await;
            }
            ui.render(true);
            ui.attach_dbus_listeners(c);
        });
    }

    fn reset_all_widgets(self: &Rc<Self>) {
        for (_, c) in self.player_cards.borrow_mut().drain() {
            c.stop();
            self.players_box.remove(&c.root);
        }
        self.player_order.borrow_mut().clear();

        for (_, r) in self.other_rows.borrow_mut().drain() {
            r.stop();
            self.other_list_box.remove(&r.root);
        }
        self.other_order.borrow_mut().clear();

        self.art_cache.borrow_mut().clear();
        if let Some(id) = self.visible_sync_timer.borrow_mut().take() {
            id.remove();
        }
        if self.window.is_visible() {
            self.stop_pactl_watcher();
            self.start_pactl_watcher();
        }
    }

    fn force_refresh(self: &Rc<Self>) {
        let my_gen = {
            let mut g = self.refresh_gen.borrow_mut();
            *g += 1;
            *g
        };
        self.refresh_btn.add_css_class("refreshing");

        // Cancel pending settle retries and invalidate all cached/in-flight album art & seek clamps
        for gen_val in self.retry_gens.borrow_mut().values_mut() {
            *gen_val += 1;
        }
        self.art_cache.borrow_mut().clear();
        for card in self.player_cards.borrow().values() {
            card.invalidate_art();
            card.seek_bar.clear_seek_suppression();
        }

        let (streams_tx, streams_rx) = futures_channel::oneshot::channel();
        std::thread::spawn(move || {
            let list = list_sink_inputs_blocking();
            let _ = streams_tx.send(list);
        });

        let ui = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let started = Instant::now();

            let conn_opt = match ui.conn.borrow().clone() {
                Some(c) => Some(c),
                None => match Connection::session().await {
                    Ok(c) => {
                        *ui.conn.borrow_mut() = Some(c.clone());
                        ui.attach_dbus_listeners(c.clone());
                        Some(c)
                    }
                    Err(_) => None,
                },
            };

            if let Some(c) = conn_opt {
                let prev_selected = ui.store.borrow().selected_bus.clone();
                let mut fresh_store = MprisStore::new();
                discover_all_players(&c, &mut fresh_store).await;

                // Recover browsers/players (e.g. Firefox + YouTube Music) whose MPRIS Position/Length
                // got stuck at 0 / --:-- until a Seek(0) or Pause->Play forces UpdatePositionState().
                let stuck_buses: Vec<String> = fresh_store
                    .players
                    .iter()
                    .filter(|p| p.status == PlaybackStatus::Playing && p.length_us <= 0)
                    .map(|p| p.bus_name.clone())
                    .collect();

                if !stuck_buses.is_empty() && !*ui.nudging_players.borrow() {
                    *ui.nudging_players.borrow_mut() = true;

                    // Pass 1: non-disruptive Seek(0) ping
                    for bn in &stuck_buses {
                        call_seek_delta(&c, bn, 0).await;
                    }
                    glib::timeout_future(Duration::from_millis(120)).await;
                    for bn in &stuck_buses {
                        if let Some(updated) = fetch_player_state(&c, bn).await {
                            fresh_store.upsert_player(updated, None);
                        }
                    }

                    // Pass 2: Pause -> Play pulse for players still reporting length_us <= 0
                    let still_stuck: Vec<String> = fresh_store
                        .players
                        .iter()
                        .filter(|p| {
                            stuck_buses.contains(&p.bus_name)
                                && p.status == PlaybackStatus::Playing
                                && p.length_us <= 0
                                && p.can_pause
                                && p.can_play
                        })
                        .map(|p| p.bus_name.clone())
                        .collect();

                    if !still_stuck.is_empty() {
                        for bn in &still_stuck {
                            call_player_method(&c, bn, "Pause").await;
                        }
                        glib::timeout_future(Duration::from_millis(120)).await;
                        // Always resume playback regardless of refresh_gen so audio is never left paused
                        for bn in &still_stuck {
                            call_player_method(&c, bn, "Play").await;
                        }
                        glib::timeout_future(Duration::from_millis(260)).await;
                        for bn in &still_stuck {
                            if let Some(updated) = fetch_player_state(&c, bn).await {
                                fresh_store.upsert_player(updated, None);
                            }
                        }
                    }

                    *ui.nudging_players.borrow_mut() = false;
                }

                // For playing sources that already have length_us > 0, send a single non-disruptive Seek(0)
                // nudge so browsers that respond to Seek(0) report fresh live Position before merging.
                let ping_buses: Vec<String> = fresh_store
                    .players
                    .iter()
                    .filter(|p| {
                        p.status == PlaybackStatus::Playing
                            && p.length_us > 0
                            && !stuck_buses.contains(&p.bus_name)
                    })
                    .map(|p| p.bus_name.clone())
                    .collect();
                if !ping_buses.is_empty() {
                    for bn in &ping_buses {
                        call_seek_delta(&c, bn, 0).await;
                    }
                    glib::timeout_future(Duration::from_millis(100)).await;
                    for bn in &ping_buses {
                        if let Some(updated) = fetch_player_state(&c, bn).await {
                            fresh_store.upsert_player(updated, None);
                        }
                    }
                }

                // Merge against prior store state so frozen-Position players keep their working local clock
                {
                    let prev_store = ui.store.borrow();
                    for fp in &mut fresh_store.players {
                        if let Some(prev) = prev_store.players.iter().find(|p| p.bus_name == fp.bus_name) {
                            let mut merged = prev.clone();
                            merged.merge_fresh(fp.clone());
                            *fp = merged;
                        }
                    }
                }

                if let Some(sel) = prev_selected {
                    if fresh_store.players.iter().any(|p| p.bus_name == sel) {
                        fresh_store.selected_bus = Some(sel);
                    }
                }
                *ui.store.borrow_mut() = fresh_store;
            }

            if let Ok(list) = streams_rx.await {
                *ui.streams.borrow_mut() = list;
            }

            if *ui.refresh_gen.borrow() == my_gen {
                // Full clean widget rebuild in the same GTK frame (no empty-state flicker)
                ui.reset_all_widgets();
                ui.render(true);

                if ui.window.is_visible() {
                    let missing_buses: Vec<String> = ui
                        .store
                        .borrow()
                        .players
                        .iter()
                        .filter(|p| p.status == PlaybackStatus::Playing && p.length_us <= 0)
                        .map(|p| p.bus_name.clone())
                        .collect();
                    for bn in missing_buses {
                        ui.schedule_settle_refreshes(bn);
                    }
                }
            }

            let elapsed = started.elapsed();
            let min_feedback = Duration::from_millis(250);
            if elapsed < min_feedback {
                glib::timeout_future(min_feedback - elapsed).await;
            }
            if *ui.refresh_gen.borrow() == my_gen {
                ui.refresh_btn.remove_css_class("refreshing");
            }
        });
    }

    fn perform_seek(self: &Rc<Self>, bus_name: &str, pos_us: i64) {
        let target = {
            let mut s = self.store.borrow_mut();
            let Some(p) = s.players.iter_mut().find(|p| p.bus_name == bus_name) else {
                return;
            };
            let prev_pos = p.current_position_us();
            p.base_position_us = pos_us;
            p.position_updated_at = Instant::now();
            p.last_dbus_pos_us = Some(pos_us);
            (p.bus_name.clone(), p.track_id.clone(), prev_pos)
        };
        let Some(c) = self.conn.borrow().clone() else {
            return;
        };
        let ui = self.clone();
        glib::MainContext::default().spawn_local(async move {
            seek_player_to(&c, &target.0, target.1.as_deref(), pos_us, target.2).await;
            glib::timeout_future(Duration::from_millis(520)).await;
            if ui.window.is_visible() {
                ui.refresh_player_full(target.0);
            }
        });
    }

    fn invoke_player(self: &Rc<Self>, bus_name: &str, method: &'static str, is_track_switch: bool) {
        let Some(c) = self.conn.borrow().clone() else {
            return;
        };
        if is_track_switch {
            if let Some(card) = self.player_cards.borrow().get(bus_name) {
                card.seek_bar.clear_seek_suppression();
            }
        }
        let bn = bus_name.to_string();
        let ui = self.clone();
        glib::MainContext::default().spawn_local(async move {
            call_player_method(&c, &bn, method).await;
            ui.schedule_settle_refreshes(bn);
            ui.refresh_streams_async();
        });
    }

    fn schedule_settle_refreshes(self: &Rc<Self>, bus_name: String) {
        let generation = {
            let mut gens = self.retry_gens.borrow_mut();
            let next = gens.get(&bus_name).copied().unwrap_or(0) + 1;
            gens.insert(bus_name.clone(), next);
            next
        };
        let ui = self.clone();
        glib::MainContext::default().spawn_local(async move {
            for delay_ms in [350u64, 750, 1300] {
                glib::timeout_future(Duration::from_millis(delay_ms)).await;
                if ui.retry_gens.borrow().get(&bus_name).copied() != Some(generation)
                    || !ui.window.is_visible()
                {
                    return;
                }
                if delay_ms == 750 {
                    let missing_len = ui
                        .store
                        .borrow()
                        .players
                        .iter()
                        .find(|p| p.bus_name == bus_name)
                        .map(|p| p.length_us <= 0 && p.status == PlaybackStatus::Playing)
                        .unwrap_or(false);
                    if missing_len {
                        if let Some(c) = ui.conn.borrow().clone() {
                            call_seek_delta(&c, &bus_name, 0).await;
                            glib::timeout_future(Duration::from_millis(100)).await;
                            if ui.retry_gens.borrow().get(&bus_name).copied() != Some(generation)
                                || !ui.window.is_visible()
                            {
                                return;
                            }
                        }
                    }
                }
                ui.refresh_player_full(bus_name.clone());
                ui.refresh_streams_async();
                let still_missing_len = ui
                    .store
                    .borrow()
                    .players
                    .iter()
                    .find(|p| p.bus_name == bus_name)
                    .map(|p| p.length_us <= 0 && p.status == PlaybackStatus::Playing)
                    .unwrap_or(false);
                if delay_ms >= 750 && !still_missing_len {
                    return;
                }
            }
        });
    }

    fn refresh_player_full(self: &Rc<Self>, bus_name: String) {
        let Some(c) = self.conn.borrow().clone() else {
            return;
        };
        let ui = self.clone();
        glib::MainContext::default().spawn_local(async move {
            if let Some(fresh) = fetch_player_state(&c, &bus_name).await {
                {
                    let mut s = ui.store.borrow_mut();
                    if let Some(p) = s.players.iter_mut().find(|p| p.bus_name == bus_name) {
                        p.merge_fresh(fresh);
                    }
                }
                ui.render(false);
            }
        });
    }

    fn refresh_all_players_full(self: &Rc<Self>, reorder: bool) {
        let Some(c) = self.conn.borrow().clone() else {
            self.render(reorder);
            return;
        };
        let buses: Vec<String> = self
            .store
            .borrow()
            .players
            .iter()
            .map(|p| p.bus_name.clone())
            .collect();
        let ui = self.clone();
        glib::MainContext::default().spawn_local(async move {
            for bn in buses {
                if let Some(fresh) = fetch_player_state(&c, &bn).await {
                    let mut s = ui.store.borrow_mut();
                    if let Some(p) = s.players.iter_mut().find(|p| p.bus_name == bn) {
                        p.merge_fresh(fresh);
                    }
                }
            }
            ui.render(reorder);
        });
    }

    fn refresh_streams_async(self: &Rc<Self>) {
        let (tx, rx) = futures_channel::oneshot::channel();
        std::thread::spawn(move || {
            let list = list_sink_inputs_blocking();
            let _ = tx.send(list);
        });
        let ui = self.clone();
        glib::MainContext::default().spawn_local(async move {
            if let Ok(list) = rx.await {
                *ui.streams.borrow_mut() = list;
                if ui.window.is_visible() {
                    ui.render(false);
                }
            }
        });
    }

    fn start_pactl_watcher(self: &Rc<Self>) {
        if self.pactl_watcher.borrow().is_some() {
            return;
        }
        let (tx, mut rx) = futures_channel::mpsc::unbounded::<()>();
        let ui_weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            while rx.next().await.is_some() {
                let Some(ui) = ui_weak.upgrade() else {
                    break;
                };
                if !ui.window.is_visible() || ui.pactl_debounce.borrow().is_some() {
                    continue;
                }
                let ui_c = ui.clone();
                let id = glib::timeout_add_local(Duration::from_millis(80), move || {
                    *ui_c.pactl_debounce.borrow_mut() = None;
                    if ui_c.window.is_visible() {
                        ui_c.refresh_streams_async();
                    }
                    glib::ControlFlow::Break
                });
                *ui.pactl_debounce.borrow_mut() = Some(id);
            }
        });
        let watcher = PactlWatcher::start(move || {
            let _ = tx.unbounded_send(());
        });
        *self.pactl_watcher.borrow_mut() = Some(watcher);
    }

    fn stop_pactl_watcher(&self) {
        if let Some(id) = self.pactl_debounce.borrow_mut().take() {
            id.remove();
        }
        if let Some(w) = self.pactl_watcher.borrow_mut().take() {
            w.stop();
        }
    }

    fn sync_visible_timer(self: &Rc<Self>, should_run: bool) {
        if !should_run {
            if let Some(id) = self.visible_sync_timer.borrow_mut().take() {
                id.remove();
            }
            return;
        }
        if self.visible_sync_timer.borrow().is_some() {
            return;
        }
        let ui = self.clone();
        let id = glib::timeout_add_local(Duration::from_millis(2500), move || {
            if !ui.window.is_visible() {
                *ui.visible_sync_timer.borrow_mut() = None;
                return glib::ControlFlow::Break;
            }
            let any_playing = ui
                .store
                .borrow()
                .players
                .iter()
                .any(|p| p.status == PlaybackStatus::Playing);
            if !any_playing {
                *ui.visible_sync_timer.borrow_mut() = None;
                return glib::ControlFlow::Break;
            }
            ui.refresh_all_players_full(false);
            glib::ControlFlow::Continue
        });
        *self.visible_sync_timer.borrow_mut() = Some(id);
    }

    fn show_popup(self: &Rc<Self>) {
        for card in self.player_cards.borrow().values() {
            card.seek_bar.clear_seek_suppression();
        }
        self.render(true);
        self.refresh_all_players_full(true);
        self.refresh_streams_async();
        self.start_pactl_watcher();
        self.window.present();
        for card in self.player_cards.borrow().values() {
            card.set_popup_visible(true);
        }
        let any_playing = self
            .store
            .borrow()
            .players
            .iter()
            .any(|p| p.status == PlaybackStatus::Playing);
        self.sync_visible_timer(any_playing);
    }

    fn hide_popup(&self) {
        for card in self.player_cards.borrow().values() {
            card.set_popup_visible(false);
        }
        self.stop_pactl_watcher();
        if let Some(id) = self.visible_sync_timer.borrow_mut().take() {
            id.remove();
        }
        self.window.set_visible(false);
    }

    fn shutdown(&self) {
        self.hide_popup();
        for card in self.player_cards.borrow_mut().drain() {
            card.1.stop();
        }
        for row in self.other_rows.borrow_mut().drain() {
            row.1.stop();
        }
    }

    fn render(self: &Rc<Self>, allow_reorder: bool) {
        let sorted_players = self.store.borrow().sorted_players();
        let streams = self.streams.borrow().clone();
        let (matched_by_bus, unmatched_streams) = match_streams(&sorted_players, &streams);

        let total_sources = sorted_players.len() + unmatched_streams.len();
        if total_sources > 0 {
            self.header_count.set_text(&if total_sources == 1 {
                "1 source".to_string()
            } else {
                format!("{total_sources} sources")
            });
            self.header_count.set_visible(true);
        } else {
            self.header_count.set_visible(false);
        }

        if total_sources == 0 {
            self.empty_box.set_visible(true);
            self.scroll_win.set_visible(false);
            self.sync_visible_timer(false);
            // Clean up stale cards if all players disappeared
            for (_, c) in self.player_cards.borrow_mut().drain() {
                c.stop();
                self.players_box.remove(&c.root);
            }
            self.player_order.borrow_mut().clear();
            for (_, r) in self.other_rows.borrow_mut().drain() {
                r.stop();
                self.other_list_box.remove(&r.root);
            }
            self.other_order.borrow_mut().clear();
            return;
        }

        self.empty_box.set_visible(false);
        self.scroll_win.set_visible(true);

        // Compute target player order:
        // Re-sort (Playing first) on popup open; keep existing order stable while open so cards
        // never jump out from under the cursor while interacting!
        let live_set: HashSet<String> = sorted_players.iter().map(|p| p.bus_name.clone()).collect();
        let target_order: Vec<String> = if allow_reorder || self.player_order.borrow().is_empty() {
            sorted_players.iter().map(|p| p.bus_name.clone()).collect()
        } else {
            let mut kept: Vec<String> = self
                .player_order
                .borrow()
                .iter()
                .filter(|b| live_set.contains(*b))
                .cloned()
                .collect();
            for p in &sorted_players {
                if !kept.contains(&p.bus_name) {
                    kept.push(p.bus_name.clone());
                }
            }
            kept
        };

        // Remove disappeared player cards
        {
            let mut cards = self.player_cards.borrow_mut();
            let to_remove: Vec<String> = cards
                .keys()
                .filter(|k| !live_set.contains(*k))
                .cloned()
                .collect();
            for k in to_remove {
                if let Some(c) = cards.remove(&k) {
                    c.stop();
                    self.players_box.remove(&c.root);
                }
            }
        }

        // Create missing cards & apply order without recreating active cards
        let order_changed = *self.player_order.borrow() != target_order;
        let is_vis = self.window.is_visible();
        {
            let mut cards = self.player_cards.borrow_mut();
            for bn in &target_order {
                if !cards.contains_key(bn) {
                    let c = PlayerCard::new(bn.clone(), self);
                    self.players_box.append(&c.root);
                    cards.insert(bn.clone(), c);
                }
            }
            if order_changed {
                let mut prev_widget: Option<gtk4::Box> = None;
                for bn in &target_order {
                    if let Some(c) = cards.get(bn) {
                        self.players_box
                            .reorder_child_after(&c.root, prev_widget.as_ref());
                        prev_widget = Some(c.root.clone());
                    }
                }
            }
        }
        *self.player_order.borrow_mut() = target_order;

        // Update each player card in-place, then ensure visibility/tick state matches actual track data
        let by_bus: HashMap<&str, &PlayerState> = sorted_players
            .iter()
            .map(|p| (p.bus_name.as_str(), p))
            .collect();
        {
            let cards = self.player_cards.borrow();
            for (bn, card) in cards.iter() {
                if let Some(p) = by_bus.get(bn.as_str()) {
                    let s_slice = matched_by_bus
                        .get(bn)
                        .map(|v| v.as_slice())
                        .unwrap_or(&[]);
                    card.update(p, s_slice, &self.art_cache);
                    card.set_popup_visible(is_vis);
                }
            }
        }

        // Update unmatched "OTHER AUDIO" rows in-place
        let other_ids: Vec<u32> = unmatched_streams.iter().map(|s| s.index).collect();
        let other_set: HashSet<u32> = other_ids.iter().copied().collect();
        {
            let mut rows = self.other_rows.borrow_mut();
            let to_remove: Vec<u32> = rows
                .keys()
                .filter(|k| !other_set.contains(*k))
                .copied()
                .collect();
            for id in to_remove {
                if let Some(r) = rows.remove(&id) {
                    r.stop();
                    self.other_list_box.remove(&r.root);
                }
            }
            for s in &unmatched_streams {
                let row = rows.entry(s.index).or_insert_with(|| {
                    let r = OtherAudioRow::new();
                    self.other_list_box.append(&r.root);
                    r
                });
                row.update(s);
            }
        }
        *self.other_order.borrow_mut() = other_ids;

        let show_other = !unmatched_streams.is_empty();
        self.other_section_lbl.set_visible(show_other);
        self.other_card.set_visible(show_other);

        let any_playing = sorted_players
            .iter()
            .any(|p| p.status == PlaybackStatus::Playing);
        self.sync_visible_timer(self.window.is_visible() && any_playing);
    }
}

fn load_css() {
    let path = css_path();
    if !path.exists() {
        return;
    }
    let provider = gtk4::CssProvider::new();
    provider.load_from_path(&path);
    if let Some(display) = gdk::Display::default() {
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_USER,
        );
    }
}

fn run_gui_app() -> i32 {
    let app = gtk4::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();

    let hold_guard: Rc<RefCell<Option<gio::ApplicationHoldGuard>>> = Rc::new(RefCell::new(None));
    let ui_slot: Rc<RefCell<Option<Rc<MusicUi>>>> = Rc::new(RefCell::new(None));

    {
        let hold_guard = hold_guard.clone();
        let ui_slot = ui_slot.clone();
        app.connect_startup(move |app| {
            if hold_guard.borrow().is_none() {
                *hold_guard.borrow_mut() = Some(app.hold());
            }
            load_css();
            let ui = MusicUi::build(app);
            ui.start_dbus();
            *ui_slot.borrow_mut() = Some(ui);

            let app_sig1 = app.clone();
            let ui_sig1 = ui_slot.clone();
            glib::unix_signal_add_local(libc::SIGTERM, move || {
                if let Some(u) = ui_sig1.borrow().as_ref() {
                    u.shutdown();
                }
                app_sig1.quit();
                glib::ControlFlow::Break
            });
            let app_sig2 = app.clone();
            let ui_sig2 = ui_slot.clone();
            glib::unix_signal_add_local(libc::SIGINT, move || {
                if let Some(u) = ui_sig2.borrow().as_ref() {
                    u.shutdown();
                }
                app_sig2.quit();
                glib::ControlFlow::Break
            });
        });
    }

    {
        let ui_slot = ui_slot.clone();
        app.connect_activate(move |_app| {
            if let Some(ui) = ui_slot.borrow().as_ref() {
                ui.show_popup();
            }
        });
    }

    {
        let ui_slot = ui_slot.clone();
        let hold_guard = hold_guard.clone();
        app.connect_command_line(move |app, cmdline| {
            let args: Vec<String> = cmdline
                .arguments()
                .into_iter()
                .skip(1)
                .map(|a| a.to_string_lossy().into_owned())
                .collect();

            let action = if args.iter().any(|a| a == "--quit") {
                "quit"
            } else if args.iter().any(|a| a == "--daemon") {
                "daemon"
            } else if args.iter().any(|a| a == "--show") {
                "show"
            } else if args.iter().any(|a| a == "--hide") {
                "hide"
            } else if args.iter().any(|a| a == "--refresh") {
                "refresh"
            } else {
                "toggle"
            };

            if action == "quit" {
                if let Some(ui) = ui_slot.borrow().as_ref() {
                    ui.shutdown();
                }
                hold_guard.borrow_mut().take();
                app.quit();
                return 0.into();
            }

            if let Some(ui) = ui_slot.borrow().as_ref() {
                match action {
                    "daemon" => {}
                    "show" => ui.show_popup(),
                    "hide" => ui.hide_popup(),
                    "refresh" => ui.force_refresh(),
                    _ => {
                        if ui.window.is_visible() {
                            ui.hide_popup();
                        } else {
                            ui.show_popup();
                        }
                    }
                }
            }
            0.into()
        });
    }

    app.run().into()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 2 {
        match args[1].as_str() {
            "watch" => {
                let mode = args.get(2).map(|s| s.as_str()).unwrap_or("bar-icon");
                std::process::exit(run_watch_mode(mode));
            }
            "prev" => std::process::exit(run_control_command("Previous")),
            "play-pause" => std::process::exit(run_control_command("PlayPause")),
            "next" => std::process::exit(run_control_command("Next")),
            _ => {}
        }
    }
    std::process::exit(run_gui_app());
}
