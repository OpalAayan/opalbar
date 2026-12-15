mod art;
mod audio;
mod ipc;
mod mpris;
mod wavy_seek;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use futures_util::future::join_all;
use gtk4::gdk;
use gtk4::gio;
use gtk4::glib;
use gtk4::graphene;
use gtk4::pango;
use gtk4::prelude::*;
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use zbus::Connection;
use zbus::zvariant::Value;

use crate::art::{
    ArtCache, ArtLoadOutcome, ArtLoader, ArtRequest, ArtResponse, fast_memory_key,
    local_path_from_url,
};
use crate::audio::{AudioBackend, SinkInput, VolumeRow, match_streams};
use crate::ipc::{IpcCommand, IpcServer, run_socket_watch, send_command};
use crate::mpris::{
    MprisEvent, MprisStore, PlaybackStatus, PlayerState, call_player_method, call_seek_delta,
    fetch_all_players_parallel, fetch_metadata_and_position, fetch_player_state,
    fetch_position_only, format_bar_icon, format_play_icon, format_tooltip, raise_player,
    resolve_unknown_sender, seek_player_to, set_player_property, start_signal_listeners,
};
use crate::wavy_seek::WavySeekBar;

const APP_ID: &str = "dev.ironbar.music";
const POPUP_WIDTH: i32 = 406;
const DEFAULT_ANCHOR_X: i32 = 265;
const FAILED_ART_RETRY_TTL: Duration = Duration::from_secs(60);
const LOCAL_ART_RESTAT_TTL: Duration = Duration::from_secs(5);

fn css_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(p) = exe
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
        {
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
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("ironbar/scripts/music_widget/music_widget.css");
        }
    }
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join(".config/ironbar/scripts/music_widget/music_widget.css")
}

// ── Hyprland Geometry & Focus Helpers ────────────────────────────────────────

#[derive(serde::Deserialize)]
struct HyprCursor {
    x: i32,
    y: i32,
}

#[derive(serde::Deserialize)]
struct HyprMonitor {
    name: String,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    scale: f64,
    transform: i32,
    focused: bool,
}

impl HyprMonitor {
    fn logical_size(&self) -> (i32, i32) {
        let scale = if self.scale > 0.1 { self.scale } else { 1.0 };
        let lw = (f64::from(self.width) / scale).round() as i32;
        let lh = (f64::from(self.height) / scale).round() as i32;
        if self.transform % 2 == 1 {
            (lh, lw)
        } else {
            (lw, lh)
        }
    }
}

struct PopupPlacement {
    monitor_name: Option<String>,
    anchor_x: Option<i32>,
}

fn hypr_socket_query(cmd: &str) -> Option<Vec<u8>> {
    let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
    let trimmed = sig.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut candidates = Vec::with_capacity(2);
    if let Ok(rt) = std::env::var("XDG_RUNTIME_DIR")
        && !rt.trim().is_empty()
    {
        candidates.push(PathBuf::from(rt).join(format!("hypr/{trimmed}/.socket.sock")));
    }
    candidates.push(PathBuf::from(format!("/tmp/hypr/{trimmed}/.socket.sock")));

    for sock_path in candidates {
        let Ok(mut stream) = UnixStream::connect(&sock_path) else {
            continue;
        };
        let timeout = Some(Duration::from_millis(150));
        let _ = stream.set_read_timeout(timeout);
        let _ = stream.set_write_timeout(timeout);
        if stream.write_all(cmd.as_bytes()).is_err() || stream.flush().is_err() {
            continue;
        }
        let mut buf = Vec::new();
        if stream.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
            return Some(buf);
        }
    }
    None
}

fn reap_spawned_child(child: std::process::Child) {
    let pid = glib::Pid(child.id() as libc::pid_t);
    std::mem::forget(child);
    glib::child_watch_add_local(pid, |_, _| {});
}

