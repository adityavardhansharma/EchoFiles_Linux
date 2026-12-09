use crate::core::svg;
use crate::core::{Color, Size};
use crate::image::atlas::{self, Atlas};

use resvg::tiny_skia;
use resvg::usvg;
use rustc_hash::FxHashMap;
use std::fs;
use std::panic;
use std::sync::Arc;

/// Entry in cache corresponding to an svg handle
pub enum Svg {
    /// Parsed svg
    Loaded(usvg::Tree),
    /// Svg not found or failed to parse
    NotFound,
}

impl Svg {
    /// Viewport width and height
    pub fn viewport_dimensions(&self) -> Size<u32> {
        match self {
            Svg::Loaded(tree) => {
                let size = tree.size();

                Size::new(size.width() as u32, size.height() as u32)
            }
            Svg::NotFound => Size::new(1, 1),
        }
    }
}

/// Caches svg vector and raster data
#[derive(Debug, Default)]
pub struct Cache {
    svgs: FxHashMap<u64, Svg>,
    rasterized: FxHashMap<(u64, u32, u32, ColorFilter), atlas::Entry>,
    svg_last_used: FxHashMap<u64, u64>,
    rasterized_last_used: FxHashMap<(u64, u32, u32, ColorFilter), u64>,
    tick: u64,
    should_trim: bool,
    fontdb: Option<Arc<usvg::fontdb::Database>>,
}

const MAX_SVGS: usize = 192;
const MAX_RASTERIZED: usize = 256;

type ColorFilter = Option<[u8; 4]>;

impl Cache {
    /// Load svg
    pub fn load(&mut self, handle: &svg::Handle) -> &Svg {
        if self.svgs.contains_key(&handle.id()) {
            return self.svgs.get(&handle.id()).unwrap();
        }

        // EchoFiles patch: our SVGs contain no `<text>` elements; avoid loading all system
        // fonts (~450 ms + duplicate font database in RAM) on Frame 1.
        if self.fontdb.is_none() {
            self.fontdb = Some(Arc::new(usvg::fontdb::Database::new()));
        }

        let options = usvg::Options {
            fontdb: self
                .fontdb
                .as_ref()
                .expect("fontdb must be initialized")
                .clone(),
            ..usvg::Options::default()
        };

        let svg = match handle.data() {
            svg::Data::Path(path) => fs::read_to_string(path)
                .ok()
                .and_then(|contents| {
                    usvg::Tree::from_str(&contents, &options).ok()
                })
                .map(Svg::Loaded)
                .unwrap_or(Svg::NotFound),
            svg::Data::Bytes(bytes) => {
                match usvg::Tree::from_data(bytes, &options) {
                    Ok(tree) => Svg::Loaded(tree),
                    Err(_) => Svg::NotFound,
                }
            }
        };

        self.tick = self.tick.wrapping_add(1);
        let _ = self.svg_last_used.insert(handle.id(), self.tick);
        let _ = self.svgs.insert(handle.id(), svg);
        self.should_trim = self.svgs.len() > MAX_SVGS || self.rasterized.len() > MAX_RASTERIZED;
        self.svgs.get(&handle.id()).unwrap()
    }

