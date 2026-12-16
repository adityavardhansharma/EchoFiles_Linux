//! Thumbnails for the grid and the preview pane (build plan §2.6, design system `FileGrid`).
//!
//! Lookup order: memory → the freedesktop cache shared with other apps
//! (`~/.cache/thumbnails/normal/<md5 of the URI>.png`, checked against `Thumb::MTime`) →
//! an in-process decode for JPEG/PNG/WebP/GIF/BMP → the system `.thumbnailer`s for video,
//! PDF, office files and the rest. New thumbnails are written back to the shared cache.
//! At most two decodes run at once, on their own threads.

use std::collections::{HashMap, VecDeque};
use std::io::BufWriter;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};
pub type Job = (PathBuf, i64, Arc<AtomicBool>);

use iced::advanced::image::Handle;

const SIZE: u32 = 128;
const MAX_JOBS: usize = 4;
// Every cached handle is at most SIZE² RGBA bytes (32 MiB at this entry budget).
const KEEP: usize = 512;

pub enum Slot {
    Pending,
    Ready(Handle),
    Failed,
}

#[derive(Default)]
pub struct Thumbs {
    /// Path → (the file's mtime when made, LRU generation, thumbnail).
    map: HashMap<PathBuf, (i64, u64, Slot)>,
    /// Secondary directory-grouped view of ready handles for zero-alloc per-tile lookup in `draw()`.
    by_dir: HashMap<PathBuf, HashMap<std::ffi::OsString, Handle>>,
    /// O(1) lazy LRU queue of `(gen, path)`; stale generations are skipped on pop.
    lru: VecDeque<(u64, PathBuf)>,
    lru_clock: u64,
    queue: VecDeque<(PathBuf, i64)>,
    running: usize,
    cancels: HashMap<PathBuf, Arc<AtomicBool>>,
}

/// A decoded thumbnail, ready to become an image handle on the UI thread.
#[derive(Debug, Clone)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rgba: std::sync::Arc<Vec<u8>>,
}

impl Thumbs {
    /// Drop cached RGBA thumbnail handles (e.g. when hiding the window into daemon mode).
    pub fn clear(&mut self) {
        for cancel in self.cancels.values() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.cancels.clear();
        self.queue.clear();
        self.map.clear();
        self.by_dir.clear();
        self.lru.clear();
    }

    /// Borrow the per-directory ready thumbnail table once per frame (zero `PathBuf` allocs per tile).
    pub fn dir_map(&self, dir: &Path) -> Option<&HashMap<std::ffi::OsString, Handle>> {
        self.by_dir.get(dir)
    }

    fn insert_by_dir(&mut self, path: &Path, handle: Handle) {
        if let (Some(dir), Some(name)) = (path.parent(), path.file_name()) {
            self.by_dir.entry(dir.to_path_buf()).or_default().insert(name.to_os_string(), handle);
        }
    }

    fn remove_by_dir(&mut self, path: &Path) {
        if let (Some(dir), Some(name)) = (path.parent(), path.file_name())
            && let Some(m) = self.by_dir.get_mut(dir)
        {
            m.remove(name);
            if m.is_empty() {
                self.by_dir.remove(dir);
            }
        }
    }

    pub fn get(&self, path: &Path) -> Option<Handle> {
        match self.map.get(path) {
            Some((_, _, Slot::Ready(h))) => Some(h.clone()),
            _ => None,
        }
    }

    /// Queue these (visible) files, newest request first. Returns jobs to start.
    pub fn want(&mut self, items: Vec<(PathBuf, i64)>) -> Vec<Job> {
        // What's on screen now matters more than what was on screen before.
        self.queue.clear();
        for (path, cancel) in &self.cancels {
            if !items.iter().any(|(p, m)| p == path && self.map.get(path).is_some_and(|(old, _, _)| old == m)) {
                cancel.store(true, Ordering::Relaxed);
            }
        }
        let keep = ef_core::hw::thumb_cache_entries().min(KEEP);
        for (p, m) in items {
            // A changed file (new mtime) gets a new thumbnail.
            if let Some((t, g, slot)) = self.map.get_mut(&p)
                && *t == m
            {
                // Touch recency in O(1) only for settled entries (never push Slot::Pending into LRU).
                if matches!(slot, Slot::Pending) {
                    if let Some(c) = self.cancels.get(&p) {
                        c.store(false, Ordering::Relaxed);
                    }
                } else {
                    self.lru_clock = self.lru_clock.wrapping_add(1);
                    *g = self.lru_clock;
                    self.lru.push_back((self.lru_clock, p));
                }
                continue;
            }
            // Like Nautilus: no thumbnails for network or Drive files (each one reads the
            // whole file).
            if thumbnailable(&p) && !crate::remote::is_remote(&p) {
                self.queue.push_back((p, m));
            }
        }
        // Compact stale LRU markers so scrolling in a folder with <= `keep` items never grows `lru` unboundedly.
        if self.lru.len() > keep.saturating_mul(4) {
            let map = &self.map;
            self.lru.retain(|(stamp, path)| map.get(path).is_some_and(|(_, cur, _)| cur == stamp));
        }
        self.start()
    }

