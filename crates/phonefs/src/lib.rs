//! The phone's files as a folder on this computer: binary `EchoFS` over `quinn` QUIC.
//!
//! Replaces legacy `russh` + `russh-sftp` with stateless positioned `ReadRange`/`WriteRange`,
//! 1-RTT batched `ReadDirPlus`, 0-RTT parallel QUIC bidi RPC streams, BBR congestion control,
//! and aggressive safe FUSE caching backed by server-push `FsInvalidate` notifications.

pub mod echofs;

use std::collections::HashMap;
use std::ffi::OsStr;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ef_echoproto::fs::{EchoAttr, EchoDirEntry};
use fuser::{
    BackgroundSession, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, InitFlags, KernelConfig,
    MountOption, OpenFlags, RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry,
    ReplyOpen, ReplyStatfs, ReplyWrite, Request, TimeOrNow, WriteFlags,
};

use crate::echofs::EchoFsQuicClient;

/// Kernel attribute/entry TTL (safe because the phone pushes `FsInvalidate` on changes).
const TTL: Duration = Duration::from_secs(15);
/// In-process attribute cache TTL learned from `ReadDirPlus`.
const FRESH: Duration = Duration::from_secs(30);
/// Negative `ENOENT` lookup cache TTL (avoids repeated probes for `.gitignore`, `CACHEDIR.TAG`, etc.).
const NEG_TTL: Duration = Duration::from_secs(5);
/// Cached directory listing TTL while untouched (short enough that even unobserved
/// subdirectories refresh quickly, while `FsInvalidate` evicts watched roots immediately).
const CACHE_FOR: Duration = Duration::from_secs(30);
/// Entries fetched per `ReadDirPlus` RPC page.
const READDIR_PAGE: u32 = 2000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Where and how to reach the phone's `EchoFS` QUIC server.
#[derive(Clone, Debug)]
pub struct Remote {
    pub ip: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    /// `SHA256:<hex>` of the server's X.509 certificate, pinned over TLS 1.3.
    pub fingerprint: String,
    /// Display root on the phone.
    pub base: String,
}

/// A mounted phone. Dropping it (or [`PhoneFs::unmount`]) unmounts the FUSE folder and closes QUIC.
pub struct PhoneFs {
    root: PathBuf,
    session: Mutex<Option<BackgroundSession>>,
    client: Arc<EchoFsQuicClient>,
    nodes: Arc<Mutex<Nodes>>,
    cache: Arc<Mutex<HashMap<String, CachedDir>>>,
    cache_epoch: Arc<AtomicU64>,
    rt: Option<tokio::runtime::Runtime>,
}

impl std::fmt::Debug for PhoneFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhoneFs").field("root", &self.root).finish()
    }
}

impl PhoneFs {
    /// The folder where the phone's files are mounted.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// True while the underlying QUIC `EchoFS` connection to the phone is still open.
    pub fn is_alive(&self) -> bool {
        self.client.is_alive()
    }

    /// Evict cached attributes, negative lookups, and parent directory listings for `rel`
    /// (called when the phone pushes an `FsInvalidate` / `FileObserver` notification).
    pub fn invalidate_path(&self, rel: &str) {
        let rel = rel.trim_matches('/');
        self.cache_epoch.fetch_add(1, Ordering::AcqRel);
        let prefix = if rel.is_empty() { String::new() } else { format!("{rel}/") };
        {
            let mut n = self.nodes.lock().unwrap();
            if rel.is_empty() {
                n.attrs.clear();
                n.neg.clear();
            } else {
                n.attrs.retain(|k, _| k != rel && !k.starts_with(&prefix));
                n.neg.retain(|k, _| k != rel && !k.starts_with(&prefix));
            }
        }
        let mut c = self.cache.lock().unwrap();
        if rel.is_empty() {
            c.clear();
        } else {
            let parent = parent_of(rel);
            c.retain(|k, _| k != rel && k != parent && !k.starts_with(&prefix));
        }
    }

    /// Unmount the folder and close the QUIC connection cleanly without deadlocking any
    /// in-flight FUSE workers.
    pub fn unmount(&self) {
        // Close QUIC *first* so any pending RPCs fail immediately with ENOTCONN instead of
        // blocking FUSE threads while waiting for unmount.
        self.client.close();
        let session = self.session.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(s) = session {
            // Detach lazily first so open handles/in-flight ops cannot deadlock `umount_and_join`.
            detach_stale_mount(&self.root);
            let _ = s.umount_and_join();
        }
    }
}

