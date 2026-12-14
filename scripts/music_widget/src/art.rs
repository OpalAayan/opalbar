use std::collections::VecDeque;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_channel::mpsc::UnboundedSender;
use gtk4::gdk;
use gtk4::gdk_pixbuf::{InterpType, Pixbuf};
use gtk4::gio;
use gtk4::glib;

const ART_TARGET_PX: i32 = 192;
const ART_DECODE_MAX_PX: i32 = 384;
const MAX_LOCAL_BYTES: u64 = 10 * 1024 * 1024;
const MAX_HTTP_BYTES: u64 = 8 * 1024 * 1024;
const CACHE_CAPACITY: usize = 16;
const DISK_CACHE_MAX_FILES: usize = 120;
const WORKER_THREADS: usize = 2;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Thread-safe decoded RGBA/RGB pixel buffer ready to become a `gdk::MemoryTexture`
/// on the GTK main thread.
pub struct DecodedArt {
    pub cache_key: String,
    pub bytes: Vec<u8>,
    pub width: i32,
    pub height: i32,
    pub rowstride: i32,
    pub has_alpha: bool,
}

impl DecodedArt {
    pub fn into_texture(self) -> gdk::MemoryTexture {
        let format = if self.has_alpha {
            gdk::MemoryFormat::R8g8b8a8
        } else {
            gdk::MemoryFormat::R8g8b8
        };
        let glib_bytes = glib::Bytes::from_owned(self.bytes);
        gdk::MemoryTexture::new(
            self.width,
            self.height,
            format,
            &glib_bytes,
            self.rowstride as usize,
        )
    }
}

/// Bounded LRU-style texture cache keeping memory footprint tiny.
pub struct ArtCache {
    entries: VecDeque<(String, gdk::Texture)>,
}

impl ArtCache {
    pub fn new() -> Self {
        Self {
            entries: VecDeque::with_capacity(CACHE_CAPACITY),
        }
    }

    pub fn get(&mut self, key: &str) -> Option<gdk::Texture> {
        let idx = self.entries.iter().position(|(k, _)| k == key)?;
        let (k, tex) = self.entries.remove(idx)?;
        let cloned = tex.clone();
        self.entries.push_front((k, tex));
        Some(cloned)
    }

    pub fn insert(&mut self, key: String, tex: gdk::Texture) {
        if let Some(idx) = self.entries.iter().position(|(k, _)| k == &key) {
            self.entries.remove(idx);
        }
        while self.entries.len() >= CACHE_CAPACITY {
            self.entries.pop_back();
        }
        self.entries.push_front((key, tex));
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// Decode percent-encoded `file://` URL into a filesystem path.
pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn local_path_from_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if let Some(rest) = trimmed.strip_prefix("file://") {
        let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
        return Some(percent_decode(path_part));
    }
    if trimmed.starts_with('/') {
        return Some(trimmed.to_string());
    }
    None
}

/// Decodes a `data:image/...;base64,...` URI into raw image bytes.
pub fn decode_data_uri(url: &str) -> Option<Vec<u8>> {
    let rest = url.trim().strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    if !meta.to_ascii_lowercase().contains(";base64") {
        return None;
    }
    decode_base64(payload)
}

fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' | b'-' => Some(62),
        b'/' | b'_' => Some(63),
        _ => None,
    }
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let max_bytes = MAX_LOCAL_BYTES as usize;
    let est = (input.len() / 4).saturating_mul(3).saturating_add(3);
    if est > max_bytes + 64 {
        return None;
    }
    let mut out = Vec::with_capacity(est.min(max_bytes));
    let mut buf = 0u32;
    let mut bits = 0u8;
    for &b in input.as_bytes() {
        if b.is_ascii_whitespace() || b == b'=' {
            continue;
        }
        let val = b64_val(b)?;
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            if out.len() >= max_bytes {
                return None;
            }
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

fn fnv1a_128_hex(input: &str) -> String {
    let mut h1: u64 = 0xcbf29ce484222325;
    let mut h2: u64 = 0x84222325cbf29ce4;
    for &b in input.as_bytes() {
        h1 ^= u64::from(b);
        h1 = h1.wrapping_mul(0x100000001b3);
        h2 ^= u64::from(b).wrapping_add(0x9e);
        h2 = h2.wrapping_mul(0x100000001b3);
    }
    format!("{h1:016x}{h2:016x}")
}

pub fn disk_cache_dir() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("ironbar-music/art"));
        }
    }
    let home = std::env::var("HOME").ok()?;
    let trimmed = home.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(PathBuf::from(trimmed).join(".cache/ironbar-music/art"))
}

fn disk_cache_path_for(url: &str) -> Option<PathBuf> {
    let dir = disk_cache_dir()?;
    Some(dir.join(format!("{}.png", fnv1a_128_hex(url))))
}

fn prune_disk_cache(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(".tmp-"))
        {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(UNIX_EPOCH);
        files.push((mtime, path));
    }
    if files.len() <= DISK_CACHE_MAX_FILES {
        return;
    }
    files.sort_by_key(|(t, _)| *t);
    let to_remove = files.len() - DISK_CACHE_MAX_FILES;
    for (_, path) in files.into_iter().take(to_remove) {
        let _ = fs::remove_file(path);
    }
}