    fn start(&mut self) -> Vec<Job> {
        let mut jobs = Vec::new();
        let max_jobs = ef_core::hw::logical_cpus().clamp(2, 6).max(MAX_JOBS);
        while self.running < max_jobs {
            let Some((p, m)) = self.queue.pop_front() else { break };
            self.lru_clock = self.lru_clock.wrapping_add(1);
            self.map.insert(p.clone(), (m, self.lru_clock, Slot::Pending));
            self.running += 1;
            let cancel = Arc::new(AtomicBool::new(false));
            self.cancels.insert(p.clone(), cancel.clone());
            jobs.push((p, m, cancel));
        }
        jobs
    }

    /// A job finished; returns the next jobs to start.
    pub fn done(&mut self, path: PathBuf, mtime: i64, token: &Arc<AtomicBool>, px: Option<Pixels>) -> Vec<Job> {
        self.running = self.running.saturating_sub(1);
        if !self.cancels.get(&path).is_some_and(|c| Arc::ptr_eq(c, token)) {
            return self.start();
        }
        self.cancels.remove(&path);
        if token.load(Ordering::Relaxed) {
            self.remove_by_dir(&path);
            self.map.remove(&path);
            return self.start();
        }
        let slot = match px {
            Some(px) => {
                // Zero-copy transfer out of Arc when uniquely owned (eliminates 64 KiB UI-thread clone).
                let rgba = Arc::try_unwrap(px.rgba).unwrap_or_else(|a| (*a).clone());
                let h = Handle::from_rgba(px.width, px.height, rgba);
                self.insert_by_dir(&path, h.clone());
                Slot::Ready(h)
            }
            None => {
                self.remove_by_dir(&path);
                Slot::Failed
            }
        };
        self.lru_clock = self.lru_clock.wrapping_add(1);
        let stamp = self.lru_clock;
        self.map.insert(path.clone(), (mtime, stamp, slot));
        self.lru.push_back((stamp, path));
        let keep = ef_core::hw::thumb_cache_entries().min(KEEP);
        while self.map.len() > keep {
            let Some((old_gen, old)) = self.lru.pop_front() else { break };
            if self.map.get(&old).is_some_and(|(_, cur_gen, _)| *cur_gen == old_gen) {
                self.remove_by_dir(&old);
                self.map.remove(&old);
            }
        }
        self.start()
    }
}

const DECODE: [&str; 9] = ["jpg", "jpeg", "png", "webp", "gif", "bmp", "jfif", "tif", "tiff"];

fn ext(p: &Path) -> String {
    p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
}

/// MIME types by extension, for picking a system thumbnailer.
fn mime(e: &str) -> Option<&'static str> {
    Some(match e {
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "avi" => "video/vnd.avi",
        "wmv" => "video/x-ms-wmv",
        "mpg" | "mpeg" => "video/mpeg",
        "ts" | "m2ts" => "video/mp2t",
        "3gp" => "video/3gpp",
        "flv" => "video/x-flv",
        "pdf" => "application/pdf",
        "epub" => "application/epub+zip",
        "cbz" => "application/vnd.comicbook+zip",
        "heic" | "heif" => "image/heif",
        "avif" => "image/avif",
        "jxl" => "image/jxl",
        "svg" => "image/svg+xml",
        "tif" | "tiff" => "image/tiff",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "odt" => "application/vnd.oasis.opendocument.text",
        "ods" => "application/vnd.oasis.opendocument.spreadsheet",
        "odp" => "application/vnd.oasis.opendocument.presentation",
        _ => return None,
    })
}

pub fn thumbnailable(p: &Path) -> bool {
    let e = ext(p);
    DECODE.contains(&e.as_str()) || mime(&e).is_some_and(|m| thumbnailer_for(m).is_some())
}