impl Drop for PhoneFs {
    fn drop(&mut self) {
        self.unmount();
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

/// Connect to the phone's `EchoFS` QUIC server and mount it via FUSE at `at`.
pub fn mount(remote: &Remote, at: &Path) -> Result<PhoneFs, String> {
    if remote.fingerprint.is_empty() {
        return Err("The phone didn't say which certificate its file server uses. Update EchoConnect on the phone.".into());
    }
    let ip: IpAddr = remote.ip.parse().map_err(|_| format!("invalid phone address: {}", remote.ip))?;
    let addr = SocketAddr::new(ip, remote.port);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("phonefs-quic")
        .build()
        .map_err(|e| e.to_string())?;
    let client = rt
        .block_on(async {
            tokio::time::timeout(CONNECT_TIMEOUT, EchoFsQuicClient::connect(addr, remote.fingerprint.clone(), remote.password.clone()))
                .await
                .map_err(|_| "The phone didn't answer in time.".to_string())?
                .map_err(|e| format!("couldn't connect to phone EchoFS over QUIC: {e}"))
        })?;
    let client = Arc::new(client);
    // Verify the root is reachable before mounting FUSE.
    let root_attr = rt
        .block_on(client.stat("", true))
        .map_err(|e| format!("phone root not accessible: {e}"))?;

    prepare_mountpoint(at)?;
    let meta = std::fs::metadata(at).map_err(|e| e.to_string())?;
    let nodes = Arc::new(Mutex::new(Nodes::new()));
    nodes.lock().unwrap().remember("", root_attr);
    let cache = Arc::new(Mutex::new(HashMap::new()));
    let cache_epoch = Arc::new(AtomicU64::new(1));
    let fs = Fs {
        client: client.clone(),
        nodes: nodes.clone(),
        cache: cache.clone(),
        cache_epoch: cache_epoch.clone(),
        open_dirs: Arc::new(Mutex::new(HashMap::new())),
        open_files: Arc::new(Mutex::new(HashMap::new())),
        next_fh: AtomicU64::new(1),
        uid: meta.uid(),
        gid: meta.gid(),
        rt: rt.handle().clone(),
    };
    let mut config = fuser::Config::default();
    config.n_threads = Some(4);
    config.clone_fd = true;
    config.mount_options = vec![
        MountOption::FSName("echofs".into()),
        MountOption::Subtype("echoconnect".into()),
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoAtime,
        MountOption::DefaultPermissions,
    ];
    let session = fuser::spawn_mount(fs, at, &config).map_err(|e| format!("FUSE mount failed: {e}"))?;
    Ok(PhoneFs {
        root: at.to_path_buf(),
        session: Mutex::new(Some(session)),
        client,
        nodes,
        cache,
        cache_epoch,
        rt: Some(rt),
    })
}

fn detach_stale_mount(at: &Path) {
    for bin in ["fusermount3", "fusermount"] {
        if let Ok(status) = std::process::Command::new(bin).args(["-uz"]).arg(at).status()
            && status.success()
        {
            return;
        }
    }
    let _ = std::process::Command::new("umount").args(["-l"]).arg(at).status();
}

/// Ensure `at` is an existing directory, lazily detaching any stale FUSE mount (`ENOTCONN`)
/// left behind if a previous EchoFiles process was killed abruptly.
fn prepare_mountpoint(at: &Path) -> Result<(), String> {
    if let Err(e) = std::fs::symlink_metadata(at)
        && e.raw_os_error() == Some(107) // ENOTCONN: Transport endpoint is not connected
    {
        detach_stale_mount(at);
    }
    match std::fs::create_dir_all(at) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists || e.raw_os_error() == Some(107) => {
            detach_stale_mount(at);
            std::fs::create_dir_all(at).map_err(|e2| format!("couldn't make {}: {e2}", at.display()))
        }
        Err(e) => Err(format!("couldn't make {}: {e}", at.display())),
    }
}

fn io_errno(e: &std::io::Error) -> Errno {
    e.raw_os_error().map(Errno::from_i32).unwrap_or(Errno::EIO)
}

fn parent_of(path: &str) -> &str {
    match path.rsplit_once('/') {
        Some((p, _)) => p,
        None => "",
    }
}

fn join(dir: &str, name: &OsStr) -> Option<String> {
    let s = name.to_str()?;
    if s.is_empty() || s == "." || s == ".." || s.contains('/') || s.contains('\0') {
        return None;
    }
    Some(if dir.is_empty() { s.to_owned() } else { format!("{dir}/{s}") })
}

struct CachedDir {
    entries: Arc<Vec<EchoDirEntry>>,
    at: Instant,
}

struct Nodes {
    next: u64,
    by_path: HashMap<String, u64>,
    by_ino: HashMap<u64, (String, u64)>,
    attrs: HashMap<String, (EchoAttr, Instant)>,
    neg: HashMap<String, Instant>,
}

impl Nodes {
    fn new() -> Self {
        let mut by_path = HashMap::new();
        let mut by_ino = HashMap::new();
        by_path.insert(String::new(), INodeNo::ROOT.0);
        by_ino.insert(INodeNo::ROOT.0, (String::new(), 1));
        Self { next: INodeNo::ROOT.0 + 1, by_path, by_ino, attrs: HashMap::new(), neg: HashMap::new() }
    }

