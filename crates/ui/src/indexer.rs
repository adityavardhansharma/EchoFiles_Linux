//! The search index inside the app (docs/threading-freshness-and-next-optimizations.md,
//! Part 2): saved index files open instantly, crawls run on a low-priority pool, and a
//! watcher on the folders where new files land re-crawls just those folders within a
//! minute. A periodic safety net re-crawls the configured roots every 30 minutes and
//! mounted drives every 6 hours, so an idle disk can spin down.

use std::mem::MaybeUninit;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime};

use ef_config::{self as config, SearchConfig};
use ef_index::{Index, MappedIndex, Options};
use rustix::fd::OwnedFd;
use rustix::fs::inotify;

// Serialize publication and cleanup with settings changes. A completed crawl may be
// obsolete even before its completion message reaches the UI.
static PUBLICATION: Mutex<()> = Mutex::new(());
static GENERATION: AtomicU64 = AtomicU64::new(0);

pub fn invalidate() -> u64 {
    GENERATION.fetch_add(1, Ordering::AcqRel) + 1
}

/// Background work (crawls, live "everywhere" search) runs here: few threads, low CPU and
/// idle I/O priority, so it never delays the folder you're opening.
pub fn background_pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(ef_core::hw::index_threads())
            .thread_name(|i| format!("ef-bg-{i}"))
            .start_handler(|_| lower_priority())
            .build()
            .expect("background pool")
    })
}

fn lower_priority() {
    // SAFETY: plain syscalls on the calling thread only.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
        // ioprio_set(IOPRIO_WHO_PROCESS, this thread, IOPRIO_CLASS_IDLE)
        libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13);
    }
}

/// One indexed folder as the app sees it.
#[derive(Clone)]
pub struct RootIndex {
    pub root: PathBuf,
    pub map: Option<Arc<MappedIndex>>,
    pub updated: Option<SystemTime>,
    pub error: Option<String>,
}

impl std::fmt::Debug for RootIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RootIndex({}, {} entries)", self.root.display(), self.entries())
    }
}

impl RootIndex {
    pub fn entries(&self) -> usize {
        self.map.as_ref().map_or(0, |m| m.len().saturating_sub(1))
    }

    pub fn bytes(&self) -> u64 {
        self.map.as_ref().map_or(0, |m| m.mapped_bytes() as u64)
    }
}

/// Open whatever index files already exist (fast: map + validate).
pub fn open_existing(cfg: &SearchConfig) -> Vec<RootIndex> {
    cfg.roots()
        .into_iter()
        .map(|root| {
            let file = config::index_file_for(&root);
            let updated = std::fs::metadata(&file).and_then(|m| m.modified()).ok();
            match MappedIndex::open(&file) {
                Ok(m) if m.options() == &Options::from_search(cfg, &root) => {
                    RootIndex { root, map: Some(Arc::new(m)), updated, error: None }
                }
                _ => RootIndex { root, map: None, updated: None, error: None },
            }
        })
        .collect()
}

/// What a crawl covers.
#[derive(Clone, Debug, Default)]
pub struct Scope {
    /// Only these roots (`None`: every root).
    pub roots: Option<Vec<PathBuf>>,
    /// Folders known to have changed. A root holding any of them is updated by re-crawling
    /// just those folders ([`Index::rescan`]) instead of the whole root.
    pub folders: Vec<PathBuf>,
}

impl Scope {
    pub fn all() -> Scope {
        Scope::default()
    }

    /// Exactly these roots, crawled in full.
    pub fn roots(roots: Vec<PathBuf>) -> Scope {
        Scope { roots: Some(roots), folders: Vec::new() }
    }

    /// The roots (of `all`) holding the changed `folders`, updated folder by folder.
    pub fn changed(folders: Vec<PathBuf>, all: &[PathBuf]) -> Scope {
        let mut roots: Vec<PathBuf> = folders.iter().filter_map(|f| root_of(f, all)).cloned().collect();
        roots.sort();
        roots.dedup();
        Scope { roots: Some(roots), folders }
    }

    fn includes(&self, root: &Path) -> bool {
        self.roots.as_ref().is_none_or(|r| r.iter().any(|x| x == root))
    }

    /// Changed folders whose closest root is `root`.
    fn folders_in(&self, root: &Path, all: &[PathBuf]) -> Vec<&PathBuf> {
        self.folders.iter().filter(|f| root_of(f, all).is_some_and(|r| r == root)).collect()
    }