/// `file://` URI as the thumbnail spec hashes it.
fn uri(p: &Path) -> String {
    let mut out = String::from("file://");
    for &b in p.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~/!$&'()*+,;=:@".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| ef_config::home().join(".cache"))
        .join("thumbnails")
}

/// (MIME types, Exec line) of each installed thumbnailer.
fn thumbnailers() -> &'static Vec<(Vec<String>, String)> {
    static T: OnceLock<Vec<(Vec<String>, String)>> = OnceLock::new();
    T.get_or_init(|| {
        let mut out = Vec::new();
        for dir in ["/usr/share/thumbnailers", "/usr/local/share/thumbnailers"] {
            let Ok(rd) = std::fs::read_dir(dir) else { continue };
            for e in rd.flatten() {
                let Ok(text) = std::fs::read_to_string(e.path()) else { continue };
                let mut exec = None;
                let mut mimes = Vec::new();
                let mut try_exec_ok = true;
                for line in text.lines() {
                    if let Some(v) = line.strip_prefix("Exec=") {
                        exec = Some(v.to_string());
                    } else if let Some(v) = line.strip_prefix("MimeType=") {
                        mimes = v.split(';').filter(|s| !s.is_empty()).map(String::from).collect();
                    } else if let Some(v) = line.strip_prefix("TryExec=") {
                        try_exec_ok = which(v);
                    }
                }
                if let (Some(x), true) = (exec, try_exec_ok) {
                    out.push((mimes, x));
                }
            }
        }
        out
    })
}

fn which(prog: &str) -> bool {
    if prog.starts_with('/') {
        return Path::new(prog).exists();
    }
    std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|d| d.join(prog).exists()))
}

fn thumbnailer_for(mime: &str) -> Option<&'static str> {
    thumbnailers().iter().find(|(m, _)| m.iter().any(|x| x == mime)).map(|(_, e)| e.as_str())
}

/// Read a cached PNG if it's for this version of the file.
fn read_cached(file: &Path, mtime: i64) -> Option<Pixels> {
    let f = std::fs::File::open(file).ok()?;
    if f.metadata().ok()?.len() > 8 << 20 {
        return None;
    }
    let mut dec = png::Decoder::new(std::io::BufReader::new(f));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().ok()?;
    if reader.info().width > SIZE || reader.info().height > SIZE {
        return None;
    }
    let fresh = reader
        .info()
        .uncompressed_latin1_text
        .iter()
        .any(|t| t.keyword == "Thumb::MTime" && t.text.trim().parse::<i64>().ok() == Some(mtime));
    if !fresh {
        return None;
    }
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf[..info.buffer_size()].to_vec(),
        png::ColorType::Rgb => buf[..info.buffer_size()].chunks(3).flat_map(|c| [c[0], c[1], c[2], 255]).collect(),
        png::ColorType::GrayscaleAlpha => buf[..info.buffer_size()].chunks(2).flat_map(|c| [c[0], c[0], c[0], c[1]]).collect(),
        png::ColorType::Grayscale => buf[..info.buffer_size()].iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return None,
    };
    Some(Pixels { width: info.width, height: info.height, rgba: std::sync::Arc::new(rgba) })
}

fn write_cached(file: &Path, px: &Pixels, uri: &str, mtime: i64) {
    let Some(dir) = file.parent() else { return };
    let _ = std::fs::create_dir_all(dir);
    let Ok(tmp) = tempfile::NamedTempFile::new_in(dir) else { return };
    let Ok(f) = tmp.reopen() else { return };
    let opaque = px.rgba.chunks_exact(4).all(|p| p[3] == 255);
    let mut enc = png::Encoder::new(BufWriter::new(f), px.width, px.height);
    enc.set_color(if opaque { png::ColorType::Rgb } else { png::ColorType::Rgba });
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Fast);
    let _ = enc.add_text_chunk("Thumb::URI".into(), uri.into());
    let _ = enc.add_text_chunk("Thumb::MTime".into(), mtime.to_string());
    let ok = if opaque {
        let mut rgb = Vec::with_capacity((px.rgba.len() / 4) * 3);
        for p in px.rgba.chunks_exact(4) {
            rgb.extend_from_slice(&p[..3]);
        }
        enc.write_header().and_then(|mut w| w.write_image_data(&rgb)).is_ok()
    } else {
        enc.write_header().and_then(|mut w| w.write_image_data(&px.rgba)).is_ok()
    };
    if ok {
        let _ = tmp.persist(file);
    } else {
        drop(tmp);
    }
}