fn query_hypr_placement() -> PopupPlacement {
    let cur_bytes = hypr_socket_query("j/cursorpos").or_else(|| {
        Command::new("hyprctl")
            .args(["-j", "cursorpos"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .and_then(|o| {
                if o.status.success() {
                    Some(o.stdout)
                } else {
                    None
                }
            })
    });
    let mon_bytes = hypr_socket_query("j/monitors").or_else(|| {
        Command::new("hyprctl")
            .args(["-j", "monitors"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .and_then(|o| {
                if o.status.success() {
                    Some(o.stdout)
                } else {
                    None
                }
            })
    });

    let cursor = cur_bytes.and_then(|b| serde_json::from_slice::<HyprCursor>(&b).ok());
    let monitors = mon_bytes
        .and_then(|b| serde_json::from_slice::<Vec<HyprMonitor>>(&b).ok())
        .unwrap_or_default();

    let target_mon = if let Some(c) = &cursor {
        monitors
            .iter()
            .find(|m| {
                let (lw, lh) = m.logical_size();
                c.x >= m.x && c.x < m.x + lw && c.y >= m.y && c.y < m.y + lh
            })
            .or_else(|| monitors.iter().find(|m| m.focused))
            .or_else(|| monitors.first())
    } else {
        monitors
            .iter()
            .find(|m| m.focused)
            .or_else(|| monitors.first())
    };

    let Some(mon) = target_mon else {
        return PopupPlacement {
            monitor_name: None,
            anchor_x: None,
        };
    };

    let (lw, _) = mon.logical_size();
    let anchor_x = cursor.and_then(|c| {
        let local_y = c.y - mon.y;
        if local_y <= 48 {
            let local_x = c.x - mon.x;
            let max_x = (lw - POPUP_WIDTH - 8).max(8);
            Some((local_x - POPUP_WIDTH / 2).clamp(8, max_x))
        } else {
            None
        }
    });

    PopupPlacement {
        monitor_name: Some(mon.name.clone()),
        anchor_x,
    }
}

fn find_gdk_monitor(connector: &str) -> Option<gdk::Monitor> {
    let display = gdk::Display::default()?;
    let list = display.monitors();
    for i in 0..list.n_items() {
        let Some(obj) = list.item(i) else {
            continue;
        };
        let Ok(mon) = obj.downcast::<gdk::Monitor>() else {
            continue;
        };
        if mon.connector().as_deref() == Some(connector) {
            return Some(mon);
        }
    }
    None
}

// ── Fallback One-Shot Action (if daemon isn't running yet) ────────────────────

fn run_fallback_control_command(method: &str) -> i32 {
    let m = method.to_string();
    glib::MainContext::default().block_on(async move {
        let Ok(conn) = Connection::session().await else {
            return 1;
        };
        let list = fetch_all_players_parallel(&conn).await;
        let mut store = MprisStore::new();
        for (ps, owner) in list {
            store.upsert_player(ps, owner);
        }
        let Some(active) = store.active_player() else {
            return 0;
        };
        call_player_method(&conn, &active.bus_name, &m).await;
        0
    })
}

// ── MPRIS Signal Handling ────────────────────────────────────────────────────

struct EventOutcome {
    changed: bool,
    track_changed: bool,
    needs_meta_settle: bool,
    needs_pos_refresh: bool,
    bus_name: Option<String>,
    expected_gen: Option<u64>,
}

fn apply_mpris_event_sync(
    store: &Rc<RefCell<MprisStore>>,
    event: &MprisEvent,
) -> Option<EventOutcome> {
    match event {
        MprisEvent::NameOwnerChanged { name, new_owner } => {
            if new_owner.is_empty() {
                store.borrow_mut().remove_player(name);
                return Some(EventOutcome {
                    changed: true,
                    track_changed: true,
                    needs_meta_settle: false,
                    needs_pos_refresh: false,
                    bus_name: Some(name.clone()),
                    expected_gen: None,
                });
            }
            None // Async fetch needed for new player
        }
        MprisEvent::PropertiesChanged {
            sender,
            iface,
            changed,
            invalidated,
        } => {
            let bus_opt = store.borrow().resolve_bus_name(sender);
            let bus_name = bus_opt?;

            if iface == mpris::MPRIS_ROOT_IFACE {
                let mut s = store.borrow_mut();
                if let Some(p) = s.players.iter_mut().find(|p| p.bus_name == bus_name) {
                    p.apply_root_properties(changed);
                    let expected = p.state_gen;
                    return Some(EventOutcome {
                        changed: true,
                        track_changed: false,
                        needs_meta_settle: false,
                        needs_pos_refresh: false,
                        bus_name: Some(bus_name),
                        expected_gen: Some(expected),
                    });
                }
                return None;
            }

            if iface != mpris::MPRIS_PLAYER_IFACE {
                return Some(EventOutcome {
                    changed: false,
                    track_changed: false,
                    needs_meta_settle: false,
                    needs_pos_refresh: false,
                    bus_name: None,
                    expected_gen: None,
                });
            }

            let mut s = store.borrow_mut();
            let p = s.players.iter_mut().find(|p| p.bus_name == bus_name)?;
            let prev_status = p.status;
            let track_changed = p.apply_properties(changed);
            let status_changed = p.status != prev_status;
            let became_playing =
                p.status == PlaybackStatus::Playing && prev_status != PlaybackStatus::Playing;
            let invalidated_meta = invalidated.iter().any(|k| k == "Metadata");
            let invalidated_pos = invalidated.iter().any(|k| k == "Position");
            let needs_meta_settle =
                (track_changed && p.length_us <= 0 && p.status == PlaybackStatus::Playing)
                    || invalidated_meta;
            let needs_pos_refresh =
                (track_changed || status_changed || invalidated_pos || invalidated_meta)
                    && !changed.contains_key("Position");
            let expected_gen = p.state_gen;

            if became_playing {
                s.pinned_bus = None;
                s.selected_bus = Some(bus_name.clone());
            }

            Some(EventOutcome {
                changed: true,
                track_changed,
                needs_meta_settle,
                needs_pos_refresh,
                bus_name: Some(bus_name),
                expected_gen: Some(expected_gen),
            })
        }
        MprisEvent::Seeked {
            sender,
            position_us,
        } => {
            let mut s = store.borrow_mut();
            let bus_name = s.resolve_bus_name(sender)?;
            if let Some(p) = s.players.iter_mut().find(|p| p.bus_name == bus_name) {
                p.base_position_us = *position_us;
                p.position_updated_at = Instant::now();
                p.last_dbus_pos_us = Some(*position_us);
                p.position_is_frozen = false;
                p.seek_hold_until = None;
                p.bump_gen();
                let expected_gen = p.state_gen;
                return Some(EventOutcome {
                    changed: true,
                    track_changed: false,
                    needs_meta_settle: false,
                    needs_pos_refresh: false,
                    bus_name: Some(bus_name),
                    expected_gen: Some(expected_gen),
                });
            }
            None
        }
    }
}

// ── Per-Player Stacked Card Component ────────────────────────────────────────

struct PlayerCard {
    root: gtk4::Box,
    player_pill_btn: gtk4::Button,
    status_badge: gtk4::Label,
    pin_badge: gtk4::Label,
    art_stack: gtk4::Stack,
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
    art_loading_url: Rc<RefCell<Option<String>>>,
    failed_art: RefCell<Option<(String, Instant)>>,
    last_file_stat: RefCell<Option<(String, Instant)>>,
}

impl PlayerCard {
    fn new(bus_name: String, ui: &Rc<MusicUi>) -> Rc<Self> {
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        root.add_css_class("music-card");

        // Top mini row: Clickable Player Pill (raises app) + Pin/Active indicator + Playing/Paused badge
        let top_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        top_row.set_valign(gtk4::Align::Center);

        let player_pill_btn = gtk4::Button::with_label("");
        player_pill_btn.add_css_class("music-player-pill");
        player_pill_btn.set_valign(gtk4::Align::Center);
        player_pill_btn.set_tooltip_text(Some("Focus player window"));
        if let Some(child) = player_pill_btn
            .child()
            .and_then(|c| c.downcast::<gtk4::Label>().ok())
        {
            child.set_ellipsize(pango::EllipsizeMode::End);
            child.set_max_width_chars(22);
        }
        top_row.append(&player_pill_btn);

        let spacer = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        top_row.append(&spacer);

        let pin_badge = gtk4::Label::new(Some("Active"));
        pin_badge.add_css_class("music-pin-badge");
        pin_badge.set_visible(false);
        top_row.append(&pin_badge);

        let status_badge = gtk4::Label::new(Some("Paused"));
        status_badge.add_css_class("music-status-badge");
        top_row.append(&status_badge);
        root.append(&top_row);

        // Clicking the card header area (outside the raise pill) selects/pins this player when >1 exist
        {
            let ui_w = Rc::downgrade(ui);
            let bn = bus_name.clone();
            let click = gtk4::GestureClick::new();
            click.set_button(1);
            click.connect_released(move |_g, _n, _x, _y| {
                if let Some(ui) = ui_w.upgrade() {
                    ui.select_player(&bn);
                }
            });
            top_row.add_controller(click);
        }

        // Hero Row: Fixed-size Album Art Stack (zero layout jump) + Track Info
        let hero_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        hero_row.set_valign(gtk4::Align::Center);

        let art_btn = gtk4::Button::new();
        art_btn.add_css_class("music-art-btn");
        art_btn.set_valign(gtk4::Align::Center);
        art_btn.set_tooltip_text(Some("Focus player window"));

        let art_frame = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        art_frame.add_css_class("music-art-frame");
        art_frame.set_overflow(gtk4::Overflow::Hidden);
        art_frame.set_size_request(76, 76);

        let art_stack = gtk4::Stack::new();
        art_stack.set_transition_type(gtk4::StackTransitionType::Crossfade);
        art_stack.set_transition_duration(150);
        art_stack.set_size_request(76, 76);

        let art_placeholder = gtk4::Label::new(Some("󰎈"));
        art_placeholder.add_css_class("music-art-placeholder");
        art_placeholder.set_halign(gtk4::Align::Fill);
        art_placeholder.set_valign(gtk4::Align::Fill);
        art_stack.add_named(&art_placeholder, Some("placeholder"));

        let art_picture = gtk4::Picture::new();
        art_picture.set_size_request(76, 76);
        art_picture.set_content_fit(gtk4::ContentFit::Cover);
        art_picture.set_can_shrink(true);
        art_stack.add_named(&art_picture, Some("image"));
        art_stack.set_visible_child_name("placeholder");

        art_frame.append(&art_stack);
        art_btn.set_child(Some(&art_frame));
        hero_row.append(&art_btn);

        let info_col = gtk4::Box::new(gtk4::Orientation::Vertical, 3);
        info_col.set_hexpand(true);
        info_col.set_valign(gtk4::Align::Center);

        let title_lbl = gtk4::Label::new(Some(""));
        title_lbl.add_css_class("music-title");
        title_lbl.set_xalign(0.0);
        title_lbl.set_ellipsize(pango::EllipsizeMode::End);
        title_lbl.set_max_width_chars(26);
        info_col.append(&title_lbl);

        let subtitle_lbl = gtk4::Label::new(Some(""));
        subtitle_lbl.add_css_class("music-subtitle");
        subtitle_lbl.set_xalign(0.0);
        subtitle_lbl.set_ellipsize(pango::EllipsizeMode::End);
        subtitle_lbl.set_max_width_chars(30);
        info_col.append(&subtitle_lbl);

        hero_row.append(&info_col);
        root.append(&hero_row);

        // Material 3 Expressive Wavy Seek Bar
        let seek_bar = {
            let ui_weak1 = Rc::downgrade(ui);
            let ui_weak2 = Rc::downgrade(ui);
            let bn1 = bus_name.clone();
            let bn2 = bus_name.clone();
            WavySeekBar::new(
                move |pos_us| {
                    if let Some(ui) = ui_weak1.upgrade() {
                        ui.perform_seek(&bn1, pos_us);
                    }
                },
                move |delta_us| {
                    if let Some(ui) = ui_weak2.upgrade() {
                        ui.perform_seek_delta(&bn2, delta_us);
                    }
                },
            )
        };
        root.append(&seek_bar.container);

        // Controls Row
        let controls = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        controls.set_halign(gtk4::Align::Center);
        controls.set_valign(gtk4::Align::Center);

        let shuffle_btn = gtk4::Button::with_label("󰒟");
        shuffle_btn.add_css_class("music-ctrl-subtle");
        shuffle_btn.set_tooltip_text(Some("Toggle Shuffle (S)"));
        shuffle_btn.set_visible(false);
        controls.append(&shuffle_btn);

        let prev_btn = gtk4::Button::with_label("󰒮");
        prev_btn.add_css_class("music-ctrl-btn");
        prev_btn.set_tooltip_text(Some("Previous (P)"));
        controls.append(&prev_btn);

        let play_btn = gtk4::Button::with_label("󰐊");
        play_btn.add_css_class("music-play-btn");
        play_btn.add_css_class("paused");
        play_btn.set_tooltip_text(Some("Play / Pause (Space)"));
        controls.append(&play_btn);

        let next_btn = gtk4::Button::with_label("󰒭");
        next_btn.add_css_class("music-ctrl-btn");
        next_btn.set_tooltip_text(Some("Next (N)"));
        controls.append(&next_btn);

        let loop_btn = gtk4::Button::with_label("󰑖");
        loop_btn.add_css_class("music-ctrl-subtle");
        loop_btn.set_tooltip_text(Some("Cycle Loop Mode (L)"));
        loop_btn.set_visible(false);
        controls.append(&loop_btn);
        root.append(&controls);

        // Per-App Volume Mixer Row (PipeWire primary + MPRIS Volume fallback)
        let vol_divider = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        vol_divider.add_css_class("music-divider");
        vol_divider.set_visible(false);
        root.append(&vol_divider);

        let mpris_vol_cb: Rc<dyn Fn(String, f64)> = {
            let ui_w = Rc::downgrade(ui);
            Rc::new(move |bn, vol| {
                if let Some(ui) = ui_w.upgrade() {
                    ui.set_mpris_volume(&bn, vol);
                }
            })
        };
        let vol_row = VolumeRow::new(ui.audio_backend.clone(), Some(mpris_vol_cb));
        vol_row.container.set_visible(false);
        root.append(&vol_row.container);

        // Raise / focus player window when clicking pill or album art
        {
            let ui_w = Rc::downgrade(ui);
            let bn = bus_name.clone();
            player_pill_btn.connect_clicked(move |_| {
                if let Some(ui) = ui_w.upgrade() {
                    ui.raise_and_focus(&bn);
                }
            });
        }
        {
            let ui_w = Rc::downgrade(ui);
            let bn = bus_name.clone();
            art_btn.connect_clicked(move |_| {
                if let Some(ui) = ui_w.upgrade() {
                    ui.raise_and_focus(&bn);
                }
            });
        }

        // Transport & property controls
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
                if let Some(ui) = ui_w.upgrade() {
                    ui.toggle_shuffle(&bn);
                }
            });
        }
        {
            let ui_w = Rc::downgrade(ui);
            let bn = bus_name;
            loop_btn.connect_clicked(move |_| {
                if let Some(ui) = ui_w.upgrade() {
                    ui.cycle_loop(&bn);
                }
            });
        }

        Rc::new(Self {
            root,
            player_pill_btn,
            status_badge,
            pin_badge,
            art_stack,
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
            art_loading_url: Rc::new(RefCell::new(None)),
            failed_art: RefCell::new(None),
            last_file_stat: RefCell::new(None),
        })
    }

    fn update(
        self: &Rc<Self>,
        p: &PlayerState,
        is_active: bool,
        multi_players: bool,
        matched_streams: &[SinkInput],
        art_cache: &Rc<RefCell<ArtCache>>,
        art_loader: &ArtLoader,
    ) {
        self.player_pill_btn
            .set_label(&format!("{}  {}", p.player_icon(), p.identity));
        self.title_lbl.set_text(&p.display_title());
        self.subtitle_lbl.set_text(&p.display_subtitle());

        if multi_players && is_active {
            self.root.add_css_class("active");
            self.pin_badge.set_text("Active");
            self.pin_badge.add_css_class("active");
            self.pin_badge.set_visible(true);
        } else if multi_players {
            self.root.remove_css_class("active");
            self.pin_badge.set_text("Select");
            self.pin_badge.remove_css_class("active");
            self.pin_badge.set_visible(true);
        } else {
            self.root.remove_css_class("active");
            self.pin_badge.set_visible(false);
        }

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
            p.base_position_us,
            p.position_updated_at,
            p.rate,
        );

        let mpris_fallback = p.mpris_volume.map(|v| (p.bus_name.as_str(), v));
        let has_audio = self
            .vol_row
            .sync_streams_or_mpris(matched_streams, mpris_fallback);
        self.vol_divider.set_visible(has_audio);

        self.update_album_art(&p.bus_name, &p.art_url, art_cache, art_loader);
    }

    fn invalidate_art(&self) {
        *self.current_art_key.borrow_mut() = String::new();
        *self.art_loading_url.borrow_mut() = None;
        *self.failed_art.borrow_mut() = None;
        *self.last_file_stat.borrow_mut() = None;
        *self.art_req_id.borrow_mut() += 1;
    }

    fn update_album_art(
        self: &Rc<Self>,
        bus_name: &str,
        url: &str,
        art_cache: &Rc<RefCell<ArtCache>>,
        art_loader: &ArtLoader,
    ) {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            *self.current_art_key.borrow_mut() = String::new();
            *self.art_loading_url.borrow_mut() = None;
            *self.failed_art.borrow_mut() = None;
            *self.last_file_stat.borrow_mut() = None;
            *self.art_req_id.borrow_mut() += 1;
            self.art_picture
                .set_paintable(Option::<&gdk::Texture>::None);
            self.art_stack.set_visible_child_name("placeholder");
            return;
        }

        if let Some((failed_url, failed_at)) = self.failed_art.borrow().as_ref()
            && failed_url == trimmed
            && failed_at.elapsed() < FAILED_ART_RETRY_TTL
        {
            return;
        }

        if let Some(mem_key) = fast_memory_key(trimmed) {
            if self.current_art_key.borrow().as_str() == mem_key
                && self.art_stack.visible_child_name().as_deref() == Some("image")
            {
                return;
            }
            if let Some(cached) = art_cache.borrow_mut().get(&mem_key) {
                *self.art_loading_url.borrow_mut() = None;
                *self.current_art_key.borrow_mut() = mem_key;
                self.art_picture.set_paintable(Some(&cached));
                self.art_stack.set_visible_child_name("image");
                return;
            }
        }

        if self.art_loading_url.borrow().as_deref() == Some(trimmed) {
            return;
        }

        let is_local = local_path_from_url(trimmed).is_some();
        if is_local
            && self.art_stack.visible_child_name().as_deref() == Some("image")
            && let Some((last_url, checked_at)) = self.last_file_stat.borrow().as_ref()
            && last_url == trimmed
            && checked_at.elapsed() < LOCAL_ART_RESTAT_TTL
        {
            return;
        }

        // Local file URLs are stat'd off-thread by ArtLoader (no fs::metadata on UI thread!).
        if !is_local && fast_memory_key(trimmed).is_none() {
            *self.current_art_key.borrow_mut() = String::new();
            *self.art_loading_url.borrow_mut() = None;
            *self.art_req_id.borrow_mut() += 1;
            self.art_picture
                .set_paintable(Option::<&gdk::Texture>::None);
            self.art_stack.set_visible_child_name("placeholder");
            return;
        }

        if is_local {
            *self.last_file_stat.borrow_mut() = Some((trimmed.to_string(), Instant::now()));
        }
        *self.art_loading_url.borrow_mut() = Some(trimmed.to_string());
        let req_id = {
            let mut id = self.art_req_id.borrow_mut();
            *id += 1;
            *id
        };
        let current_key = self.current_art_key.borrow().clone();

        art_loader.enqueue(ArtRequest {
            bus_name: bus_name.to_string(),
            req_id,
            url: trimmed.to_string(),
            current_key,
        });
    }

    fn handle_art_response(&self, resp: ArtResponse, art_cache: &Rc<RefCell<ArtCache>>) {
        if *self.art_req_id.borrow() != resp.req_id {
            return;
        }
        let requested_url = self.art_loading_url.borrow_mut().take();
        match resp.outcome {
            ArtLoadOutcome::Unchanged => {
                *self.failed_art.borrow_mut() = None;
            }
            ArtLoadOutcome::Loaded(decoded) => {
                *self.failed_art.borrow_mut() = None;
                let key = decoded.cache_key.clone();
                let tex: gdk::Texture = decoded.into_texture().upcast();
                if !key.starts_with("file:") {
                    art_cache.borrow_mut().insert(key.clone(), tex.clone());
                }
                *self.current_art_key.borrow_mut() = key;
                self.art_picture.set_paintable(Some(&tex));
                self.art_stack.set_visible_child_name("image");
            }
            ArtLoadOutcome::Failed => {
                if let Some(url) = requested_url {
                    *self.failed_art.borrow_mut() = Some((url, Instant::now()));
                }
                *self.current_art_key.borrow_mut() = String::new();
                self.art_picture
                    .set_paintable(Option::<&gdk::Texture>::None);
                self.art_stack.set_visible_child_name("placeholder");
            }
        }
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
    fn new(backend: AudioBackend) -> Rc<Self> {
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
        let title_lbl = gtk4::Label::new(Some(""));
        title_lbl.add_css_class("music-title");
        title_lbl.set_xalign(0.0);
        title_lbl.set_ellipsize(pango::EllipsizeMode::End);
        title_lbl.set_max_width_chars(32);
        root.append(&title_lbl);

        let vol_row = VolumeRow::new(backend, None);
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
    app: gtk4::Application,
    window: gtk4::ApplicationWindow,
    revealer: gtk4::Revealer,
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
    ipc_server: Rc<RefCell<Option<IpcServer>>>,
    audio_backend: AudioBackend,
    art_loader: ArtLoader,
    art_cache: Rc<RefCell<ArtCache>>,
    streams: Rc<RefCell<Vec<SinkInput>>>,
    player_cards: Rc<RefCell<HashMap<String, Rc<PlayerCard>>>>,
    player_order: Rc<RefCell<Vec<String>>>,
    other_rows: Rc<RefCell<HashMap<u32, Rc<OtherAudioRow>>>>,
    other_order: Rc<RefCell<Vec<u32>>>,
    visible_sync_timer: Rc<RefCell<Option<glib::SourceId>>>,
    hide_timer: Rc<RefCell<Option<glib::SourceId>>>,
    retry_gens: Rc<RefCell<HashMap<String, u64>>>,
    resolving_senders: Rc<RefCell<HashSet<String>>>,
    listeners_attached: Cell<bool>,
    refresh_gen: Rc<RefCell<u64>>,
    anchor_x: Rc<RefCell<i32>>,
    last_monitor_name: Rc<RefCell<Option<String>>>,
    want_visible: Rc<RefCell<bool>>,
    initial_ready: Rc<RefCell<bool>>,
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
        window.set_layer(Layer::Top);
        window.set_exclusive_zone(0);
        window.set_anchor(Edge::Top, true);
        window.set_anchor(Edge::Bottom, true);
        window.set_anchor(Edge::Left, true);
        window.set_anchor(Edge::Right, true);
        window.set_keyboard_mode(KeyboardMode::OnDemand);

        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        root.set_hexpand(true);
        root.set_vexpand(true);
        root.add_css_class("music-backdrop");

        let revealer = gtk4::Revealer::new();
        revealer.set_transition_type(gtk4::RevealerTransitionType::SlideDown);
        revealer.set_transition_duration(135);
        revealer.set_reveal_child(false);
        revealer.set_halign(gtk4::Align::Start);
        revealer.set_valign(gtk4::Align::Start);
        revealer.set_margin_top(6);
        revealer.set_margin_start(DEFAULT_ANCHOR_X);

        let card = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        card.set_size_request(POPUP_WIDTH, -1);
        card.add_css_class("music-popup");
        revealer.set_child(Some(&card));

        root.append(&revealer);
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
        refresh_btn.set_tooltip_text(Some("Refresh players, art & audio (F5 / Ctrl+R)"));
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

        // Scrollable Multi-Source Body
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

        // Channel setup for native libpulse AudioBackend and bounded ArtLoader
        let (streams_tx, mut streams_rx) = futures_channel::mpsc::unbounded::<Vec<SinkInput>>();
        let audio_backend = AudioBackend::start(streams_tx);

        let (art_tx, mut art_rx) = futures_channel::mpsc::unbounded::<ArtResponse>();
        let art_loader = ArtLoader::start(art_tx);

        let ui = Rc::new(Self {
            app: app.clone(),
            window,
            revealer: revealer.clone(),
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
            ipc_server: Rc::new(RefCell::new(None)),
            audio_backend,
            art_loader,
            art_cache: Rc::new(RefCell::new(ArtCache::new())),
            streams: Rc::new(RefCell::new(Vec::new())),
            player_cards: Rc::new(RefCell::new(HashMap::new())),
            player_order: Rc::new(RefCell::new(Vec::new())),
            other_rows: Rc::new(RefCell::new(HashMap::new())),
            other_order: Rc::new(RefCell::new(Vec::new())),
            visible_sync_timer: Rc::new(RefCell::new(None)),
            hide_timer: Rc::new(RefCell::new(None)),
            retry_gens: Rc::new(RefCell::new(HashMap::new())),
            resolving_senders: Rc::new(RefCell::new(HashSet::new())),
            listeners_attached: Cell::new(false),
            refresh_gen: Rc::new(RefCell::new(0)),
            anchor_x: Rc::new(RefCell::new(DEFAULT_ANCHOR_X)),
            last_monitor_name: Rc::new(RefCell::new(None)),
            want_visible: Rc::new(RefCell::new(false)),
            initial_ready: Rc::new(RefCell::new(false)),
        });

        // Receive live PipeWire stream snapshots from native libpulse backend
        {
            let ui_w = Rc::downgrade(&ui);
            glib::MainContext::default().spawn_local(async move {
                while let Some(list) = streams_rx.next().await {
                    let Some(ui) = ui_w.upgrade() else {
                        break;
                    };
                    *ui.streams.borrow_mut() = list;
                    if ui.window.is_visible() {
                        ui.render(false);
                    }
                }
            });
        }

        // Receive decoded album art from bounded ArtLoader worker pool
        {
            let ui_w = Rc::downgrade(&ui);
            glib::MainContext::default().spawn_local(async move {
                while let Some(resp) = art_rx.next().await {
                    let Some(ui) = ui_w.upgrade() else {
                        break;
                    };
                    let card_opt = ui.player_cards.borrow().get(&resp.bus_name).cloned();
                    if let Some(card) = card_opt {
                        card.handle_art_response(resp, &ui.art_cache);
                    }
                }
            });
        }

        // Manual refresh
        {
            let ui_w = Rc::downgrade(&ui);
            refresh_btn.connect_clicked(move |_| {
                if let Some(ui) = ui_w.upgrade() {
                    ui.force_refresh();
                }
            });
        }

        // Open pavucontrol
        {
            let ui_w = Rc::downgrade(&ui);
            pavu_btn.connect_clicked(move |_| {
                if let Some(ui) = ui_w.upgrade() {
                    ui.hide_popup();
                }
                if let Ok(child) = Command::new("pavucontrol")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    reap_spawned_child(child);
                }
            });
        }

        // Click outside card -> hide
        {
            let ui_w = Rc::downgrade(&ui);
            let card_w = card.downgrade();
            let root_w = root.downgrade();
            let click = gtk4::GestureClick::new();
            click.set_button(0);
            click.connect_pressed(move |_g, _n, x, y| {
                let (Some(ui), Some(card_ref), Some(root_ref)) =
                    (ui_w.upgrade(), card_w.upgrade(), root_w.upgrade())
                else {
                    return;
                };
                if let Some(bounds) = card_ref.compute_bounds(&root_ref) {
                    let pt = graphene::Point::new(x as f32, y as f32);
                    if !bounds.contains_point(&pt) {
                        ui.hide_popup();
                    }
                }
            });
            root.add_controller(click);
        }

        // Full native keyboard shortcuts inside popup
        {
            let ui_w = Rc::downgrade(&ui);
            let key_ctrl = gtk4::EventControllerKey::new();
            key_ctrl.connect_key_pressed(move |_c, keyval, _code, state| {
                let Some(ui_key) = ui_w.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
                let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);

                if keyval == gdk::Key::Escape {
                    ui_key.hide_popup();
                    return glib::Propagation::Stop;
                }
                if keyval == gdk::Key::F5
                    || (ctrl && (keyval == gdk::Key::r || keyval == gdk::Key::R))
                {
                    ui_key.force_refresh();
                    return glib::Propagation::Stop;
                }
                if keyval == gdk::Key::space {
                    ui_key.active_player_action("PlayPause", false);
                    return glib::Propagation::Stop;
                }
                if keyval == gdk::Key::Left {
                    let delta = if shift { -15_000_000 } else { -5_000_000 };
                    ui_key.active_seek_delta(delta);
                    return glib::Propagation::Stop;
                }
                if keyval == gdk::Key::Right {
                    let delta = if shift { 15_000_000 } else { 5_000_000 };
                    ui_key.active_seek_delta(delta);
                    return glib::Propagation::Stop;
                }
                if keyval == gdk::Key::Up {
                    ui_key.adjust_active_volume(5);
                    return glib::Propagation::Stop;
                }
                if keyval == gdk::Key::Down {
                    ui_key.adjust_active_volume(-5);
                    return glib::Propagation::Stop;
                }
                if keyval == gdk::Key::n
                    || keyval == gdk::Key::N
                    || keyval == gdk::Key::bracketright
                {
                    ui_key.active_player_action("Next", true);
                    return glib::Propagation::Stop;
                }
                if keyval == gdk::Key::p || keyval == gdk::Key::P || keyval == gdk::Key::bracketleft
                {
                    ui_key.active_player_action("Previous", true);
                    return glib::Propagation::Stop;
                }
                if keyval == gdk::Key::m || keyval == gdk::Key::M {
                    ui_key.toggle_active_mute();
                    return glib::Propagation::Stop;
                }
                if keyval == gdk::Key::s || keyval == gdk::Key::S {
                    if let Some(bn) = ui_key.store.borrow().active_bus_name() {
                        ui_key.toggle_shuffle(&bn);
                    }
                    return glib::Propagation::Stop;
                }
                if keyval == gdk::Key::l || keyval == gdk::Key::L {
                    if let Some(bn) = ui_key.store.borrow().active_bus_name() {
                        ui_key.cycle_loop(&bn);
                    }
                    return glib::Propagation::Stop;
                }
                if keyval == gdk::Key::Tab || keyval == gdk::Key::ISO_Left_Tab {
                    ui_key.cycle_active_player(if shift { -1 } else { 1 });
                    return glib::Propagation::Stop;
                }
                let digit = match keyval {
                    gdk::Key::_1 => Some(0),
                    gdk::Key::_2 => Some(1),
                    gdk::Key::_3 => Some(2),
                    gdk::Key::_4 => Some(3),
                    gdk::Key::_5 => Some(4),
                    gdk::Key::_6 => Some(5),
                    gdk::Key::_7 => Some(6),
                    gdk::Key::_8 => Some(7),
                    gdk::Key::_9 => Some(8),
                    _ => None,
                };
                if let Some(idx) = digit {
                    ui_key.select_player_by_index(idx);
                    return glib::Propagation::Stop;
                }

                glib::Propagation::Proceed
            });
            ui.window.add_controller(key_ctrl);
        }

        ui
    }

    fn start_ipc(self: &Rc<Self>) {
        let (cmd_tx, mut cmd_rx) = futures_channel::mpsc::unbounded::<IpcCommand>();
        match IpcServer::start(cmd_tx) {
            Ok(srv) => {
                *self.ipc_server.borrow_mut() = Some(srv);
                self.broadcast_bar_state();
            }
            Err(err) => {
                eprintln!("music-widget: failed to start IPC server: {err}");
            }
        }
        let ui_w = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            while let Some(cmd) = cmd_rx.next().await {
                let Some(ui) = ui_w.upgrade() else {
                    break;
                };
                ui.handle_ipc_command(cmd);
            }
        });
    }

    fn broadcast_bar_state(&self) {
        let (bar_icon, play_icon, tooltip) = {
            let s = self.store.borrow();
            (
                format_bar_icon(&s),
                format_play_icon(&s),
                format_tooltip(&s),
            )
        };
        if let Some(srv) = self.ipc_server.borrow().as_ref() {
            srv.update_bar_outputs(&bar_icon, &play_icon, &tooltip);
        }
    }

    fn handle_ipc_command(self: &Rc<Self>, cmd: IpcCommand) {
        match cmd {
            IpcCommand::Toggle => {
                if *self.want_visible.borrow() {
                    self.hide_popup();
                } else {
                    self.show_popup();
                }
            }
            IpcCommand::Show => self.show_popup(),
            IpcCommand::Hide => self.hide_popup(),
            IpcCommand::Refresh => self.force_refresh(),
            IpcCommand::Quit => {
                self.shutdown();
                self.app.quit();
            }
            IpcCommand::Prev => self.active_player_action("Previous", true),
            IpcCommand::PlayPause => self.active_player_action("PlayPause", false),
            IpcCommand::Next => self.active_player_action("Next", true),
            IpcCommand::SeekDelta(delta_us) => self.active_seek_delta(delta_us),
            IpcCommand::VolDelta(delta_pct) => self.adjust_active_volume(delta_pct),
        }
    }

    fn attach_dbus_listeners(self: &Rc<Self>, c: Connection) {
        if self.listeners_attached.replace(true) {
            return;
        }
        let ui_w = Rc::downgrade(self);
        let c_ev = c.clone();
        glib::MainContext::default().spawn_local(async move {
            start_signal_listeners(c, move |event| {
                if let Some(ui_inner) = ui_w.upgrade() {
                    ui_inner.process_mpris_event(c_ev.clone(), event);
                }
            })
            .await;
        });
    }

    fn process_mpris_event(self: &Rc<Self>, conn: Connection, event: MprisEvent) {
        if let Some(outcome) = apply_mpris_event_sync(&self.store, &event) {
            if outcome.changed {
                if matches!(event, MprisEvent::NameOwnerChanged { .. })
                    && let Some(bn) = &outcome.bus_name
                {
                    self.retry_gens.borrow_mut().remove(bn);
                }
                if outcome.track_changed
                    && let Some(bn) = &outcome.bus_name
                {
                    let card_opt = self.player_cards.borrow().get(bn).cloned();
                    if let Some(card) = card_opt {
                        card.seek_bar.clear_seek_suppression();
                    }
                }
                self.broadcast_bar_state();
                if self.window.is_visible() {
                    self.render(false);
                }
                if let (Some(bn), Some(expected_gen)) = (outcome.bus_name, outcome.expected_gen) {
                    if outcome.needs_pos_refresh {
                        self.reconcile_player_targeted(conn, bn.clone(), expected_gen);
                    }
                    if outcome.needs_meta_settle {
                        self.schedule_meta_settle(bn, expected_gen);
                    }
                }
            }
            return;
        }

        // Handle NameOwnerChanged (new player appeared) or PropertiesChanged from unknown sender
        let ui = self.clone();
        glib::MainContext::default().spawn_local(async move {
            match event {
                MprisEvent::NameOwnerChanged { name, new_owner } => {
                    if !new_owner.is_empty()
                        && let Some(ps) = fetch_player_state(&conn, &name).await
                    {
                        let needs_meta = ps.status == PlaybackStatus::Playing && ps.length_us <= 0;
                        let state_gen = ps.state_gen;
                        ui.store.borrow_mut().upsert_player(ps, Some(new_owner));
                        ui.broadcast_bar_state();
                        if ui.window.is_visible() {
                            ui.render(false);
                            if needs_meta {
                                ui.schedule_meta_settle(name, state_gen);
                            }
                        }
                    }
                }
                MprisEvent::PropertiesChanged { sender, .. }
                | MprisEvent::Seeked { sender, .. } => {
                    if !ui.resolving_senders.borrow_mut().insert(sender.clone()) {
                        return;
                    }
                    let res = resolve_unknown_sender(&conn, &sender).await;
                    if let Some((bn, owner)) = res
                        && let Some(ps) = fetch_player_state(&conn, &bn).await
                    {
                        ui.store.borrow_mut().upsert_player(ps, Some(owner));
                        ui.broadcast_bar_state();
                        if ui.window.is_visible() {
                            ui.render(false);
                        }
                    }
                    ui.resolving_senders.borrow_mut().remove(&sender);
                }
            }
        });
    }

    fn reconcile_player_targeted(
        self: &Rc<Self>,
        conn: Connection,
        bus_name: String,
        expected_gen: u64,
    ) {
        let ui = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let Some((props, pos_opt)) = fetch_metadata_and_position(&conn, &bus_name).await else {
                return;
            };
            let updated = {
                let mut s = ui.store.borrow_mut();
                let Some(p) = s.players.iter_mut().find(|p| p.bus_name == bus_name) else {
                    return;
                };
                if p.state_gen != expected_gen {
                    if let Some(pos) = pos_opt {
                        p.apply_position_sample(pos);
                    }
                    false
                } else {
                    p.apply_properties(&props);
                    if let Some(pos) = pos_opt {
                        p.apply_position_sample(pos);
                    }
                    true
                }
            };
            if updated || pos_opt.is_some() {
                ui.broadcast_bar_state();
                if ui.window.is_visible() {
                    ui.render(false);
                }
            }
        });
    }

    fn schedule_meta_settle(self: &Rc<Self>, bus_name: String, expected_gen: u64) {
        let generation = {
            let mut gens = self.retry_gens.borrow_mut();
            let next = gens.get(&bus_name).copied().unwrap_or(0) + 1;
            gens.insert(bus_name.clone(), next);
            next
        };
        let ui = self.clone();
        glib::MainContext::default().spawn_local(async move {
            for delay_ms in [450u64, 750] {
                glib::timeout_future(Duration::from_millis(delay_ms)).await;
                if ui.retry_gens.borrow().get(&bus_name).copied() != Some(generation) {
                    return;
                }
                let still_exists = ui
                    .store
                    .borrow()
                    .players
                    .iter()
                    .any(|p| p.bus_name == bus_name);
                if !still_exists {
                    return;
                }
                let Some(c) = ui.conn.borrow().clone() else {
                    return;
                };
                if let Some((props, pos_opt)) = fetch_metadata_and_position(&c, &bus_name).await {
                    if ui.retry_gens.borrow().get(&bus_name).copied() != Some(generation) {
                        return;
                    }
                    let has_len = {
                        let mut s = ui.store.borrow_mut();
                        let Some(p) = s.players.iter_mut().find(|p| p.bus_name == bus_name) else {
                            return;
                        };
                        if p.state_gen == expected_gen || p.length_us <= 0 {
                            p.apply_properties(&props);
                        }
                        if let Some(pos) = pos_opt {
                            p.apply_position_sample(pos);
                        }
                        p.length_us > 0
                    };
                    ui.broadcast_bar_state();
                    if ui.window.is_visible() {
                        ui.render(false);
                    }
                    if has_len {
                        return;
                    }
                }
            }
        });
    }

    fn start_dbus(self: &Rc<Self>) {
        let ui = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let Ok(c) = Connection::session().await else {
                *ui.initial_ready.borrow_mut() = true;
                ui.broadcast_bar_state();
                return;
            };
            let chosen_conn = {
                let mut conn_slot = ui.conn.borrow_mut();
                if let Some(existing) = conn_slot.as_ref() {
                    existing.clone()
                } else {
                    *conn_slot = Some(c.clone());
                    c
                }
            };
            ui.attach_dbus_listeners(chosen_conn.clone());

            // Never hold `ui.store` borrow across `.await`!
            let discovered = fetch_all_players_parallel(&chosen_conn).await;
            {
                let mut s = ui.store.borrow_mut();
                for (ps, owner) in discovered {
                    s.upsert_player(ps, owner);
                }
            }
            *ui.initial_ready.borrow_mut() = true;
            ui.broadcast_bar_state();
            if *ui.want_visible.borrow() {
                ui.show_popup();
            } else if ui.window.is_visible() {
                ui.render(true);
            }
        });
    }

    /// Non-disruptive full refresh (no Pause->Play or Seek(0) stutters!).
    fn force_refresh(self: &Rc<Self>) {
        let my_gen = {
            let mut g = self.refresh_gen.borrow_mut();
            *g += 1;
            *g
        };
        self.refresh_btn.add_css_class("refreshing");

        for gen_val in self.retry_gens.borrow_mut().values_mut() {
            *gen_val += 1;
        }
        self.art_loader.clear_pending();
        self.art_cache.borrow_mut().clear();
        let cards_snapshot: Vec<Rc<PlayerCard>> =
            self.player_cards.borrow().values().cloned().collect();
        for card in cards_snapshot {
            card.invalidate_art();
            card.seek_bar.clear_seek_suppression();
        }
        self.audio_backend.request_refresh();

        let ui = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let started = Instant::now();

            let existing_conn = ui.conn.borrow().clone();
            let conn_opt = match existing_conn {
                Some(c) => Some(c),
                None => match Connection::session().await {
                    Ok(c) => {
                        let chosen = {
                            let mut slot = ui.conn.borrow_mut();
                            if let Some(existing) = slot.as_ref() {
                                existing.clone()
                            } else {
                                *slot = Some(c.clone());
                                c
                            }
                        };
                        ui.attach_dbus_listeners(chosen.clone());
                        Some(chosen)
                    }
                    Err(_) => None,
                },
            };

            let mut first_samples: HashMap<String, Option<i64>> = HashMap::new();
            if let Some(ref c) = conn_opt {
                let discovered = fetch_all_players_parallel(c).await;

                if *ui.refresh_gen.borrow() == my_gen {
                    let live_buses: HashSet<String> = discovered
                        .iter()
                        .map(|(fp, _)| fp.bus_name.clone())
                        .collect();
                    ui.retry_gens
                        .borrow_mut()
                        .retain(|k, _| live_buses.contains(k));

                    let (prev_selected, prev_pinned, prev_players) = {
                        let s = ui.store.borrow();
                        (
                            s.selected_bus.clone(),
                            s.pinned_bus.clone(),
                            s.players.clone(),
                        )
                    };

                    let mut fresh_store = MprisStore::new();
                    for (fp, owner) in discovered {
                        first_samples.insert(fp.bus_name.clone(), fp.last_dbus_pos_us);
                        if let Some(prev) = prev_players.iter().find(|p| p.bus_name == fp.bus_name)
                        {
                            let mut merged = prev.clone();
                            merged.merge_fresh(fp);
                            fresh_store.upsert_player(merged, owner);
                        } else {
                            fresh_store.upsert_player(fp, owner);
                        }
                    }

                    if let Some(pin) = prev_pinned
                        && fresh_store.players.iter().any(|p| p.bus_name == pin)
                    {
                        fresh_store.pinned_bus = Some(pin);
                    }
                    if let Some(sel) = prev_selected
                        && fresh_store.players.iter().any(|p| p.bus_name == sel)
                    {
                        fresh_store.selected_bus = Some(sel);
                    }
                    *ui.store.borrow_mut() = fresh_store;
                }
            }

            if *ui.refresh_gen.borrow() == my_gen {
                ui.broadcast_bar_state();
                if ui.window.is_visible() {
                    ui.render(true);
                    let cards: Vec<Rc<PlayerCard>> =
                        ui.player_cards.borrow().values().cloned().collect();
                    for card in cards {
                        card.seek_bar.resync_animation();
                    }
                }
            }

            let elapsed = started.elapsed();
            let min_feedback = Duration::from_millis(220);
            if elapsed < min_feedback {
                glib::timeout_future(min_feedback - elapsed).await;
            }

            // Second-pass position check: snaps live ticking D-Bus players while keeping
            // interpolated clocks on frozen-Position players (unless stuck near 0).
            if *ui.refresh_gen.borrow() == my_gen
                && let Some(ref c) = conn_opt
            {
                let buses: Vec<String> = ui
                    .store
                    .borrow()
                    .players
                    .iter()
                    .map(|p| p.bus_name.clone())
                    .collect();
                if !buses.is_empty() {
                    let futs = buses.into_iter().map(|bn| {
                        let c = c.clone();
                        async move { (bn.clone(), fetch_position_only(&c, &bn).await) }
                    });
                    let results = join_all(futs).await;
                    if *ui.refresh_gen.borrow() == my_gen {
                        let mut any_updated = false;
                        {
                            let mut s = ui.store.borrow_mut();
                            for (bn, pos2_opt) in results {
                                if let Some(pos2) = pos2_opt
                                    && let Some(p) = s.players.iter_mut().find(|p| p.bus_name == bn)
                                {
                                    let sample1 = first_samples.get(&bn).copied().flatten();
                                    p.apply_verified_position(sample1, pos2);
                                    any_updated = true;
                                }
                            }
                        }
                        if any_updated {
                            ui.broadcast_bar_state();
                            if ui.window.is_visible() {
                                ui.render(false);
                                let cards: Vec<Rc<PlayerCard>> =
                                    ui.player_cards.borrow().values().cloned().collect();
                                for card in cards {
                                    card.seek_bar.resync_animation();
                                }
                            }
                        }
                    }
                }
            }

            if *ui.refresh_gen.borrow() == my_gen {
                ui.refresh_btn.remove_css_class("refreshing");
            }
        });
    }

    fn select_player(self: &Rc<Self>, bus_name: &str) {
        self.store.borrow_mut().select_player(bus_name);
        self.broadcast_bar_state();
        if self.window.is_visible() {
            self.render(false);
        }
    }

    fn select_player_by_index(self: &Rc<Self>, idx: usize) {
        let target = self.player_order.borrow().get(idx).cloned();
        if let Some(bn) = target {
            self.select_player(&bn);
        }
    }

    fn cycle_active_player(self: &Rc<Self>, dir: isize) {
        let order = self.player_order.borrow().clone();
        if order.len() <= 1 {
            return;
        }
        let cur = self.store.borrow().active_bus_name();
        let cur_idx = cur
            .as_deref()
            .and_then(|b| order.iter().position(|x| x == b))
            .unwrap_or(0) as isize;
        let len = order.len() as isize;
        let next_idx = ((cur_idx + dir) % len + len) % len;
        if let Some(bn) = order.get(next_idx as usize) {
            self.select_player(bn);
        }
    }

    fn raise_and_focus(&self, bus_name: &str) {
        let (can_raise, pid_opt) = self
            .store
            .borrow()
            .players
            .iter()
            .find(|p| p.bus_name == bus_name)
            .map(|p| (p.can_raise, p.pid))
            .unwrap_or((false, None));
        let conn_opt = self.conn.borrow().clone();
        let bn = bus_name.to_string();
        self.hide_popup();

        glib::MainContext::default().spawn_local(async move {
            let raised = if can_raise && let Some(c) = conn_opt {
                raise_player(&c, &bn).await
            } else {
                false
            };
            if !raised && let Some(pid) = pid_opt {
                let cmd = format!("dispatch focuswindow pid:{pid}");
                if hypr_socket_query(&cmd).is_none()
                    && let Ok(child) = Command::new("hyprctl")
                        .args(["dispatch", "focuswindow", &format!("pid:{pid}")])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                {
                    reap_spawned_child(child);
                }
            }
        });
    }

    fn active_player_action(self: &Rc<Self>, method: &'static str, is_track_switch: bool) {
        let Some(bn) = self.store.borrow().active_bus_name() else {
            return;
        };
        self.invoke_player(&bn, method, is_track_switch);
    }

    fn active_seek_delta(self: &Rc<Self>, delta_us: i64) {
        let Some(bn) = self.store.borrow().active_bus_name() else {
            return;
        };
        self.perform_seek_delta(&bn, delta_us);
    }

    fn adjust_active_volume(&self, delta_pct: i32) {
        let Some(bn) = self.store.borrow().active_bus_name() else {
            return;
        };
        let card = self.player_cards.borrow().get(&bn).cloned();
        if let Some(card) = card {
            card.vol_row.adjust_by(delta_pct);
        }
    }

    fn toggle_active_mute(&self) {
        let Some(bn) = self.store.borrow().active_bus_name() else {
            return;
        };
        let card = self.player_cards.borrow().get(&bn).cloned();
        if let Some(card) = card {
            card.vol_row.toggle_mute();
        }
    }

    fn set_mpris_volume(self: &Rc<Self>, bus_name: &str, vol: f64) {
        {
            let mut s = self.store.borrow_mut();
            if let Some(p) = s.players.iter_mut().find(|p| p.bus_name == bus_name) {
                p.optimistic_set_volume(vol);
            }
        }
        let Some(c) = self.conn.borrow().clone() else {
            return;
        };
        let bn = bus_name.to_string();
        glib::MainContext::default().spawn_local(async move {
            set_player_property(&c, &bn, "Volume", Value::from(vol.clamp(0.0, 1.5))).await;
        });
    }

    fn toggle_shuffle(self: &Rc<Self>, bus_name: &str) {
        let next_sh = {
            let mut s = self.store.borrow_mut();
            let Some(p) = s.players.iter_mut().find(|p| p.bus_name == bus_name) else {
                return;
            };
            let Some(next) = p.shuffle.map(|v| !v) else {
                return;
            };
            p.optimistic_set_shuffle(next);
            next
        };
        if self.window.is_visible() {
            self.render(false);
        }
        if let Some(c) = self.conn.borrow().clone() {
            let bn = bus_name.to_string();
            glib::MainContext::default().spawn_local(async move {
                set_player_property(&c, &bn, "Shuffle", Value::from(next_sh)).await;
            });
        }
    }

    fn cycle_loop(self: &Rc<Self>, bus_name: &str) {
        let next_lp = {
            let mut s = self.store.borrow_mut();
            let Some(p) = s.players.iter_mut().find(|p| p.bus_name == bus_name) else {
                return;
            };
            let Some(next) = p.loop_status.as_deref().map(|st| match st {
                "None" => "Playlist".to_string(),
                "Playlist" => "Track".to_string(),
                _ => "None".to_string(),
            }) else {
                return;
            };
            p.optimistic_set_loop(next.clone());
            next
        };
        if self.window.is_visible() {
            self.render(false);
        }
        if let Some(c) = self.conn.borrow().clone() {
            let bn = bus_name.to_string();
            glib::MainContext::default().spawn_local(async move {
                set_player_property(&c, &bn, "LoopStatus", Value::from(next_lp.as_str())).await;
            });
        }
    }

    fn perform_seek(self: &Rc<Self>, bus_name: &str, pos_us: i64) {
        let (target_bus, track_id, prev_pos, expected_gen) = {
            let mut s = self.store.borrow_mut();
            let Some(p) = s.players.iter_mut().find(|p| p.bus_name == bus_name) else {
                return;
            };
            let prev = p.current_position_us();
            p.optimistic_seek(pos_us);
            (p.bus_name.clone(), p.track_id.clone(), prev, p.state_gen)
        };
        let Some(c) = self.conn.borrow().clone() else {
            return;
        };
        let ui = self.clone();
        glib::MainContext::default().spawn_local(async move {
            seek_player_to(&c, &target_bus, track_id.as_deref(), pos_us, prev_pos).await;
            glib::timeout_future(Duration::from_millis(450)).await;
            if ui.window.is_visible() {
                ui.reconcile_player_targeted(c, target_bus, expected_gen);
            }
        });
    }

    fn perform_seek_delta(self: &Rc<Self>, bus_name: &str, delta_us: i64) {
        let (target_bus, track_id, prev_pos, new_pos, has_len, expected_gen) = {
            let mut s = self.store.borrow_mut();
            let Some(p) = s.players.iter_mut().find(|p| p.bus_name == bus_name) else {
                return;
            };
            if !p.can_seek {
                return;
            }
            let prev = p.current_position_us();
            let target = if p.length_us > 0 {
                prev.saturating_add(delta_us).clamp(0, p.length_us)
            } else {
                prev.saturating_add(delta_us).max(0)
            };
            p.optimistic_seek(target);
            (
                p.bus_name.clone(),
                p.track_id.clone(),
                prev,
                target,
                p.length_us > 0,
                p.state_gen,
            )
        };
        if self.window.is_visible() {
            self.render(false);
        }
        let Some(c) = self.conn.borrow().clone() else {
            return;
        };
        let ui = self.clone();
        glib::MainContext::default().spawn_local(async move {
            if has_len {
                seek_player_to(&c, &target_bus, track_id.as_deref(), new_pos, prev_pos).await;
            } else {
                call_seek_delta(&c, &target_bus, delta_us).await;
            }
            glib::timeout_future(Duration::from_millis(450)).await;
            if ui.window.is_visible() {
                ui.reconcile_player_targeted(c, target_bus, expected_gen);
            }
        });
    }

    fn invoke_player(self: &Rc<Self>, bus_name: &str, method: &'static str, is_track_switch: bool) {
        let expected_gen = {
            let mut s = self.store.borrow_mut();
            let Some(p) = s.players.iter_mut().find(|p| p.bus_name == bus_name) else {
                return;
            };
            if method == "PlayPause" {
                p.optimistic_toggle_play_pause();
            } else {
                p.bump_gen();
            }
            p.state_gen
        };

        if is_track_switch && let Some(card) = self.player_cards.borrow().get(bus_name) {
            card.seek_bar.clear_seek_suppression();
        }
        self.broadcast_bar_state();
        if self.window.is_visible() {
            self.render(false);
        }

        let Some(c) = self.conn.borrow().clone() else {
            return;
        };
        let bn = bus_name.to_string();
        let ui = self.clone();
        glib::MainContext::default().spawn_local(async move {
            call_player_method(&c, &bn, method).await;
            ui.audio_backend.request_refresh();
            glib::timeout_future(Duration::from_millis(280)).await;
            ui.reconcile_player_targeted(c, bn, expected_gen);
        });
    }

    /// Lightweight 1.0s `Get(Position)`-only sync while popup is visible & playing.
    fn sync_positions_parallel(self: &Rc<Self>) {
        let Some(c) = self.conn.borrow().clone() else {
            return;
        };
        let playing_buses: Vec<String> = self
            .store
            .borrow()
            .players
            .iter()
            .filter(|p| p.status == PlaybackStatus::Playing)
            .map(|p| p.bus_name.clone())
            .collect();
        if playing_buses.is_empty() {
            return;
        }
        let ui = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let futs = playing_buses.into_iter().map(|bn| {
                let c = c.clone();
                async move { (bn.clone(), fetch_position_only(&c, &bn).await) }
            });
            let results = join_all(futs).await;
            let mut changed = false;
            {
                let mut s = ui.store.borrow_mut();
                for (bn, pos_opt) in results {
                    if let Some(pos) = pos_opt
                        && let Some(p) = s.players.iter_mut().find(|p| p.bus_name == bn)
                    {
                        let prev = p.base_position_us;
                        let prev_at = p.position_updated_at;
                        p.apply_position_sample(pos);
                        if p.base_position_us != prev || p.position_updated_at != prev_at {
                            changed = true;
                        }
                    }
                }
            }
            if changed && ui.window.is_visible() {
                ui.render(false);
            }
        });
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
        let id = glib::timeout_add_local(Duration::from_millis(1000), move || {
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
            ui.sync_positions_parallel();
            glib::ControlFlow::Continue
        });
        *self.visible_sync_timer.borrow_mut() = Some(id);
    }

    fn show_popup(self: &Rc<Self>) {
        *self.want_visible.borrow_mut() = true;
        if let Some(id) = self.hide_timer.borrow_mut().take() {
            id.remove();
        }

        // Calibrate monitor & horizontal placement under the music pill
        let placement = query_hypr_placement();
        if let Some(mon_name) = placement.monitor_name {
            let changed = *self.last_monitor_name.borrow() != Some(mon_name.clone());
            if changed && let Some(gdk_mon) = find_gdk_monitor(&mon_name) {
                self.window.set_monitor(Some(&gdk_mon));
                *self.last_monitor_name.borrow_mut() = Some(mon_name);
            }
        }
        if let Some(ax) = placement.anchor_x {
            *self.anchor_x.borrow_mut() = ax;
        }
        self.revealer.set_margin_start(*self.anchor_x.borrow());

        let cards_snapshot: Vec<Rc<PlayerCard>> =
            self.player_cards.borrow().values().cloned().collect();
        for card in &cards_snapshot {
            card.seek_bar.clear_seek_suppression();
        }

        self.render(true);
        self.audio_backend.request_refresh();
        self.window.set_visible(true);
        self.window.present();
        self.revealer.set_reveal_child(true);

        let post_cards: Vec<Rc<PlayerCard>> =
            self.player_cards.borrow().values().cloned().collect();
        for card in post_cards {
            card.seek_bar.resync_animation();
        }

        let any_playing = self
            .store
            .borrow()
            .players
            .iter()
            .any(|p| p.status == PlaybackStatus::Playing);
        self.sync_visible_timer(any_playing);

        // Background non-disruptive parallel sync on open (including pruning dead players)
        let ui = self.clone();
        if let Some(c) = self.conn.borrow().clone() {
            glib::MainContext::default().spawn_local(async move {
                let discovered = fetch_all_players_parallel(&c).await;
                let live_buses: HashSet<String> = discovered
                    .iter()
                    .map(|(ps, _)| ps.bus_name.clone())
                    .collect();
                {
                    let mut s = ui.store.borrow_mut();
                    let gone: Vec<String> = s
                        .players
                        .iter()
                        .filter(|p| !live_buses.contains(&p.bus_name))
                        .map(|p| p.bus_name.clone())
                        .collect();
                    for bus in gone {
                        s.remove_player(&bus);
                        ui.retry_gens.borrow_mut().remove(&bus);
                    }
                    for (ps, owner) in discovered {
                        s.upsert_player(ps, owner);
                    }
                }
                ui.broadcast_bar_state();
                if ui.window.is_visible() {
                    ui.render(false);
                }
            });
        }
    }

    fn hide_popup(&self) {
        *self.want_visible.borrow_mut() = false;
        for card in self.player_cards.borrow().values() {
            card.set_popup_visible(false);
        }
        if let Some(id) = self.visible_sync_timer.borrow_mut().take() {
            id.remove();
        }
        if let Some(id) = self.hide_timer.borrow_mut().take() {
            id.remove();
        }

        self.revealer.set_reveal_child(false);
        let win = self.window.clone();
        let want_vis = self.want_visible.clone();
        let hide_slot = self.hide_timer.clone();
        let id = glib::timeout_add_local(Duration::from_millis(120), move || {
            *hide_slot.borrow_mut() = None;
            if !*want_vis.borrow() {
                win.set_visible(false);
            }
            glib::ControlFlow::Break
        });
        *self.hide_timer.borrow_mut() = Some(id);
    }

    fn shutdown(&self) {
        *self.want_visible.borrow_mut() = false;
        if let Some(id) = self.hide_timer.borrow_mut().take() {
            id.remove();
        }
        if let Some(id) = self.visible_sync_timer.borrow_mut().take() {
            id.remove();
        }
        self.window.set_visible(false);
        if let Some(srv) = self.ipc_server.borrow_mut().take() {
            srv.stop();
        }
        self.audio_backend.stop();
        self.art_loader.stop();
        let drained_cards: Vec<Rc<PlayerCard>> = self
            .player_cards
            .borrow_mut()
            .drain()
            .map(|(_, c)| c)
            .collect();
        for c in drained_cards {
            c.stop();
        }
        let drained_rows: Vec<Rc<OtherAudioRow>> = self
            .other_rows
            .borrow_mut()
            .drain()
            .map(|(_, r)| r)
            .collect();
        for r in drained_rows {
            r.stop();
        }
    }

    fn render(self: &Rc<Self>, allow_reorder: bool) {
        let (sorted_players, active_bus) = {
            let s = self.store.borrow();
            (s.sorted_players(), s.active_bus_name())
        };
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
            let drained_cards: Vec<Rc<PlayerCard>> = self
                .player_cards
                .borrow_mut()
                .drain()
                .map(|(_, c)| c)
                .collect();
            for c in drained_cards {
                c.stop();
                self.players_box.remove(&c.root);
            }
            self.player_order.borrow_mut().clear();
            let drained_rows: Vec<Rc<OtherAudioRow>> = self
                .other_rows
                .borrow_mut()
                .drain()
                .map(|(_, r)| r)
                .collect();
            for r in drained_rows {
                r.stop();
                self.other_list_box.remove(&r.root);
            }
            self.other_order.borrow_mut().clear();
            return;
        }

        self.empty_box.set_visible(false);
        self.scroll_win.set_visible(true);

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

        let removed_cards: Vec<Rc<PlayerCard>> = {
            let mut cards = self.player_cards.borrow_mut();
            let to_remove: Vec<String> = cards
                .keys()
                .filter(|k| !live_set.contains(*k))
                .cloned()
                .collect();
            to_remove
                .into_iter()
                .filter_map(|k| cards.remove(&k))
                .collect()
        };
        for c in removed_cards {
            c.stop();
            self.players_box.remove(&c.root);
        }

        let order_changed = *self.player_order.borrow() != target_order;
        let is_vis = *self.want_visible.borrow();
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

        let multi_players = sorted_players.len() > 1;
        let by_bus: HashMap<&str, &PlayerState> = sorted_players
            .iter()
            .map(|p| (p.bus_name.as_str(), p))
            .collect();
        let cards_snapshot: Vec<(String, Rc<PlayerCard>)> = self
            .player_cards
            .borrow()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (bn, card) in cards_snapshot {
            if let Some(p) = by_bus.get(bn.as_str()) {
                let s_slice = matched_by_bus.get(&bn).map(|v| v.as_slice()).unwrap_or(&[]);
                let is_active = active_bus.as_deref() == Some(bn.as_str());
                card.update(
                    p,
                    is_active,
                    multi_players,
                    s_slice,
                    &self.art_cache,
                    &self.art_loader,
                );
                card.set_popup_visible(is_vis);
            }
        }

        let other_ids: Vec<u32> = unmatched_streams.iter().map(|s| s.index).collect();
        let other_set: HashSet<u32> = other_ids.iter().copied().collect();
        let removed_rows: Vec<Rc<OtherAudioRow>> = {
            let mut rows = self.other_rows.borrow_mut();
            let to_remove: Vec<u32> = rows
                .keys()
                .filter(|k| !other_set.contains(*k))
                .copied()
                .collect();
            to_remove
                .into_iter()
                .filter_map(|id| rows.remove(&id))
                .collect()
        };
        for r in removed_rows {
            r.stop();
            self.other_list_box.remove(&r.root);
        }

        let other_order_changed = *self.other_order.borrow() != other_ids;
        {
            let mut rows = self.other_rows.borrow_mut();
            for s in &unmatched_streams {
                let row = rows.entry(s.index).or_insert_with(|| {
                    let r = OtherAudioRow::new(self.audio_backend.clone());
                    self.other_list_box.append(&r.root);
                    r
                });
                row.update(s);
            }
            if other_order_changed {
                let mut prev_widget: Option<gtk4::Box> = None;
                for id in &other_ids {
                    if let Some(r) = rows.get(id) {
                        self.other_list_box
                            .reorder_child_after(&r.root, prev_widget.as_ref());
                        prev_widget = Some(r.root.clone());
                    }
                }
            }
        }
        *self.other_order.borrow_mut() = other_ids;

        let show_other = !unmatched_streams.is_empty();
        self.other_section_lbl.set_visible(show_other);
        self.other_card.set_visible(show_other);

        let any_playing = sorted_players
            .iter()
            .any(|p| p.status == PlaybackStatus::Playing);
        self.sync_visible_timer(is_vis && any_playing);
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

