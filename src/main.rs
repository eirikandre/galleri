//! Galleri: a fast image browser that shows thumbnails of every picture in a folder and all its subfolders.

use eframe::egui::{
    self, Align2, Color32, ColorImage, CornerRadius, FontId, Key, Pos2, Rect, Sense, Stroke,
    TextureHandle, TextureOptions, Vec2,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::SystemTime;

// The original's image list (41 types, data at 0x1002efd38) and RAW list (30 types, 0x1002eff70), plus qoi.
const EXTS: &[&str] = &[
    "jpg", "jpeg", "jpe", "jxl", "png", "gif", "bmp", "heif", "heic", "heics", "hif", "avif", "tif",
    "tiff", "webp", "jfif", "jp2", "ai", "psd", "ico", "cur", "icns", "svg", "tga", "pvr", "dds",
    "astc", "ktx", "ktx2", "exr", "hdr", "mpo", "pict", "pct", "sgi", "pbm", "pgm", "ppm", "pnm",
    "pam", "pfm", "qoi", "raw", "dng", "crw", "cr2", "cr3", "dxo", "erf", "raf", "fff", "3fr", "dcr",
    "kdc", "k25", "mrw", "mos", "rwl", "nef", "nefx", "nrw", "orf", "rw2", "pef", "ptx", "iiq", "cap",
    "srw", "arw", "sr2", "srf", "axr",
];
// Thumbnail size in pixels: default 512 (0x1000810e8), choices 128..=10000 in steps of 16 (0x100145018).
const THUMB_DEFAULT_PX: f32 = 512.0;
const THUMB_MIN_PX: f32 = 128.0;
const THUMB_MAX_PX: f32 = 10000.0;
const THUMB_STEP_PX: f32 = 16.0;
const THUMB_PX: u32 = 512;
const FULL_PX: u32 = 4096;
const ZOOM_STEP: f32 = 1.25; // large-view zoom in/out factor (0x10000e220)
static SHOW_HIDDEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn hidden(name: &std::ffi::OsStr) -> bool {
    !SHOW_HIDDEN.load(std::sync::atomic::Ordering::Relaxed) && name.to_string_lossy().starts_with('.')
}

/// Finder-style name order (the original sorts with localizedStandardCompare, 0x10016c5cc):
/// case-insensitive, digit runs compared as numbers so "img2" < "img10".
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering::Equal;
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, _) => return std::cmp::Ordering::Less,
            (_, None) => return std::cmp::Ordering::Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                let take = |it: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut s = String::new();
                    while let Some(c) = it.next_if(|c| c.is_ascii_digit()) {
                        s.push(c);
                    }
                    s.trim_start_matches('0').to_string()
                };
                let (m, n) = (take(&mut x), take(&mut y));
                let o = m.len().cmp(&n.len()).then_with(|| m.cmp(&n));
                if o != Equal {
                    return o;
                }
            }
            (Some(c), Some(d)) => {
                let o = c.to_lowercase().cmp(d.to_lowercase());
                if o != Equal {
                    return o;
                }
                x.next();
                y.next();
            }
        }
    }
}
const LABEL_H: f32 = 22.0;
const PAD: f32 = 5.0;
// Colours read off the person's screenshot of the original.
const BG: Color32 = Color32::from_rgb(0x2b, 0x2b, 0x2b);
const SIDEBAR_BG: Color32 = Color32::from_rgb(0x25, 0x25, 0x25);
const CARD: Color32 = Color32::from_rgb(0x34, 0x34, 0x34);
const SELECT: Color32 = Color32::from_rgb(0x2a, 0x5c, 0xdc);
const FOLDER: Color32 = Color32::from_rgb(0x4f, 0xa6, 0xf5);
const TEXT_DIM: Color32 = Color32::from_rgb(0x9a, 0x9a, 0x9a);

fn is_image(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTS.contains(&e.to_ascii_lowercase().as_str()))
}

struct Item {
    path: PathBuf,
    name: String,
    aspect: f32, // width / height, from the file header until the thumbnail arrives
    modified: SystemTime,
    created: SystemTime,
    size: u64,
}

enum Msg {
    Found(u64, Vec<Item>),
    ScanDone(u64),
    Thumb(u64, usize, Option<ColorImage>),
    Full(u64, usize, Option<(ColorImage, [u32; 2])>),
}

#[derive(Clone, Copy, PartialEq)]
enum JobKind {
    Thumb,
    Full,
}

struct Job {
    generation: u64,
    idx: usize,
    path: PathBuf,
    kind: JobKind,
    cache: Option<PathBuf>,
}

// Thumbnail disk cache (the original keeps one too: SDImageCache/SDDiskCache). Pictures on a
// network drive are fetched once; after that their thumbnails come from the local disk.
const CACHE_MAX_BYTES: u64 = 2 << 30;
const CACHE_KEEP_BYTES: u64 = 3 << 29; // prune down to 1.5 GB when over 2 GB

fn cache_dir() -> Option<&'static PathBuf> {
    static DIR: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let home = home_dir()?;
        #[cfg(target_os = "macos")]
        let base = home.join("Library/Caches/Galleri");
        #[cfg(not(target_os = "macos"))]
        let base = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).unwrap_or(home.join(".cache")).join("galleri");
        let dir = base.join(format!("thumbs-{THUMB_PX}"));
        std::fs::create_dir_all(&dir).ok()?;
        Some(dir)
    })
    .as_ref()
}

/// Cache file for one picture: a stable hash (FNV-1a) of its path, size and change time, so an
/// edited or replaced picture gets a new thumbnail.
fn cache_path(path: &Path, size: u64, modified: SystemTime) -> Option<PathBuf> {
    let t = modified.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
    let mut h: u64 = 0xcbf29ce484222325;
    let bytes = path.as_os_str().as_encoded_bytes().iter().copied()
        .chain(size.to_le_bytes()).chain(t.as_secs().to_le_bytes()).chain(t.subsec_nanos().to_le_bytes());
    for b in bytes {
        h = (h ^ b as u64).wrapping_mul(0x100000001b3);
    }
    Some(cache_dir()?.join(format!("{h:016x}.jpg")))
}

fn cache_load(file: &Path) -> Option<ColorImage> {
    let rgba = image::open(file).ok()?.to_rgba8();
    Some(ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], &rgba))
}

