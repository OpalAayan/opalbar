use std::collections::VecDeque;
use std::fs;
use std::process::{Command, Stdio};
use std::time::UNIX_EPOCH;

use gtk4::gdk;
use gtk4::gdk_pixbuf::{InterpType, Pixbuf};
use gtk4::gio;
use gtk4::glib;

const ART_TARGET_PX: i32 = 96;
const ART_DECODE_MAX_PX: i32 = 192;
const MAX_LOCAL_BYTES: u64 = 10 * 1024 * 1024;
const CACHE_CAPACITY: usize = 12;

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
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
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

/// Computes a cache key that invalidates automatically whenever Firefox (or another player)
/// overwrites a local `file://` thumbnail in place (e.g. `8725_1.png`).
pub fn compute_cache_key(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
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
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Some(trimmed.to_string());
    }
    None
}

fn fetch_raw_bytes(url: &str) -> Option<(String, Vec<u8>)> {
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
        return Some((key, bytes));
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let output = Command::new("curl")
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
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if output.status.success() && !output.stdout.is_empty() {
            return Some((trimmed.to_string(), output.stdout));
        }
        return None;
    }
    None
}

/// Fetches, decodes, center-crops to a square, and downscales album art off the main thread.
pub fn load_art_blocking(url: &str) -> Option<DecodedArt> {
    let (cache_key, raw) = fetch_raw_bytes(url)?;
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

    let final_pb = if cropped.width() != ART_TARGET_PX || cropped.height() != ART_TARGET_PX {
        cropped.scale_simple(ART_TARGET_PX, ART_TARGET_PX, InterpType::Bilinear)?
    } else {
        cropped
    };

    let bytes = final_pb.read_pixel_bytes().to_vec();
    Some(DecodedArt {
        cache_key,
        bytes,
        width: final_pb.width(),
        height: final_pb.height(),
        rowstride: final_pb.rowstride(),
        has_alpha: final_pb.has_alpha(),
    })
}