/// Fast, non-blocking key for URLs that don't require filesystem `stat` on the UI thread.
pub fn fast_memory_key(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Some(trimmed.to_string());
    }
    if trimmed.starts_with("data:image/") {
        return Some(format!("data:{}", fnv1a_128_hex(trimmed)));
    }
    None
}

/// Computes a cache key (safe on worker threads; runs `fs::metadata` for local files).
pub fn compute_cache_key(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(fast) = fast_memory_key(trimmed) {
        return Some(fast);
    }
    if let Some(path) = local_path_from_url(trimmed) {
        let meta = fs::metadata(&path).ok()?;
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_LOCAL_BYTES {
            return None;
        }
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        return Some(format!("file:{path}:{mtime_ns}:{}", meta.len()));
    }
    None
}

fn decode_pixbuf_cropped_and_scaled(raw: Vec<u8>) -> Option<Pixbuf> {
    let stream = gio::MemoryInputStream::from_bytes(&glib::Bytes::from_owned(raw));
    let pixbuf = Pixbuf::from_stream_at_scale(
        &stream,
        ART_DECODE_MAX_PX,
        ART_DECODE_MAX_PX,
        true,
        gio::Cancellable::NONE,
    )
    .ok()?;

    let w = pixbuf.width();
    let h = pixbuf.height();
    if w <= 0 || h <= 0 {
        return None;
    }

    let side = w.min(h);
    let x = (w - side) / 2;
    let y = (h - side) / 2;
    let cropped = if w != h {
        pixbuf.new_subpixbuf(x, y, side, side)
    } else {
        pixbuf
    };

    if cropped.width() != ART_TARGET_PX || cropped.height() != ART_TARGET_PX {
        cropped.scale_simple(ART_TARGET_PX, ART_TARGET_PX, InterpType::Bilinear)
    } else {
        Some(cropped)
    }
}

fn pixbuf_to_decoded(cache_key: String, pb: &Pixbuf) -> DecodedArt {
    DecodedArt {
        cache_key,
        bytes: pb.read_pixel_bytes().to_vec(),
        width: pb.width(),
        height: pb.height(),
        rowstride: pb.rowstride(),
        has_alpha: pb.has_alpha(),
    }
}