/// Runtime-dispatched SIMD (AVX2 / SSE4.1 / NEON) aspect-preserving downscale to RGBA8.
fn resize_simd(img: &image::DynamicImage, max_side: u32) -> (u32, u32, Vec<u8>) {
    let (sw, sh) = (img.width(), img.height());
    if sw == 0 || sh == 0 {
        return (0, 0, Vec::new());
    }
    if sw <= max_side && sh <= max_side {
        let rgba = img.to_rgba8();
        return (rgba.width(), rgba.height(), rgba.into_raw());
    }
    let scale = (max_side as f64 / sw.max(sh) as f64).min(1.0);
    let dw = ((sw as f64 * scale).round() as u32).max(1);
    let dh = ((sh as f64 * scale).round() as u32).max(1);
    let rgba = img.to_rgba8();
    if let Ok(src) = fast_image_resize::images::Image::from_vec_u8(
        sw,
        sh,
        rgba.into_raw(),
        fast_image_resize::PixelType::U8x4,
    ) {
        let mut dst = fast_image_resize::images::Image::new(dw, dh, fast_image_resize::PixelType::U8x4);
        thread_local! {
            static RESIZER: std::cell::RefCell<fast_image_resize::Resizer> =
                std::cell::RefCell::new(fast_image_resize::Resizer::new());
        }
        let opts = fast_image_resize::ResizeOptions::new()
            .resize_alg(fast_image_resize::ResizeAlg::Convolution(fast_image_resize::FilterType::Bilinear));
        let ok = RESIZER.with(|r| r.borrow_mut().resize(&src, &mut dst, Some(&opts)).is_ok());
        if ok {
            return (dw, dh, dst.into_vec());
        }
    }
    let t = img.thumbnail(max_side, max_side).to_rgba8();
    (t.width(), t.height(), t.into_raw())
}

/// A small picture file (the phone's own thumbnail) as a grid thumbnail.
pub(crate) fn small_image(file: &Path) -> Option<Pixels> {
    let img = image::open(file).ok()?;
    let (width, height, rgba) = resize_simd(&img, SIZE);
    Some(Pixels { width, height, rgba: std::sync::Arc::new(rgba) })
}

/// The camera's preview embedded in a JPEG, read from its first 128 KB only (a phone
/// photo is several MB over Wi-Fi). None for other files or when it has no preview.
pub(crate) fn head_preview(p: &Path) -> Option<Pixels> {
    use std::io::Read;
    if !matches!(ext(p).as_str(), "jpg" | "jpeg" | "jfif") {
        return None;
    }
    let mut data = Vec::with_capacity(128 << 10);
    std::fs::File::open(p).ok()?.take(128 << 10).read_to_end(&mut data).ok()?;
    let orient = crate::jpeg::exif_orientation(&data);
    let img = image::load_from_memory_with_format(crate::jpeg::exif_thumbnail(&data)?, image::ImageFormat::Jpeg).ok()?;
    let (rw, rh, raw) = resize_simd(&img, SIZE);
    let (width, height, rgba) = crate::jpeg::apply_orientation(rw, rh, raw, orient);
    Some(Pixels { width, height, rgba: std::sync::Arc::new(rgba) })
}