fn run_gui_app(initial_show: bool) -> i32 {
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
            ui.start_ipc();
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
        app.connect_shutdown(move |_app| {
            if let Some(ui) = ui_slot.borrow_mut().take() {
                ui.shutdown();
            }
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
        app.connect_shutdown(move |_app| {
            if let Some(ui) = ui_slot.borrow_mut().take() {
                ui.shutdown();
            }
        });
    }

    {
        let ui_slot = ui_slot.clone();
        let hold_guard = hold_guard.clone();
        let show_on_cold_start = Rc::new(RefCell::new(initial_show));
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
                let first_cold = std::mem::replace(&mut *show_on_cold_start.borrow_mut(), false);
                match action {
                    "daemon" => {}
                    "show" => {
                        if first_cold && !*ui.initial_ready.borrow() {
                            // Wait briefly (up to 250ms) for initial parallel discovery to avoid empty flash
                            let ui_w = ui.clone();
                            *ui.want_visible.borrow_mut() = true;
                            glib::MainContext::default().spawn_local(async move {
                                glib::timeout_future(Duration::from_millis(250)).await;
                                if *ui_w.want_visible.borrow() && !ui_w.window.is_visible() {
                                    ui_w.show_popup();
                                }
                            });
                        } else {
                            ui.show_popup();
                        }
                    }
                    "hide" => ui.hide_popup(),
                    "refresh" => ui.force_refresh(),
                    _ => {
                        if first_cold && !*ui.initial_ready.borrow() {
                            let ui_w = ui.clone();
                            *ui.want_visible.borrow_mut() = true;
                            glib::MainContext::default().spawn_local(async move {
                                glib::timeout_future(Duration::from_millis(250)).await;
                                if *ui_w.want_visible.borrow() && !ui_w.window.is_visible() {
                                    ui_w.show_popup();
                                }
                            });
                        } else if *ui.want_visible.borrow() {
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
                std::process::exit(run_socket_watch(mode));
            }
            "prev" => {
                if send_command("prev", Duration::from_millis(400)).is_ok() {
                    std::process::exit(0);
                }
                std::process::exit(run_fallback_control_command("Previous"));
            }
            "play-pause" => {
                if send_command("play-pause", Duration::from_millis(400)).is_ok() {
                    std::process::exit(0);
                }
                std::process::exit(run_fallback_control_command("PlayPause"));
            }
            "next" => {
                if send_command("next", Duration::from_millis(400)).is_ok() {
                    std::process::exit(0);
                }
                std::process::exit(run_fallback_control_command("Next"));
            }
            "--quit" => {
                let _ = send_command("quit", Duration::from_millis(300));
                std::process::exit(0);
            }
            "--hide" => {
                let _ = send_command("hide", Duration::from_millis(300));
                std::process::exit(0);
            }
            "--refresh" => {
                if send_command("refresh", Duration::from_millis(400)).is_ok() {
                    std::process::exit(0);
                }
                std::process::exit(1);
            }
            "--show" => {
                if send_command("show", Duration::from_millis(300)).is_ok() {
                    std::process::exit(0);
                }
                std::process::exit(run_gui_app(true));
            }
            "--toggle" => {
                if send_command("toggle", Duration::from_millis(300)).is_ok() {
                    std::process::exit(0);
                }
                std::process::exit(run_gui_app(true));
            }
            "--daemon" => {
                std::process::exit(run_gui_app(false));
            }
            _ => {}
        }
    }
    if send_command("toggle", Duration::from_millis(300)).is_ok() {
        std::process::exit(0);
    }
    std::process::exit(run_gui_app(true));
}