    fn path(&self, ino: INodeNo) -> Option<String> {
        self.by_ino.get(&ino.0).map(|(p, _)| p.clone())
    }

    fn ino(&mut self, path: &str) -> u64 {
        if let Some(&id) = self.by_path.get(path) {
            return id;
        }
        let id = self.next;
        self.next += 1;
        self.by_path.insert(path.to_owned(), id);
        self.by_ino.insert(id, (path.to_owned(), 0));
        id
    }

    fn entered(&mut self, path: &str) -> u64 {
        let id = self.ino(path);
        if let Some(entry) = self.by_ino.get_mut(&id) {
            entry.1 = entry.1.saturating_add(1);
        }
        id
    }

    fn forget(&mut self, ino: u64, nlookup: u64) {
        if ino == INodeNo::ROOT.0 {
            return;
        }
        let remove = if let Some((_, count)) = self.by_ino.get_mut(&ino) {
            *count = count.saturating_sub(nlookup);
            *count == 0
        } else {
            false
        };
        if remove && let Some((path, _)) = self.by_ino.remove(&ino) {
            if self.by_path.get(&path) == Some(&ino) {
                self.by_path.remove(&path);
            }
            self.attrs.remove(&path);
        }
    }

    fn remember(&mut self, path: &str, attr: EchoAttr) {
        self.neg.remove(path);
        self.attrs.insert(path.to_owned(), (attr, Instant::now()));
    }

    fn fresh(&self, path: &str) -> Option<EchoAttr> {
        self.attrs.get(path).filter(|(_, t)| t.elapsed() < FRESH).map(|(a, _)| *a)
    }

    fn remember_missing(&mut self, path: &str) {
        if self.neg.len() > 2048 {
            self.neg.retain(|_, t| t.elapsed() < NEG_TTL);
        }
        self.neg.insert(path.to_owned(), Instant::now());
    }

    fn is_recently_missing(&self, path: &str) -> bool {
        self.neg.get(path).is_some_and(|t| t.elapsed() < NEG_TTL)
    }

    fn removed(&mut self, path: &str) {
        self.by_path.remove(path);
        self.attrs.remove(path);
        self.remember_missing(path);
    }