    /// Load svg and upload raster data
    pub fn upload(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        belt: &mut wgpu::util::StagingBelt,
        handle: &svg::Handle,
        color: Option<Color>,
        size: Size,
        scale: f32,
        atlas: &mut Atlas,
    ) -> Option<&atlas::Entry> {
        let id = handle.id();

        let (width, height) = (
            (scale * size.width).ceil() as u32,
            (scale * size.height).ceil() as u32,
        );

        let color = color.map(Color::into_rgba8);
        let key = (id, width, height, color);

        // TODO: Optimize!
        // We currently rerasterize the SVG when its size changes. This is slow
        // as heck. A GPU rasterizer like `pathfinder` may perform better.
        // It would be cool to be able to smooth resize the `svg` example.
        if self.rasterized.contains_key(&key) {
            self.tick = self.tick.wrapping_add(1);
            let now = self.tick;
            let _ = self.svg_last_used.insert(id, now);
            let _ = self.rasterized_last_used.insert(key, now);

            return self.rasterized.get(&key);
        }

        match self.load(handle) {
            Svg::Loaded(tree) => {
                if width == 0 || height == 0 {
                    return None;
                }

                // TODO: Optimize!
                // We currently rerasterize the SVG when its size changes. This is slow
                // as heck. A GPU rasterizer like `pathfinder` may perform better.
                // It would be cool to be able to smooth resize the `svg` example.
                let mut img = tiny_skia::Pixmap::new(width, height)?;

                let tree_size = tree.size().to_int_size();

                let target_size = if width > height {
                    tree_size.scale_to_width(width)
                } else {
                    tree_size.scale_to_height(height)
                };

                let transform = if let Some(target_size) = target_size {
                    let tree_size = tree_size.to_size();
                    let target_size = target_size.to_size();

                    tiny_skia::Transform::from_scale(
                        target_size.width() / tree_size.width(),
                        target_size.height() / tree_size.height(),
                    )
                } else {
                    tiny_skia::Transform::default()
                };

                // SVG rendering can panic on malformed or complex vectors.
                // We catch panics to prevent crashes and continue gracefully.
                let render =
                    panic::catch_unwind(panic::AssertUnwindSafe(|| {
                        resvg::render(tree, transform, &mut img.as_mut());
                    }));

                if let Err(error) = render {
                    log::warn!(
                        "SVG rendering for {handle:?} panicked: {error:?}"
                    );
                }

                let mut rgba = img.take();

                if let Some(color) = color {
                    rgba.chunks_exact_mut(4).for_each(|rgba| {
                        if rgba[3] > 0 {
                            rgba[0] = color[0];
                            rgba[1] = color[1];
                            rgba[2] = color[2];
                        }
                    });
                }

                let allocation = atlas
                    .upload(device, encoder, belt, width, height, &rgba)?;

                log::debug!("allocating {id} {width}x{height}");

                self.tick = self.tick.wrapping_add(1);
                let now = self.tick;
                let _ = self.svg_last_used.insert(id, now);
                let _ = self.rasterized_last_used.insert(key, now);
                let _ = self.rasterized.insert(key, allocation);
                self.should_trim = self.rasterized.len() > MAX_RASTERIZED || self.svgs.len() > MAX_SVGS;

                self.rasterized.get(&key)
            }
            Svg::NotFound => None,
        }
    }

    /// Evict least-recently-used SVGs and rasterized entries when over budget.
    pub fn trim(&mut self, atlas: &mut Atlas) {
        if !self.should_trim {
            return;
        }

        if self.rasterized.len() > MAX_RASTERIZED {
            let mut entries: Vec<_> = self
                .rasterized
                .keys()
                .map(|k| (*k, self.rasterized_last_used.get(k).copied().unwrap_or(0)))
                .collect();
            entries.sort_unstable_by_key(|&(_, t)| t);
            let evict = entries.len().saturating_sub(MAX_RASTERIZED);
            for (k, _) in entries.into_iter().take(evict) {
                if let Some(entry) = self.rasterized.remove(&k) {
                    atlas.remove(&entry);
                }
                let _ = self.rasterized_last_used.remove(&k);
            }
        }

        if self.svgs.len() > MAX_SVGS {
            let mut entries: Vec<_> = self
                .svgs
                .keys()
                .map(|k| (*k, self.svg_last_used.get(k).copied().unwrap_or(0)))
                .collect();
            entries.sort_unstable_by_key(|&(_, t)| t);
            let evict = entries.len().saturating_sub(MAX_SVGS);
            for (k, _) in entries.into_iter().take(evict) {
                let _ = self.svgs.remove(&k);
                let _ = self.svg_last_used.remove(&k);
            }
        }

        self.should_trim = false;
    }
}

impl std::fmt::Debug for Svg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Svg::Loaded(_) => write!(f, "Svg::Loaded"),
            Svg::NotFound => write!(f, "Svg::NotFound"),
        }
    }
}