    fn to_json(&self, cfg: &SearchConfig) -> Option<Vec<u8>> {
        let bytes = |v: &[PathBuf]| v.iter().map(|p| p.as_os_str().as_encoded_bytes().to_vec()).collect::<Vec<_>>();
        serde_json::to_vec(
            &serde_json::json!({ "search": cfg, "roots": self.roots.as_deref().map(bytes), "folders": bytes(&self.folders) }),
        )
        .ok()
    }

    fn from_json(input: &[u8]) -> Option<(SearchConfig, Scope)> {
        use std::os::unix::ffi::OsStringExt;
        let v: serde_json::Value = serde_json::from_slice(input).ok()?;
        let cfg = serde_json::from_value(v["search"].clone()).ok()?;
        let paths = |v: &serde_json::Value| -> Option<Vec<PathBuf>> {
            serde_json::from_value::<Vec<Vec<u8>>>(v.clone())
                .ok()
                .map(|l| l.into_iter().map(|b| PathBuf::from(std::ffi::OsString::from_vec(b))).collect())
        };
        let roots = if v["roots"].is_null() { None } else { Some(paths(&v["roots"])?) };
        Some((cfg, Scope { roots, folders: paths(&v["folders"]).unwrap_or_default() }))
    }
}

/// The deepest root `folder` lies in.
fn root_of<'a>(folder: &Path, all: &'a [PathBuf]) -> Option<&'a PathBuf> {
    all.iter().filter(|r| folder.starts_with(r)).max_by_key(|r| r.as_os_str().len())
}

/// Crawl the indexed folders `scope` covers, save, and map the new files. Runs on the
/// background pool. Roots outside the scope come back without a map; the caller keeps
/// the one it has.
///
/// The crawl itself runs in a short-lived child process (`echofiles --index-worker`): its
/// peak memory (about 100 bytes per entry) then goes back to the system when the child
/// exits, instead of staying in this long-running process's allocator. If the child can't
/// run, the crawl happens here.
pub fn build_all(cfg: &SearchConfig, generation: u64, scope: &Scope) -> Vec<RootIndex> {
    let cfg = cfg.clone();
    let child = {
        let _publication = PUBLICATION.lock().unwrap();
        build_in_child(&cfg, scope).map(|ok| ok && GENERATION.load(Ordering::Acquire) == generation)
    };
    let untouched = |root: PathBuf| RootIndex { root, map: None, updated: None, error: None };
    match child {
        Some(true) => cfg
            .roots()
            .into_iter()
            .map(|root| {
                if !scope.includes(&root) {
                    return untouched(root);
                }
                match MappedIndex::open(&config::index_file_for(&root)) {
                    Ok(m) => RootIndex { root, map: Some(Arc::new(m)), updated: Some(SystemTime::now()), error: None },
                    Err(e) => RootIndex {
                        root: root.clone(),
                        map: None,
                        updated: None,
                        error: Some(format!("Couldn't index {}: {e}", config::tilde(&root))),
                    },
                }
            })
            .collect(),
        Some(false) if GENERATION.load(Ordering::Acquire) != generation => cfg
            .roots()
            .into_iter()
            .map(|root| RootIndex { root, map: None, updated: None, error: Some("index settings changed during the crawl".into()) })
            .collect(),
        _ => build_here(&cfg, generation, scope),
    }
}

/// Run the index worker; `None` if it couldn't be started, else whether it succeeded.
fn build_in_child(cfg: &SearchConfig, scope: &Scope) -> Option<bool> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let exe = std::env::current_exe().ok()?;
    let input = scope.to_json(cfg)?;
    let mut child = Command::new(exe).arg("--index-worker").stdin(Stdio::piped()).stdout(Stdio::null()).spawn().ok()?;
    let sent = child.stdin.take().map(|mut s| s.write_all(&input));
    let status = child.wait().ok()?;
    Some(matches!(sent, Some(Ok(()))) && status.success())
}

