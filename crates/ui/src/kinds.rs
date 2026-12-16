//! File-type presentation: colour icon and human label by extension (extension only — no
//! content sniffing on the listing path, build plan §2.2).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use ef_cloud::drive::GoogleKind;
use ef_core::Kind;

/// Google Docs in Drive folders, by folder then name as the mount shows it (rclone names
/// them `Name.link.html`; only the Drive API knows Doc from Sheet). Filled after a Drive
/// folder is listed.
static GOOGLE: RwLock<Option<HashMap<PathBuf, HashMap<String, GoogleKind>>>> = RwLock::new(None);
static GOOGLE_REV: AtomicU64 = AtomicU64::new(1);

pub fn google_rev() -> u64 {
    GOOGLE_REV.load(Ordering::Relaxed)
}

pub fn set_google(dir: PathBuf, kinds: HashMap<String, GoogleKind>) {
    let mut g = GOOGLE.write().unwrap_or_else(|e| e.into_inner());
    let map = g.get_or_insert_with(HashMap::new);
    // A handful of folders is plenty; forget the rest.
    if map.len() > 256 {
        map.clear();
    }
    map.insert(dir, kinds);
    GOOGLE_REV.fetch_add(1, Ordering::Relaxed);
}

/// A Google Doc in a Drive folder: its kind (from the Drive API when known, "Google file"
/// otherwise). Only names ending `.link.html` inside a Drive mount can be one.
pub fn google(dir: &Path, name: &[u8]) -> Option<GoogleKind> {
    if !name.ends_with(ef_cloud::drive::LINK_SUFFIX.as_bytes()) || !ef_config::is_cloud_path(dir) {
        return None;
    }
    let g = GOOGLE.read().unwrap_or_else(|e| e.into_inner());
    let known = g.as_ref().and_then(|m| m.get(dir)).and_then(|k| k.get(String::from_utf8_lossy(name).as_ref())).copied();
    Some(known.unwrap_or(GoogleKind::Other))
}

/// (extension, colour icon, label)
const TYPES: &[(&str, &str, &str)] = &[
    ("jpg", "file-image", "JPEG image"),
    ("jpeg", "file-image", "JPEG image"),
    ("png", "file-image", "PNG image"),
    ("webp", "file-image", "WebP image"),
    ("heic", "file-image", "HEIC image"),
    ("gif", "file-image", "GIF image"),
    ("avif", "file-image", "AVIF image"),
    ("svg", "file-vector", "SVG image"),
    ("mp4", "file-video", "MP4 video"),
    ("mkv", "file-video", "Matroska video"),
    ("mov", "file-video", "QuickTime video"),
    ("webm", "file-video", "WebM video"),
    ("mp3", "file-audio", "MP3 audio"),
    ("flac", "file-audio", "FLAC audio"),
    ("ogg", "file-audio", "Ogg audio"),
    ("wav", "file-audio", "WAV audio"),
    ("m4a", "file-audio", "AAC audio"),
    ("pdf", "file-pdf", "PDF"),
    ("doc", "file-doc", "Word document"),
    ("docx", "file-doc", "Word document"),
    ("odt", "file-doc", "Text document"),
    ("md", "file-text", "Markdown"),
    ("txt", "file-lines", "Text"),
    ("xls", "file-sheet", "Spreadsheet"),
    ("xlsx", "file-sheet", "Spreadsheet"),
    ("csv", "file-sheet", "CSV"),
    ("ods", "file-sheet", "Spreadsheet"),
    ("ppt", "file-slides", "Presentation"),
    ("pptx", "file-slides", "Presentation"),
    ("odp", "file-slides", "Presentation"),
    ("rs", "file-code", "Rust source"),
    ("js", "file-code", "JavaScript"),
    ("ts", "file-code", "TypeScript"),
    ("py", "file-code", "Python"),
    ("c", "file-code", "C source"),
    ("h", "file-code", "C header"),
    ("html", "file-code", "HTML"),
    ("json", "file-code", "JSON"),
    ("toml", "file-config", "TOML"),
    ("ini", "file-config", "Settings"),
    ("conf", "file-config", "Config"),
    ("yaml", "file-config", "YAML"),
    ("yml", "file-config", "YAML"),
    ("sh", "file-script", "Shell script"),
    ("ps1", "file-script", "PowerShell script"),
    ("bat", "file-script", "Batch file"),
    ("exe", "file-script", "Windows program"),
    ("zip", "file-archive", "ZIP archive"),
    ("7z", "file-archive", "7-Zip archive"),
    ("tar", "file-archive-alt", "Tar archive"),
    ("gz", "file-archive-alt", "Gzip archive"),
    ("zst", "file-archive-alt", "Zstd archive"),
    ("xz", "file-archive-alt", "XZ archive"),
    ("rar", "file-package", "RAR archive"),
    ("ttf", "file-font", "Font"),
    ("otf", "file-font", "Font"),
    ("woff2", "file-font", "Font"),
    ("lnk", "file", "Shortcut"),
    ("iso", "drive", "Disc image"),
];

pub fn extension(name: &[u8]) -> &[u8] {
    match name.iter().rposition(|&c| c == b'.') {
        Some(p) if p > 0 => &name[p + 1..],
        _ => b"",
    }
}

fn lookup(name: &[u8]) -> Option<&'static (&'static str, &'static str, &'static str)> {
    use std::collections::HashMap;
    use std::sync::OnceLock;
    static MAP: OnceLock<HashMap<[u8; 5], usize>> = OnceLock::new();
    let ext = extension(name);
    if ext.is_empty() || ext.len() > 5 {
        return None;
    }
    let map = MAP.get_or_init(|| {
        let mut m = HashMap::with_capacity(TYPES.len() * 2);
        for (idx, &(e, _, _)) in TYPES.iter().enumerate() {
            let mut key = [0u8; 5];
            let b = e.as_bytes();
            for (k, &c) in key.iter_mut().zip(b.iter()) {
                *k = c.to_ascii_lowercase();
            }
            m.insert(key, idx);
        }
        m
    });
    let mut key = [0u8; 5];
    for (k, &c) in key.iter_mut().zip(ext.iter()) {
        *k = c.to_ascii_lowercase();
    }
    map.get(&key).map(|&i| &TYPES[i])
}

pub fn icon(name: &[u8], kind: Kind) -> &'static str {
    match kind {
        Kind::Dir => "folder",
        Kind::Symlink => "file",
        _ => lookup(name).map_or("file", |t| t.1),
    }
}

pub fn label(name: &[u8], kind: Kind, out: &mut String) {
    match kind {
        Kind::Dir => out.push_str("Folder"),
        Kind::Symlink => out.push_str("Link"),
        Kind::Other => out.push_str("Special file"),
        _ => match lookup(name) {
            Some(t) => out.push_str(t.2),
            None => {
                let ext = extension(name);
                if ext.is_empty() || ext.len() > 8 {
                    out.push_str("File");
                } else {
                    out.push_str(&String::from_utf8_lossy(ext).to_uppercase());
                    out.push_str(" file");
                }
            }
        },
    }
}
