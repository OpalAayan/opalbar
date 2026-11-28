use std::collections::HashMap;
use std::time::Instant;

use futures_util::StreamExt;
use gtk4::glib;
use zbus::fdo::DBusProxy;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};
use zbus::{Connection, MatchRule, MessageStream};

pub const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";
pub const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
pub const MPRIS_ROOT_IFACE: &str = "org.mpris.MediaPlayer2";
pub const MPRIS_PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";
const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";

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
    pub rate: f64,
    pub can_seek: bool,
    pub can_go_next: bool,
    pub can_go_previous: bool,
    pub can_play: bool,
    pub can_pause: bool,
    pub shuffle: Option<bool>,
    pub loop_status: Option<String>,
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
            rate: 1.0,
            can_seek: false,
            can_go_next: false,
            can_go_previous: false,
            can_play: true,
            can_pause: true,
            shuffle: None,
            loop_status: None,
        }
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
        let lower = format!("{} {}", self.bus_name, self.identity).to_lowercase();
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

    /// Applies an incoming `PropertiesChanged` map; returns `true` if track identity changed.
    pub fn apply_properties(&mut self, props: &HashMap<String, OwnedValue>) -> bool {
        let mut track_changed = false;

        if let Some(v) = props.get("PlaybackStatus") {
            if let Some(s) = value_as_str(v) {
                let new_status = PlaybackStatus::from_str(&s);
                if new_status != self.status {
                    self.base_position_us = self.current_position_us();
                    self.position_updated_at = Instant::now();
                    self.status = new_status;
                }
            }
        }
        if let Some(v) = props.get("Rate") {
            if let Some(r) = value_as_f64(v) {
                if r.is_finite() && r > 0.0 {
                    self.base_position_us = self.current_position_us();
                    self.position_updated_at = Instant::now();
                    self.rate = r;
                }
            }
        }
        if let Some(v) = props.get("Position") {
            if let Some(p) = value_as_i64(v) {
                self.base_position_us = p.max(0);
                self.position_updated_at = Instant::now();
            }
        }
        if let Some(v) = props.get("CanSeek") {
            if let Some(b) = value_as_bool(v) {
                self.can_seek = b;
            }
        }
        if let Some(v) = props.get("CanGoNext") {
            if let Some(b) = value_as_bool(v) {
                self.can_go_next = b;
            }
        }
        if let Some(v) = props.get("CanGoPrevious") {
            if let Some(b) = value_as_bool(v) {
                self.can_go_previous = b;
            }
        }
        if let Some(v) = props.get("CanPlay") {
            if let Some(b) = value_as_bool(v) {
                self.can_play = b;
            }
        }
        if let Some(v) = props.get("CanPause") {
            if let Some(b) = value_as_bool(v) {
                self.can_pause = b;
            }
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

        track_changed
    }

    fn apply_metadata(&mut self, val: &OwnedValue) -> bool {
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
                    if let Some(len) = raw_value_as_i64(v) {
                        if len > 0 {
                            new_length_us = Some(len);
                        }
                    }
                }
                _ => {}
            }
        }

        let track_changed = self.track_id != new_track_id
            || self.title != new_title
            || self.artist != new_artist
            || (!new_url.is_empty() && !self.url.is_empty() && self.url != new_url);

        self.title = new_title;
        self.artist = new_artist;
        self.album = new_album;
        self.url = new_url;
        self.art_url = new_art_url;
        self.track_id = new_track_id;

        // Preserve known length if the browser sends an interim Metadata update without mpris:length
        // for the same song; reset cleanly when the song actually changes.
        match new_length_us {
            Some(len) => self.length_us = len,
            None if track_changed => self.length_us = 0,
            None => {}
        }

        if track_changed {
            self.base_position_us = 0;
            self.position_updated_at = Instant::now();
        }
        track_changed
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
}