/// Bring one root's index file up to date: re-crawl only the changed `folders` when the
/// saved index matches the settings, the whole root otherwise.
fn update_root(cfg: &SearchConfig, root: &Path, folders: &[&PathBuf]) -> std::io::Result<()> {
    let file = config::index_file_for(root);
    let opts = Options::from_search(cfg, root);
    if !folders.is_empty()
        && let Ok(mut idx) = Index::load(&file)
        && idx.root() == root
        && idx.options() == &opts
        && folders.iter().all(|f| idx.rescan(f).is_ok())
    {
        return idx.save_if_changed(&file).map(drop);
    }
    Index::build_with(root, &opts).and_then(|idx| idx.save_if_changed(&file)).map(drop)
}

/// The worker's side: read the search settings and scope on stdin, update and save every
/// root in scope (an unchanged index file is left alone), exit non-zero on any failure.
pub fn worker_main() -> std::process::ExitCode {
    use std::io::Read;
    lower_priority();
    let _ = rayon::ThreadPoolBuilder::new()
        .num_threads(ef_core::hw::index_threads())
        .thread_name(|i| format!("ef-idx-{i}"))
        .start_handler(|_| lower_priority())
        .build_global();
    let mut input = Vec::new();
    let Some((cfg, scope)) = std::io::stdin().read_to_end(&mut input).ok().and_then(|_| Scope::from_json(&input)) else {
        eprintln!("index worker: invalid settings on stdin");
        return std::process::ExitCode::FAILURE;
    };
    let mut ok = true;
    let _ = std::fs::create_dir_all(config::index_dir());
    let all = cfg.roots();
    for root in all.iter().filter(|r| scope.includes(r)) {
        if let Err(e) = update_root(&cfg, root, &scope.folders_in(root, &all)) {
            eprintln!("index worker: {}: {e}", root.display());
            ok = false;
        }
    }
    if scope.roots.is_none() {
        remove_stale_files(&cfg);
    }
    if ok { std::process::ExitCode::SUCCESS } else { std::process::ExitCode::FAILURE }
}