/// Save as JPEG; transparent parts are filled with the card colour they're drawn on anyway.
fn cache_store(file: &Path, img: &ColorImage) {
    let [w, h] = img.resolution();
    let bg = CARD.to_array();
    let rgb: Vec<u8> = img.pixels().iter().flat_map(|c| {
        let [r, g, b, a] = c.to_srgba_unmultiplied();
        let mix = |v: u8, k: u8| ((v as u32 * a as u32 + k as u32 * (255 - a as u32)) / 255) as u8;
        [mix(r, bg[0]), mix(g, bg[1]), mix(b, bg[2])]
    }).collect();
    let tmp = file.with_extension(format!("tmp{:?}", thread::current().id()).replace(['(', ')'], ""));
    let ok = std::fs::File::create(&tmp).ok().is_some_and(|f| {
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(std::io::BufWriter::new(f), 85);
        enc.encode(&rgb, w as u32, h as u32, image::ExtendedColorType::Rgb8).is_ok()
    });
    if !(ok && std::fs::rename(&tmp, file).is_ok()) {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// Keep the cache under its size limit by removing the oldest thumbnails. Runs once at start.
fn cache_prune() {
    let Some(dir) = cache_dir() else { return };
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = rd.flatten()
        .filter_map(|e| { let m = e.metadata().ok()?; Some((m.modified().ok()?, m.len(), e.path())) })
        .collect();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    if total <= CACHE_MAX_BYTES {
        return;
    }
    files.sort();
    for (_, len, path) in files {
        if total <= CACHE_KEEP_BYTES {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total -= len;
        }
    }
}

type Queue = Arc<(Mutex<Vec<Job>>, Condvar)>;

/// Decode with EXIF rotation applied, then shrink to fit `max` px.
fn decode(path: &Path, max: u32) -> Option<(ColorImage, [u32; 2])> {
    finish(decode_builtin(path).or_else(|| decode_external(path, max))?, max)
}

/// Shrink to fit `max` px and hand over as an egui image, with the original size.
fn finish(mut img: image::DynamicImage, max: u32) -> Option<(ColorImage, [u32; 2])> {
    let size = [img.width(), img.height()];
    if img.width() > max || img.height() > max {
        img = if max <= THUMB_PX { img.thumbnail(max, max) } else { img.resize(max, max, image::imageops::FilterType::Triangle) };
    }
    let rgba = img.to_rgba8();
    let ci = ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], &rgba);
    Some((ci, size))
}

/// Reads `len` bytes at `offset`; a RAW reader asks only for the parts it needs, so a 50 MB file
/// on a network drive costs a few small reads instead of the whole file.
type Get<'a> = &'a dyn Fn(u64, usize) -> Option<Vec<u8>>;

/// Fujifilm RAW (.raf): "FUJIFILMCCD-RAW" header, then the big-endian offset (byte 84) and length
/// (byte 88) of a full-size JPEG preview.
fn raf_jpeg(get: Get) -> Option<(u64, u64)> {
    let h = get(0, 92)?;
    if !h.starts_with(b"FUJIFILMCCD-RAW") {
        return None;
    }
    let be = |i: usize| u32::from_be_bytes([h[i], h[i + 1], h[i + 2], h[i + 3]]) as u64;
    Some((be(84), be(88)))
}

/// Walk a TIFF structure starting at `base` (IFD chain and SubIFDs 0x014A) and list every
/// embedded JPEG (JPEGInterchangeFormat 0x0201 / length 0x0202) as absolute (offset, length),
/// plus the Orientation tag (0x0112) of the first IFD. Nikon NEF files are TIFF; so is the EXIF
/// block inside a JPEG, whose second IFD holds the small thumbnail.
fn tiff_jpegs(get: Get, base: u64) -> Option<(Vec<(u64, u64)>, u8)> {
    let h = get(base, 8)?;
    let le = match h[..4] {
        [b'I', b'I', 42, 0] => true,
        [b'M', b'M', 0, 42] => false,
        _ => return None,
    };
    let u16_of = |x: &[u8]| if le { u16::from_le_bytes([x[0], x[1]]) } else { u16::from_be_bytes([x[0], x[1]]) };
    let u32_of = |x: &[u8]| (if le { u32::from_le_bytes([x[0], x[1], x[2], x[3]]) } else { u32::from_be_bytes([x[0], x[1], x[2], x[3]]) }) as u64;
    let (mut todo, mut seen, mut found, mut orientation) = (vec![u32_of(&h[4..8])], 0, Vec::new(), 1u8);
    while let Some(ifd) = todo.pop() {
        seen += 1;
        if seen > 64 || ifd == 0 {
            continue; // guard against loops in broken files
        }
        let Some(n) = get(base + ifd, 2).map(|x| u16_of(&x) as usize) else { continue };
        let Some(block) = get(base + ifd + 2, 12 * n + 4) else { continue };
        let (mut off, mut len) = (None, None);
        for e in block[..12 * n].chunks_exact(12) {
            let (tag, count, val) = (u16_of(&e[0..2]), u32_of(&e[4..8]), u32_of(&e[8..12]));
            match tag {
                0x0201 => off = Some(val),
                0x0202 => len = Some(val),
                0x0112 if seen == 1 => orientation = u16_of(&e[8..10]) as u8,
                0x014A if count == 1 => todo.push(val),
                0x014A => {
                    if let Some(list) = get(base + val, 4 * count.min(16) as usize) {
                        todo.extend(list.chunks_exact(4).map(u32_of));
                    }
                }
                _ => {}
            }
        }
        todo.push(u32_of(&block[12 * n..]));
        if let (Some(o), Some(l)) = (off, len) && l > 0 {
            found.push((base + o, l));
        }
    }
    Some((found, orientation))
}

/// Where the EXIF block (a TIFF) starts inside the JPEG at `jpeg_off`, if it has one.
fn exif_base(get: Get, jpeg_off: u64) -> Option<u64> {
    let head = get(jpeg_off, 4)?;
    if head[..2] != [0xFF, 0xD8] {
        return None;
    }
    let mut pos = jpeg_off + 2;
    for _ in 0..16 {
        let seg = get(pos, 10)?;
        if seg[0] != 0xFF || !(0xE0..=0xEF).contains(&seg[1]) {
            return None; // EXIF comes among the first APPn segments
        }
        if seg[1] == 0xE1 && &seg[4..10] == b"Exif\0\0" {
            return Some(pos + 10);
        }
        pos += 2 + u16::from_be_bytes([seg[2], seg[3]]) as u64;
    }
    None
}

struct RawPreviews {
    small: Option<(u64, u64)>,
    large: (u64, u64),
    orientation: u8,
}

/// The JPEG previews a RAW file carries: the biggest for the large view and the final thumbnail,
/// and a small one (usually ~160 px) shown first so the grid fills in at once.
fn raw_previews(get: Get, ext: &str) -> Option<RawPreviews> {
    let (mut list, mut orientation) = match ext {
        "raf" => (vec![raf_jpeg(get)?], 1),
        "nef" | "nrw" => tiff_jpegs(get, 0)?,
        _ => return None,
    };
    let large = *list.iter().max_by_key(|j| j.1)?;
    if let Some((inner, o)) = exif_base(get, large.0).and_then(|b| tiff_jpegs(get, b)) {
        list.extend(inner);
        if orientation == 1 {
            orientation = o;
        }
    }
    let small = list.iter().copied().filter(|j| j.1 < large.1).min_by_key(|j| j.1);
    Some(RawPreviews { small, large, orientation })
}

fn is_raw_preview_ext(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    matches!(ext.as_str(), "raf" | "nef" | "nrw").then_some(ext)
}

/// Decode a RAW file's embedded preview: the small one (`small`) or the large one.
fn decode_raw(path: &Path, small: bool) -> Option<image::DynamicImage> {
    use std::io::{Read, Seek, SeekFrom};
    let ext = is_raw_preview_ext(path)?;
    let file = std::cell::RefCell::new(std::fs::File::open(path).ok()?);
    let get = |off: u64, len: usize| -> Option<Vec<u8>> {
        let mut f = file.borrow_mut();
        f.seek(SeekFrom::Start(off)).ok()?;
        let mut buf = vec![0; len];
        f.read_exact(&mut buf).ok()?;
        Some(buf)
    };
    let p = raw_previews(&get, &ext)?;
    let (off, len) = if small { p.small? } else { p.large };
    let jpeg = get(off, usize::try_from(len).ok().filter(|&l| l <= 256 << 20)?)?;
    let mut img = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg).ok()?;
    if let Some(o) = image::metadata::Orientation::from_exif(p.orientation) {
        img.apply_orientation(o);
    }
    Some(img)
}

