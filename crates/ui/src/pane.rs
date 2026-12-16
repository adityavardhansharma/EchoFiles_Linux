//! One folder view: location, history, listing, selection and search. A tab holds one pane,
//! or two side by side (design system `DualPane`).

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ef_config::Scope;
use ef_core::Listing;
use ef_core::listing;
use ef_core::sort::{self, NameKeys, SortBy, SortSpec};
use ef_core::volume::{self, FsInfo};
use iced::Task;
use iced::futures::channel::mpsc;

use crate::app::{Message, background};
use crate::file_list;
use crate::search::Results;

/// A directory as far as it has been loaded. Shared with the loader thread through `Arc`.
#[derive(Clone)]
pub struct Loaded {
    pub listing: Listing,
    pub keys: Arc<NameKeys>,
    pub metadata_ready: bool,
    /// Dotfiles in the listing, counted once on the loader thread (not per frame).
    pub hidden: usize,
    pub names_ms: f64,
    pub meta_ms: f64,
    pub sort_ms: f64,
}

impl std::fmt::Debug for Loaded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Loaded({} entries, metadata: {})", self.listing.len(), self.metadata_ready)
    }
}

/// Listing and search generations are unique across all panes, so a late result finds its
/// pane (or no pane) by number alone.
static NEXT: AtomicU64 = AtomicU64::new(1);

pub fn next_id() -> u64 {
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

/// Error text per the design system: name the thing, the reason, and the fix.
fn describe(dir: &std::path::Path, e: &std::io::Error) -> String {
    // A network place: name the server, never GVfs' FUSE path, and say how to recover.
    let root = ef_net::gvfs::fuse_root();
    if let Ok(rest) = dir.strip_prefix(&root) {
        let mut parts = rest.components();
        let server = parts.next().and_then(|c| ef_net::gvfs::folder_name(&root.join(c))).unwrap_or_else(|| "the server".into());
        let inside: Vec<String> = parts.map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
        let what = if inside.is_empty() { server.clone() } else { format!("{} on {server}", inside.join("/")) };
        return match e.kind() {
            std::io::ErrorKind::PermissionDenied => format!("Couldn't open {what} — the server doesn't let you read it."),
            std::io::ErrorKind::NotFound if !inside.is_empty() => format!("{what} doesn't exist (any more)."),
            _ => format!("Lost the connection to {server}. Reconnect it from the Network section in the sidebar."),
        };
    }
    let name = ef_config::tilde(dir);
    match e.kind() {
        std::io::ErrorKind::PermissionDenied => format!("Couldn't open {name} — you don't have permission to read it."),
        std::io::ErrorKind::NotFound => format!("{name} no longer exists."),
        _ => format!("Couldn't open {name}: {e}"),
    }
}

/// Keep entries whose name contains `query`, ignoring ASCII case.
fn filter(l: &Listing, order: Vec<u32>, query: &str) -> Vec<u32> {
    if query.is_empty() {
        return order;
    }
    let q = query.as_bytes();
    order
        .into_iter()
        .filter(|&i| {
            let n = l.name_bytes(i as usize);
            n.len() >= q.len() && n.windows(q.len()).any(|w| w.eq_ignore_ascii_case(q))
        })
        .collect()
}

/// How a folder is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    List,
    /// Tiles (design system `FileGrid`).
    Grid,
    /// Miller columns: the folders above on the left, what's inside the cursor's folder on
    /// the right.
    Columns,
}

impl Layout {
    pub fn name(self) -> &'static str {
        match self {
            Layout::List => "list",
            Layout::Grid => "grid",
            Layout::Columns => "columns",
        }
    }

    pub fn parse(s: &str) -> Option<Layout> {
        [Layout::List, Layout::Grid, Layout::Columns].into_iter().find(|l| l.name() == s)
    }
}