/// Index files nothing uses any more: other roots' files untouched for a week (old
/// settings, benchmark corpora) and the pre-`index/` single file.
fn remove_stale_files(cfg: &SearchConfig) {
    let keep: Vec<PathBuf> = cfg.roots().iter().map(|r| config::index_file_for(r)).collect();
    let week = std::time::Duration::from_secs(7 * 86_400);
    if let Ok(dir) = std::fs::read_dir(config::index_dir()) {
        for e in dir.flatten() {
            let p = e.path();
            let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > week);
            if p.extension().is_some_and(|x| x == "efidx") && !keep.contains(&p) && old {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    if let Some(legacy) = config::index_dir().parent().map(|d| d.join("home.efidx")) {
        let _ = std::fs::remove_file(legacy);
    }
}

/// The crawl in this process (fallback when the worker can't run).
fn build_here(cfg: &SearchConfig, generation: u64, scope: &Scope) -> Vec<RootIndex> {
    let cfg = cfg.clone();
    background_pool().install(move || {
        cfg.roots()
            .into_iter()
            .map(|root| {
                if !scope.includes(&root) {
                    return RootIndex { root, map: None, updated: None, error: None };
                }
                let file = config::index_file_for(&root);
                let built = Index::build_with(&root, &Options::from_search(&cfg, &root)).and_then(|idx| {
                    let _publication = PUBLICATION.lock().unwrap();
                    if GENERATION.load(Ordering::Acquire) != generation {
                        return Err(std::io::Error::other("index settings changed during the crawl"));
                    }
                    std::fs::create_dir_all(config::index_dir())?;
                    idx.save_if_changed(&file)?;
                    if GENERATION.load(Ordering::Acquire) != generation {
                        let _ = std::fs::remove_file(&file);
                        return Err(std::io::Error::other("index settings changed during publication"));
                    }
                    MappedIndex::open(&file)
                });
                match built {
                    Ok(m) => RootIndex { root, map: Some(Arc::new(m)), updated: Some(SystemTime::now()), error: None },
                    Err(e) => RootIndex {
                        root: root.clone(),
                        map: None,
                        updated: None,
                        error: Some(format!("Couldn't index {}: {e}", config::tilde(&root))),
                    },
                }
            })
            .collect()
    })
}

/// Delete the index files (search index turned off).
pub fn remove_files(cfg: &SearchConfig, generation: u64) {
    let _publication = PUBLICATION.lock().unwrap();
    if GENERATION.load(Ordering::Acquire) != generation {
        return;
    }
    for root in cfg.roots() {
        let _ = std::fs::remove_file(config::index_file_for(&root));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexState {
    Off,
    Opening,
    Building,
    Ready,
}

// ---------------------------------------------------------------------------------------
// Watcher
// ---------------------------------------------------------------------------------------

/// One file-level inotify event inside a watched folder.
#[derive(Debug, Clone)]
pub enum FileEvent {
    /// Entry was created, moved in, or closed after writing: stat and insert/update.
    Upsert(std::ffi::OsString),
    /// Entry was deleted or moved out: remove from listing.
    Remove(std::ffi::OsString),
}

/// A change in a watched folder.
#[derive(Debug, Clone)]
pub struct Change {
    pub folder: PathBuf,
    /// Something was created, deleted or renamed (the index only stores names).
    pub names_changed: bool,
    /// At least one changed entry isn't a dotfile.
    pub visible: bool,
    /// Specific filenames changed (up to 64). When `overflow` is true, reload the whole folder.
    pub events: Vec<FileEvent>,
    pub overflow: bool,
}

/// inotify on a handful of folders (not recursive): where new files land, plus the folder
/// that's open.
pub struct Watcher {
    fd: Arc<OwnedFd>,
    watches: Arc<Mutex<Vec<(i32, PathBuf)>>>,
    current: Mutex<Vec<i32>>,
}

impl Watcher {
    pub fn new(on_change: impl Fn(Change) + Send + 'static) -> Option<Watcher> {
        let fd = Arc::new(inotify::init(inotify::CreateFlags::CLOEXEC).ok()?);
        let watches: Arc<Mutex<Vec<(i32, PathBuf)>>> = Arc::default();
        let (rfd, rw) = (fd.clone(), watches.clone());
        std::thread::Builder::new()
            .name("ef-watch".into())
            .spawn(move || {
                use std::os::fd::AsRawFd;
                use std::os::unix::ffi::OsStringExt;
                const MAX_BATCH_EVENTS: usize = 64;
                let mut buf = vec![MaybeUninit::<u8>::uninit(); 16 * 1024];
                loop {
                    let mut changed: Vec<Change> = Vec::new();
                    let mut got_any = false;
                    // Drain available events and coalesce rapid bursts over a 40 ms window
                    // so bulk file ops don't flood the UI with hundreds of reloads/sec.
                    let mut burst_start: Option<Instant> = None;
                    loop {
                        if got_any {
                            let elapsed = burst_start.map_or(0, |t| t.elapsed().as_millis() as i32);
                            let wait_ms = (40 - elapsed).max(0);
                            if wait_ms == 0 {
                                break;
                            }
                            let mut pfd = libc::pollfd { fd: rfd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                            // SAFETY: valid single pollfd pointer.
                            let rc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
                            if rc <= 0 {
                                break;
                            }
                        }
                        let mut reader = inotify::Reader::new(&*rfd, &mut buf);
                        loop {
                            match reader.next() {
                                Ok(ev) => {
                                    got_any = true;
                                    burst_start.get_or_insert_with(Instant::now);
                                    let flags = ev.events();
                                    if flags.contains(inotify::ReadFlags::QUEUE_OVERFLOW) {
                                        changed.push(Change {
                                            folder: PathBuf::new(),
                                            names_changed: true,
                                            visible: true,
                                            events: Vec::new(),
                                            overflow: true,
                                        });
                                    }
                                    let wd = ev.wd();
                                    let names = !flags.contains(inotify::ReadFlags::CLOSE_WRITE);
                                    let raw_name = ev.file_name().map(|n| n.to_bytes());
                                    let visible = raw_name.is_some_and(|n| n.first() != Some(&b'.'));
                                    let file_ev = raw_name.map(|n| {
                                        let os = std::ffi::OsString::from_vec(n.to_vec());
                                        if flags.intersects(inotify::ReadFlags::DELETE | inotify::ReadFlags::MOVED_FROM) {
                                            FileEvent::Remove(os)
                                        } else {
                                            FileEvent::Upsert(os)
                                        }
                                    });
                                    if let Some((_, p)) = rw.lock().unwrap().iter().find(|(w, _)| *w == wd) {
                                        match changed.iter_mut().find(|c| &c.folder == p) {
                                            Some(c) => {
                                                c.names_changed |= names;
                                                c.visible |= visible;
                                                if !c.overflow {
                                                    if c.events.len() < MAX_BATCH_EVENTS {
                                                        if let Some(fe) = file_ev {
                                                            c.events.push(fe);
                                                        }
                                                    } else {
                                                        c.overflow = true;
                                                        c.events.clear();
                                                    }
                                                }
                                            }
                                            None => changed.push(Change {
                                                folder: p.clone(),
                                                names_changed: names,
                                                visible,
                                                events: file_ev.into_iter().collect(),
                                                overflow: false,
                                            }),
                                        }
                                    }
                                    if reader.is_buffer_empty() {
                                        break;
                                    }
                                }
                                Err(rustix::io::Errno::INTR) => continue,
                                Err(_) => return,
                            }
                        }
                    }
                    for c in changed {
                        on_change(c);
                    }
                }
            })
            .ok()?;
        Some(Watcher { fd, watches, current: Mutex::new(Vec::new()) })
    }

    fn add(&self, path: &Path) -> Option<i32> {
        let mask = inotify::WatchFlags::CREATE
            | inotify::WatchFlags::DELETE
            | inotify::WatchFlags::MOVED_FROM
            | inotify::WatchFlags::MOVED_TO
            | inotify::WatchFlags::CLOSE_WRITE
            | inotify::WatchFlags::ONLYDIR;
        let wd = inotify::add_watch(&*self.fd, path, mask).ok()?;
        let mut w = self.watches.lock().unwrap();
        if !w.iter().any(|(x, _)| *x == wd) {
            w.push((wd, path.to_path_buf()));
        }
        Some(wd)
    }

    /// The fixed set: where new files usually land.
    pub fn watch_landing_folders(&self) {
        let home = config::home();
        for p in [
            home.clone(),
            home.join("Downloads"),
            home.join("Desktop"),
            home.join("Documents"),
            home.join("Pictures"),
            home.join("Videos"),
            home.join("Music"),
        ] {
            if p.is_dir() {
                self.add(&p);
            }
        }
    }

    /// Watch the Omarchy active theme directory (and its parent, where the `theme` symlink
    /// is swapped) so theme updates arrive immediately via inotify without 1 Hz polling.
    pub fn watch_theme(&self) {
        if let Some(dir) = ef_theme::omarchy_theme_dir() {
            if dir.is_dir() {
                self.add(&dir);
            }
            if let Some(parent) = dir.parent()
                && parent.is_dir()
            {
                self.add(parent);
            }
        }
    }

    /// Follow the folders that are open (every visible pane), dropping the ones no longer
    /// shown unless they're landing folders.
    pub fn watch_open(&self, paths: &[PathBuf]) {
        let mut cur = self.current.lock().unwrap();
        let theme_dir = ef_theme::omarchy_theme_dir();
        let theme_parent = theme_dir.as_deref().and_then(Path::parent).map(Path::to_path_buf);
        let pinned = |wd: i32| {
            let home = config::home();
            self.watches.lock().unwrap().iter().any(|(w, p)| {
                *w == wd
                    && (p == &home
                        || ["Downloads", "Desktop", "Documents", "Pictures", "Videos", "Music"].iter().any(|n| p == &home.join(n))
                        || theme_dir.as_ref().is_some_and(|d| p == d)
                        || theme_parent.as_ref().is_some_and(|d| p == d))
            })
        };
        let wanted: Vec<i32> = paths.iter().filter_map(|p| self.add(p)).collect();
        for old in cur.drain(..) {
            if !wanted.contains(&old) && !pinned(old) {
                let _ = inotify::remove_watch(&*self.fd, old);
                self.watches.lock().unwrap().retain(|(w, _)| *w != old);
            }
        }
        *cur = wanted;
    }
}

/// How long ago, in words ("20 s ago").
pub fn ago(t: Option<SystemTime>) -> String {
    let Some(t) = t else { return "never".into() };
    let secs = SystemTime::now().duration_since(t).map_or(0, |d| d.as_secs());
    match secs {
        0..=4 => "just now".into(),
        5..=59 => format!("{secs} s ago"),
        60..=3599 => format!("{} min ago", secs / 60),
        3600..=86_399 => format!("{} h ago", secs / 3600),
        _ => format!("{} days ago", secs / 86_400),
    }
}

/// Debounce helper: true once `since` is at least `ms` old.
pub fn settled(since: Option<Instant>, ms: u64) -> bool {
    since.is_some_and(|t| t.elapsed().as_millis() as u64 >= ms)
}