fn decode(p: &Path) -> Option<Pixels> {
    use std::io::Read;
    // Big JPEGs (photos): inspect the first 128 KiB head first for an embedded EXIF
    // thumbnail + orientation before reading the whole file into RAM.
    if matches!(ext(p).as_str(), "jpg" | "jpeg" | "jfif")
        && let Ok(mut file) = std::fs::File::open(p)
        && let Ok(meta) = file.metadata()
        && meta.len() <= 64 << 20
    {
        let mut head = Vec::with_capacity((meta.len() as usize).min(128 << 10));
        if (&mut file).take(128 << 10).read_to_end(&mut head).is_ok() {
            let orient = crate::jpeg::exif_orientation(&head);
            if let (Some(t), Some((w, h))) = (crate::jpeg::exif_thumbnail(&head), crate::jpeg::dimensions(&head))
                && let Ok(img) = image::load_from_memory_with_format(t, image::ImageFormat::Jpeg)
                && img.width().max(img.height()) >= SIZE
                && ((img.width() as f64 / img.height().max(1) as f64) - (w as f64 / h.max(1) as f64)).abs() < 0.02
            {
                let (rw, rh, raw) = resize_simd(&img, SIZE);
                let (width, height, rgba) = crate::jpeg::apply_orientation(rw, rh, raw, orient);
                return Some(Pixels { width, height, rgba: std::sync::Arc::new(rgba) });
            }
            // Read the remainder of the JPEG into `head` without reopening the file.
            if file.read_to_end(&mut head).is_ok() {
                if let Some(small) = crate::jpeg::decode_eighth(&head)
                    && small.width.max(small.height) >= SIZE
                {
                    let (w, h, rgba) = crate::jpeg::shrink(&small, SIZE);
                    let (width, height, rgba) = crate::jpeg::apply_orientation(w, h, rgba, orient);
                    return Some(Pixels { width, height, rgba: std::sync::Arc::new(rgba) });
                }
                if let Ok(img) = image::load_from_memory_with_format(&head, image::ImageFormat::Jpeg) {
                    let (rw, rh, raw) = resize_simd(&img, SIZE);
                    let (width, height, rgba) = crate::jpeg::apply_orientation(rw, rh, raw, orient);
                    return Some(Pixels { width, height, rgba: std::sync::Arc::new(rgba) });
                }
            }
        }
    }
    let mut reader = image::ImageReader::open(p).ok()?.with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(128 << 20);
    reader.limits(limits);
    let img = reader.decode().ok()?;
    let (width, height, rgba) = resize_simd(&img, SIZE);
    Some(Pixels { width, height, rgba: std::sync::Arc::new(rgba) })
}

/// `bwrap`, when bubblewrap is installed.
fn bwrap() -> Option<&'static Path> {
    static BWRAP: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    BWRAP.get_or_init(|| ["/usr/bin/bwrap", "/bin/bwrap"].iter().map(PathBuf::from).find(|p| p.is_file())).as_deref()
}

/// The thumbnailer command, inside a bubblewrap sandbox like GNOME's: a thumbnailer parses
/// whatever file was just downloaded, so it gets no network, no home folder except the one
/// file it reads, a private /tmp with only its output folder writable, and no capabilities.
/// Without bubblewrap it runs as before.
fn sandboxed(args: &[String], input: &Path, work: &Path) -> Option<Command> {
    let (prog, rest) = args.split_first()?;
    let Some(bwrap) = bwrap() else {
        let mut cmd = Command::new(prog);
        cmd.args(rest);
        return Some(cmd);
    };
    let mut cmd = Command::new(bwrap);
    cmd.args(["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp", "--tmpfs", "/run"]);
    cmd.arg("--tmpfs").arg(ef_config::home());
    cmd.arg("--ro-bind").arg(input).arg(input);
    cmd.arg("--bind").arg(work).arg(work);
    cmd.args(["--unshare-all", "--die-with-parent", "--new-session", "--cap-drop", "ALL", "--"]);
    cmd.arg(prog).args(rest);
    Some(cmd)
}

fn run_thumbnailer(p: &Path, uri: &str, cancel: &AtomicBool) -> Option<Pixels> {
    let exec = thumbnailer_for(mime(&ext(p))?)?;
    let work = tempfile::Builder::new().prefix("ef-thumb-").tempdir().ok()?;
    let out = work.path().join("result.png");
    let args: Vec<String> = parse_exec(exec)?.into_iter().map(|a| expand_codes(&a, p, uri, &out)).collect();
    let mut cmd = sandboxed(&args, p, work.path())?;
    let mut child =
        cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success().then(|| decode(&out)).flatten(),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => {}
        }
        if cancel.load(Ordering::Relaxed) || std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Produce a thumbnail for `p` (blocking; run on a worker thread).
/// A very tall or wide picture (a long screenshot, a 50×2000 strip) becomes a sliver a
/// pixel or two across; show its middle at 1:3 at most. Only what EchoFiles draws is
/// cropped: the shared thumbnail cache keeps the whole picture for other apps.
fn crop_extreme(px: Pixels) -> Pixels {
    let (w, h) = (px.width as usize, px.height as usize);
    if h > w * 3 && w > 0 {
        let ch = w * 3;
        let top = (h - ch) / 2;
        let rgba = px.rgba[top * w * 4..(top + ch) * w * 4].to_vec();
        Pixels { width: px.width, height: ch as u32, rgba: std::sync::Arc::new(rgba) }
    } else if w > h * 3 && h > 0 {
        let cw = h * 3;
        let left = (w - cw) / 2;
        let mut rgba = Vec::with_capacity(cw * h * 4);
        for row in 0..h {
            let start = (row * w + left) * 4;
            rgba.extend_from_slice(&px.rgba[start..start + cw * 4]);
        }
        Pixels { width: cw as u32, height: px.height, rgba: std::sync::Arc::new(rgba) }
    } else {
        px
    }
}