pub struct Pane {
    pub id: u64,
    pub location: PathBuf,
    pub back: Vec<PathBuf>,
    pub forward: Vec<PathBuf>,
    pub generation: u64,
    pub order_revision: AtomicU64,
    nav_started: Instant,
    pub first_paint_ms: f64,
    pub loaded: Option<Arc<Loaded>>,
    pub order: Arc<Vec<u32>>,
    pub selected: Vec<u64>,
    /// Entries shown dimmed because they're cut to the clipboard.
    pub cut: Vec<u64>,
    pub cursor: Option<usize>,
    pub anchor: Option<usize>,
    /// Select these names once the next listing arrives ("Show in folder", pasted items).
    pub reveal: Vec<OsString>,
    typeahead: (String, Instant),
    pub sort: SortSpec,
    pub query: String,
    pub pending: bool,
    pub skeleton: bool,
    pub fs: Option<FsInfo>,
    pub scope: Scope,
    pub results: Option<Results>,
    pub result_cursor: Option<usize>,
    pub searching: bool,
    pub search_generation: u64,
    /// Step 2 of search: Google Drive asked live (design §10).
    pub live: Option<crate::cloud_live::LiveStatus>,
    pub search_cancel: Arc<AtomicBool>,
    pub layout: Layout,
    /// Icon size step (`folders::ZOOMS`).
    pub zoom: u8,
    /// The folder filter takes in subfolders too (results come from the search engine).
    pub deep: bool,
    /// The quick-filter bar (Ctrl+F) is open over the list.
    pub filter_bar: bool,
    /// Put the cursor on the first item once the next listing arrives (columns: → enters).
    pub select_first: bool,
    /// 10xer: Space marked items, so moving keeps the selection; `v` extends it from here.
    pub marking: bool,
    pub visual: Option<usize>,
    /// Miller columns around the listing, filled in by the app (`columns.rs`).
    pub miller: crate::columns::Trail,
    /// Showing the Drives overview instead of a folder.
    pub drives: bool,
    /// Showing an SMB server's shares instead of a folder.
    pub shares: Option<crate::network::SharesPage>,
    /// Showing a phone page (hub, photos, messages, notifications).
    pub phone: Option<crate::phone::PhonePage>,
}

impl Pane {
    pub fn new(location: PathBuf, scope: Scope) -> Self {
        Pane {
            id: next_id(),
            fs: None,
            location,
            back: Vec::new(),
            forward: Vec::new(),
            generation: 0,
            order_revision: AtomicU64::new(0),
            nav_started: Instant::now(),
            first_paint_ms: 0.0,
            loaded: None,
            order: Arc::new(Vec::new()),
            selected: Vec::new(),
            cut: Vec::new(),
            cursor: None,
            anchor: None,
            reveal: Vec::new(),
            typeahead: (String::new(), Instant::now()),
            sort: SortSpec::default(),
            query: String::new(),
            pending: true,
            skeleton: false,
            scope,
            results: None,
            result_cursor: None,
            searching: false,
            search_generation: 0,
            live: None,
            search_cancel: Arc::new(AtomicBool::new(false)),
            layout: Layout::List,
            zoom: crate::folders::DEFAULT_ZOOM,
            deep: false,
            filter_bar: false,
            select_first: false,
            marking: false,
            visual: None,
            miller: Default::default(),
            drives: false,
            shares: None,
            phone: None,
        }
    }