fn decode_builtin(path: &Path) -> Option<image::DynamicImage> {
    use image::ImageDecoder;
    if is_raw_preview_ext(path).is_some() {
        return decode_raw(path, false);
    }
    let mut dec = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?.into_decoder().ok()?;
    let orientation = dec.orientation().ok();
    let mut img = image::DynamicImage::from_decoder(dec).ok()?;
    if let Some(o) = orientation {
        img.apply_orientation(o);
    }
    Some(img)
}

/// Formats the image library can't read (HEIC, RAW, PSD, SVG, JPEG XL...): let the system convert
/// to PNG. macOS has `sips`; on Linux ImageMagick is used if it's installed.
fn decode_external(path: &Path, max: u32) -> Option<image::DynamicImage> {
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let tmp = std::env::temp_dir().join(format!("galleri-{}-{}.png", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let size = max.to_string();
    #[cfg(target_os = "macos")]
    let ok = Command::new("sips").args(["-s", "format", "png", "-Z", &size]).arg(path).arg("--out").arg(&tmp)
        .stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    #[cfg(not(target_os = "macos"))]
    let ok = {
        let src = format!("{}[0]", path.display());
        let geom = format!("{size}x{size}>");
        ["magick", "convert"].iter().any(|exe| {
            Command::new(exe).args([src.as_str(), "-auto-orient", "-resize", &geom]).arg(&tmp)
                .stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
        })
    };
    let img = if ok { image::open(&tmp).ok() } else { None };
    let _ = std::fs::remove_file(&tmp);
    img
}

fn spawn_workers(queue: Queue, tx: mpsc::Sender<Msg>, ctx: egui::Context) {
    let n = thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 8);
    for _ in 0..n {
        let (queue, tx, ctx) = (queue.clone(), tx.clone(), ctx.clone());
        thread::spawn(move || loop {
            let job = {
                let (lock, cv) = &*queue;
                let mut q = lock.lock().unwrap();
                loop {
                    // LIFO: the newest requests are what's on screen right now.
                    if let Some(j) = q.pop() {
                        break j;
                    }
                    q = cv.wait(q).unwrap();
                }
            };
            let msg = match job.kind {
                JobKind::Thumb if let Some(hit) = job.cache.as_deref().and_then(cache_load) => Msg::Thumb(job.generation, job.idx, Some(hit)),
                JobKind::Thumb => {
                    // RAW: show the small built-in thumbnail at once, then the sharp one replaces it
                    if let Some(img) = decode_raw(&job.path, true).and_then(|i| finish(i, THUMB_PX)) {
                        if tx.send(Msg::Thumb(job.generation, job.idx, Some(img.0))).is_err() {
                            return;
                        }
                        ctx.request_repaint();
                    }
                    let img = decode(&job.path, THUMB_PX).map(|r| r.0);
                    if let (Some(img), Some(file)) = (&img, &job.cache) {
                        cache_store(file, img);
                    }
                    Msg::Thumb(job.generation, job.idx, img)
                }
                JobKind::Full => Msg::Full(job.generation, job.idx, decode(&job.path, FULL_PX)),
            };
            if tx.send(msg).is_err() {
                return;
            }
            ctx.request_repaint();
        });
    }
}

fn spawn_scan(root: PathBuf, recursive: bool, generation: u64, tx: mpsc::Sender<Msg>, ctx: egui::Context) {
    thread::spawn(move || {
        // files before subfolders, so each folder's own pictures come first
        let mut walk = walkdir::WalkDir::new(&root).follow_links(true).sort_by(|a, b| {
            a.file_type().is_dir().cmp(&b.file_type().is_dir()).then_with(|| natural_cmp(&a.file_name().to_string_lossy(), &b.file_name().to_string_lossy()))
        });
        if !recursive {
            walk = walk.max_depth(1);
        }
        let mut batch = Vec::new();
        let entries = walk.into_iter().filter_entry(|e| e.depth() == 0 || !hidden(e.file_name()));
        for e in entries.flatten() {
            if !e.file_type().is_file() || !is_image(e.path()) {
                continue;
            }
            let meta = e.metadata().ok();
            let time = |f: fn(&std::fs::Metadata) -> std::io::Result<SystemTime>| meta.as_ref().and_then(|m| f(m).ok()).unwrap_or(SystemTime::UNIX_EPOCH);
            let (modified, created) = (time(std::fs::Metadata::modified), time(std::fs::Metadata::created));
            let size = meta.as_ref().map_or(0, |m| m.len());
            let path = e.into_path();
            // a cached thumbnail is on the local disk; the picture itself may be across the network
            let cached = cache_path(&path, size, modified).filter(|c| c.exists());
            let aspect = image::image_dimensions(cached.as_deref().unwrap_or(&path)).map(|(w, h)| w as f32 / h.max(1) as f32).unwrap_or(1.0);
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            batch.push(Item { path, name, aspect, modified, created, size });
            if batch.len() >= 200 {
                if tx.send(Msg::Found(generation, std::mem::take(&mut batch))).is_err() {
                    return;
                }
                ctx.request_repaint();
            }
        }
        let _ = tx.send(Msg::Found(generation, batch));
        let _ = tx.send(Msg::ScanDone(generation));
        ctx.request_repaint();
    });
}

/// Split items into rows that fill `width` exactly, each row about `target_h` tall
/// (the last row keeps `target_h`). Returns (row height, first item, item count).
fn justify(aspects: &[f32], width: f32, target_h: f32, gap: f32) -> Vec<(f32, usize, usize)> {
    let mut rows = Vec::new();
    let (mut start, mut sum) = (0, 0.0);
    for (i, a) in aspects.iter().enumerate() {
        sum += a.clamp(0.2, 5.0);
        let n = i + 1 - start;
        let natural = sum * target_h + gap * (n - 1) as f32;
        if natural >= width {
            let h = ((width - gap * (n - 1) as f32) / sum).max(20.0);
            rows.push((h, start, n));
            start = i + 1;
            sum = 0.0;
        }
    }
    if start < aspects.len() {
        rows.push((target_h, start, aspects.len() - start));
    }
    rows
}

/// One folder in the sidebar tree; children are read from disk the first time it opens.
struct Node {
    path: PathBuf,
    name: String,
    children: Option<Vec<Node>>,
    expanded: bool,
}

impl Node {
    fn new(path: PathBuf, name: String) -> Self {
        Node { path, name, children: None, expanded: false }
    }

    fn load(&mut self) -> &mut Vec<Node> {
        self.children.get_or_insert_with(|| {
            let mut v: Vec<Node> = std::fs::read_dir(&self.path)
                .map(|rd| {
                    rd.flatten()
                        .filter(|e| e.path().is_dir())
                        .filter_map(|e| {
                            let name = e.file_name().to_string_lossy().into_owned();
                            (!hidden(&e.file_name())).then(|| Node::new(e.path(), name))
                        })
                        .collect()
                })
                .unwrap_or_default();
            v.sort_by(|a, b| natural_cmp(&a.name, &b.name));
            v
        })
    }

    /// Open every folder on the way down to `target`.
    fn expand_to(&mut self, target: &Path) {
        if target.starts_with(&self.path) && target != self.path {
            self.expanded = true;
            for c in self.load() {
                c.expand_to(target);
            }
        }
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

fn tree_roots() -> Vec<Node> {
    let mut roots = Vec::new();
    if let Some(h) = home_dir() {
        roots.push(Node::new(h, "Hjem".into()));
    }
    roots.push(Node::new(PathBuf::from("/"), "Datamaskin".into()));
    roots
}

/// Where the last opened folder is remembered between runs.
fn state_file() -> Option<PathBuf> {
    let home = home_dir()?;
    #[cfg(target_os = "macos")]
    let dir = home.join("Library/Application Support/Galleri");
    #[cfg(not(target_os = "macos"))]
    let dir = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or(home.join(".config")).join("galleri");
    Some(dir.join("last-folder"))
}

enum Thumb {
    Pending,
    Ready(TextureHandle),
    Failed,
}

struct Viewer {
    idx: usize, // index into `items`
    zoom: f32,
    pan: Vec2,
}

#[derive(PartialEq, Clone, Copy)]
enum Sort {
    Name,
    Size,
    Type,
    Created,
    Modified,
}

impl Sort {
    // the original's sort menu (0x1001165b4) also has date added, Finder tag, EXIF and rating
    const ALL: [(Sort, &'static str); 5] =
        [(Sort::Name, "Navn"), (Sort::Size, "Størrelse"), (Sort::Type, "Filtype"), (Sort::Created, "Opprettet"), (Sort::Modified, "Endret")];
    fn label(self) -> &'static str {
        Sort::ALL.iter().find(|s| s.0 == self).unwrap().1
    }
}

struct App {
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    queue: Queue,
    generation: u64,
    root: Option<PathBuf>,
    back: Vec<PathBuf>,
    forward: Vec<PathBuf>,
    recursive: bool,
    scanning: bool,
    items: Vec<Item>,
    tree: Vec<Node>,
    scroll_tree: bool,
    show_sidebar: bool,
    search: String,
    sort: Sort,
    sort_desc: bool,
    show_hidden: bool,
    grid_width: f32,
    visible: Vec<usize>,
    visible_dirty: bool,
    thumbs: HashMap<usize, Thumb>,
    thumb_px: f32,
    show_names: bool,
    viewer: Option<Viewer>,
    full: Option<(usize, Option<(TextureHandle, [u32; 2])>)>,
    pending_open: Option<PathBuf>,
    screenshot: Option<PathBuf>,
    frame: u64,
}

impl App {
    fn new(cc: &eframe::CreationContext, start: Option<PathBuf>, screenshot: Option<PathBuf>) -> Self {
        let mut v = egui::Visuals::dark();
        v.panel_fill = BG;
        v.window_fill = BG;
        v.extreme_bg_color = Color32::from_gray(0x1e);
        v.selection.bg_fill = SELECT;
        cc.egui_ctx.set_visuals(v);
        let (tx, rx) = mpsc::channel();
        let queue: Queue = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
        spawn_workers(queue.clone(), tx.clone(), cc.egui_ctx.clone());
        let mut app = App {
            tx, rx, queue, generation: 0, root: None, back: Vec::new(), forward: Vec::new(),
            recursive: true, scanning: false, items: Vec::new(), tree: tree_roots(), scroll_tree: false,
            show_sidebar: true, search: String::new(), sort: Sort::Name, sort_desc: false, show_hidden: false, grid_width: 0.0, visible: Vec::new(),
            visible_dirty: false, thumbs: HashMap::new(), thumb_px: THUMB_DEFAULT_PX, show_names: true,
            viewer: None, full: None, pending_open: None, screenshot, frame: 0,
        };
        // Reopen last session's folder, except in screenshot runs so they stay predictable.
        let start = start.or_else(|| {
            if app.screenshot.is_some() {
                return None;
            }
            let p = PathBuf::from(std::fs::read_to_string(state_file()?).ok()?.trim());
            p.is_dir().then_some(p)
        });
        if let Some(p) = start {
            app.open_path(p, &cc.egui_ctx);
        }
        app
    }

    /// Open a folder, or an image (its folder is opened and the image shown large).
    fn open_path(&mut self, p: PathBuf, ctx: &egui::Context) {
        if p.is_file() {
            if let Some(parent) = p.parent() {
                self.pending_open = Some(p.clone());
                self.navigate(parent.to_path_buf(), ctx);
            }
        } else if p.is_dir() {
            self.pending_open = None;
            self.navigate(p, ctx);
        }
    }

    /// Open a folder and remember where we came from for the back button.
    fn navigate(&mut self, p: PathBuf, ctx: &egui::Context) {
        if self.root.as_ref() == Some(&p) {
            return;
        }
        if let Some(old) = self.root.take() {
            self.back.push(old);
        }
        self.forward.clear();
        self.open_folder(p, ctx);
    }

    fn go_back(&mut self, ctx: &egui::Context) {
        if let Some(p) = self.back.pop() {
            if let Some(cur) = self.root.take() {
                self.forward.push(cur);
            }
            self.open_folder(p, ctx);
        }
    }

    fn go_forward(&mut self, ctx: &egui::Context) {
        if let Some(p) = self.forward.pop() {
            if let Some(cur) = self.root.take() {
                self.back.push(cur);
            }
            self.open_folder(p, ctx);
        }
    }

    fn open_folder(&mut self, root: PathBuf, ctx: &egui::Context) {
        self.generation += 1;
        self.queue.0.lock().unwrap().clear();
        self.items.clear();
        // grid() may run later this frame; old indices into `items` must not survive
        self.visible.clear();
        self.thumbs.clear();
        self.viewer = None;
        self.full = None;
        self.visible_dirty = true;
        self.scanning = true;
        for n in &mut self.tree {
            n.expand_to(&root);
        }
        self.scroll_tree = true;
        if self.screenshot.is_none() {
            if let Some(f) = state_file() {
                let _ = f.parent().map(std::fs::create_dir_all);
                let _ = std::fs::write(f, root.to_string_lossy().as_bytes());
            }
        }
        spawn_scan(root.clone(), self.recursive, self.generation, self.tx.clone(), ctx.clone());
        self.root = Some(root);
    }

    fn push_job(&self, idx: usize, kind: JobKind) {
        let (lock, cv) = &*self.queue;
        let it = &self.items[idx];
        let cache = if kind == JobKind::Thumb { cache_path(&it.path, it.size, it.modified) } else { None };
        lock.lock().unwrap().push(Job { generation: self.generation, idx, path: it.path.clone(), kind, cache });
        cv.notify_one();
    }

    fn receive(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Found(g, batch) if g == self.generation => {
                    for it in batch {
                        let wanted = self.pending_open.as_deref() == Some(it.path.as_path());
                        self.items.push(it);
                        if wanted {
                            self.pending_open = None;
                            self.open_viewer(self.items.len() - 1);
                        }
                    }
                    self.visible_dirty = true;
                }
                Msg::ScanDone(g) if g == self.generation => self.scanning = false,
                Msg::Thumb(g, idx, img) if g == self.generation => {
                    let t = match img {
                        Some(img) => {
                            // the thumbnail is rotated correctly, the file header may not be
                            self.items[idx].aspect = img.width() as f32 / img.height().max(1) as f32;
                            Thumb::Ready(ctx.load_texture(format!("t{idx}"), img, TextureOptions::LINEAR))
                        }
                        None => Thumb::Failed,
                    };
                    self.thumbs.insert(idx, t);
                }
                Msg::Full(g, idx, img) if g == self.generation => {
                    if self.full.as_ref().is_some_and(|f| f.0 == idx) {
                        let tex = img.map(|(img, size)| (ctx.load_texture("full", img, TextureOptions::LINEAR), size));
                        self.full = Some((idx, tex));
                    }
                }
                _ => {} // stale message from a folder that is no longer open
            }
        }
    }

    fn refresh_visible(&mut self) {
        if !self.visible_dirty {
            return;
        }
        self.visible_dirty = false;
        let q = self.search.to_lowercase();
        self.visible = (0..self.items.len()).filter(|&i| q.is_empty() || self.items[i].name.to_lowercase().contains(&q)).collect();
        let items = &self.items;
        let ext = |i: &Item| i.path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        let (sort, desc) = (self.sort, self.sort_desc);
        self.visible.sort_by(|&a, &b| {
            let (x, y) = (&items[a], &items[b]);
            // by full path, so subfolders stay together (the original's "sort using full path" option)
            let by_path = || natural_cmp(&x.path.to_string_lossy(), &y.path.to_string_lossy());
            let o = match sort {
                Sort::Name => by_path(),
                Sort::Size => x.size.cmp(&y.size),
                Sort::Type => ext(x).cmp(&ext(y)),
                Sort::Created => x.created.cmp(&y.created),
                Sort::Modified => x.modified.cmp(&y.modified),
            }
            .then_with(by_path);
            if desc { o.reverse() } else { o }
        });
    }

    fn open_viewer(&mut self, idx: usize) {
        self.viewer = Some(Viewer { idx, zoom: 1.0, pan: Vec2::ZERO });
        if self.full.as_ref().is_none_or(|f| f.0 != idx) {
            self.full = Some((idx, None));
            self.push_job(idx, JobKind::Full);
        }
    }

    /// Drop thumbnails far from the screen so big folders don't eat all memory.
    fn evict(&mut self, first: usize, last: usize) {
        if self.thumbs.len() < 1200 {
            return;
        }
        let keep: std::collections::HashSet<usize> =
            self.visible[first.saturating_sub(300)..(last + 300).min(self.visible.len())].iter().copied().collect();
        self.thumbs.retain(|i, t| keep.contains(i) || matches!(t, Thumb::Pending));
    }

    /// Row height in screen points: the size setting is in pixels, as in the original.
    fn row_height(&self, ctx: &egui::Context) -> f32 {
        self.thumb_px / ctx.pixels_per_point()
    }

    /// Bigger (dir 1) or smaller (dir -1) thumbnails, or the default (dir 0). Like the original
    /// (0x1000810e8) it keeps stepping 16 px until the layout really changes, here until the
    /// first row holds a different number of pictures.
    fn step_thumb(&mut self, dir: i32, ctx: &egui::Context) {
        if dir == 0 {
            self.thumb_px = THUMB_DEFAULT_PX;
            return;
        }
        let aspects: Vec<f32> = self.visible.iter().map(|&i| self.items[i].aspect).collect();
        let gap = 10.0 + 2.0 * PAD;
        let first_row = |px: f32| justify(&aspects, self.grid_width - 2.0 * PAD, px / ctx.pixels_per_point(), gap).first().map_or(0, |r| r.2);
        let start = first_row(self.thumb_px);
        let mut px = (self.thumb_px / THUMB_STEP_PX).round() * THUMB_STEP_PX;
        loop {
            px = (px + dir as f32 * THUMB_STEP_PX).clamp(THUMB_MIN_PX, THUMB_MAX_PX);
            if px <= THUMB_MIN_PX || px >= THUMB_MAX_PX || aspects.is_empty() || first_row(px) != start {
                break;
            }
        }
        self.thumb_px = px;
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let icon = |t: &str| egui::Button::new(egui::RichText::new(t).size(16.0)).frame(false);
            if ui.add(icon("◫")).on_hover_text("Vis/skjul sidepanel").clicked() {
                self.show_sidebar = !self.show_sidebar;
            }
            ui.add_space(4.0);
            if ui.add_enabled(!self.back.is_empty(), icon("‹")).on_hover_text("Tilbake").clicked() {
                self.go_back(&ctx);
            }
            if ui.add_enabled(!self.forward.is_empty(), icon("›")).on_hover_text("Fram").clicked() {
                self.go_forward(&ctx);
            }
            ui.add_space(6.0);
            // Breadcrumb: each part of the path opens that folder.
            let mut goto = None;
            if let Some(root) = self.root.clone() {
                let parts: Vec<PathBuf> = root.ancestors().map(Path::to_path_buf).collect();
                // shortcut: long paths show only the last 4 folders; the sidebar tree shows the rest
                let skip = parts.len().saturating_sub(4);
                if skip > 0 {
                    ui.label(egui::RichText::new("… ›").color(TEXT_DIM));
                }
                for (i, p) in parts.iter().rev().enumerate().skip(skip) {
                    if i > skip {
                        ui.label(egui::RichText::new("›").color(TEXT_DIM));
                    }
                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "Datamaskin".into());
                    let last = i == parts.len() - 1;
                    let text = egui::RichText::new(name).color(if last { Color32::WHITE } else { Color32::from_gray(210) });
                    if ui.add(egui::Button::new(text).frame(false)).clicked() && !last {
                        goto = Some(p.clone());
                    }
                }
                let n = self.visible.len();
                let count = if self.scanning { format!("({n} bilder, leter…)") } else if n == 1 { "(1 bilde)".into() } else { format!("({n} bilder)") };
                ui.label(egui::RichText::new(count).color(TEXT_DIM));
                if self.scanning {
                    ui.spinner();
                }
            } else {
                ui.label(egui::RichText::new("Ingen mappe valgt").color(TEXT_DIM));
            }
            if let Some(p) = goto {
                self.navigate(p, &ctx);
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(icon("📂")).on_hover_text("Åpne mappe eller bilde…").clicked() {
                    if let Some(p) = rfd::FileDialog::new().pick_folder() {
                        self.open_path(p, &ctx);
                    }
                }
                let before = (self.sort, self.sort_desc);
                if ui.add(icon(if self.sort_desc { "↓" } else { "↑" })).on_hover_text("Stigende / synkende").clicked() {
                    self.sort_desc = !self.sort_desc;
                }
                egui::ComboBox::from_id_salt("sort")
                    .width(90.0)
                    .selected_text(self.sort.label())
                    .show_ui(ui, |ui| {
                        for (s, label) in Sort::ALL {
                            ui.selectable_value(&mut self.sort, s, label);
                        }
                    });
                if (self.sort, self.sort_desc) != before {
                    self.visible_dirty = true;
                }
                ui.add(egui::Slider::new(&mut self.thumb_px, THUMB_MIN_PX..=THUMB_MAX_PX).logarithmic(true).step_by(THUMB_STEP_PX as f64).show_value(false))
                    .on_hover_text("Størrelse på miniatyrbilder (+ / − / 0)");
                ui.checkbox(&mut self.show_names, "Navn");
                if ui.checkbox(&mut self.show_hidden, "Skjulte").on_hover_text("Vis skjulte filer og mapper").changed() {
                    SHOW_HIDDEN.store(self.show_hidden, std::sync::atomic::Ordering::Relaxed);
                    self.tree = tree_roots();
                    if let Some(r) = self.root.clone() {
                        self.open_folder(r, &ctx);
                    }
                }
                if ui.checkbox(&mut self.recursive, "Undermapper").on_hover_text("Vis også bilder fra alle undermapper").changed() {
                    if let Some(r) = self.root.clone() {
                        self.open_folder(r, &ctx);
                    }
                }
                if ui.add(egui::TextEdit::singleline(&mut self.search).hint_text("🔍 Søk").desired_width(120.0)).changed() {
                    self.visible_dirty = true;
                }
            });
        });
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        let mut tree = std::mem::take(&mut self.tree);
        let mut open = None;
        let current = self.root.clone();
        let scroll = std::mem::take(&mut self.scroll_tree);
        egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
            ui.add_space(4.0);
            for n in &mut tree {
                tree_node(ui, n, 0, current.as_deref(), scroll, &mut open);
            }
        });
        self.tree = tree;
        if let Some(p) = open {
            self.navigate(p, ui.ctx());
        }
    }

    fn grid(&mut self, ui: &mut egui::Ui) {
        if self.root.is_none() {
            ui.centered_and_justified(|ui| {
                ui.label(egui::RichText::new("Velg en mappe til venstre for å se alle bildene i den og undermappene.\n\nDu kan også dra en mappe eller et bilde inn i vinduet.").size(17.0).color(TEXT_DIM));
            });
            return;
        }
        if self.visible.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(egui::RichText::new(if self.scanning { "Leter etter bilder…" } else { "Fant ingen bilder her." }).size(17.0).color(TEXT_DIM));
            });
            return;
        }
        let gap = 10.0;
        let label_h = if self.show_names { LABEL_H } else { 0.0 };
        let width = ui.available_width() - 12.0;
        let aspects: Vec<f32> = self.visible.iter().map(|&i| self.items[i].aspect).collect();
        // Card width = image width + padding, so justify the image part only.
        self.grid_width = width;
        let rows = justify(&aspects, width - 2.0 * PAD, self.row_height(ui.ctx()), gap + 2.0 * PAD);
        let total_h: f32 = rows.iter().map(|r| r.0 + 2.0 * PAD + label_h + gap).sum();
        let mut clicked = None;
        let mut shown = (usize::MAX, 0);
        egui::ScrollArea::vertical().auto_shrink(false).show_viewport(ui, |ui, vp| {
            let origin = ui.max_rect().min;
            ui.set_min_size(Vec2::new(width, total_h));
            let mut y = 0.0;
            for &(h, start, n) in &rows {
                let card_h = h + 2.0 * PAD + label_h;
                if y + card_h >= vp.min.y && y <= vp.max.y {
                    let mut x = 0.0;
                    for k in start..start + n {
                        let idx = self.visible[k];
                        shown = (shown.0.min(k), shown.1.max(k));
                        let img_w = h * aspects[k].clamp(0.2, 5.0);
                        let card = Rect::from_min_size(origin + Vec2::new(x, y), Vec2::new(img_w + 2.0 * PAD, card_h));
                        x += card.width() + gap;
                        let resp = ui.interact(card, ui.scope_id().with(("thumb", idx)), Sense::click());
                        let img_rect = Rect::from_min_size(card.min + Vec2::splat(PAD), Vec2::new(img_w, h));
                        let p = ui.painter();
                        p.rect_filled(card, CornerRadius::same(4), CARD);
                        match self.thumbs.get(&idx) {
                            Some(Thumb::Ready(tex)) => {
                                p.image(tex.id(), img_rect, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
                            }
                            Some(Thumb::Failed) => {
                                p.text(img_rect.center(), Align2::CENTER_CENTER, "⚠", FontId::proportional(28.0), Color32::from_gray(110));
                            }
                            Some(Thumb::Pending) => {
                                p.rect_filled(img_rect, 0.0, Color32::from_gray(0x3a));
                            }
                            None => {
                                p.rect_filled(img_rect, 0.0, Color32::from_gray(0x3a));
                                self.thumbs.insert(idx, Thumb::Pending);
                                self.push_job(idx, JobKind::Thumb);
                            }
                        }
                        if resp.hovered() {
                            ui.painter().rect_stroke(card, CornerRadius::same(4), Stroke::new(2.0, SELECT), egui::StrokeKind::Inside);
                        }
                        if self.show_names {
                            let lr = Rect::from_min_size(Pos2::new(card.min.x, img_rect.max.y), Vec2::new(card.width(), label_h + PAD));
                            ui.painter().with_clip_rect(lr.shrink2(Vec2::new(PAD, 0.0))).text(lr.center(), Align2::CENTER_CENTER, &self.items[idx].name, FontId::proportional(12.0), TEXT_DIM);
                        }
                        let tip = self.items[idx].path.strip_prefix(self.root.as_ref().unwrap()).unwrap_or(&self.items[idx].path).display().to_string();
                        if resp.on_hover_text(tip).clicked() {
                            clicked = Some(idx);
                        }
                    }
                }
                y += card_h + gap;
            }
        });
        if shown.0 != usize::MAX {
            self.evict(shown.0, shown.1);
        }
        if let Some(idx) = clicked {
            self.open_viewer(idx);
        }
    }

    fn viewer_ui(&mut self, ui: &mut egui::Ui) {
        let Some(v) = &self.viewer else { return };
        let idx = v.idx;
        let pos = self.visible.iter().position(|&i| i == idx);
        let (prev, next) = match pos {
            Some(p) => (p.checked_sub(1).map(|p| self.visible[p]), self.visible.get(p + 1).copied()),
            None => (None, None),
        };
        let mut go = None;
        let mut close = false;
        ui.input(|i| {
            if i.key_pressed(Key::Escape) {
                close = true;
            }
            if i.key_pressed(Key::ArrowLeft) || i.key_pressed(Key::ArrowUp) {
                go = prev;
            }
            if i.key_pressed(Key::ArrowRight) || i.key_pressed(Key::ArrowDown) || i.key_pressed(Key::Space) {
                go = next;
            }
            if i.key_pressed(Key::Home) {
                go = self.visible.first().copied();
            }
            if i.key_pressed(Key::End) {
                go = self.visible.last().copied();
            }
        });
        let zoom_key = ui.input(|i| {
            if i.key_pressed(Key::Plus) || i.key_pressed(Key::Equals) {
                Some(ZOOM_STEP)
            } else if i.key_pressed(Key::Minus) {
                Some(1.0 / ZOOM_STEP)
            } else if i.key_pressed(Key::Num0) {
                Some(0.0)
            } else {
                None
            }
        });
        if let (Some(f), Some(v)) = (zoom_key, self.viewer.as_mut()) {
            if f == 0.0 {
                (v.zoom, v.pan) = (1.0, Vec2::ZERO);
            } else {
                v.zoom = (v.zoom * f).clamp(0.1, 30.0);
                v.pan *= f;
            }
        }

        let item = &self.items[idx];
        let size = self.full.as_ref().filter(|f| f.0 == idx).and_then(|f| f.1.as_ref()).map(|t| t.1);
        egui::Panel::top("viewer_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                if ui.button("⬅ Tilbake").clicked() {
                    close = true;
                }
                if ui.add_enabled(prev.is_some(), egui::Button::new("◀")).clicked() {
                    go = prev;
                }
                if ui.add_enabled(next.is_some(), egui::Button::new("▶")).clicked() {
                    go = next;
                }
                ui.strong(&item.name);
                if let Some(p) = pos {
                    ui.label(format!("{} / {}", p + 1, self.visible.len()));
                }
                if let Some([w, h]) = size {
                    ui.label(format!("{w} × {h}"));
                }
                let dir = item.path.parent().and_then(|d| d.strip_prefix(self.root.as_ref()?).ok()).filter(|d| !d.as_os_str().is_empty());
                if let Some(d) = dir {
                    ui.label(egui::RichText::new(format!("📁 {}", d.display())).color(Color32::GRAY));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Vis i mappe").clicked() {
                        reveal(&item.path);
                    }
                    if ui.button("Åpne i standardprogram").clicked() {
                        open_external(&item.path);
                    }
                });
            });
        });

        let full_tex = self.full.as_ref().filter(|f| f.0 == idx).map(|f| f.1.as_ref().map(|t| t.0.clone()));
        egui::CentralPanel::no_frame().show(ui, |ui| {
            let area = ui.max_rect();
            let resp = ui.allocate_rect(area, Sense::click_and_drag());
            ui.painter().rect_filled(area, 0.0, Color32::from_gray(12));
            let v = self.viewer.as_mut().unwrap();
            if resp.hovered() {
                let scroll = ui.input(|i| i.smooth_scroll_delta.y + (i.zoom_delta() - 1.0) * 200.0);
                if scroll != 0.0 {
                    let old = v.zoom;
                    v.zoom = (v.zoom * (scroll * 0.003).exp()).clamp(0.1, 30.0);
                    // keep the point under the mouse still while zooming
                    if let Some(m) = resp.hover_pos() {
                        let from_center = m - area.center() - v.pan;
                        v.pan -= from_center * (v.zoom / old - 1.0);
                    }
                }
            }
            v.pan += resp.drag_delta();
            if resp.double_clicked() {
                v.zoom = 1.0;
                v.pan = Vec2::ZERO;
            }
            let tex = match full_tex {
                Some(Some(t)) => Some(t),
                Some(None) => {
                    // still loading or broken: show the thumbnail meanwhile
                    match self.thumbs.get(&idx) {
                        Some(Thumb::Ready(t)) => Some(t.clone()),
                        _ => None,
                    }
                }
                None => None,
            };
            match tex {
                Some(t) => {
                    let base = fit(t.resolution_vec2(), area.shrink(12.0));
                    let r = Rect::from_center_size(base.center() + v.pan, base.size() * v.zoom);
                    ui.painter().with_clip_rect(area).image(t.id(), r, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
                }
                None => {
                    ui.painter().text(area.center(), Align2::CENTER_CENTER, "Laster…", FontId::proportional(20.0), Color32::GRAY);
                }
            }
        });

        if close {
            self.viewer = None;
        } else if let Some(i) = go {
            self.open_viewer(i);
        }
    }
}

