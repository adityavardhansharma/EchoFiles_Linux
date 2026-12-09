//! Design-system tokens as Iced values: colours from the Omarchy-derived palette, plus the
//! fixed geometry from `design/tokens.json`.

use std::collections::HashMap;

use ef_theme::{Palette, Rgb};
use iced::advanced::svg;
use iced::{Color, Font};

pub fn color(c: Rgb) -> Color {
    Color { r: c.r, g: c.g, b: c.b, a: c.a }
}

/// Omarchy's default font; `omarchy-font-set` changes it system-wide.
pub const FONT: Font = Font::with_name("JetBrainsMono Nerd Font");
pub const FONT_BOLD: Font = Font { weight: iced::font::Weight::Bold, ..FONT };

pub const BODY: f32 = 13.0;
pub const META: f32 = 12.0;
pub const LABEL: f32 = 11.0;

pub const ROW: f32 = 28.0;
pub const HEADER: f32 = 26.0;
pub const TOOLBAR: f32 = 40.0;
pub const STATUSBAR: f32 = 24.0;
pub const SIDEBAR: f32 = 236.0;
pub const ICON_ROW: f32 = 18.0;
pub const GLYPH: f32 = 16.0;

pub const SPACE_1: f32 = 4.0;
pub const SPACE_3: f32 = 8.0;
pub const SPACE_4: f32 = 12.0;
pub const SPACE_5: f32 = 16.0;

/// Column widths of the details view (name takes the rest).
pub const COL_SIZE: f32 = 88.0;
pub const COL_KIND: f32 = 120.0;
pub const COL_DATE: f32 = 132.0;

/// Regular and bold files of `family`, found by file name only (no font parsing): the
/// family without spaces is the file-name prefix, e.g. `JetBrainsMonoNerdFont-Regular.ttf`.
pub fn find_font_files(family: &str) -> Vec<std::path::PathBuf> {
    let prefix = format!("{}-", family.replace(' ', ""));
    let mut dirs = vec![std::path::PathBuf::from("/usr/share/fonts")];
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(std::path::PathBuf::from(home).join(".local/share/fonts"));
    }
    let mut found = Vec::new();
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                dirs.push(path);
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(&prefix) && (name.contains("-Regular.") || name.contains("-Bold.")) {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

/// Targeted fallback font files (emoji, CJK, symbols, sans/mono) via `fc-match`, keeping
/// `cosmic_text::fontdb` lean (~8–12 files instead of 700+ system fonts in RAM).
pub fn find_fallback_fonts(mut seed: Vec<std::path::PathBuf>) -> Vec<std::path::PathBuf> {
    let queries = [
        "sans-serif",
        "monospace",
        "emoji",
        "Noto Color Emoji",
        "Noto Sans CJK SC",
        "Noto Sans Symbols 2",
        "DejaVu Sans",
    ];
    for q in queries {
        if let Ok(out) = std::process::Command::new("fc-match").args(["-f", "%{file}\n", q]).output()
            && out.status.success()
        {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                let pb = std::path::PathBuf::from(p);
                if pb.is_file() && !seed.contains(&pb) {
                    seed.push(pb);
                }
            }
        }
    }
    seed
}

/// Theme-coloured SVG handles, rebuilt when the Omarchy theme changes.
pub struct Icons {
    palette: Palette,
    color: HashMap<&'static str, svg::Handle>,
    glyph: HashMap<&'static str, svg::Handle>,
    /// Folder icons in the colours people can give folders, built lazily on first use
    /// instead of generating 120 SVG variants eagerly on startup.
    tinted: std::sync::Mutex<HashMap<(String, usize), svg::Handle>>,
}

/// The glyph ink on a coloured folder: its back shade at 45% brightness.
fn darken(hex: &str) -> String {
    let v = u32::from_str_radix(hex.trim_start_matches('#'), 16).unwrap_or(0);
    let ch = |shift: u32| (((v >> shift) & 0xFF) as f32 * 0.45) as u32;
    format!("#{:02X}{:02X}{:02X}", ch(16), ch(8), ch(0))
}

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/icons_gen.rs"));
}

impl Icons {
    pub fn new(palette: &Palette) -> Self {
        let color =
            embedded::COLOR.iter().map(|(name, svg)| (*name, svg::Handle::from_memory(palette.recolor_icon(svg).into_bytes()))).collect();
        let glyph = embedded::GLYPHS.iter().map(|(name, svg)| (*name, svg::Handle::from_memory(svg.as_bytes()))).collect();
        Self { palette: palette.clone(), color, glyph, tinted: std::sync::Mutex::new(HashMap::new()) }
    }

    /// A folder's icon: its chosen colour icon (`folder` by default), in its chosen colour.
    pub fn folder(&self, icon: &str, tint: Option<&str>) -> svg::Handle {
        let Some(shade) = tint.and_then(|t| crate::folders::COLORS.iter().position(|c| c.0 == t)) else {
            return self.color(icon);
        };
        if let Ok(g) = self.tinted.lock()
            && let Some(h) = g.get(&(icon.to_string(), shade))
        {
            return h.clone();
        }
        let Some((_, raw)) = embedded::COLOR.iter().find(|(n, _)| *n == icon) else {
            return self.color(icon);
        };
        let (_, _, front, back) = crate::folders::COLORS[shade];
        let svg = raw.replace("#FFC83D", front).replace("#F2AE1C", back).replace("#7A5306", &darken(back));
        let handle = svg::Handle::from_memory(self.palette.recolor_icon(&svg).into_bytes());
        if let Ok(mut g) = self.tinted.lock() {
            g.insert((icon.to_string(), shade), handle.clone());
        }
        handle
    }

    /// Colour icon by name, falling back to the generic file icon.
    pub fn color(&self, name: &str) -> svg::Handle {
        self.color.get(name).or_else(|| self.color.get("file")).cloned().expect("file icon")
    }

    /// Single-ink glyph; tint it with `svg::Svg::color`.
    pub fn glyph(&self, name: &str) -> svg::Handle {
        self.glyph.get(name).or_else(|| self.glyph.get("file")).cloned().expect("file glyph")
    }
}