/// Fetches, decodes, center-crops to a square, and downscales album art off the main thread.
/// HTTP(S) art is cached on disk as pre-cropped/scaled PNGs for `<2ms` reloads.
pub fn load_art_blocking(url: &str) -> Option<DecodedArt> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(path) = local_path_from_url(trimmed) {
        let key = compute_cache_key(trimmed)?;
        let bytes = fs::read(&path).ok()?;
        if bytes.is_empty() {
            return None;
        }
        let pb = decode_pixbuf_cropped_and_scaled(bytes)?;
        return Some(pixbuf_to_decoded(key, &pb));
    }

    if trimmed.starts_with("data:image/") {
        let key = fast_memory_key(trimmed)?;
        let raw = decode_data_uri(trimmed)?;
        let pb = decode_pixbuf_cropped_and_scaled(raw)?;
        return Some(pixbuf_to_decoded(key, &pb));
    }

    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let cache_path = disk_cache_path_for(trimmed);
        if let Some(cp) = &cache_path
            && let Ok(cached_bytes) = fs::read(cp)
            && !cached_bytes.is_empty()
            && cached_bytes.len() as u64 <= MAX_HTTP_BYTES
        {
            let stream = gio::MemoryInputStream::from_bytes(&glib::Bytes::from_owned(cached_bytes));
            if let Ok(pb) = Pixbuf::from_stream_at_scale(
                &stream,
                ART_TARGET_PX,
                ART_TARGET_PX,
                true,
                gio::Cancellable::NONE,
            ) {
                return Some(pixbuf_to_decoded(trimmed.to_string(), &pb));
            }
        }

        let mut child = Command::new("curl")
            .args([
                "-fsSL",
                "--max-time",
                "5",
                "--connect-timeout",
                "3",
                "--max-filesize",
                "8388608",
                "--",
                trimmed,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        let mut buf = Vec::new();
        let read_ok = if let Some(stdout) = child.stdout.take() {
            stdout
                .take(MAX_HTTP_BYTES + 1)
                .read_to_end(&mut buf)
                .is_ok()
        } else {
            false
        };
        if !read_ok || buf.len() as u64 > MAX_HTTP_BYTES {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        let Ok(status) = child.wait() else {
            return None;
        };
        if !status.success() || buf.is_empty() {
            return None;
        }
        let pb = decode_pixbuf_cropped_and_scaled(buf)?;

        if let Some(cp) = &cache_path
            && let Some(dir) = cp.parent()
            && fs::create_dir_all(dir).is_ok()
        {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp = dir.join(format!(
                ".tmp-{}-{seq}-{}",
                std::process::id(),
                fnv1a_128_hex(trimmed)
            ));
            if pb.savev(&tmp, "png", &[]).is_ok() {
                let _ = fs::rename(&tmp, cp);
                prune_disk_cache(dir);
            } else {
                let _ = fs::remove_file(&tmp);
            }
        }

        return Some(pixbuf_to_decoded(trimmed.to_string(), &pb));
    }

    None
}

// ── Bounded 2-Thread Album Art Worker Pool ───────────────────────────────────

pub struct ArtRequest {
    pub bus_name: String,
    pub req_id: u64,
    pub url: String,
    pub current_key: String,
}

pub enum ArtLoadOutcome {
    Unchanged,
    Loaded(DecodedArt),
    Failed,
}

pub struct ArtResponse {
    pub bus_name: String,
    pub req_id: u64,
    pub outcome: ArtLoadOutcome,
}

#[derive(Default)]
struct ArtQueueState {
    running: bool,
    jobs: VecDeque<ArtRequest>,
}

#[derive(Clone)]
pub struct ArtLoader {
    queue: Arc<(Mutex<ArtQueueState>, Condvar)>,
}

impl ArtLoader {
    pub fn start(resp_tx: UnboundedSender<ArtResponse>) -> Self {
        let queue = Arc::new((
            Mutex::new(ArtQueueState {
                running: true,
                jobs: VecDeque::new(),
            }),
            Condvar::new(),
        ));

        for idx in 0..WORKER_THREADS {
            let q = queue.clone();
            let tx = resp_tx.clone();
            if let Err(err) = std::thread::Builder::new()
                .name(format!("music-art-{idx}"))
                .spawn(move || {
                    let (lock, cvar) = &*q;
                    loop {
                        let job = {
                            let mut g = match lock.lock() {
                                Ok(g) => g,
                                Err(_) => return,
                            };
                            while g.running && g.jobs.is_empty() {
                                g = match cvar.wait(g) {
                                    Ok(next) => next,
                                    Err(_) => return,
                                };
                            }
                            if !g.running {
                                return;
                            }
                            g.jobs.pop_front()
                        };
                        let Some(req) = job else {
                            continue;
                        };
                        let outcome = process_art_request(&req);
                        let _ = tx.unbounded_send(ArtResponse {
                            bus_name: req.bus_name,
                            req_id: req.req_id,
                            outcome,
                        });
                    }
                })
            {
                eprintln!("music-widget: failed to spawn art worker {idx}: {err}");
            }
        }

        Self { queue }
    }

    pub fn enqueue(&self, req: ArtRequest) {
        let (lock, cvar) = &*self.queue;
        if let Ok(mut g) = lock.lock() {
            // Drop any older queued job for the same bus_name
            g.jobs.retain(|j| j.bus_name != req.bus_name);
            g.jobs.push_back(req);
            cvar.notify_one();
        }
    }

    pub fn clear_pending(&self) {
        let (lock, _) = &*self.queue;
        if let Ok(mut g) = lock.lock() {
            g.jobs.clear();
        }
    }

    pub fn stop(&self) {
        let (lock, cvar) = &*self.queue;
        if let Ok(mut g) = lock.lock() {
            g.running = false;
            g.jobs.clear();
            cvar.notify_all();
        }
    }
}

fn process_art_request(req: &ArtRequest) -> ArtLoadOutcome {
    let trimmed = req.url.trim();
    if let Some(key) = compute_cache_key(trimmed)
        && !req.current_key.is_empty()
        && req.current_key == key
    {
        return ArtLoadOutcome::Unchanged;
    }

    let mut decoded = load_art_blocking(trimmed);
    if decoded.is_none() && local_path_from_url(trimmed).is_some() {
        std::thread::sleep(Duration::from_millis(250));
        decoded = load_art_blocking(trimmed);
    }

    match decoded {
        Some(art) => ArtLoadOutcome::Loaded(art),
        None => ArtLoadOutcome::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decode_handles_utf8_and_spaces() {
        assert_eq!(
            percent_decode("/home/user/My%20Music/cover%231.png"),
            "/home/user/My Music/cover#1.png"
        );
        assert_eq!(
            local_path_from_url("file://localhost/tmp/a%20b.jpg").as_deref(),
            Some("/tmp/a b.jpg")
        );
    }

    #[test]
    fn data_uri_base64_decodes_cleanly() {
        // "Hello!" in base64 -> SGVsbG8h
        let raw = decode_data_uri("data:image/png;base64,SGVsbG8h").expect("decodes");
        assert_eq!(raw, b"Hello!");
        assert!(fast_memory_key("data:image/png;base64,SGVsbG8h").is_some());
    }

    #[test]
    fn fast_key_and_hash_are_deterministic() {
        let url = "https://yt3.googleusercontent.com/example=s0";
        assert_eq!(fast_memory_key(url).as_deref(), Some(url));
        assert_eq!(fnv1a_128_hex(url), fnv1a_128_hex(url));
        assert_ne!(fnv1a_128_hex(url), fnv1a_128_hex("https://other"));
    }
}