/// Largest rect with `size`'s aspect ratio that fits inside `bounds`.
fn fit(size: Vec2, bounds: Rect) -> Rect {
    let s = (bounds.width() / size.x).min(bounds.height() / size.y);
    Rect::from_center_size(bounds.center(), size * s)
}

fn open_external(p: &Path) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(p).spawn();
    #[cfg(not(target_os = "macos"))]
    let _ = std::process::Command::new("xdg-open").arg(p).spawn();
}

fn reveal(p: &Path) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg("-R").arg(p).spawn();
    #[cfg(not(target_os = "macos"))]
    if let Some(dir) = p.parent() {
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}

/// Draw one folder row (chevron, blue folder, name) and its open children.
fn tree_node(ui: &mut egui::Ui, node: &mut Node, depth: usize, current: Option<&Path>, scroll: bool, open: &mut Option<PathBuf>) {
    let row_h = 26.0;
    let width = ui.available_width().max(200.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, row_h), Sense::click());
    let selected = current == Some(node.path.as_path());
    let p = ui.painter();
    if selected {
        p.rect_filled(rect.shrink2(Vec2::new(6.0, 1.0)), CornerRadius::same(4), SELECT);
        if scroll {
            ui.scroll_to_rect(rect, Some(egui::Align::Center));
        }
    } else if resp.hovered() {
        p.rect_filled(rect.shrink2(Vec2::new(6.0, 1.0)), CornerRadius::same(4), Color32::from_gray(0x33));
    }
    let x0 = rect.min.x + 14.0 + depth as f32 * 16.0;
    let cy = rect.center().y;
    let has_children = node.children.as_ref().is_none_or(|c| !c.is_empty());
    let chevron = Rect::from_center_size(Pos2::new(x0, cy), Vec2::splat(16.0));
    if has_children {
        let s = Stroke::new(1.3, Color32::from_gray(if selected { 240 } else { 170 }));
        let c = chevron.center();
        let pts = if node.expanded {
            [c + Vec2::new(-4.0, -2.0), c + Vec2::new(0.0, 2.0), c + Vec2::new(4.0, -2.0)]
        } else {
            [c + Vec2::new(-2.0, -4.0), c + Vec2::new(2.0, 0.0), c + Vec2::new(-2.0, 4.0)]
        };
        p.line_segment([pts[0], pts[1]], s);
        p.line_segment([pts[1], pts[2]], s);
    }
    // folder icon: tab + body
    let fx = x0 + 12.0;
    p.rect_filled(Rect::from_min_size(Pos2::new(fx, cy - 7.0), Vec2::new(8.0, 4.0)), CornerRadius::same(1), FOLDER);
    p.rect_filled(Rect::from_min_size(Pos2::new(fx, cy - 5.0), Vec2::new(17.0, 12.0)), CornerRadius::same(2), FOLDER);
    p.text(Pos2::new(fx + 25.0, cy), Align2::LEFT_CENTER, &node.name, FontId::proportional(14.0), Color32::from_gray(if selected { 255 } else { 225 }));

    if resp.clicked() {
        let on_chevron = resp.interact_pointer_pos().is_some_and(|m| chevron.expand(4.0).contains(m));
        if on_chevron {
            node.expanded = !node.expanded;
        } else {
            node.expanded = true;
            *open = Some(node.path.clone());
        }
    }
    if node.expanded {
        for c in node.load() {
            tree_node(ui, c, depth + 1, current, scroll, open);
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.receive(ctx);
        if let Some(p) = ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf())) {
            self.open_path(p, ctx);
        }
        self.refresh_visible();
        if self.viewer.is_none() {
            let (enter, back, fwd) = ctx.input(|i| {
                let cmd = i.modifiers.command;
                (i.key_pressed(Key::Enter), cmd && i.key_pressed(Key::OpenBracket), cmd && i.key_pressed(Key::CloseBracket))
            });
            if enter && let Some(&first) = self.visible.first() {
                self.open_viewer(first);
            }
            if back {
                self.go_back(ctx);
            }
            if fwd {
                self.go_forward(ctx);
            }
            // + / - / 0, the original's "Enlarge/Reduce the Thumbnails" and "Default Thumbnail Size" keys (0x10011a234)
            if !ctx.egui_wants_keyboard_input() {
                let dir = ctx.input(|i| {
                    if i.key_pressed(Key::Plus) || i.key_pressed(Key::Equals) {
                        Some(1)
                    } else if i.key_pressed(Key::Minus) {
                        Some(-1)
                    } else if i.key_pressed(Key::Num0) {
                        Some(0)
                    } else {
                        None
                    }
                });
                if let Some(d) = dir {
                    self.step_thumb(d, ctx);
                }
            }
        }
        if let Some(path) = self.screenshot.clone() {
            self.frame += 1;
            ctx.request_repaint(); // keep drawing even though the window is not focused
            if self.frame == 120 {
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::ScreenshotCallback::new(move |img| {
                    let [w, h] = img.resolution();
                    let buf: Vec<u8> = img.pixels().iter().flat_map(|c| c.to_array()).collect();
                    let code = match image::save_buffer(&path, &buf, w as u32, h as u32, image::ColorType::Rgba8) {
                        Ok(()) => 0,
                        Err(e) => {
                            eprintln!("could not save screenshot: {e}");
                            1
                        }
                    };
                    std::process::exit(code);
                })));
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if self.viewer.is_some() {
            self.viewer_ui(ui);
            return;
        }
        let bar = egui::Frame::new().fill(Color32::from_gray(0x2e)).inner_margin(egui::Margin::symmetric(10, 8));
        egui::Panel::top("toolbar").frame(bar).show(ui, |ui| self.toolbar(ui));
        if self.show_sidebar {
            let side = egui::Frame::new().fill(SIDEBAR_BG);
            egui::Panel::left("folders").frame(side).resizable(true).default_size(260.0).show(ui, |ui| self.sidebar(ui));
        }
        let center = egui::Frame::new().fill(BG).inner_margin(egui::Margin { left: 12, right: 0, top: 12, bottom: 0 });
        egui::CentralPanel::default_margins().frame(center).show(ui, |ui| self.grid(ui));
    }
}