    fn moved(&mut self, from: &str, to: &str) {
        let prefix = format!("{from}/");
        let updates: Vec<(u64, String, String)> = self
            .by_ino
            .iter()
            .filter_map(|(&ino, (p, _))| {
                if p == from {
                    Some((ino, p.clone(), to.to_owned()))
                } else if let Some(rest) = p.strip_prefix(&prefix) {
                    Some((ino, p.clone(), format!("{to}/{rest}")))
                } else {
                    None
                }
            })
            .collect();
        for (ino, old, new_p) in updates {
            self.by_path.remove(&old);
            self.by_path.insert(new_p.clone(), ino);
            if let Some((slot, _)) = self.by_ino.get_mut(&ino) {
                *slot = new_p.clone();
            }
            if let Some(a) = self.attrs.remove(&old) {
                self.attrs.insert(new_p.clone(), a);
            }
            self.neg.remove(&new_p);
        }
    }
}

struct Fs {
    client: Arc<EchoFsQuicClient>,
    nodes: Arc<Mutex<Nodes>>,
    cache: Arc<Mutex<HashMap<String, CachedDir>>>,
    cache_epoch: Arc<AtomicU64>,
    open_dirs: Arc<Mutex<HashMap<u64, (String, Arc<Vec<EchoDirEntry>>)>>>,
    open_files: Arc<Mutex<HashMap<u64, (String, bool)>>>,
    next_fh: AtomicU64,
    uid: u32,
    gid: u32,
    rt: tokio::runtime::Handle,
}

impl Fs {
    fn attr(&self, ino: u64, a: &EchoAttr) -> FileAttr {
        let mtime = if a.mtime_secs >= 0 {
            UNIX_EPOCH + Duration::new(a.mtime_secs as u64, a.mtime_nanos.min(999_999_999))
        } else {
            UNIX_EPOCH
        };
        let kind = if a.is_dir {
            FileType::Directory
        } else if a.is_symlink {
            FileType::Symlink
        } else {
            FileType::RegularFile
        };
        let perm = (a.mode & 0o7777) as u16;
        let perm = if perm == 0 { if a.is_dir { 0o755 } else { 0o644 } } else { perm };
        FileAttr {
            ino: INodeNo(ino),
            size: a.size,
            blocks: a.size.div_ceil(512),
            atime: mtime,
            mtime,
            ctime: mtime,
            crtime: SystemTime::UNIX_EPOCH,
            kind,
            perm,
            nlink: if a.is_dir { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn invalidate_dir(&self, dir: &str) {
        self.cache.lock().unwrap().remove(dir);
    }

    fn next_handle(&self) -> u64 {
        self.next_fh.fetch_add(1, Ordering::Relaxed)
    }

    async fn fetch_full_dir(client: &EchoFsQuicClient, path: &str) -> std::io::Result<Vec<EchoDirEntry>> {
        let mut out = Vec::new();
        let mut cursor = 0u32;
        loop {
            let (page, next) = client.readdir_plus(path, cursor, READDIR_PAGE).await?;
            out.extend(page);
            match next {
                Some(c) if c > cursor => cursor = c,
                _ => break,
            }
        }
        Ok(out)
    }
}

impl Filesystem for Fs {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> std::io::Result<()> {
        let _ = config.add_capabilities(
            InitFlags::FUSE_ASYNC_READ
                | InitFlags::FUSE_CACHE_SYMLINKS
                | InitFlags::FUSE_DO_READDIRPLUS
                | InitFlags::FUSE_READDIRPLUS_AUTO,
        );
        Ok(())
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let Some(dir) = self.nodes.lock().unwrap().path(parent) else { return reply.error(Errno::ENOENT) };
        let Some(rel) = join(&dir, name) else { return reply.error(Errno::ENOENT) };
        let cached = {
            let mut n = self.nodes.lock().unwrap();
            if let Some(a) = n.fresh(&rel) {
                Some(Ok((n.entered(&rel), a)))
            } else if n.is_recently_missing(&rel) {
                Some(Err(Errno::ENOENT))
            } else {
                None
            }
        };
        match cached {
            Some(Ok((ino, a))) => return reply.entry(&TTL, &self.attr(ino, &a), Generation(0)),
            Some(Err(e)) => return reply.error(e),
            None => {}
        }
        let epoch = self.cache_epoch.load(Ordering::Acquire);
        let client = self.client.clone();
        let nodes = self.nodes.clone();
        let cache_epoch = self.cache_epoch.clone();
        let (uid, gid) = (self.uid, self.gid);
        self.rt.spawn(async move {
            match client.stat(&rel, false).await {
                Ok(a) => {
                    let ino = {
                        let mut n = nodes.lock().unwrap();
                        if cache_epoch.load(Ordering::Acquire) == epoch {
                            n.remember(&rel, a);
                        }
                        n.entered(&rel)
                    };
                    let fa = make_attr(ino, &a, uid, gid);
                    reply.entry(&TTL, &fa, Generation(0));
                }
                Err(e) => {
                    let code = io_errno(&e);
                    if code == Errno::ENOENT && cache_epoch.load(Ordering::Acquire) == epoch {
                        nodes.lock().unwrap().remember_missing(&rel);
                    }
                    reply.error(code);
                }
            }
        });
    }

    fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
        self.nodes.lock().unwrap().forget(ino.0, nlookup);
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let (rel, fresh) = {
            let n = self.nodes.lock().unwrap();
            let Some(rel) = n.path(ino) else { return reply.error(Errno::ENOENT) };
            let fresh = n.fresh(&rel);
            (rel, fresh)
        };
        if let Some(a) = fresh {
            return reply.attr(&TTL, &self.attr(ino.0, &a));
        }
        let epoch = self.cache_epoch.load(Ordering::Acquire);
        let client = self.client.clone();
        let nodes = self.nodes.clone();
        let cache_epoch = self.cache_epoch.clone();
        let (uid, gid) = (self.uid, self.gid);
        self.rt.spawn(async move {
            match client.stat(&rel, false).await {
                Ok(a) => {
                    if cache_epoch.load(Ordering::Acquire) == epoch {
                        nodes.lock().unwrap().remember(&rel, a);
                    }
                    reply.attr(&TTL, &make_attr(ino.0, &a, uid, gid));
                }
                Err(e) => reply.error(io_errno(&e)),
            }
        });
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        let Some(rel) = self.nodes.lock().unwrap().path(ino) else { return reply.error(Errno::ENOENT) };
        let client = self.client.clone();
        let nodes = self.nodes.clone();
        let cache_epoch = self.cache_epoch.clone();
        let (uid, gid) = (self.uid, self.gid);
        self.rt.spawn(async move {
            if let Some(sz) = size
                && let Err(e) = client.truncate(&rel, sz).await
            {
                return reply.error(io_errno(&e));
            }
            if let Some(mt) = mtime {
                let st = match mt {
                    TimeOrNow::SpecificTime(t) => t,
                    TimeOrNow::Now => SystemTime::now(),
                };
                if let Ok(d) = st.duration_since(UNIX_EPOCH)
                    && let Err(e) = client.set_mtime(&rel, d.as_secs() as i64, d.subsec_nanos()).await
                {
                    return reply.error(io_errno(&e));
                }
            }
            cache_epoch.fetch_add(1, Ordering::AcqRel);
            match client.stat(&rel, false).await {
                Ok(a) => {
                    nodes.lock().unwrap().remember(&rel, a);
                    reply.attr(&TTL, &make_attr(ino.0, &a, uid, gid));
                }
                Err(e) => reply.error(io_errno(&e)),
            }
        });
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        let Some(rel) = self.nodes.lock().unwrap().path(ino) else { return reply.error(Errno::ENOENT) };
        let writable = (flags.0 & (libc::O_WRONLY | libc::O_RDWR)) != 0;
        let fh = self.next_handle();
        self.open_files.lock().unwrap().insert(fh, (rel, writable));
        reply.opened(FileHandle(fh), FopenFlags::empty());
    }

    fn read(&self, _req: &Request, ino: INodeNo, fh: FileHandle, offset: u64, size: u32, _flags: OpenFlags, _lock: Option<fuser::LockOwner>, reply: ReplyData) {
        let from_fh = { self.open_files.lock().unwrap().get(&fh.0).map(|(p, _)| p.clone()) };
        let Some(rel) = from_fh.or_else(|| self.nodes.lock().unwrap().path(ino)) else { return reply.error(Errno::EBADF) };
        let client = self.client.clone();
        self.rt.spawn(async move {
            match client.read_range(&rel, offset, size).await {
                Ok((data, _eof)) => reply.data(&data),
                Err(e) => reply.error(io_errno(&e)),
            }
        });
    }

    fn write(&self, _req: &Request, ino: INodeNo, fh: FileHandle, offset: u64, data: &[u8], _write_flags: WriteFlags, _flags: OpenFlags, _lock: Option<fuser::LockOwner>, reply: ReplyWrite) {
        let from_fh = { self.open_files.lock().unwrap().get(&fh.0).map(|(p, _)| p.clone()) };
        let Some(rel) = from_fh.or_else(|| self.nodes.lock().unwrap().path(ino)) else { return reply.error(Errno::EBADF) };
        let payload = data.to_vec();
        let client = self.client.clone();
        let nodes = self.nodes.clone();
        let cache_epoch = self.cache_epoch.clone();
        self.rt.spawn(async move {
            match client.write_range(&rel, offset, payload, false).await {
                Ok(n) => {
                    cache_epoch.fetch_add(1, Ordering::AcqRel);
                    nodes.lock().unwrap().attrs.remove(&rel);
                    reply.written(n);
                }
                Err(e) => reply.error(io_errno(&e)),
            }
        });
    }

    fn release(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _flags: OpenFlags, _lock: Option<fuser::LockOwner>, _flush: bool, reply: ReplyEmpty) {
        let removed = { self.open_files.lock().unwrap().remove(&fh.0) };
        if let Some((rel, true)) = removed {
            self.cache_epoch.fetch_add(1, Ordering::AcqRel);
            self.invalidate_dir(parent_of(&rel));
        }
        reply.ok();
    }

    fn create(&self, _req: &Request, parent: INodeNo, name: &OsStr, _mode: u32, _umask: u32, flags: i32, reply: ReplyCreate) {
        let Some(dir) = self.nodes.lock().unwrap().path(parent) else { return reply.error(Errno::ENOENT) };
        let Some(rel) = join(&dir, name) else { return reply.error(Errno::EINVAL) };
        let excl = (flags & libc::O_EXCL) != 0;
        let fh = self.next_handle();
        let client = self.client.clone();
        let nodes = self.nodes.clone();
        let cache = self.cache.clone();
        let cache_epoch = self.cache_epoch.clone();
        let open_files = self.open_files.clone();
        let (uid, gid) = (self.uid, self.gid);
        self.rt.spawn(async move {
            match client.create(&rel, excl).await {
                Ok(a) => {
                    cache_epoch.fetch_add(1, Ordering::AcqRel);
                    let ino = {
                        let mut n = nodes.lock().unwrap();
                        n.remember(&rel, a);
                        n.entered(&rel)
                    };
                    cache.lock().unwrap().remove(&dir);
                    open_files.lock().unwrap().insert(fh, (rel, true));
                    reply.created(&TTL, &make_attr(ino, &a, uid, gid), Generation(0), FileHandle(fh), FopenFlags::empty());
                }
                Err(e) => reply.error(io_errno(&e)),
            }
        });
    }

    fn mkdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, _mode: u32, _umask: u32, reply: ReplyEntry) {
        let Some(dir) = self.nodes.lock().unwrap().path(parent) else { return reply.error(Errno::ENOENT) };
        let Some(rel) = join(&dir, name) else { return reply.error(Errno::EINVAL) };
        let client = self.client.clone();
        let nodes = self.nodes.clone();
        let cache = self.cache.clone();
        let cache_epoch = self.cache_epoch.clone();
        let (uid, gid) = (self.uid, self.gid);
        self.rt.spawn(async move {
            if let Err(e) = client.mkdir(&rel).await {
                return reply.error(io_errno(&e));
            }
            match client.stat(&rel, false).await {
                Ok(a) => {
                    cache_epoch.fetch_add(1, Ordering::AcqRel);
                    let ino = {
                        let mut n = nodes.lock().unwrap();
                        n.remember(&rel, a);
                        n.entered(&rel)
                    };
                    cache.lock().unwrap().remove(&dir);
                    reply.entry(&TTL, &make_attr(ino, &a, uid, gid), Generation(0));
                }
                Err(e) => reply.error(io_errno(&e)),
            }
        });
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let Some(dir) = self.nodes.lock().unwrap().path(parent) else { return reply.error(Errno::ENOENT) };
        let Some(rel) = join(&dir, name) else { return reply.error(Errno::EINVAL) };
        let client = self.client.clone();
        let nodes = self.nodes.clone();
        let cache = self.cache.clone();
        let cache_epoch = self.cache_epoch.clone();
        self.rt.spawn(async move {
            match client.unlink(&rel, false).await {
                Ok(()) => {
                    cache_epoch.fetch_add(1, Ordering::AcqRel);
                    nodes.lock().unwrap().removed(&rel);
                    cache.lock().unwrap().remove(&dir);
                    reply.ok();
                }
                Err(e) => reply.error(io_errno(&e)),
            }
        });
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let Some(dir) = self.nodes.lock().unwrap().path(parent) else { return reply.error(Errno::ENOENT) };
        let Some(rel) = join(&dir, name) else { return reply.error(Errno::EINVAL) };
        let client = self.client.clone();
        let nodes = self.nodes.clone();
        let cache = self.cache.clone();
        let cache_epoch = self.cache_epoch.clone();
        self.rt.spawn(async move {
            match client.unlink(&rel, true).await {
                Ok(()) => {
                    cache_epoch.fetch_add(1, Ordering::AcqRel);
                    nodes.lock().unwrap().removed(&rel);
                    let prefix = format!("{rel}/");
                    cache.lock().unwrap().retain(|k, _| k != &dir && k != &rel && !k.starts_with(&prefix));
                    reply.ok();
                }
                Err(e) => reply.error(io_errno(&e)),
            }
        });
    }

    fn rename(&self, _req: &Request, parent: INodeNo, name: &OsStr, newparent: INodeNo, newname: &OsStr, flags: RenameFlags, reply: ReplyEmpty) {
        let (from_dir, to_dir) = {
            let n = self.nodes.lock().unwrap();
            match (n.path(parent), n.path(newparent)) {
                (Some(a), Some(b)) => (a, b),
                _ => return reply.error(Errno::ENOENT),
            }
        };
        let (Some(from), Some(to)) = (join(&from_dir, name), join(&to_dir, newname)) else {
            return reply.error(Errno::EINVAL);
        };
        let noreplace = flags.contains(RenameFlags::RENAME_NOREPLACE);
        let client = self.client.clone();
        let nodes = self.nodes.clone();
        let cache = self.cache.clone();
        let cache_epoch = self.cache_epoch.clone();
        let open_files = self.open_files.clone();
        self.rt.spawn(async move {
            match client.rename(&from, &to, noreplace).await {
                Ok(()) => {
                    cache_epoch.fetch_add(1, Ordering::AcqRel);
                    nodes.lock().unwrap().moved(&from, &to);
                    let from_prefix = format!("{from}/");
                    {
                        let mut c = cache.lock().unwrap();
                        c.retain(|k, _| k != &from_dir && k != &to_dir && k != &from && !k.starts_with(&from_prefix));
                    }
                    {
                        let mut of = open_files.lock().unwrap();
                        for (p, _) in of.values_mut() {
                            if *p == from {
                                *p = to.clone();
                            } else if let Some(rest) = p.strip_prefix(&from_prefix) {
                                *p = format!("{to}/{rest}");
                            }
                        }
                    }
                    reply.ok();
                }
                Err(e) => reply.error(io_errno(&e)),
            }
        });
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let Some(rel) = self.nodes.lock().unwrap().path(ino) else { return reply.error(Errno::ENOENT) };
        let cached = { self.cache.lock().unwrap().get(&rel).filter(|c| c.at.elapsed() < CACHE_FOR).map(|c| c.entries.clone()) };
        if let Some(entries) = cached {
            let fh = self.next_handle();
            self.open_dirs.lock().unwrap().insert(fh, (rel, entries));
            return reply.opened(FileHandle(fh), FopenFlags::empty());
        }
        let epoch = self.cache_epoch.load(Ordering::Acquire);
        let client = self.client.clone();
        let nodes = self.nodes.clone();
        let cache = self.cache.clone();
        let cache_epoch = self.cache_epoch.clone();
        let open_dirs = self.open_dirs.clone();
        let fh = self.next_handle();
        // Run off the FUSE reader thread so slow or stalled directory fetches never head-of-line
        // block other FUSE requests or deadlock unmount.
        self.rt.spawn(async move {
            let entries = match Self::fetch_full_dir(&client, &rel).await {
                Ok(list) => Arc::new(list),
                Err(e) => return reply.error(io_errno(&e)),
            };
            if cache_epoch.load(Ordering::Acquire) == epoch {
                {
                    let mut n = nodes.lock().unwrap();
                    for e in entries.iter() {
                        if let Some(p) = join(&rel, OsStr::new(&e.name)) {
                            n.remember(&p, e.attr);
                        }
                    }
                }
                {
                    let mut c = cache.lock().unwrap();
                    if c.len() >= 512 {
                        c.retain(|_, v| v.at.elapsed() < CACHE_FOR);
                    }
                    c.insert(rel.clone(), CachedDir { entries: entries.clone(), at: Instant::now() });
                }
            }
            open_dirs.lock().unwrap().insert(fh, (rel, entries));
            reply.opened(FileHandle(fh), FopenFlags::empty());
        });
    }

    fn readdir(&self, _req: &Request, ino: INodeNo, fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let Some((dir, entries)) = self.open_dirs.lock().unwrap().get(&fh.0).cloned() else {
            return reply.error(Errno::EBADF);
        };
        let mut n = self.nodes.lock().unwrap();
        let up = n.by_path.get(parent_of(&dir)).copied().unwrap_or(ino.0);
        let dots = [(ino.0, "."), (up, "..")];
        for (i, (d, name)) in dots.iter().enumerate().skip(offset as usize) {
            if reply.add(INodeNo(*d), i as u64 + 1, FileType::Directory, name) {
                return reply.ok();
            }
        }
        let start = (offset as usize).saturating_sub(2);
        for (k, entry) in entries.iter().enumerate().skip(start) {
            let Some(p) = join(&dir, OsStr::new(&entry.name)) else { continue };
            let attr = self.attr(n.ino(&p), &entry.attr);
            if reply.add(attr.ino, (k + 3) as u64, attr.kind, &entry.name) {
                break;
            }
        }
        reply.ok();
    }

    fn readdirplus(&self, _req: &Request, ino: INodeNo, fh: FileHandle, offset: u64, mut reply: ReplyDirectoryPlus) {
        let Some((dir, entries)) = self.open_dirs.lock().unwrap().get(&fh.0).cloned() else {
            return reply.error(Errno::EBADF);
        };
        let mut n = self.nodes.lock().unwrap();
        let default_dir = EchoAttr { size: 0, mtime_secs: 0, mtime_nanos: 0, mode: 0o040755, is_dir: true, is_symlink: false };
        let here = n.fresh(&dir).map_or_else(|| self.attr(ino.0, &default_dir), |a| self.attr(ino.0, &a));
        let up = n.by_path.get(parent_of(&dir)).copied().unwrap_or(ino.0);
        let dots = [(ino.0, ".", here), (up, "..", self.attr(up, &default_dir))];
        for (i, (d, name, attr)) in dots.iter().enumerate().skip(offset as usize) {
            if reply.add(INodeNo(*d), i as u64 + 1, name, &TTL, attr, Generation(0)) {
                return reply.ok();
            }
        }
        let start = (offset as usize).saturating_sub(2);
        for (k, entry) in entries.iter().enumerate().skip(start) {
            let Some(p) = join(&dir, OsStr::new(&entry.name)) else { continue };
            let attr = self.attr(n.ino(&p), &entry.attr);
            if reply.add(attr.ino, (k + 3) as u64, &entry.name, &TTL, &attr, Generation(0)) {
                break;
            }
            n.entered(&p);
        }
        reply.ok();
    }

    fn releasedir(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _flags: OpenFlags, reply: ReplyEmpty) {
        self.open_dirs.lock().unwrap().remove(&fh.0);
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let client = self.client.clone();
        self.rt.spawn(async move {
            match client.statfs("").await {
                Ok(s) => {
                    let bs = s.block_size.max(512);
                    let blocks = s.total_bytes / bs as u64;
                    let bfree = s.free_bytes / bs as u64;
                    let bavail = s.avail_bytes / bs as u64;
                    reply.statfs(blocks, bfree, bavail, 0, 0, bs, 255, bs);
                }
                Err(_) => reply.statfs(0, 0, 0, 0, 0, 4096, 255, 4096),
            }
        });
    }

    fn access(&self, _req: &Request, _ino: INodeNo, _mask: fuser::AccessFlags, reply: ReplyEmpty) {
        reply.ok();
    }
}

fn make_attr(ino: u64, a: &EchoAttr, uid: u32, gid: u32) -> FileAttr {
    let mtime = if a.mtime_secs >= 0 {
        UNIX_EPOCH + Duration::new(a.mtime_secs as u64, a.mtime_nanos.min(999_999_999))
    } else {
        UNIX_EPOCH
    };
    let kind = if a.is_dir {
        FileType::Directory
    } else if a.is_symlink {
        FileType::Symlink
    } else {
        FileType::RegularFile
    };
    let perm = (a.mode & 0o7777) as u16;
    let perm = if perm == 0 { if a.is_dir { 0o755 } else { 0o644 } } else { perm };
    FileAttr {
        ino: INodeNo(ino),
        size: a.size,
        blocks: a.size.div_ceil(512),
        atime: mtime,
        mtime,
        ctime: mtime,
        crtime: SystemTime::UNIX_EPOCH,
        kind,
        perm,
        nlink: if a.is_dir { 2 } else { 1 },
        uid,
        gid,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_join_without_escaping() {
        assert_eq!(join("", OsStr::new("DCIM")).as_deref(), Some("DCIM"));
        assert_eq!(join("DCIM", OsStr::new("a.jpg")).as_deref(), Some("DCIM/a.jpg"));
        assert_eq!(join("DCIM", OsStr::new("..")), None);
        assert_eq!(join("DCIM", OsStr::new("a/b")), None);
        assert_eq!(parent_of("DCIM/Camera/a.jpg"), "DCIM/Camera");
        assert_eq!(parent_of("DCIM"), "");
    }

    #[test]
    fn moves_carry_children_and_forget_frees() {
        let mut n = Nodes::new();
        let dir = n.entered("DCIM");
        let file = n.entered("DCIM/a.jpg");
        n.moved("DCIM", "Photos");
        assert_eq!(n.path(INodeNo(dir)).as_deref(), Some("Photos"));
        assert_eq!(n.path(INodeNo(file)).as_deref(), Some("Photos/a.jpg"));
        assert!(!n.by_path.contains_key("DCIM/a.jpg"));
        n.forget(file, 1);
        assert!(n.path(INodeNo(file)).is_none());
        assert!(!n.by_path.contains_key("Photos/a.jpg"));
        n.forget(INodeNo::ROOT.0, 99);
        assert_eq!(n.path(INodeNo::ROOT).as_deref(), Some(""));
    }

    #[test]
    fn removed_paths_get_new_inodes() {
        let mut n = Nodes::new();
        let a = n.entered("x.txt");
        n.removed("x.txt");
        let b = n.entered("x.txt");
        assert_ne!(a, b);
        assert_eq!(n.path(INodeNo(a)).as_deref(), Some("x.txt"));
        n.forget(a, 1);
        assert_eq!(n.by_path.get("x.txt"), Some(&b));
    }
}
