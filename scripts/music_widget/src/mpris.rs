use std::collections::HashMap;
use std::future::Future;
use std::pin::pin;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use futures_util::future::{Either, join_all, join4, select};
use gtk4::glib;
use zbus::fdo::DBusProxy;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};
use zbus::{Connection, MatchRule, MessageStream};

pub const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";
pub const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
pub const MPRIS_ROOT_IFACE: &str = "org.mpris.MediaPlayer2";
pub const MPRIS_PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";
const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";

pub const DBUS_CALL_TIMEOUT: Duration = Duration::from_millis(800);
const LIVE_DRIFT_SYNC_US: i64 = 650_000;
const SEEK_HOLD_DURATION: Duration = Duration::from_millis(1500);

/// Runs an async future with a hard wall-clock timeout using GLib's main context timer.
pub async fn with_timeout<F, T>(dur: Duration, fut: F) -> Option<T>
where
    F: Future<Output = T>,
{
    let fut_pin = pin!(fut);
    let timer_pin = pin!(glib::timeout_future(dur));
    match select(fut_pin, timer_pin).await {
        Either::Left((val, _)) => Some(val),
        Either::Right(((), _)) => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackStatus {
    Playing,
    Paused,
    Stopped,
}

impl PlaybackStatus {
    pub fn from_str(s: &str) -> Self {
        match s {
            "Playing" => Self::Playing,
            "Paused" => Self::Paused,
            _ => Self::Stopped,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PlayerState {
    pub bus_name: String,
    pub pid: Option<u32>,
    pub identity: String,
    pub desktop_entry: String,
    pub can_raise: bool,
    pub status: PlaybackStatus,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub url: String,
    pub art_url: String,
    pub track_id: Option<String>,
    pub length_us: i64,
    pub base_position_us: i64,
    pub position_updated_at: Instant,
    pub last_dbus_pos_us: Option<i64>,
    pub position_is_frozen: bool,
    pub seek_hold_until: Option<Instant>,
    pub track_started_at: Instant,
    pub rate: f64,
    pub mpris_volume: Option<f64>,
    pub can_seek: bool,
    pub can_go_next: bool,
    pub can_go_previous: bool,
    pub can_play: bool,
    pub can_pause: bool,
    pub shuffle: Option<bool>,
    pub loop_status: Option<String>,
    pub state_gen: u64,
}

impl PlayerState {
    pub fn new(bus_name: String) -> Self {
        let fallback_name = bus_name
            .strip_prefix(MPRIS_PREFIX)
            .unwrap_or(&bus_name)
            .split('.')
            .next()
            .unwrap_or("Player")
            .to_string();
        Self {
            bus_name,
            pid: None,
            identity: fallback_name,
            desktop_entry: String::new(),
            can_raise: false,
            status: PlaybackStatus::Stopped,
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            url: String::new(),
            art_url: String::new(),
            track_id: None,
            length_us: 0,
            base_position_us: 0,
            position_updated_at: Instant::now(),
            last_dbus_pos_us: None,
            position_is_frozen: false,
            seek_hold_until: None,
            track_started_at: Instant::now(),
            rate: 1.0,
            mpris_volume: None,
            can_seek: false,
            can_go_next: false,
            can_go_previous: false,
            can_play: true,
            can_pause: true,
            shuffle: None,
            loop_status: None,
            state_gen: 1,
        }
    }

    pub fn bump_gen(&mut self) {
        self.state_gen = self.state_gen.wrapping_add(1);
    }

    pub fn current_position_us(&self) -> i64 {
        let pos = if self.status == PlaybackStatus::Playing {
            let elapsed_us = (self.position_updated_at.elapsed().as_secs_f64()
                * 1_000_000.0
                * self.rate.max(0.0)) as i64;
            self.base_position_us.saturating_add(elapsed_us)
        } else {
            self.base_position_us
        };
        if self.length_us > 0 {
            pos.clamp(0, self.length_us)
        } else {
            pos.max(0)
        }
    }

    pub fn display_title(&self) -> String {
        if !self.title.trim().is_empty() {
            self.title.trim().to_string()
        } else {
            self.identity.clone()
        }
    }

    pub fn display_subtitle(&self) -> String {
        let artist = self.artist.trim();
        let album = self.album.trim();
        match (artist.is_empty(), album.is_empty()) {
            (false, false) => format!("{artist} • {album}"),
            (false, true) => artist.to_string(),
            (true, false) => album.to_string(),
            (true, true) => self.identity.clone(),
        }
    }

    pub fn player_icon(&self) -> &'static str {
        let lower =
            format!("{} {} {}", self.bus_name, self.identity, self.desktop_entry).to_lowercase();
        if lower.contains("spotify") {
            "󰓇"
        } else if lower.contains("firefox") {
            "󰈹"
        } else if lower.contains("chrom") || lower.contains("brave") {
            ""
        } else if lower.contains("vlc") {
            "󰕼"
        } else if lower.contains("mpv") {
            ""
        } else {
            "󰎈"
        }
    }

    pub fn optimistic_toggle_play_pause(&mut self) {
        self.base_position_us = self.current_position_us();
        self.position_updated_at = Instant::now();
        self.status = match self.status {
            PlaybackStatus::Playing => PlaybackStatus::Paused,
            PlaybackStatus::Paused | PlaybackStatus::Stopped => PlaybackStatus::Playing,
        };
        self.bump_gen();
    }

    fn is_seek_held(&self) -> bool {
        self.seek_hold_until
            .is_some_and(|until| Instant::now() < until)
    }

    fn is_spurious_mid_track_zero(&self, pos_us: i64, prev_interp: i64) -> bool {
        pos_us == 0
            && self.status == PlaybackStatus::Playing
            && prev_interp >= 1_500_000
            && (self.length_us <= 0 || prev_interp < self.length_us.saturating_sub(3_000_000))
    }

    pub fn optimistic_seek(&mut self, pos_us: i64) {
        let clamped = if self.length_us > 0 {
            pos_us.clamp(0, self.length_us)
        } else {
            pos_us.max(0)
        };
        self.base_position_us = clamped;
        self.position_updated_at = Instant::now();
        self.seek_hold_until = Some(Instant::now() + SEEK_HOLD_DURATION);
        self.bump_gen();
    }

    pub fn optimistic_set_shuffle(&mut self, shuffle: bool) {
        self.shuffle = Some(shuffle);
        self.bump_gen();
    }

    pub fn optimistic_set_loop(&mut self, loop_status: String) {
        self.loop_status = Some(loop_status);
        self.bump_gen();
    }

    pub fn optimistic_set_volume(&mut self, vol: f64) {
        self.mpris_volume = Some(vol.clamp(0.0, 1.5));
        self.bump_gen();
    }

    pub fn apply_root_properties(&mut self, props: &HashMap<String, OwnedValue>) {
        if let Some(v) = props.get("Identity")
            && let Some(id) = value_as_str(v)
        {
            let trimmed = id.trim();
            if !trimmed.is_empty() {
                self.identity = trimmed.to_string();
            }
        }
        if let Some(v) = props.get("DesktopEntry")
            && let Some(de) = value_as_str(v)
        {
            self.desktop_entry = de.trim().to_string();
        }
        if let Some(v) = props.get("CanRaise")
            && let Some(b) = value_as_bool(v)
        {
            self.can_raise = b;
        }
        self.bump_gen();
    }

    /// Applies an incoming `PropertiesChanged` map for `org.mpris.MediaPlayer2.Player`;
    /// returns `true` if track identity changed.
    pub fn apply_properties(&mut self, props: &HashMap<String, OwnedValue>) -> bool {
        let mut track_changed = false;

        if let Some(v) = props.get("PlaybackStatus")
            && let Some(s) = value_as_str(v)
        {
            let new_status = PlaybackStatus::from_str(&s);
            if new_status != self.status {
                self.base_position_us = self.current_position_us();
                self.position_updated_at = Instant::now();
                self.status = new_status;
            }
        }
        if let Some(v) = props.get("Rate")
            && let Some(r) = value_as_f64(v)
            && r.is_finite()
            && r > 0.0
        {
            self.base_position_us = self.current_position_us();
            self.position_updated_at = Instant::now();
            self.rate = r;
        }
        if let Some(v) = props.get("Volume")
            && let Some(vol) = value_as_f64(v)
            && vol.is_finite()
            && vol >= 0.0
        {
            self.mpris_volume = Some(vol.clamp(0.0, 1.5));
        }
        if let Some(v) = props.get("Position")
            && let Some(p) = value_as_i64(v)
        {
            self.apply_position_sample(p.max(0));
        }
        if let Some(v) = props.get("CanSeek")
            && let Some(b) = value_as_bool(v)
        {
            self.can_seek = b;
        }
        if let Some(v) = props.get("CanGoNext")
            && let Some(b) = value_as_bool(v)
        {
            self.can_go_next = b;
        }
        if let Some(v) = props.get("CanGoPrevious")
            && let Some(b) = value_as_bool(v)
        {
            self.can_go_previous = b;
        }
        if let Some(v) = props.get("CanPlay")
            && let Some(b) = value_as_bool(v)
        {
            self.can_play = b;
        }
        if let Some(v) = props.get("CanPause")
            && let Some(b) = value_as_bool(v)
        {
            self.can_pause = b;
        }
        if let Some(v) = props.get("Shuffle") {
            self.shuffle = value_as_bool(v);
        }
        if let Some(v) = props.get("LoopStatus") {
            self.loop_status = value_as_str(v);
        }
        if let Some(v) = props.get("Metadata") {
            track_changed = self.apply_metadata(v);
        }

        self.bump_gen();
        track_changed
    }

    pub fn apply_metadata(&mut self, val: &OwnedValue) -> bool {
        let Ok(dict) = <&zbus::zvariant::Dict>::try_from(&**val) else {
            return false;
        };

        let mut new_title = String::new();
        let mut new_artist = String::new();
        let mut new_album = String::new();
        let mut new_url = String::new();
        let mut new_art_url = String::new();
        let mut new_track_id: Option<String> = None;
        let mut new_length_us: Option<i64> = None;

        for (k, v) in dict.iter() {
            let Ok(key) = <&str>::try_from(k) else {
                continue;
            };
            match key {
                "xesam:title" => {
                    if let Some(s) = raw_value_as_str(v) {
                        new_title = s;
                    }
                }
                "xesam:album" => {
                    if let Some(s) = raw_value_as_str(v) {
                        new_album = s;
                    }
                }
                "xesam:url" => {
                    if let Some(s) = raw_value_as_str(v) {
                        new_url = s;
                    }
                }
                "xesam:artist" => {
                    if let Some(arr) = raw_value_as_str_list(v) {
                        new_artist = arr
                            .into_iter()
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join(", ");
                    } else if let Some(s) = raw_value_as_str(v) {
                        new_artist = s.trim().to_string();
                    }
                }
                "mpris:artUrl" => {
                    if let Some(s) = raw_value_as_str(v) {
                        new_art_url = s.trim().to_string();
                    }
                }
                "mpris:trackid" => {
                    new_track_id = raw_value_as_str(v);
                }
                "mpris:length" => {
                    if let Some(len) = raw_value_as_i64(v)
                        && len > 0
                    {
                        new_length_us = Some(len);
                    }
                }
                _ => {}
            }
        }

        // Ignore transient empty metadata blips while a known track is active.
        if new_title.is_empty() && !self.title.is_empty() && new_track_id.is_none() {
            return false;
        }

        // Guard against two-stage or partial browser metadata emissions (e.g. title arrives
        // first, or an update omits artist/trackid/url for the same active track).
        let track_id_compatible = match (&self.track_id, &new_track_id) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        let artist_compatible =
            self.artist.is_empty() || new_artist.is_empty() || self.artist == new_artist;
        let url_compatible = self.url.is_empty() || new_url.is_empty() || self.url == new_url;
        let same_title_nonempty = !self.title.is_empty() && self.title == new_title;
        let track_id_same_known = self.track_id.is_some() && self.track_id == new_track_id;
        let title_changed_nonempty =
            !self.title.is_empty() && !new_title.is_empty() && self.title != new_title;

        let track_changed = if track_id_same_known {
            title_changed_nonempty
        } else if same_title_nonempty && track_id_compatible && artist_compatible && url_compatible
        {
            false
        } else {
            self.track_id != new_track_id
                || self.title != new_title
                || self.artist != new_artist
                || (!new_url.is_empty() && !self.url.is_empty() && self.url != new_url)
        };

        if track_changed {
            self.title = new_title;
            self.artist = new_artist;
            self.album = new_album;
            self.url = new_url;
            self.art_url = new_art_url;
            self.track_id = new_track_id;
        } else {
            if !new_title.is_empty() {
                self.title = new_title;
            }
            if !new_artist.is_empty() {
                self.artist = new_artist;
            }
            if !new_album.is_empty() {
                self.album = new_album;
            }
            if !new_url.is_empty() {
                self.url = new_url;
            }
            if !new_art_url.is_empty() {
                self.art_url = new_art_url;
            }
            if new_track_id.is_some() {
                self.track_id = new_track_id;
            }
        }

        match new_length_us {
            Some(len) => self.length_us = len,
            None if track_changed => self.length_us = 0,
            None => {}
        }

        if track_changed {
            self.base_position_us = 0;
            self.position_updated_at = Instant::now();
            self.last_dbus_pos_us = None;
            self.position_is_frozen = false;
            self.seek_hold_until = None;
            self.track_started_at = Instant::now();
        }
        track_changed
    }

    pub fn is_same_track(&self, other: &PlayerState) -> bool {
        if self.track_id.is_some() && other.track_id.is_some() && self.track_id != other.track_id {
            return false;
        }
        self.title == other.title
            && (self.artist == other.artist || self.artist.is_empty() || other.artist.is_empty())
            && (self.url.is_empty() || other.url.is_empty() || self.url == other.url)
    }

    /// Applies a single `Position` reading (from lightweight 1s sync or `Get(Position)`),
    /// preserving local interpolation when the player reports frozen positions (Firefox)
    /// and tightening real drift sync to 650ms.
    pub fn apply_position_sample(&mut self, fresh_pos_us: i64) {
        let fresh_pos_us = fresh_pos_us.max(0);
        let prev_interp = self.current_position_us();
        let prev_dbus_pos = self.last_dbus_pos_us;
        let dbus_pos_changed = prev_dbus_pos.is_some_and(|p| p != fresh_pos_us);
        let stale_end = self.length_us > 10_000_000
            && fresh_pos_us >= self.length_us - 2_000_000
            && self.track_started_at.elapsed() < Duration::from_secs(2);

        self.last_dbus_pos_us = Some(fresh_pos_us);

        if self.is_seek_held() {
            if dbus_pos_changed
                && !stale_end
                && !self.is_spurious_mid_track_zero(fresh_pos_us, prev_interp)
                && (fresh_pos_us - prev_interp).abs() <= 2_000_000
            {
                self.base_position_us = fresh_pos_us;
                self.position_updated_at = Instant::now();
                self.position_is_frozen = false;
                self.seek_hold_until = None;
            }
            return;
        }

        if self.status == PlaybackStatus::Playing {
            if self.is_spurious_mid_track_zero(fresh_pos_us, prev_interp) {
                self.position_is_frozen = true;
            } else if prev_dbus_pos.is_none() {
                if !stale_end && !(fresh_pos_us == 0 && prev_interp >= 1_500_000) {
                    self.base_position_us = fresh_pos_us;
                    self.position_updated_at = Instant::now();
                    self.position_is_frozen = false;
                }
            } else if !dbus_pos_changed {
                // Frozen D-Bus Position (e.g. Firefox): keep smoothly advancing local clock
                self.position_is_frozen = true;
            } else if !stale_end {
                self.position_is_frozen = false;
                let drift = (fresh_pos_us - prev_interp).abs();
                if drift >= LIVE_DRIFT_SYNC_US || fresh_pos_us > prev_interp.saturating_add(250_000)
                {
                    self.base_position_us = fresh_pos_us;
                    self.position_updated_at = Instant::now();
                }
            }
        } else if dbus_pos_changed || prev_dbus_pos.is_none() {
            self.base_position_us = fresh_pos_us;
            self.position_updated_at = Instant::now();
            self.position_is_frozen = false;
        }
    }

    /// Applies a second-pass position reading during manual Refresh (`force_refresh`)
    /// so genuinely live ticking D-Bus players snap back cleanly while frozen/0-reporting
    /// players preserve the interpolated clock unless stuck at 0.
    pub fn apply_verified_position(&mut self, sample1: Option<i64>, sample2: i64) {
        let sample2 = sample2.max(0);
        if self.status != PlaybackStatus::Playing {
            if sample2 > 0 || self.current_position_us() < 1_500_000 {
                self.base_position_us = sample2;
                self.position_updated_at = Instant::now();
                self.last_dbus_pos_us = Some(sample2);
                self.position_is_frozen = false;
                self.seek_hold_until = None;
                self.bump_gen();
            }
            return;
        }

        let prev_interp = self.current_position_us();
        match sample1 {
            Some(p1) if sample2 > p1 => {
                // Confirmed live ticking D-Bus clock
                self.base_position_us = sample2;
                self.position_updated_at = Instant::now();
                self.last_dbus_pos_us = Some(sample2);
                self.position_is_frozen = false;
                self.seek_hold_until = None;
                self.bump_gen();
            }
            Some(p1) if sample2 == p1 => {
                // Confirmed frozen D-Bus clock
                self.last_dbus_pos_us = Some(sample2);
                self.position_is_frozen = true;
                if sample2 > 0 && prev_interp < 1_000_000 {
                    self.base_position_us = sample2;
                    self.position_updated_at = Instant::now();
                    self.bump_gen();
                }
            }
            Some(_) => {
                // Sample moved backwards (e.g. user restarted or sought during refresh window)
                if !self.is_spurious_mid_track_zero(sample2, prev_interp) {
                    self.base_position_us = sample2;
                    self.position_updated_at = Instant::now();
                    self.last_dbus_pos_us = Some(sample2);
                    self.position_is_frozen = false;
                    self.seek_hold_until = None;
                    self.bump_gen();
                }
            }
            None => self.apply_position_sample(sample2),
        }
    }

    /// Merges a freshly polled D-Bus `PlayerState` into `self` without letting browsers that return
    /// a frozen `Position` (notably Firefox MPRIS after track changes) reset our local clock.
    pub fn merge_fresh(&mut self, fresh: PlayerState) {
        let same_track = self.is_same_track(&fresh);
        let prev_interp = self.current_position_us();
        let prev_dbus_pos = self.last_dbus_pos_us;
        let prev_status = self.status;
        let prev_base = self.base_position_us;
        let prev_at = self.position_updated_at;
        let prev_len = self.length_us;
        let prev_started = self.track_started_at;
        let prev_gen = self.state_gen;
        let prev_frozen = self.position_is_frozen;
        let prev_seek_hold = self.seek_hold_until;
        let prev_title = if same_track && fresh.title.is_empty() {
            Some(std::mem::take(&mut self.title))
        } else {
            None
        };
        let prev_artist = if same_track && fresh.artist.is_empty() {
            Some(std::mem::take(&mut self.artist))
        } else {
            None
        };
        let prev_album = if same_track && fresh.album.is_empty() {
            Some(std::mem::take(&mut self.album))
        } else {
            None
        };
        let prev_url = if same_track && fresh.url.is_empty() {
            Some(std::mem::take(&mut self.url))
        } else {
            None
        };
        let prev_art_url = if same_track && fresh.art_url.is_empty() {
            Some(std::mem::take(&mut self.art_url))
        } else {
            None
        };
        let prev_track_id = if same_track && fresh.track_id.is_none() {
            self.track_id.take()
        } else {
            None
        };

        let merged_len = if same_track && fresh.length_us <= 0 {
            prev_len
        } else {
            fresh.length_us
        };

        *self = fresh;
        self.length_us = merged_len;
        self.state_gen = prev_gen.wrapping_add(1);

        if !same_track {
            if merged_len > 10_000_000 && self.base_position_us >= merged_len - 2_000_000 {
                self.base_position_us = 0;
                self.position_updated_at = Instant::now();
            }
            self.position_is_frozen = false;
            self.seek_hold_until = None;
            self.track_started_at = Instant::now();
            return;
        }

        if let Some(t) = prev_title {
            self.title = t;
        }
        if let Some(a) = prev_artist {
            self.artist = a;
        }
        if let Some(al) = prev_album {
            self.album = al;
        }
        if let Some(u) = prev_url {
            self.url = u;
        }
        if let Some(au) = prev_art_url {
            self.art_url = au;
        }
        if let Some(tid) = prev_track_id {
            self.track_id = Some(tid);
        }

        self.track_started_at = prev_started;
        let fresh_dbus_pos = self.last_dbus_pos_us;
        let dbus_pos_changed = fresh_dbus_pos.is_some() && fresh_dbus_pos != prev_dbus_pos;
        let stale_end = merged_len > 10_000_000
            && self.base_position_us >= merged_len - 2_000_000
            && prev_started.elapsed() < Duration::from_secs(2);

        if fresh_dbus_pos.is_none() {
            if self.status != prev_status {
                self.base_position_us = prev_interp;
                self.position_updated_at = Instant::now();
            } else {
                self.base_position_us = prev_base;
                self.position_updated_at = prev_at;
            }
            self.last_dbus_pos_us = prev_dbus_pos;
            self.position_is_frozen = prev_frozen;
            self.seek_hold_until = prev_seek_hold;
            return;
        }

        if prev_seek_hold.is_some_and(|u| Instant::now() < u) {
            let confirmed_seek = dbus_pos_changed
                && !stale_end
                && !self.is_spurious_mid_track_zero(self.base_position_us, prev_interp)
                && (self.base_position_us - prev_interp).abs() <= 2_000_000;
            if confirmed_seek {
                self.seek_hold_until = None;
                self.position_is_frozen = false;
            } else {
                if self.status != prev_status {
                    self.base_position_us = prev_interp;
                    self.position_updated_at = Instant::now();
                } else {
                    self.base_position_us = prev_base;
                    self.position_updated_at = prev_at;
                }
                self.position_is_frozen = prev_frozen;
                self.seek_hold_until = prev_seek_hold;
            }
            return;
        }

        if self.status == PlaybackStatus::Playing {
            if self.is_spurious_mid_track_zero(self.base_position_us, prev_interp) {
                self.base_position_us = prev_base;
                self.position_updated_at = prev_at;
                self.last_dbus_pos_us = Some(0);
                self.position_is_frozen = true;
            } else if prev_status != PlaybackStatus::Playing {
                if (dbus_pos_changed || prev_dbus_pos.is_none()) && !stale_end {
                    self.position_is_frozen = false;
                } else {
                    self.base_position_us = prev_interp;
                    self.position_updated_at = Instant::now();
                    self.last_dbus_pos_us = prev_dbus_pos;
                    self.position_is_frozen = prev_frozen;
                }
            } else if prev_dbus_pos.is_none() && fresh_dbus_pos.is_some() {
                if stale_end || (self.base_position_us == 0 && prev_interp >= 1_500_000) {
                    self.base_position_us = prev_base;
                    self.position_updated_at = prev_at;
                }
                self.position_is_frozen = false;
            } else if !dbus_pos_changed {
                self.base_position_us = prev_base;
                self.position_updated_at = prev_at;
                self.last_dbus_pos_us = prev_dbus_pos;
                self.position_is_frozen = true;
            } else if !stale_end {
                self.position_is_frozen = false;
                let drift = (self.base_position_us - prev_interp).abs();
                if drift < LIVE_DRIFT_SYNC_US
                    && self.base_position_us <= prev_interp.saturating_add(250_000)
                {
                    self.base_position_us = prev_base;
                    self.position_updated_at = prev_at;
                }
            } else {
                self.base_position_us = prev_base;
                self.position_updated_at = prev_at;
                self.position_is_frozen = prev_frozen;
            }
        } else if dbus_pos_changed || prev_dbus_pos.is_none() {
            self.position_updated_at = Instant::now();
            self.position_is_frozen = false;
        } else {
            self.base_position_us = prev_interp;
            self.position_updated_at = Instant::now();
            self.last_dbus_pos_us = prev_dbus_pos;
            self.position_is_frozen = prev_frozen;
        }
    }
}

fn unwrap_value<'a>(mut v: &'a Value<'a>) -> &'a Value<'a> {
    while let Value::Value(inner) = v {
        v = inner;
    }
    v
}

fn raw_value_as_str(v: &Value<'_>) -> Option<String> {
    match unwrap_value(v) {
        Value::Str(s) => Some(s.as_str().to_string()),
        Value::ObjectPath(p) => Some(p.as_str().to_string()),
        _ => None,
    }
}

fn raw_value_as_str_list(v: &Value<'_>) -> Option<Vec<String>> {
    match unwrap_value(v) {
        Value::Array(arr) => {
            let mut out = Vec::new();
            for item in arr.iter() {
                if let Some(s) = raw_value_as_str(item) {
                    out.push(s);
                }
            }
            Some(out)
        }
        _ => None,
    }
}

fn raw_value_as_i64(v: &Value<'_>) -> Option<i64> {
    match unwrap_value(v) {
        Value::I64(n) => Some(*n),
        Value::U64(n) => i64::try_from(*n).ok(),
        Value::I32(n) => Some(i64::from(*n)),
        Value::U32(n) => Some(i64::from(*n)),
        Value::F64(n) if n.is_finite() => Some(*n as i64),
        _ => None,
    }
}

fn value_as_str(v: &OwnedValue) -> Option<String> {
    raw_value_as_str(v)
}

fn value_as_i64(v: &OwnedValue) -> Option<i64> {
    raw_value_as_i64(v)
}

fn value_as_f64(v: &OwnedValue) -> Option<f64> {
    match unwrap_value(v) {
        Value::F64(n) => Some(*n),
        Value::I64(n) => Some(*n as f64),
        Value::U64(n) => Some(*n as f64),
        _ => None,
    }
}

fn value_as_bool(v: &OwnedValue) -> Option<bool> {
    match unwrap_value(v) {
        Value::Bool(b) => Some(*b),
        _ => None,
    }
}

/// Manages active MPRIS players and selection ordering.
pub struct MprisStore {
    pub players: Vec<PlayerState>,
    pub owner_to_bus: HashMap<String, String>,
    pub selected_bus: Option<String>,
    pub pinned_bus: Option<String>,
}

impl MprisStore {
    pub fn new() -> Self {
        Self {
            players: Vec::new(),
            owner_to_bus: HashMap::new(),
            selected_bus: None,
            pinned_bus: None,
        }
    }

    pub fn sorted_players(&self) -> Vec<PlayerState> {
        let mut list = self.players.clone();
        list.sort_by(|a, b| {
            let rank = |st: PlaybackStatus| match st {
                PlaybackStatus::Playing => 0u8,
                PlaybackStatus::Paused => 1u8,
                PlaybackStatus::Stopped => 2u8,
            };
            rank(a.status)
                .cmp(&rank(b.status))
                .then_with(|| a.identity.to_lowercase().cmp(&b.identity.to_lowercase()))
                .then_with(|| a.bus_name.cmp(&b.bus_name))
        });
        list
    }

    pub fn active_index(&self) -> Option<usize> {
        if self.players.is_empty() {
            return None;
        }
        if let Some(pinned) = &self.pinned_bus
            && let Some(idx) = self.players.iter().position(|p| &p.bus_name == pinned)
        {
            return Some(idx);
        }
        if let Some(sel) = &self.selected_bus
            && let Some(idx) = self.players.iter().position(|p| &p.bus_name == sel)
        {
            return Some(idx);
        }
        self.players
            .iter()
            .position(|p| p.status == PlaybackStatus::Playing)
            .or(Some(0))
    }

    pub fn active_player(&self) -> Option<&PlayerState> {
        self.active_index().and_then(|i| self.players.get(i))
    }

    pub fn active_bus_name(&self) -> Option<String> {
        self.active_player().map(|p| p.bus_name.clone())
    }

    pub fn select_player(&mut self, bus_name: &str) {
        if self.players.iter().any(|p| p.bus_name == bus_name) {
            self.pinned_bus = Some(bus_name.to_string());
            self.selected_bus = Some(bus_name.to_string());
        }
    }

    pub fn upsert_player(&mut self, state: PlayerState, owner: Option<String>) {
        if let Some(own) = owner {
            self.owner_to_bus
                .retain(|k, v| v != &state.bus_name || k == &own);
            self.owner_to_bus.insert(own, state.bus_name.clone());
        }
        let is_playing = state.status == PlaybackStatus::Playing;
        let bus = state.bus_name.clone();
        if let Some(existing) = self.players.iter_mut().find(|p| p.bus_name == bus) {
            existing.merge_fresh(state);
        } else {
            self.players.push(state);
            self.players.sort_by(|a, b| a.bus_name.cmp(&b.bus_name));
        }
        if self.selected_bus.is_none() || (is_playing && self.pinned_bus.is_none()) {
            self.selected_bus = Some(bus);
        }
    }

    pub fn remove_player(&mut self, bus_name: &str) {
        self.players.retain(|p| p.bus_name != bus_name);
        self.owner_to_bus.retain(|_, v| v != bus_name);
        if self.pinned_bus.as_deref() == Some(bus_name) {
            self.pinned_bus = None;
        }
        if self.selected_bus.as_deref() == Some(bus_name) {
            self.selected_bus = self
                .players
                .iter()
                .find(|p| p.status == PlaybackStatus::Playing)
                .or_else(|| self.players.first())
                .map(|p| p.bus_name.clone());
        }
    }

    pub fn resolve_bus_name(&self, sender: &str) -> Option<String> {
        if sender.starts_with(MPRIS_PREFIX) {
            return Some(sender.to_string());
        }
        self.owner_to_bus.get(sender).cloned()
    }
}

async fn get_all_props_timeout(
    conn: &Connection,
    bus_name: &str,
    iface: &str,
) -> Option<HashMap<String, OwnedValue>> {
    let reply = with_timeout(
        DBUS_CALL_TIMEOUT,
        conn.call_method(
            Some(bus_name),
            MPRIS_PATH,
            Some(PROPS_IFACE),
            "GetAll",
            &(iface,),
        ),
    )
    .await?
    .ok()?;
    reply
        .body()
        .deserialize::<HashMap<String, OwnedValue>>()
        .ok()
}

pub async fn fetch_position_only(conn: &Connection, bus_name: &str) -> Option<i64> {
    let reply = with_timeout(
        DBUS_CALL_TIMEOUT,
        conn.call_method(
            Some(bus_name),
            MPRIS_PATH,
            Some(PROPS_IFACE),
            "Get",
            &(MPRIS_PLAYER_IFACE, "Position"),
        ),
    )
    .await?
    .ok()?;
    let val = reply.body().deserialize::<OwnedValue>().ok()?;
    value_as_i64(&val).map(|p| p.max(0))
}

async fn fetch_pid_timeout(conn: &Connection, bus_name: &str) -> Option<u32> {
    let dbus = with_timeout(DBUS_CALL_TIMEOUT, DBusProxy::new(conn))
        .await?
        .ok()?;
    let bn = zbus::names::BusName::try_from(bus_name).ok()?;
    with_timeout(DBUS_CALL_TIMEOUT, dbus.get_connection_unix_process_id(bn))
        .await?
        .ok()
}

pub async fn fetch_player_state(conn: &Connection, bus_name: &str) -> Option<PlayerState> {
    let (pid_opt, root_props_opt, player_props_opt, pos_opt) = join4(
        fetch_pid_timeout(conn, bus_name),
        get_all_props_timeout(conn, bus_name, MPRIS_ROOT_IFACE),
        get_all_props_timeout(conn, bus_name, MPRIS_PLAYER_IFACE),
        fetch_position_only(conn, bus_name),
    )
    .await;

    let player_props = player_props_opt?;
    let mut state = PlayerState::new(bus_name.to_string());
    state.pid = pid_opt;

    if let Some(root_props) = root_props_opt {
        state.apply_root_properties(&root_props);
    }
    state.apply_properties(&player_props);

    if let Some(pos) = pos_opt {
        state.base_position_us = pos;
        state.position_updated_at = Instant::now();
        state.last_dbus_pos_us = Some(pos);
    }

    Some(state)
}

pub async fn fetch_metadata_and_position(
    conn: &Connection,
    bus_name: &str,
) -> Option<(HashMap<String, OwnedValue>, Option<i64>)> {
    let (props_opt, pos_opt) = futures_util::future::join(
        get_all_props_timeout(conn, bus_name, MPRIS_PLAYER_IFACE),
        fetch_position_only(conn, bus_name),
    )
    .await;
    let props = props_opt?;
    Some((props, pos_opt))
}

/// Discovers and fetches every active MPRIS player concurrently with strict per-call timeouts.
/// Returns plain data so callers never hold `RefCell` borrows across `.await`.
pub async fn fetch_all_players_parallel(conn: &Connection) -> Vec<(PlayerState, Option<String>)> {
    let Some(Ok(dbus)) = with_timeout(DBUS_CALL_TIMEOUT, DBusProxy::new(conn)).await else {
        return Vec::new();
    };
    let Some(Ok(names)) = with_timeout(DBUS_CALL_TIMEOUT, dbus.list_names()).await else {
        return Vec::new();
    };

    let mpris_names: Vec<String> = names
        .into_iter()
        .map(|n| n.as_str().to_string())
        .filter(|s| s.starts_with(MPRIS_PREFIX))
        .collect();

    let futs = mpris_names.into_iter().map(|bus_name| {
        let conn = conn.clone();
        let dbus = dbus.clone();
        async move {
            let owner_fut = async {
                let bn = zbus::names::BusName::try_from(bus_name.as_str()).ok()?;
                with_timeout(DBUS_CALL_TIMEOUT, dbus.get_name_owner(bn))
                    .await?
                    .ok()
                    .map(|o| o.as_str().to_string())
            };
            let (owner, state_opt) =
                futures_util::future::join(owner_fut, fetch_player_state(&conn, &bus_name)).await;
            state_opt.map(|ps| (ps, owner))
        }
    });

    join_all(futs).await.into_iter().flatten().collect()
}

/// Resolves an unknown unique D-Bus sender (`:1.xxx`) to its `org.mpris.MediaPlayer2.*` bus name.
pub async fn resolve_unknown_sender(conn: &Connection, sender: &str) -> Option<(String, String)> {
    if sender.starts_with(MPRIS_PREFIX) {
        return Some((sender.to_string(), sender.to_string()));
    }
    let dbus = with_timeout(DBUS_CALL_TIMEOUT, DBusProxy::new(conn))
        .await?
        .ok()?;
    let names = with_timeout(DBUS_CALL_TIMEOUT, dbus.list_names())
        .await?
        .ok()?;
    let mpris_names: Vec<String> = names
        .into_iter()
        .map(|n| n.as_str().to_string())
        .filter(|s| s.starts_with(MPRIS_PREFIX))
        .collect();

    let futs = mpris_names.into_iter().map(|bn| {
        let dbus = dbus.clone();
        async move {
            let bus_name = zbus::names::BusName::try_from(bn.as_str()).ok()?;
            let owner = with_timeout(DBUS_CALL_TIMEOUT, dbus.get_name_owner(bus_name))
                .await?
                .ok()?;
            Some((bn, owner.as_str().to_string()))
        }
    });

    for item in join_all(futs).await.into_iter().flatten() {
        if item.1 == sender {
            return Some(item);
        }
    }
    None
}

pub async fn call_player_method(conn: &Connection, bus_name: &str, method: &str) {
    let _ = with_timeout(
        DBUS_CALL_TIMEOUT,
        conn.call_method(
            Some(bus_name),
            MPRIS_PATH,
            Some(MPRIS_PLAYER_IFACE),
            method,
            &(),
        ),
    )
    .await;
}

pub async fn raise_player(conn: &Connection, bus_name: &str) -> bool {
    matches!(
        with_timeout(
            DBUS_CALL_TIMEOUT,
            conn.call_method(
                Some(bus_name),
                MPRIS_PATH,
                Some(MPRIS_ROOT_IFACE),
                "Raise",
                &(),
            ),
        )
        .await,
        Some(Ok(_))
    )
}

pub async fn call_seek_delta(conn: &Connection, bus_name: &str, delta_us: i64) {
    let _ = with_timeout(
        DBUS_CALL_TIMEOUT,
        conn.call_method(
            Some(bus_name),
            MPRIS_PATH,
            Some(MPRIS_PLAYER_IFACE),
            "Seek",
            &(delta_us,),
        ),
    )
    .await;
}

/// Seeks via `SetPosition(track_id, pos_us)` with automatic fallback to `Seek(delta_us)`.
pub async fn seek_player_to(
    conn: &Connection,
    bus_name: &str,
    track_id: Option<&str>,
    target_pos_us: i64,
    current_pos_us: i64,
) {
    let clamped = target_pos_us.max(0);
    if let Some(tid) = track_id
        && let Ok(path) = ObjectPath::try_from(tid)
        && matches!(
            with_timeout(
                DBUS_CALL_TIMEOUT,
                conn.call_method(
                    Some(bus_name),
                    MPRIS_PATH,
                    Some(MPRIS_PLAYER_IFACE),
                    "SetPosition",
                    &(&path, clamped),
                ),
            )
            .await,
            Some(Ok(_))
        )
    {
        return;
    }
    let delta = clamped.saturating_sub(current_pos_us.max(0));
    call_seek_delta(conn, bus_name, delta).await;
}

pub async fn set_player_property(conn: &Connection, bus_name: &str, prop: &str, val: Value<'_>) {
    let _ = with_timeout(
        DBUS_CALL_TIMEOUT,
        conn.call_method(
            Some(bus_name),
            MPRIS_PATH,
            Some(PROPS_IFACE),
            "Set",
            &(MPRIS_PLAYER_IFACE, prop, val),
        ),
    )
    .await;
}

#[derive(Debug)]
pub enum MprisEvent {
    NameOwnerChanged {
        name: String,
        new_owner: String,
    },
    PropertiesChanged {
        sender: String,
        iface: String,
        changed: HashMap<String, OwnedValue>,
        invalidated: Vec<String>,
    },
    Seeked {
        sender: String,
        position_us: i64,
    },
}

pub async fn start_signal_listeners<F>(conn: Connection, on_event: F)
where
    F: Fn(MprisEvent) + Clone + 'static,
{
    if let Ok(dbus) = DBusProxy::new(&conn).await
        && let Ok(mut stream) = dbus.receive_name_owner_changed().await
    {
        let cb = on_event.clone();
        glib::MainContext::default().spawn_local(async move {
            while let Some(sig) = stream.next().await {
                if let Ok(args) = sig.args() {
                    let name = args.name().as_str();
                    if name.starts_with(MPRIS_PREFIX) {
                        cb(MprisEvent::NameOwnerChanged {
                            name: name.to_string(),
                            new_owner: args
                                .new_owner()
                                .as_ref()
                                .map(|s| s.as_str().to_string())
                                .unwrap_or_default(),
                        });
                    }
                }
            }
        });
    }

    if let Ok(rule) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .path(MPRIS_PATH)
        .and_then(|b| b.interface(PROPS_IFACE))
        .and_then(|b| b.member("PropertiesChanged"))
        .map(|b| b.build())
        && let Ok(mut stream) = MessageStream::for_match_rule(rule, &conn, None).await
    {
        let cb = on_event.clone();
        glib::MainContext::default().spawn_local(async move {
            while let Some(res) = stream.next().await {
                let Ok(msg) = res else {
                    eprintln!("music-widget: D-Bus PropertiesChanged stream error");
                    continue;
                };
                let sender = msg
                    .header()
                    .sender()
                    .map(|s| s.as_str().to_string())
                    .unwrap_or_default();
                if let Ok((iface, changed, invalidated)) =
                    msg.body()
                        .deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
                {
                    cb(MprisEvent::PropertiesChanged {
                        sender,
                        iface,
                        changed,
                        invalidated,
                    });
                }
            }
        });
    }

    if let Ok(rule) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .path(MPRIS_PATH)
        .and_then(|b| b.interface(MPRIS_PLAYER_IFACE))
        .and_then(|b| b.member("Seeked"))
        .map(|b| b.build())
        && let Ok(mut stream) = MessageStream::for_match_rule(rule, &conn, None).await
    {
        let cb = on_event;
        glib::MainContext::default().spawn_local(async move {
            while let Some(res) = stream.next().await {
                let Ok(msg) = res else {
                    eprintln!("music-widget: D-Bus Seeked stream error");
                    continue;
                };
                let sender = msg
                    .header()
                    .sender()
                    .map(|s| s.as_str().to_string())
                    .unwrap_or_default();
                if let Ok(pos_us) = msg.body().deserialize::<i64>() {
                    cb(MprisEvent::Seeked {
                        sender,
                        position_us: pos_us.max(0),
                    });
                }
            }
        });
    }
}

pub fn format_time_us(us: i64) -> String {
    if us < 0 {
        return "0:00".to_string();
    }
    let total_secs = us / 1_000_000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins}:{secs:02}")
    }
}

pub fn format_bar_icon(store: &MprisStore) -> String {
    let Some(p) = store.active_player() else {
        return "<span color='#6c7086'>󰎈</span>".to_string();
    };
    let any_playing = store
        .players
        .iter()
        .any(|pl| pl.status == PlaybackStatus::Playing);
    let color = if p.status == PlaybackStatus::Playing || any_playing {
        "#cba6f7"
    } else {
        "#94e2d5"
    };
    format!("<span color='{color}'>󰎈</span>")
}

pub fn format_play_icon(store: &MprisStore) -> String {
    if let Some(active) = store.active_player() {
        if active.status == PlaybackStatus::Playing {
            return "󰏤".to_string();
        }
        return "󰐊".to_string();
    }
    "󰐊".to_string()
}

pub fn format_tooltip(store: &MprisStore) -> String {
    let Some(p) = store
        .active_player()
        .cloned()
        .or_else(|| store.sorted_players().into_iter().next())
    else {
        return "No active media player".to_string();
    };
    let state = match p.status {
        PlaybackStatus::Playing => "Playing",
        PlaybackStatus::Paused => "Paused",
        PlaybackStatus::Stopped => "Stopped",
    };
    let sub = p.display_subtitle();
    let title = p.display_title();
    let mut out = if sub != p.identity && !sub.is_empty() {
        format!("{title} — {sub} ({state} • {})", p.identity)
    } else {
        format!("{title} ({state} • {})", p.identity)
    };
    if store.players.len() > 1 {
        out.push_str(&format!(" • +{} more source(s)", store.players.len() - 1));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_player(
        title: &str,
        status: PlaybackStatus,
        len_s: i64,
        pos_s: i64,
        dbus_pos_s: Option<i64>,
    ) -> PlayerState {
        let mut p = PlayerState::new("org.mpris.MediaPlayer2.firefox.instance_1".to_string());
        p.title = title.to_string();
        p.artist = "Artist".to_string();
        p.status = status;
        p.length_us = len_s * 1_000_000;
        p.base_position_us = pos_s * 1_000_000;
        p.last_dbus_pos_us = dbus_pos_s.map(|s| s * 1_000_000);
        p
    }

    #[test]
    fn frozen_dbus_position_does_not_reset_playing_clock() {
        let mut cur = make_player("Homage", PlaybackStatus::Playing, 177, 1, Some(1));
        cur.position_updated_at = Instant::now() - Duration::from_secs(12);
        let before_pos = cur.current_position_us();
        assert!(before_pos >= 12_500_000);

        let fresh = make_player("Homage", PlaybackStatus::Playing, 177, 1, Some(1));
        cur.merge_fresh(fresh);

        let after_pos = cur.current_position_us();
        assert!(
            (12_500_000..=15_000_000).contains(&after_pos),
            "expected local clock ~13s preserved, got {after_pos}"
        );
        assert!(cur.position_is_frozen);
    }

    #[test]
    fn real_seek_updates_position_even_if_later_polls_stay_frozen() {
        let mut cur = make_player("Homage", PlaybackStatus::Playing, 177, 1, Some(1));
        cur.position_updated_at = Instant::now() - Duration::from_secs(10);

        let seek_poll = make_player("Homage", PlaybackStatus::Playing, 177, 90, Some(90));
        cur.merge_fresh(seek_poll);
        assert!(cur.current_position_us() >= 89_900_000);

        cur.position_updated_at = Instant::now() - Duration::from_secs(4);
        let frozen_poll = make_player("Homage", PlaybackStatus::Playing, 177, 90, Some(90));
        cur.merge_fresh(frozen_poll);
        assert!(cur.current_position_us() >= 93_900_000);
    }

    #[test]
    fn drift_sync_updates_at_650ms_while_ignoring_tiny_jitter() {
        let mut cur = make_player("Homage", PlaybackStatus::Playing, 177, 20, Some(19));
        cur.position_updated_at = Instant::now() - Duration::from_secs(1); // interp ~21s

        // 400ms behind interp -> ignored as IPC jitter
        cur.apply_position_sample(20_600_000);
        assert!(cur.current_position_us() >= 20_900_000);

        // 900ms behind interp (>650ms) -> synced cleanly
        cur.apply_position_sample(20_100_000);
        assert!(cur.current_position_us() < 20_500_000);
    }

    #[test]
    fn two_stage_metadata_does_not_reset_position() {
        let mut cur = make_player("Jane!", PlaybackStatus::Playing, 0, 42, Some(42));
        cur.artist = String::new();
        cur.track_id = Some("/dev/nucleusframework/track/2".to_string());
        cur.position_updated_at = Instant::now() - Duration::from_secs(5);

        let mut map = HashMap::new();
        let meta = zbus::zvariant::Dict::from(HashMap::from([
            (
                "mpris:trackid",
                Value::from("/dev/nucleusframework/track/2"),
            ),
            ("xesam:title", Value::from("Jane!")),
            ("xesam:artist", Value::from(vec!["The Long Faces"])),
        ]));
        map.insert(
            "Metadata".to_string(),
            OwnedValue::try_from(Value::from(meta)).unwrap(),
        );

        let track_changed = cur.apply_properties(&map);
        assert!(!track_changed);
        assert_eq!(cur.artist, "The Long Faces");
        assert!(cur.current_position_us() >= 46_000_000);
    }

    #[test]
    fn track_change_resets_position_and_guards_stale_end_position() {
        let mut cur = make_player("Song A", PlaybackStatus::Playing, 180, 179, Some(179));

        let fresh_b = make_player("Song B", PlaybackStatus::Playing, 180, 179, Some(179));
        cur.merge_fresh(fresh_b);
        assert_eq!(cur.title, "Song B");
        assert!(cur.current_position_us() < 1_000_000);
    }

    #[test]
    fn pause_freezes_or_snaps_appropriately() {
        let mut cur = make_player("Homage", PlaybackStatus::Playing, 177, 1, Some(1));
        cur.position_updated_at = Instant::now() - Duration::from_secs(14);
        let paused_frozen = make_player("Homage", PlaybackStatus::Paused, 177, 1, Some(1));
        cur.merge_fresh(paused_frozen);
        assert_eq!(cur.status, PlaybackStatus::Paused);
        assert!(cur.current_position_us() >= 14_500_000);

        let mut cur2 = make_player("Homage", PlaybackStatus::Playing, 177, 1, Some(1));
        cur2.position_updated_at = Instant::now() - Duration::from_secs(14);
        let paused_fresh = make_player("Homage", PlaybackStatus::Paused, 177, 16, Some(16));
        cur2.merge_fresh(paused_fresh);
        assert_eq!(cur2.current_position_us(), 16_000_000);
    }

    #[test]
    fn pinned_player_takes_precedence_until_removed() {
        let mut store = MprisStore::new();
        let mut p1 = make_player("Track 1", PlaybackStatus::Playing, 120, 10, Some(10));
        p1.bus_name = "org.mpris.MediaPlayer2.metrolist".to_string();
        let mut p2 = make_player("Track 2", PlaybackStatus::Paused, 120, 20, Some(20));
        p2.bus_name = "org.mpris.MediaPlayer2.firefox.instance_2".to_string();

        store.upsert_player(p1, None);
        store.upsert_player(p2, None);
        assert_eq!(
            store.active_bus_name().as_deref(),
            Some("org.mpris.MediaPlayer2.metrolist")
        );

        store.select_player("org.mpris.MediaPlayer2.firefox.instance_2");
        assert_eq!(
            store.active_bus_name().as_deref(),
            Some("org.mpris.MediaPlayer2.firefox.instance_2")
        );
        assert_eq!(format_play_icon(&store), "󰐊");

        store.remove_player("org.mpris.MediaPlayer2.firefox.instance_2");
        assert_eq!(
            store.active_bus_name().as_deref(),
            Some("org.mpris.MediaPlayer2.metrolist")
        );
        assert_eq!(format_play_icon(&store), "󰏤");
    }

    #[test]
    fn optimistic_seek_does_not_poison_frozen_dbus_position() {
        let mut cur = make_player(
            "welcome and goodbye",
            PlaybackStatus::Playing,
            140,
            20,
            Some(20),
        );
        cur.optimistic_seek(95_000_000);
        assert_eq!(cur.last_dbus_pos_us, Some(20_000_000));
        assert!(cur.current_position_us() >= 95_000_000);

        // Next poll still returns frozen D-Bus position 20s or spurious 0
        cur.apply_position_sample(20_000_000);
        assert!(cur.current_position_us() >= 95_000_000);

        let frozen_poll = make_player(
            "welcome and goodbye",
            PlaybackStatus::Playing,
            140,
            20,
            Some(20),
        );
        cur.merge_fresh(frozen_poll);
        assert!(cur.current_position_us() >= 95_000_000);

        let zero_poll = make_player(
            "welcome and goodbye",
            PlaybackStatus::Playing,
            140,
            0,
            Some(0),
        );
        cur.merge_fresh(zero_poll);
        assert!(cur.current_position_us() >= 95_000_000);
    }

    #[test]
    fn spurious_zero_position_mid_track_does_not_reset_playing_clock() {
        let mut cur = make_player(
            "welcome and goodbye",
            PlaybackStatus::Playing,
            140,
            60,
            Some(60),
        );
        cur.position_updated_at = Instant::now() - Duration::from_secs(10);

        // Firefox tab occluded on another workspace reports 0 mid-track
        cur.apply_position_sample(0);
        assert!(cur.current_position_us() >= 69_000_000);
        assert!(cur.position_is_frozen);

        let zero_poll = make_player(
            "welcome and goodbye",
            PlaybackStatus::Playing,
            140,
            0,
            Some(0),
        );
        cur.merge_fresh(zero_poll);
        assert!(cur.current_position_us() >= 69_000_000);
        assert!(cur.position_is_frozen);
    }

    #[test]
    fn missing_dbus_position_on_poll_never_resets_position() {
        let mut cur = make_player(
            "welcome and goodbye",
            PlaybackStatus::Playing,
            140,
            50,
            None,
        );
        cur.position_updated_at = Instant::now() - Duration::from_secs(8);

        let missing_pos = make_player("welcome and goodbye", PlaybackStatus::Playing, 140, 0, None);
        cur.merge_fresh(missing_pos);
        assert!(cur.current_position_us() >= 57_000_000);
    }

    #[test]
    fn partial_metadata_blip_does_not_reset_position() {
        let mut cur = make_player(
            "welcome and goodbye",
            PlaybackStatus::Playing,
            140,
            45,
            Some(45),
        );
        cur.track_id = Some("/org/mpris/track/42".to_string());
        cur.position_updated_at = Instant::now() - Duration::from_secs(5);

        // Partial metadata update omits trackid and artist
        let mut map = HashMap::new();
        let meta = zbus::zvariant::Dict::from(HashMap::from([(
            "xesam:title",
            Value::from("welcome and goodbye"),
        )]));
        map.insert(
            "Metadata".to_string(),
            OwnedValue::try_from(Value::from(meta)).unwrap(),
        );
        assert!(!cur.apply_properties(&map));
        assert_eq!(cur.artist, "Artist");
        assert_eq!(cur.track_id.as_deref(), Some("/org/mpris/track/42"));
        assert!(cur.current_position_us() >= 49_000_000);

        // Empty title blip with no trackid also ignored
        let mut empty_map = HashMap::new();
        let empty_meta =
            zbus::zvariant::Dict::from(HashMap::from([("xesam:title", Value::from(""))]));
        empty_map.insert(
            "Metadata".to_string(),
            OwnedValue::try_from(Value::from(empty_meta)).unwrap(),
        );
        assert!(!cur.apply_properties(&empty_map));
        assert_eq!(cur.title, "welcome and goodbye");
        assert!(cur.current_position_us() >= 49_000_000);
    }

    #[test]
    fn force_resync_live_vs_frozen_position() {
        // Live ticking D-Bus clock snaps cleanly to sample2
        let mut live = make_player("Track", PlaybackStatus::Playing, 180, 10, Some(10));
        live.apply_verified_position(Some(50_000_000), 50_250_000);
        assert_eq!(live.base_position_us, 50_250_000);
        assert!(!live.position_is_frozen);

        // Frozen D-Bus clock preserves local interpolated clock unless stuck near 0
        let mut frozen = make_player("Track", PlaybackStatus::Playing, 180, 80, Some(20));
        frozen.position_updated_at = Instant::now() - Duration::from_secs(5);
        frozen.apply_verified_position(Some(20_000_000), 20_000_000);
        assert!(frozen.current_position_us() >= 84_000_000);
        assert!(frozen.position_is_frozen);

        // Frozen D-Bus clock rescues local clock if stuck at 0 while D-Bus has >0
        let mut stuck = make_player("Track", PlaybackStatus::Playing, 180, 0, Some(0));
        stuck.apply_verified_position(Some(42_000_000), 42_000_000);
        assert_eq!(stuck.base_position_us, 42_000_000);
    }
}