fn main() -> eframe::Result {
    thread::spawn(cache_prune);
    let mut args = std::env::args().skip(1);
    let (mut screenshot, mut start) = (None, None);
    while let Some(a) = args.next() {
        if a == "--screenshot" {
            screenshot = args.next().map(PathBuf::from);
        } else {
            start = Some(PathBuf::from(a));
        }
    }
    let mut viewport = egui::ViewportBuilder::default().with_inner_size([1200.0, 800.0]).with_min_inner_size([480.0, 320.0]).with_title("Galleri").with_drag_and_drop(true);
    if screenshot.is_some() {
        viewport = viewport.with_active(false);
        #[cfg(windows)]
        {
            viewport = viewport.with_window_level(egui::WindowLevel::AlwaysOnBottom);
        }
    }
    #[allow(unused_mut)]
    let mut options = eframe::NativeOptions { viewport, ..Default::default() };
    #[cfg(target_os = "macos")]
    if screenshot.is_some() {
        options.event_loop_builder = Some(Box::new(|b| {
            use winit::platform::macos::EventLoopBuilderExtMacOS;
            b.with_activate_ignoring_other_apps(false);
        }));
    }
    eframe::run_native("Galleri", options, Box::new(move |cc| Ok(Box::new(App::new(cc, start, screenshot)))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_extensions() {
        assert!(is_image(Path::new("a/B.JPG")));
        assert!(is_image(Path::new("x.webp")));
        assert!(!is_image(Path::new("notes.txt")));
        assert!(!is_image(Path::new("noext")));
    }

    fn slice_get(b: &[u8]) -> impl Fn(u64, usize) -> Option<Vec<u8>> + '_ {
        move |o, l| b.get(o as usize..(o as usize).checked_add(l)?).map(<[u8]>::to_vec)
    }

    #[test]
    fn raf_preview_found() {
        let mut f = b"FUJIFILMCCD-RAW 0201FF383501".to_vec();
        f.resize(100, 0);
        f[84..88].copy_from_slice(&100u32.to_be_bytes());
        f[88..92].copy_from_slice(&3u32.to_be_bytes());
        f.extend_from_slice(&[0xFF, 0xD8, 0xFF]);
        let p = raw_previews(&slice_get(&f), "raf").unwrap();
        assert_eq!((p.large, p.small), ((100, 3), None)); // no EXIF block: no small thumbnail
        assert!(raw_previews(&slice_get(b"not a raf"), "raf").is_none());
    }

    #[test]
    fn nef_previews_found() {
        // little-endian TIFF: IFD0 (orientation 6, one SubIFD, small JPEG) -> SubIFD with a bigger JPEG
        let mut f = vec![0u8; 300];
        f[0..8].copy_from_slice(&[b'I', b'I', 42, 0, 8, 0, 0, 0]);
        let entry = |f: &mut Vec<u8>, at: usize, tag: u16, count: u32, val: u32| {
            f[at..at + 2].copy_from_slice(&tag.to_le_bytes());
            f[at + 4..at + 8].copy_from_slice(&count.to_le_bytes());
            f[at + 8..at + 12].copy_from_slice(&val.to_le_bytes());
        };
        f[8..10].copy_from_slice(&4u16.to_le_bytes());
        entry(&mut f, 10, 0x0112, 1, 6);
        entry(&mut f, 22, 0x014A, 1, 100);
        entry(&mut f, 34, 0x0201, 1, 200);
        entry(&mut f, 46, 0x0202, 1, 2);
        f[100..102].copy_from_slice(&2u16.to_le_bytes());
        entry(&mut f, 102, 0x0201, 1, 250);
        entry(&mut f, 114, 0x0202, 1, 40);
        let p = raw_previews(&slice_get(&f), "nef").unwrap();
        assert_eq!((p.large, p.small, p.orientation), ((250, 40), Some((200, 2)), 6));
        assert!(raw_previews(&slice_get(b"not a tiff"), "nef").is_none());
        // a looping IFD chain must end
        f[58..62].copy_from_slice(&8u32.to_le_bytes());
        assert!(raw_previews(&slice_get(&f), "nef").is_some());
    }

    #[test]
    fn cache_key_changes_with_file() {
        let t = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let a = cache_path(Path::new("/x/a.jpg"), 10, t);
        assert_eq!(a, cache_path(Path::new("/x/a.jpg"), 10, t));
        assert_ne!(a, cache_path(Path::new("/x/a.jpg"), 11, t));
        assert_ne!(a, cache_path(Path::new("/x/b.jpg"), 10, t));
        assert_ne!(a, cache_path(Path::new("/x/a.jpg"), 10, t + std::time::Duration::from_secs(1)));
    }

    #[test]
    fn natural_order() {
        use std::cmp::Ordering::*;
        assert_eq!(natural_cmp("img2.jpg", "img10.jpg"), Less);
        assert_eq!(natural_cmp("IMG_b", "img_A"), Greater);
        assert_eq!(natural_cmp("a", "a1"), Less);
        assert_eq!(natural_cmp("x007", "x7"), natural_cmp("x007", "x7")); // stable, no panic
        assert!(is_image(Path::new("photo.HEIC")) && is_image(Path::new("r.cr3")));
    }

    #[test]
    fn fit_keeps_aspect() {
        let r = fit(Vec2::new(2000.0, 1000.0), Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 100.0)));
        assert!((r.width() - 100.0).abs() < 0.01 && (r.height() - 50.0).abs() < 0.01);
    }

    #[test]
    fn justified_rows_fill_width() {
        let aspects = [1.5, 1.0, 0.75, 1.33, 2.0, 1.0, 1.0];
        let (width, gap) = (1000.0, 10.0);
        let rows = justify(&aspects, width, 200.0, gap);
        assert_eq!(rows.iter().map(|r| r.2).sum::<usize>(), aspects.len());
        for &(h, start, n) in &rows[..rows.len() - 1] {
            let w: f32 = aspects[start..start + n].iter().map(|a| a * h).sum::<f32>() + gap * (n - 1) as f32;
            assert!((w - width).abs() < 0.5, "row width {w}");
        }
        assert_eq!(rows.last().unwrap().0, 200.0);
    }
}