pub fn load_cancellable(p: &Path, mtime: i64, cancel: &AtomicBool) -> Option<Pixels> {
    load_uncropped(p, mtime, cancel).map(crop_extreme)
}

fn load_uncropped(p: &Path, mtime: i64, cancel: &AtomicBool) -> Option<Pixels> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let u = uri(p);
    let name = format!("{}.png", crate::codec::md5_hex(u.as_bytes()));
    let base = cache_dir();
    for size in ["normal", "large", "x-large"] {
        if let Some(px) = read_cached(&base.join(size).join(&name), mtime) {
            return Some(px);
        }
    }
    // A failure recorded by another app (or us) for this version: don't retry.
    let fail = base.join("fail/echofiles").join(&name);
    if std::fs::read_to_string(&fail).is_ok_and(|m| m.trim().parse::<i64>().ok() == Some(mtime)) {
        return None;
    }
    // On the phone: its own thumbnail, never the whole file over Wi-Fi.
    let (px, phone) = match crate::phone::phone_thumb(p, cancel) {
        Some(px) => (px, true),
        None => (if DECODE.contains(&ext(p).as_str()) { decode(p) } else { run_thumbnailer(p, &u, cancel) }, false),
    };
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    match &px {
        Some(px) => write_cached(&base.join("normal").join(&name), px, &u, mtime),
        // A phone thumbnail can fail for now (older EchoConnect, phone asleep) and work
        // later: no failure record for those.
        None if phone => {}
        None => {
            let _ = std::fs::create_dir_all(base.join("fail/echofiles"));
            let _ = std::fs::write(&fail, mtime.to_string());
        }
    }
    px
}

fn parse_exec(line: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut escaped = false;
    let mut started = false;
    for c in line.chars() {
        if escaped {
            word.push(c);
            escaped = false;
            started = true;
            continue;
        }
        match c {
            '\\' => {
                escaped = true;
                started = true;
            }
            '\"' => {
                quoted = !quoted;
                started = true;
            }
            c if c.is_whitespace() && !quoted => {
                if started {
                    args.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            c => {
                word.push(c);
                started = true;
            }
        }
    }
    if quoted || escaped {
        return None;
    }
    if started {
        args.push(word);
    }
    Some(args)
}

fn expand_codes(arg: &str, path: &Path, uri: &str, out: &Path) -> String {
    let mut result = String::new();
    let mut chars = arg.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            result.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => result.push_str(&SIZE.to_string()),
            Some('u') => result.push_str(uri),
            Some('i') => result.push_str(&path.to_string_lossy()),
            Some('o') => result.push_str(&out.to_string_lossy()),
            Some('%') => result.push('%'),
            Some(c) => {
                result.push('%');
                result.push(c);
            }
            None => result.push('%'),
        }
    }
    result
}

#[cfg(test)]
mod review_tests {
    use super::*;
    #[test]
    fn quoted_helpers_and_field_codes() {
        assert_eq!(
            parse_exec("\"/opt/My Helper/bin\" --name \"a b\" %i %o").unwrap(),
            vec!["/opt/My Helper/bin", "--name", "a b", "%i", "%o"]
        );
        assert!(parse_exec("\"unterminated").is_none());
        assert_eq!(expand_codes("%i", Path::new("/tmp/literal%o"), "unused", Path::new("output")), "/tmp/literal%o");
        assert_eq!(expand_codes("%%", Path::new(""), "", Path::new("")), "%");
    }

    #[test]
    fn older_thumbnail_cannot_complete_a_newer_request() {
        let mut thumbs = Thumbs::default();
        let path = PathBuf::from("/fixture/photo.jpg");
        let first = thumbs.want(vec![(path.clone(), 1)]).pop().unwrap();
        let second = thumbs.want(vec![(path.clone(), 2)]).pop().unwrap();
        assert!(first.2.load(Ordering::Relaxed));
        let pixels = || Some(Pixels { width: 1, height: 1, rgba: Arc::new(vec![0; 4]) });
        thumbs.done(second.0, second.1, &second.2, pixels());
        thumbs.done(first.0, first.1, &first.2, None);
        assert!(thumbs.get(&path).is_some());
        assert_eq!(thumbs.map[&path].0, 2);
        assert_eq!(thumbs.running, 0);
    }
}