impl MprisStore {
    pub fn new() -> Self {
        Self {
            players: Vec::new(),
            owner_to_bus: HashMap::new(),
            selected_bus: None,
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
        if let Some(sel) = &self.selected_bus {
            if let Some(idx) = self.players.iter().position(|p| &p.bus_name == sel) {
                return Some(idx);
            }
        }
        self.players
            .iter()
            .position(|p| p.status == PlaybackStatus::Playing)
            .or(Some(0))
    }

    pub fn active_player(&self) -> Option<&PlayerState> {
        self.active_index().and_then(|i| self.players.get(i))
    }

    pub fn upsert_player(&mut self, state: PlayerState, owner: Option<String>) {
        if let Some(own) = owner {
            self.owner_to_bus.insert(own, state.bus_name.clone());
        }
        let is_playing = state.status == PlaybackStatus::Playing;
        let bus = state.bus_name.clone();
        if let Some(existing) = self.players.iter_mut().find(|p| p.bus_name == bus) {
            *existing = state;
        } else {
            self.players.push(state);
            self.players.sort_by(|a, b| a.bus_name.cmp(&b.bus_name));
        }
        if self.selected_bus.is_none() || is_playing {
            self.selected_bus = Some(bus);
        }
    }

    pub fn remove_player(&mut self, bus_name: &str) {
        self.players.retain(|p| p.bus_name != bus_name);
        self.owner_to_bus.retain(|_, v| v != bus_name);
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

pub async fn fetch_player_state(conn: &Connection, bus_name: &str) -> Option<PlayerState> {
    let mut state = PlayerState::new(bus_name.to_string());

    if let Ok(dbus) = DBusProxy::new(conn).await {
        if let Ok(bn) = zbus::names::BusName::try_from(bus_name) {
            state.pid = dbus.get_connection_unix_process_id(bn).await.ok();
        }
    }

    if let Ok(reply) = conn
        .call_method(
            Some(bus_name),
            MPRIS_PATH,
            Some(PROPS_IFACE),
            "Get",
            &(MPRIS_ROOT_IFACE, "Identity"),
        )
        .await
    {
        if let Ok(val) = reply.body().deserialize::<OwnedValue>() {
            if let Some(id) = value_as_str(&val) {
                if !id.trim().is_empty() {
                    state.identity = id.trim().to_string();
                }
            }
        }
    }

    let reply = conn
        .call_method(
            Some(bus_name),
            MPRIS_PATH,
            Some(PROPS_IFACE),
            "GetAll",
            &(MPRIS_PLAYER_IFACE,),
        )
        .await
        .ok()?;
    let props = reply
        .body()
        .deserialize::<HashMap<String, OwnedValue>>()
        .ok()?;
    state.apply_properties(&props);

    if let Some(pos) = fetch_position_us(conn, bus_name).await {
        state.base_position_us = pos;
        state.position_updated_at = Instant::now();
    }

    Some(state)
}

pub async fn fetch_position_us(conn: &Connection, bus_name: &str) -> Option<i64> {
    let reply = conn
        .call_method(
            Some(bus_name),
            MPRIS_PATH,
            Some(PROPS_IFACE),
            "Get",
            &(MPRIS_PLAYER_IFACE, "Position"),
        )
        .await
        .ok()?;
    let val = reply.body().deserialize::<OwnedValue>().ok()?;
    value_as_i64(&val).map(|p| p.max(0))
}

pub async fn discover_all_players(conn: &Connection, store: &mut MprisStore) {
    let Ok(dbus) = DBusProxy::new(conn).await else {
        return;
    };
    let Ok(names) = dbus.list_names().await else {
        return;
    };
    for name in names {
        let s = name.as_str();
        if !s.starts_with(MPRIS_PREFIX) {
            continue;
        }
        let owner = dbus
            .get_name_owner(name.clone().into())
            .await
            .ok()
            .map(|o| o.as_str().to_string());
        if let Some(ps) = fetch_player_state(conn, s).await {
            store.upsert_player(ps, owner);
        }
    }
}

pub async fn call_player_method(conn: &Connection, bus_name: &str, method: &str) {
    let _ = conn
        .call_method(
            Some(bus_name),
            MPRIS_PATH,
            Some(MPRIS_PLAYER_IFACE),
            method,
            &(),
        )
        .await;
}

pub async fn call_seek_delta(conn: &Connection, bus_name: &str, delta_us: i64) {
    let _ = conn
        .call_method(
            Some(bus_name),
            MPRIS_PATH,
            Some(MPRIS_PLAYER_IFACE),
            "Seek",
            &(delta_us,),
        )
        .await;
}

/// Seeks via `SetPosition(track_id, pos_us)` with automatic fallback to `Seek(delta_us)`
/// for players whose track_id is missing or whose SetPosition rejects the path.
pub async fn seek_player_to(
    conn: &Connection,
    bus_name: &str,
    track_id: Option<&str>,
    target_pos_us: i64,
    current_pos_us: i64,
) {
    let clamped = target_pos_us.max(0);
    if let Some(tid) = track_id {
        if let Ok(path) = ObjectPath::try_from(tid) {
            if conn
                .call_method(
                    Some(bus_name),
                    MPRIS_PATH,
                    Some(MPRIS_PLAYER_IFACE),
                    "SetPosition",
                    &(&path, clamped),
                )
                .await
                .is_ok()
            {
                return;
            }
        }
    }
    let delta = clamped.saturating_sub(current_pos_us.max(0));
    let _ = conn
        .call_method(
            Some(bus_name),
            MPRIS_PATH,
            Some(MPRIS_PLAYER_IFACE),
            "Seek",
            &(delta,),
        )
        .await;
}

pub async fn set_player_property(
    conn: &Connection,
    bus_name: &str,
    prop: &str,
    val: Value<'_>,
) {
    let _ = conn
        .call_method(
            Some(bus_name),
            MPRIS_PATH,
            Some(PROPS_IFACE),
            "Set",
            &(MPRIS_PLAYER_IFACE, prop, val),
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
    if let Ok(dbus) = DBusProxy::new(&conn).await {
        if let Ok(mut stream) = dbus.receive_name_owner_changed().await {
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
    }

    if let Ok(rule) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .path(MPRIS_PATH)
        .and_then(|b| b.interface(PROPS_IFACE))
        .and_then(|b| b.member("PropertiesChanged"))
        .map(|b| b.build())
    {
        if let Ok(mut stream) = MessageStream::for_match_rule(rule, &conn, None).await {
            let cb = on_event.clone();
            glib::MainContext::default().spawn_local(async move {
                while let Some(Ok(msg)) = stream.next().await {
                    let sender = msg
                        .header()
                        .sender()
                        .map(|s| s.as_str().to_string())
                        .unwrap_or_default();
                    if let Ok((iface, changed, _invalidated)) = msg
                        .body()
                        .deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
                    {
                        cb(MprisEvent::PropertiesChanged {
                            sender,
                            iface,
                            changed,
                        });
                    }
                }
            });
        }
    }

    if let Ok(rule) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .path(MPRIS_PATH)
        .and_then(|b| b.interface(MPRIS_PLAYER_IFACE))
        .and_then(|b| b.member("Seeked"))
        .map(|b| b.build())
    {
        if let Ok(mut stream) = MessageStream::for_match_rule(rule, &conn, None).await {
            let cb = on_event;
            glib::MainContext::default().spawn_local(async move {
                while let Some(Ok(msg)) = stream.next().await {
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
    let color = if any_playing || p.status == PlaybackStatus::Playing {
        "#cba6f7"
    } else {
        "#94e2d5"
    };
    format!("<span color='{color}'>󰎈</span>")
}

pub fn format_play_icon(store: &MprisStore) -> String {
    let any_playing = store
        .players
        .iter()
        .any(|pl| pl.status == PlaybackStatus::Playing);
    if any_playing {
        "󰏤".to_string()
    } else {
        "󰐊".to_string()
    }
}

pub fn format_tooltip(store: &MprisStore) -> String {
    let sorted = store.sorted_players();
    let Some(p) = sorted.first() else {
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
    if sorted.len() > 1 {
        out.push_str(&format!(" • +{} more source(s)", sorted.len() - 1));
    }
    out
}