    /// Start listing `dir` on the rayon pool: names first, then metadata (build plan §2.2).
    pub fn load(&mut self, dir: PathBuf, show_hidden: bool) -> Task<Message> {
        self.generation = next_id();
        self.nav_started = Instant::now();
        let generation = self.generation;
        let spec = self.sort;
        self.pending = true;
        self.fs = None;
        let (tx, rx) = mpsc::unbounded();
        let timer_tx = tx.clone();
        let done_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let timer_done = done_flag.clone();
        crate::app::io_pool().spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            if !timer_done.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = timer_tx.unbounded_send(Message::ShowSkeleton(generation));
            }
        });

        rayon::spawn(move || {
            struct Guard(Arc<std::sync::atomic::AtomicBool>);
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.0.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
            let _done = Guard(done_flag);
            let fs = volume::fs_info(&dir);
            let windows = fs.as_ref().is_some_and(|f| f.fs_type.starts_with("ntfs"));
            let _ = tx.unbounded_send(Message::PaneFs(generation, fs));
            let send = |m: Message| {
                let _ = tx.unbounded_send(m);
            };
            let t0 = Instant::now();
            if dir == ef_core::trash::home_trash().join("files") {
                let _ = ef_core::trash::ensure_home();
            }
            let fd = match listing::open_dir(&dir) {
                Ok(fd) => fd,
                Err(e) => return send(Message::LoadFailed { generation, error: describe(&dir, &e) }),
            };
            // A slow folder (the phone, over Wi-Fi) paints what's been read so far every
            // quarter second instead of waiting for its last entry.
            let partial = |names: &Listing| {
                let names = names.clone();
                let keys = Arc::new(NameKeys::build(&names));
                let order = Arc::new(sort::order(&names, &keys, spec, show_hidden));
                let hidden = (0..names.len()).filter(|&i| names.is_hidden(i)).count();
                send(Message::Loaded {
                    generation,
                    loaded: Arc::new(Loaded {
                        listing: names,
                        keys,
                        metadata_ready: false,
                        hidden,
                        names_ms: ms(t0),
                        meta_ms: 0.0,
                        sort_ms: 0.0,
                    }),
                    order,
                });
            };
            let mut names = match listing::read_names_with(&dir, &fd, Duration::from_millis(250), partial) {
                Ok(l) => l,
                Err(e) => return send(Message::LoadFailed { generation, error: describe(&dir, &e) }),
            };
            if windows {
                listing::mark_windows_junk(&mut names);
            }
            let names_ms = ms(t0);
            let hidden = (0..names.len()).filter(|&i| names.is_hidden(i)).count();
            let t1 = Instant::now();
            let keys = Arc::new(NameKeys::build(&names));
            let order = Arc::new(sort::order(&names, &keys, spec, show_hidden));
            let sort_ms = ms(t1);
            let mut full = names.clone();
            send(Message::Loaded {
                generation,
                loaded: Arc::new(Loaded {
                    listing: names,
                    keys: keys.clone(),
                    metadata_ready: false,
                    hidden,
                    names_ms,
                    meta_ms: 0.0,
                    sort_ms,
                }),
                order: order.clone(),
            });
            let t2 = Instant::now();
            listing::fill_metadata(&mut full, &fd);
            if windows {
                listing::fill_windows_attributes(&mut full, &fd);
            }
            let hidden = (0..full.len()).filter(|&i| full.is_hidden(i)).count();
            let meta_ms = ms(t2);
            let order = if matches!(spec.by, SortBy::Size | SortBy::Modified) || windows {
                Arc::new(sort::order(&full, &keys, spec, show_hidden))
            } else {
                order
            };
            send(Message::Loaded {
                generation,
                loaded: Arc::new(Loaded { listing: full, keys, metadata_ready: true, hidden, names_ms, meta_ms, sort_ms }),
                order,
            });
        });
        Task::run(rx, |m| m)
    }

    /// A listing arrived for this pane.
    pub fn apply_loaded(&mut self, loaded: Arc<Loaded>, order: Arc<Vec<u32>>) -> bool {
        let first = !loaded.metadata_ready;
        let same_dir = self.loaded.as_ref().is_some_and(|l| l.listing.dir == loaded.listing.dir);
        // Keep the cursor and the selection on the same names across a refresh.
        let keep_cursor = same_dir
            .then(|| {
                let pos = self.cursor?;
                let i = *self.order.get(pos)? as usize;
                Some(self.loaded.as_ref()?.listing.name(i).to_os_string())
            })
            .flatten();
        // The `v` anchor is a display position: keep it on the same name too.
        let keep_visual = same_dir
            .then(|| {
                let i = *self.order.get(self.visual?)? as usize;
                Some(self.loaded.as_ref()?.listing.name(i).to_os_string())
            })
            .flatten();
        if !same_dir {
            self.marking = false;
        }
        let keep_sel: HashSet<OsString> = if same_dir { self.selected_names().into_iter().collect() } else { HashSet::new() };
        if first && self.pending {
            self.pending = false;
            self.skeleton = false;
            self.first_paint_ms = ms(self.nav_started);
        }
        self.selected = vec![0; loaded.listing.len().div_ceil(64)];
        self.loaded = Some(loaded);
        self.order = order;
        let l = &self.loaded.as_ref().unwrap().listing;
        self.visual = keep_visual.and_then(|name| self.order.iter().position(|&i| l.name(i as usize) == name));
        let reveal = std::mem::take(&mut self.reveal);
        if self.select_first && reveal.is_empty() {
            self.select_first = false;
            if !self.order.is_empty() {
                self.select_only(0);
            }
        } else if !reveal.is_empty() {
            self.cursor = None;
            self.anchor = None;
            if !self.select_names(&reveal) {
                // Not listed yet (names phase can miss a brand-new file): try again next time.
                self.reveal = reveal;
            }
        } else {
            let l = &self.loaded.as_ref().unwrap().listing;
            self.cursor = keep_cursor.and_then(|name| self.order.iter().position(|&i| l.name(i as usize) == name));
            if !keep_sel.is_empty() {
                for p in 0..self.order.len() {
                    let i = self.order[p] as usize;
                    if keep_sel.contains(l.name(i)) {
                        file_list::set_bit(&mut self.selected, i, true);
                    }
                }
            }
            if self.cursor.is_none() {
                self.anchor = None;
            }
        }
        first
    }

    /// Show the list in a new order (sort or filter changed), keeping the `v` anchor on the
    /// same entry, or dropping it when the filter hides that entry.
    pub fn set_order(&mut self, order: Arc<Vec<u32>>) {
        let anchor = self.visual.and_then(|v| self.order.get(v).copied());
        self.visual = anchor.and_then(|a| order.iter().position(|&i| i == a));
        self.order = order;
        self.cursor = None;
    }

    /// Surgically apply a small batch of inotify file events directly to an already-loaded
    /// local listing without re-reading or re-sorting the whole directory. Returns `true` if
    /// patched in place, `false` if a full reload is needed.
    pub fn try_patch_fs_events(&mut self, events: &[crate::indexer::FileEvent], show_hidden: bool) -> bool {
        use std::os::unix::ffi::OsStrExt;
        if self.pending || events.is_empty() || events.len() > 32 {
            return false;
        }
        let Some(loaded_arc) = self.loaded.as_mut() else {
            return false;
        };
        // Never run synchronous open_dir / stat_one on FUSE or network mounts on the UI thread.
        if !loaded_arc.metadata_ready
            || !loaded_arc.listing.attrs.is_empty()
            || crate::remote::is_remote(&loaded_arc.listing.dir)
            || loaded_arc.listing.dir.to_str().is_some_and(|s| s.starts_with("/run/user/") && s.contains("/echofiles/"))
        {
            return false;
        }
        // Only patch in place when we hold sole ownership (zero 5 MB listing clone).
        let Some(loaded) = Arc::get_mut(loaded_arc) else {
            return false;
        };
        let Ok(dir_fd) = listing::open_dir(&loaded.listing.dir) else {
            return false;
        };
        let keys = Arc::make_mut(&mut loaded.keys);
        let order = Arc::make_mut(&mut self.order);
        // Track cursor, Shift-anchor, and visual-mode anchor by entry index so inserts/removals
        // above them never drift onto wrong rows.
        let cursor_pos_before = self.cursor;
        let cursor_idx = self.cursor.and_then(|p| order.get(p).copied());
        let anchor_idx = self.anchor.and_then(|p| order.get(p).copied());
        let visual_idx = self.visual.and_then(|p| order.get(p).copied());
        let query = if self.scope == Scope::Folder { self.query.as_str() } else { "" };
        let spec = self.sort;
        let matches_filter = |name: &[u8]| {
            if query.is_empty() {
                return true;
            }
            let q = query.as_bytes();
            name.windows(q.len()).any(|w| w.eq_ignore_ascii_case(q))
        };
        let remove_entry = |listing: &mut Listing, hidden: &mut usize, selected: &mut Vec<u64>, cut: &mut Vec<u64>, order: &mut Vec<u32>, i: usize| {
            if listing.is_hidden(i) {
                *hidden = hidden.saturating_sub(1);
            }
            listing.mark_deleted(i);
            file_list::set_bit(selected, i, false);
            file_list::set_bit(cut, i, false);
            if let Some(pos) = order.iter().position(|&idx| idx as usize == i) {
                order.remove(pos);
            }
        };
        for ev in events {
            match ev {
                crate::indexer::FileEvent::Remove(name) => {
                    let nb = name.as_bytes();
                    if let Some(i) = loaded.listing.find_name(nb) {
                        remove_entry(&mut loaded.listing, &mut loaded.hidden, &mut self.selected, &mut self.cut, order, i);
                    }
                }
                crate::indexer::FileEvent::Upsert(name) => {
                    let nb = name.as_bytes();
                    let Some((kind, size, mtime, mode, extra)) = listing::stat_one(&dir_fd, nb) else {
                        // Vanished before stat: treat identically to Remove so hidden/selection/order stay clean.
                        if let Some(i) = loaded.listing.find_name(nb) {
                            remove_entry(&mut loaded.listing, &mut loaded.hidden, &mut self.selected, &mut self.cut, order, i);
                        }
                        continue;
                    };
                    let (i, is_new) = loaded.listing.upsert_stat(nb, kind, size, mtime, mode, extra);
                    if is_new {
                        keys.push_one(nb);
                        if loaded.listing.is_hidden(i) {
                            loaded.hidden += 1;
                        }
                        let need_words = loaded.listing.len().div_ceil(64);
                        if self.selected.len() < need_words {
                            self.selected.resize(need_words, 0);
                        }
                        if self.cut.len() < need_words {
                            self.cut.resize(need_words, 0);
                        }
                    } else if let Some(pos) = order.iter().position(|&idx| idx as usize == i) {
                        order.remove(pos);
                    }
                    let visible = (show_hidden || !loaded.listing.is_hidden(i)) && matches_filter(nb);
                    if visible {
                        let at = order
                            .binary_search_by(|&existing| sort::compare_entries(&loaded.listing, keys, spec, existing as usize, i))
                            .unwrap_or_else(|p| p);
                        order.insert(at, i as u32);
                    }
                }
            }
        }
        // Reconcile cursor / anchor / visual positions after all order shifts.
        self.cursor = match cursor_idx {
            Some(idx) => order
                .iter()
                .position(|&x| x == idx)
                .or_else(|| (!order.is_empty()).then(|| cursor_pos_before.unwrap_or(0).min(order.len() - 1))),
            None => None,
        };
        self.anchor = anchor_idx.and_then(|idx| order.iter().position(|&x| x == idx));
        self.visual = visual_idx.and_then(|idx| order.iter().position(|&x| x == idx));
        if self.cursor.is_none() {
            self.anchor = None;
        }
        let reveal = std::mem::take(&mut self.reveal);
        if !reveal.is_empty() && !self.select_names(&reveal) {
            self.reveal = reveal;
        }
        true
    }

    /// Select the entries with these names; the cursor goes to the first. False if none found.
    pub fn select_names(&mut self, names: &[OsString]) -> bool {
        let Some(l) = self.loaded.clone() else { return false };
        let want: HashSet<&std::ffi::OsStr> = names.iter().map(OsString::as_os_str).collect();
        let mut matched: Vec<(usize, usize)> = Vec::new();
        for p in 0..self.order.len() {
            let i = self.order[p] as usize;
            if want.contains(l.listing.name(i)) {
                matched.push((p, i));
            }
        }
        let Some(&(first, _)) = matched.first() else {
            return false;
        };
        self.clear_selection();
        for (_, i) in matched {
            file_list::set_bit(&mut self.selected, i, true);
        }
        self.cursor = Some(first);
        self.anchor = Some(first);
        true
    }

    pub fn reorder(&self, show_hidden: bool) -> Task<Message> {
        let revision = next_id();
        self.order_revision.store(revision, Ordering::Relaxed);
        let Some(loaded) = self.loaded.clone() else { return Task::none() };
        let generation = self.generation;
        let spec = self.sort;
        let query = if self.scope == Scope::Folder { self.query.clone() } else { String::new() };
        background(
            move || {
                let order = sort::order(&loaded.listing, &loaded.keys, spec, show_hidden);
                filter(&loaded.listing, order, &query)
            },
            move |order| Message::Reordered { generation, revision, order: Arc::new(order) },
        )
    }

    pub fn entry_at(&self, pos: usize) -> Option<usize> {
        self.order.get(pos).map(|&i| i as usize)
    }

    pub fn set_bit(&mut self, i: usize, on: bool) {
        file_list::set_bit(&mut self.selected, i, on);
    }

    pub fn clear_selection(&mut self) {
        self.selected.iter_mut().for_each(|w| *w = 0);
    }

    pub fn select_only(&mut self, pos: usize) {
        self.marking = false;
        self.visual = None;
        self.clear_selection();
        if let Some(i) = self.entry_at(pos) {
            self.set_bit(i, true);
        }
        self.cursor = Some(pos);
        self.anchor = Some(pos);
    }

    /// Drop selected entries that the current order (the search filter) doesn't show.
    pub fn retain_visible_selection(&mut self) {
        if self.selected.iter().all(|&w| w == 0) {
            return;
        }
        let mut visible = vec![0u64; self.selected.len()];
        for &i in self.order.iter() {
            let i = i as usize;
            if file_list::is_selected(&self.selected, i) {
                file_list::set_bit(&mut visible, i, true);
            }
        }
        self.selected = visible;
    }

    pub fn select_all(&mut self) {
        for p in 0..self.order.len() {
            let i = self.order[p] as usize;
            self.set_bit(i, true);
        }
    }

    /// Selected entry IDs when display order is irrelevant (status calculations).
    pub fn selected_bits(&self) -> impl Iterator<Item = usize> + '_ {
        self.selected.iter().enumerate().flat_map(|(word, &bits)| {
            let mut bits = bits;
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                Some(word * 64 + bit)
            })
        })
    }

    /// Selected entries in display order.
    pub fn selected_entries(&self) -> Vec<usize> {
        self.order.iter().map(|&i| i as usize).filter(|&i| file_list::is_selected(&self.selected, i)).collect()
    }

    pub fn selected_names(&self) -> Vec<OsString> {
        let Some(l) = self.loaded.as_ref() else { return Vec::new() };
        self.selected_entries().into_iter().map(|i| l.listing.name(i).to_os_string()).collect()
    }

    /// What an action applies to: the selection, else the entry under the cursor.
    pub fn targets(&self) -> Vec<PathBuf> {
        if self.special() {
            return Vec::new();
        }
        if self.everywhere() {
            return self
                .results
                .as_ref()
                .and_then(|r| self.result_cursor.and_then(|c| r.hits.get(c)))
                .filter(|h| h.path.is_absolute())
                .map(|h| vec![h.path.clone()])
                .unwrap_or_default();
        }
        let Some(l) = self.loaded.as_ref() else { return Vec::new() };
        let sel = self.selected_entries();
        if !sel.is_empty() {
            return sel.into_iter().map(|i| l.listing.path(i)).collect();
        }
        self.cursor.and_then(|c| self.entry_at(c)).map(|i| vec![l.listing.path(i)]).unwrap_or_default()
    }

    /// (files, folders, bytes of the files) selected.
    pub fn selection_stats(&self) -> (usize, usize, u64) {
        let Some(l) = self.loaded.as_ref().map(|l| &l.listing) else { return (0, 0, 0) };
        let (mut files, mut dirs, mut bytes) = (0, 0, 0);
        for (wi, &w) in self.selected.iter().enumerate() {
            let mut bits = w;
            while bits != 0 {
                let i = wi * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if l.is_dir(i) {
                    dirs += 1;
                } else {
                    files += 1;
                    bytes += l.size[i];
                }
            }
        }
        (files, dirs, bytes)
    }

    pub fn jump_to_prefix(&mut self, c: &str) {
        let now = Instant::now();
        if now.duration_since(self.typeahead.1) > Duration::from_millis(900) {
            self.typeahead.0.clear();
        }
        self.typeahead.0.push_str(&c.to_lowercase());
        self.typeahead.1 = now;
        let Some(l) = self.loaded.as_ref().map(|l| &l.listing) else { return };
        let prefix = self.typeahead.0.as_bytes();
        if let Some(pos) = self.order.iter().position(|&i| {
            let n = l.name_bytes(i as usize);
            n.len() >= prefix.len() && n[..prefix.len()].eq_ignore_ascii_case(prefix)
        }) {
            self.select_only(pos);
        }
    }

    pub fn grid(&self) -> bool {
        self.layout == Layout::Grid
    }

    /// Search results replace the listing: an Everywhere search, or the folder filter
    /// reaching into subfolders.
    pub fn everywhere(&self) -> bool {
        (self.scope == Scope::Everywhere || self.deep) && !self.query.trim().is_empty()
    }

    pub fn clear_search(&mut self) {
        self.search_generation = next_id();
        self.filter_bar = false;
        self.deep = false;
        self.live = None;
        self.query.clear();
        self.results = None;
        self.result_cursor = None;
        self.searching = false;
        self.search_cancel.store(true, Ordering::Relaxed);
    }

    /// A page that isn't a folder (Drives, an SMB server's shares).
    pub fn special(&self) -> bool {
        self.drives || self.shares.is_some() || self.phone.is_some()
    }

    /// Short label for tabs and the window title.
    pub fn title(&self) -> String {
        if self.drives {
            return "Drives".into();
        }
        if let Some(page) = &self.shares {
            return page.address.host.clone();
        }
        if let Some(page) = self.phone {
            return page.title().into();
        }
        if let Some(n) = ef_net::gvfs::folder_name(&self.location) {
            return n;
        }
        if self.location == ef_config::home() {
            return "Home".into();
        }
        if let Some(t) = ef_core::trash::label(&self.location) {
            return t;
        }
        self.location.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "Computer".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ef_core::ops::{self, Kind, Progress, Resolution};
    use std::collections::HashMap;
    use std::fs;

    #[test]
    fn multiple_selected_files_copy_move_and_delete_together() {
        let root = std::env::temp_dir().join(format!("echofiles-bulk-{}-{}", std::process::id(), next_id()));
        let source = root.join("source");
        let copied = root.join("copied");
        let moved = root.join("moved");
        for dir in [&source, &copied, &moved] {
            fs::create_dir_all(dir).unwrap();
        }
        for name in ["first.txt", "second.txt", "untouched.txt"] {
            fs::write(source.join(name), name).unwrap();
        }
        let listing = listing::list(&source).unwrap();
        let keys = Arc::new(NameKeys::build(&listing));
        let mut pane = Pane::new(source.clone(), Scope::default());
        pane.order = Arc::new(sort::order(&listing, &keys, SortSpec::default(), true));
        pane.selected = vec![0; listing.len().div_ceil(64)];
        for i in 0..listing.len() {
            if listing.name(i) != "untouched.txt" {
                pane.set_bit(i, true);
            }
        }
        pane.loaded = Some(Arc::new(Loaded { listing, keys, metadata_ready: true, hidden: 0, names_ms: 0.0, meta_ms: 0.0, sort_ms: 0.0 }));
        // A marquee has no keyboard cursor. Menu and shortcut actions use these targets.
        assert!(pane.cursor.is_none());
        let selected = pane.targets();
        assert_eq!(selected, vec![source.join("first.txt"), source.join("second.txt")]);
        let progress = Progress::default();
        let plan = ops::plan(Kind::Copy, &selected, &copied, &progress).unwrap();
        let outcome = ops::execute(&plan, &HashMap::new(), Resolution::Skip, false, &progress);
        assert!(outcome.errors.is_empty());
        assert_eq!(outcome.done.len(), 2);
        for name in ["first.txt", "second.txt"] {
            assert_eq!(fs::read(copied.join(name)).unwrap(), name.as_bytes());
            assert!(source.join(name).exists());
        }
        assert!(!copied.join("untouched.txt").exists());
        let progress = Progress::default();
        let plan = ops::plan(Kind::Move, &selected, &moved, &progress).unwrap();
        let outcome = ops::execute(&plan, &HashMap::new(), Resolution::Skip, false, &progress);
        assert!(outcome.errors.is_empty());
        assert_eq!(outcome.done.len(), 2);
        assert!(selected.iter().all(|p| !p.exists()));
        let destinations: Vec<_> = outcome.done.into_iter().map(|(_, to)| to).collect();
        assert!(ops::delete(&destinations, &Progress::default()).is_empty());
        assert!(destinations.iter().all(|p| !p.exists()));
        assert!(source.join("untouched.txt").exists());
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;
    #[test]
    fn visible_targets_and_cleared_search_generation() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("important"), b"keep").unwrap();
        let fd = listing::open_dir(dir.path()).unwrap();
        let listing = listing::read_names(dir.path(), &fd).unwrap();
        let keys = Arc::new(NameKeys::build(&listing));
        let mut p = Pane::new(dir.path().into(), Scope::Folder);
        p.apply_loaded(
            Arc::new(Loaded { listing, keys, metadata_ready: true, hidden: 0, names_ms: 0., meta_ms: 0., sort_ms: 0. }),
            Arc::new(vec![0]),
        );
        p.select_only(0);
        assert_eq!(p.targets().len(), 1);
        p.phone = Some(crate::phone::PhonePage::Hub);
        assert!(p.targets().is_empty());
        p.phone = None;
        p.drives = true;
        assert!(p.targets().is_empty());
        p.drives = false;
        p.scope = Scope::Everywhere;
        p.query = "other".into();
        p.results = Some(Results { query: "other".into(), hits: Vec::new(), total: 0, from_index: true, index_updated: None, note: None });
        assert!(p.targets().is_empty());
        p.search_generation = next_id();
        let old = p.search_generation;
        p.clear_search();
        assert_ne!(old, p.search_generation);
    }
}
