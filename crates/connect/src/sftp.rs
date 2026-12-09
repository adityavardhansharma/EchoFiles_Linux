//! The SFTP server EchoFiles browses the phone through: one random user and password per
//! start, an Ed25519 host key that stays the same across starts (EchoFiles checks it
//! against the fingerprint sent over the paired link), and only the shared folders
//! (internal storage, SD cards) are reachable. Errors carry `errno N` so the laptop's
//! folder reports the same error the phone hit (not empty, exists, no space…).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use russh::keys::PrivateKey;
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::server::{Auth, ChannelOpenHandle, Msg, Server as _, Session};
use russh::{Channel, ChannelId};
use russh_sftp::extensions::{STATVFS, Statvfs, StatvfsExtension};
use russh_sftp::protocol::{
    Attrs, Data, ExtendedReply, File, FileAttributes, Handle, Name, OpenFlags, Packet, Status, StatusCode, Version,
};
use russh_sftp::server::StatusReply;

pub struct Server {
    rt: Option<tokio::runtime::Runtime>,
    port: u16,
    user: String,
    password: String,
    fingerprint: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

fn random_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    let _ = getrandom::fill(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

impl Server {
    /// Serve `roots` on a free port in 1739–1764, with the host key made from `seed`.
    pub fn start(roots: Vec<String>, seed: [u8; 32]) -> Result<Server, String> {
        let roots: Vec<PathBuf> = roots.into_iter().filter_map(|p| std::fs::canonicalize(p).ok()).filter(|p| p.is_dir()).collect();
        if roots.is_empty() {
            return Err("Nothing to share: allow All files access for EchoConnect.".into());
        }
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("sftp")
            .build()
            .map_err(|e| e.to_string())?;
        let key = PrivateKey::from(Ed25519Keypair::from_seed(&seed));
        let user = "echoconnect".to_string();
        let password = random_hex(16);
        let listener = rt.block_on(async {
            for p in 1739..=1764u16 {
                if let Ok(l) = tokio::net::TcpListener::bind(("0.0.0.0", p)).await {
                    return Some(l);
                }
            }
            None
        });
        let listener = listener.ok_or("No free port for file browsing (1739–1764).")?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let fingerprint = key.public_key().fingerprint(russh::keys::HashAlg::Sha256).to_string();
        let config = Arc::new(russh::server::Config {
            auth_rejection_time: Duration::from_secs(2),
            auth_rejection_time_initial: Some(Duration::from_secs(0)),
            inactivity_timeout: Some(Duration::from_secs(3600)),
            // Small status replies to writes otherwise wait on Nagle + delayed ACK (~40 ms each).
            nodelay: true,
            window_size: 8 * 1024 * 1024,
            maximum_packet_size: 65535,
            keys: vec![key],
            ..Default::default()
        });
        let mut app = App { roots: Arc::new(roots), user: user.clone(), password: password.clone() };
        rt.spawn(async move {
            let _ = app.run_on_socket(config, &listener).await;
        });
        Ok(Server { rt: Some(rt), port, user, password, fingerprint })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
    pub fn user(&self) -> String {
        self.user.clone()
    }
    pub fn fingerprint(&self) -> String {
        self.fingerprint.clone()
    }
    pub fn password(&self) -> String {
        self.password.clone()
    }
}

#[derive(Clone)]
struct App {
    roots: Arc<Vec<PathBuf>>,
    user: String,
    password: String,
}

impl russh::server::Server for App {
    type Handler = Conn;
    fn new_client(&mut self, _: Option<SocketAddr>) -> Conn {
        Conn { app: self.clone(), channels: HashMap::new() }
    }
}

struct Conn {
    app: App,
    channels: HashMap<ChannelId, Channel<Msg>>,
}

impl russh::server::Handler for Conn {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        if user == self.app.user && password == self.app.password { Ok(Auth::Accept) } else { Ok(Auth::reject()) }
    }

    async fn channel_open_session(&mut self, channel: Channel<Msg>, reply: ChannelOpenHandle, _: &mut Session) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn channel_eof(&mut self, channel: ChannelId, session: &mut Session) -> Result<(), Self::Error> {
        session.close(channel)?;
        Ok(())
    }

    async fn subsystem_request(&mut self, id: ChannelId, name: &str, session: &mut Session) -> Result<(), Self::Error> {
        match (name, self.channels.remove(&id)) {
            ("sftp", Some(channel)) => {
                session.channel_success(id)?;
                let roots = self.app.roots.clone();
                tokio::spawn(run_concurrent(channel.into_stream(), Sftp { roots, open: HashMap::new(), next: 1 }));
            }
            _ => session.channel_failure(id)?,
        }
        Ok(())
    }
}

enum Open {
    /// A folder being listed: its names, read at opendir; each readdir stats the next batch.
    Dir {
        dir: PathBuf,
        names: std::collections::VecDeque<std::ffi::OsString>,
        sent: usize,
    },
    File {
        file: Arc<std::fs::File>,
        written: Arc<AtomicBool>,
    },
}

/// The first reply is small so the laptop can show something at once; later ones are big
/// so a camera folder takes a handful of round trips, not dozens.
const FIRST_BATCH: usize = 250;
const BATCH: usize = 1000;
/// Threads statting one batch. Shared storage is itself a FUSE filesystem run by
/// MediaProvider, so each stat is a trip into another process; several overlap well.
const STAT_THREADS: usize = 8;

fn attrs_from_stat(st: &rustix::fs::Stat) -> FileAttributes {
    FileAttributes {
        size: Some(st.st_size as u64),
        uid: Some(st.st_uid),
        user: None,
        gid: Some(st.st_gid),
        group: None,
        permissions: Some(st.st_mode as u32),
        atime: Some(st.st_atime as u32),
        mtime: Some(st.st_mtime as u32),
    }
}

/// Stat `names` in `dir` across a few threads using a single open directory fd (`statat`)
/// to avoid per-entry path joins and kernel prefix walks; vanished entries are skipped.
fn stat_batch(dir: &Path, names: Vec<std::ffi::OsString>) -> Vec<File> {
    let dirfd = rustix::fs::open(
        dir,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .ok();
    let per = names.len().div_ceil(STAT_THREADS).max(1);
    std::thread::scope(|s| {
        let dirfd_ref = dirfd.as_ref();
        let parts: Vec<_> = names
            .chunks(per)
            .map(|part| {
                s.spawn(move || {
                    part.iter()
                        .filter_map(|n| {
                            let fa = if let Some(dfd) = dirfd_ref {
                                rustix::fs::statat(dfd, n.as_os_str(), rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
                                    .ok()
                                    .map(|st| attrs_from_stat(&st))?
                            } else {
                                std::fs::symlink_metadata(dir.join(n)).ok().map(|m| attrs(&m))?
                            };
                            Some(File::new(n.to_string_lossy(), fa))
                        })
                        .collect::<Vec<File>>()
                })
            })
            .collect();
        parts.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
    })
}

struct Sftp {
    roots: Arc<Vec<PathBuf>>,
    open: HashMap<String, Open>,
    next: u64,
}

/// Offload blocking storage calls onto Tokio's blocking pool instead of stalling worker threads.
async fn blocking_async<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, StatusReply> {
    tokio::task::spawn_blocking(f).await.map_err(|_| StatusReply::from(StatusCode::Failure))
}

fn ok(id: u32) -> Status {
    Status { id, status_code: StatusCode::Ok, error_message: "Ok".into(), language_tag: "en-US".into() }
}

fn code(e: std::io::Error) -> StatusReply {
    let status = match e.kind() {
        std::io::ErrorKind::NotFound => StatusCode::NoSuchFile,
        std::io::ErrorKind::PermissionDenied => StatusCode::PermissionDenied,
        _ => StatusCode::Failure,
    };
    match e.raw_os_error() {
        Some(n) => status.with_message(format!("errno {n}")),
        None => status.into(),
    }
}

/// `path` made absolute against the first root, `.` and `..` folded, without touching the disk.
fn normal(base: &Path, path: &str) -> PathBuf {
    let p = Path::new(path);
    let full = if p.is_absolute() { p.to_path_buf() } else { base.join(p) };
    let mut out = PathBuf::from("/");
    for c in full.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(x) => out.push(x),
            _ => {}
        }
    }
    out
}

impl Sftp {
    /// The path, if it's inside a shared folder (the bare `/` lists them).
    fn inside(&self, path: &str) -> Result<PathBuf, StatusReply> {
        let p = normal(&self.roots[0], path);
        let mut ancestor = p.as_path();
        while !ancestor.exists() {
            // A dangling symlink must not become a writable escape hatch.
            if std::fs::symlink_metadata(ancestor).is_ok() {
                return Err(StatusCode::PermissionDenied.into());
            }
            ancestor = ancestor.parent().ok_or(StatusReply::from(StatusCode::PermissionDenied))?;
        }
        let resolved = std::fs::canonicalize(ancestor).map_err(code)?;
        let rest = p.strip_prefix(ancestor).map_err(|_| StatusReply::from(StatusCode::PermissionDenied))?;
        // `join("")` would add a trailing slash, and "file/" fails with ENOTDIR.
        let target = if rest.as_os_str().is_empty() { resolved } else { resolved.join(rest) };
        if self.roots.iter().any(|r| target.starts_with(r)) { Ok(target) } else { Err(StatusCode::PermissionDenied.into()) }
    }

    fn handle(&mut self, o: Open) -> String {
        let h = self.next.to_string();
        self.next += 1;
        self.open.insert(h.clone(), o);
        h
    }
}

fn attrs(m: &std::fs::Metadata) -> FileAttributes {
    FileAttributes::from(m)
}

impl russh_sftp::server::Handler for Sftp {
    type Error = StatusReply;

    fn unimplemented(&self) -> StatusReply {
        StatusCode::OpUnsupported.into()
    }

    async fn init(&mut self, _: u32, _: HashMap<String, String>) -> Result<Version, StatusReply> {
        let mut v = Version::new();
        v.extensions.insert(STATVFS.to_string(), "2".to_string());
        Ok(v)
    }

    async fn realpath(&mut self, id: u32, path: String) -> Result<Name, StatusReply> {
        let p = normal(&self.roots[0], if path.is_empty() { "." } else { &path });
        Ok(Name { id, files: vec![File::dummy(p.to_string_lossy())] })
    }

    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, StatusReply> {
        let p = self.inside(&path)?;
        let m = std::fs::metadata(&p).map_err(code)?;
        Ok(Attrs { id, attrs: attrs(&m) })
    }

    async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, StatusReply> {
        let p = self.inside(&path)?;
        let m = std::fs::symlink_metadata(&p).map_err(code)?;
        Ok(Attrs { id, attrs: attrs(&m) })
    }

    async fn fstat(&mut self, id: u32, handle: String) -> Result<Attrs, StatusReply> {
        match self.open.get(&handle) {
            Some(Open::File { file, .. }) => Ok(Attrs { id, attrs: attrs(&file.metadata().map_err(code)?) }),
            _ => Err(StatusCode::Failure.into()),
        }
    }

    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, StatusReply> {
        let p = self.inside(&path)?;
        let p2 = p.clone();
        // Names only here (one directory read); the stats wait for readdir, a batch at a time.
        let names = blocking_async(move || -> Result<std::collections::VecDeque<std::ffi::OsString>, StatusReply> {
            Ok(std::fs::read_dir(&p2).map_err(code)?.flatten().map(|e| e.file_name()).collect())
        })
        .await??;
        Ok(Handle { id, handle: self.handle(Open::Dir { dir: p, names, sent: 0 }) })
    }

    async fn readdir(&mut self, id: u32, handle: String) -> Result<Name, StatusReply> {
        let Some(Open::Dir { dir, names, sent }) = self.open.get_mut(&handle) else { return Err(StatusCode::Failure.into()) };
        loop {
            if names.is_empty() {
                return Err(StatusCode::Eof.into());
            }
            let n = names.len().min(if *sent == 0 { FIRST_BATCH } else { BATCH });
            let batch: Vec<std::ffi::OsString> = names.drain(..n).collect();
            let dir_path = dir.clone();
            let files = blocking_async(move || stat_batch(&dir_path, batch)).await?;
            *sent += n;
            // A batch whose entries all vanished says nothing; an empty reply would read as
            // the end, so go on to the next.
            if !files.is_empty() {
                return Ok(Name { id, files });
            }
        }
    }

    async fn open(&mut self, id: u32, filename: String, flags: OpenFlags, _: FileAttributes) -> Result<Handle, StatusReply> {
        let p = self.inside(&filename)?;
        let mut o = std::fs::OpenOptions::new();
        o.read(flags.contains(OpenFlags::READ))
            .write(flags.contains(OpenFlags::WRITE) || flags.contains(OpenFlags::APPEND))
            .append(flags.contains(OpenFlags::APPEND))
            .truncate(flags.contains(OpenFlags::TRUNCATE));
        if flags.contains(OpenFlags::EXCLUDE) {
            o.create_new(true);
        } else if flags.contains(OpenFlags::CREATE) {
            o.create(true);
        }
        let f = blocking_async(move || o.open(&p)).await?.map_err(code)?;
        Ok(Handle { id, handle: self.handle(Open::File { file: Arc::new(f), written: Arc::new(AtomicBool::new(false)) }) })
    }

    async fn read(&mut self, id: u32, handle: String, offset: u64, len: u32) -> Result<Data, StatusReply> {
        let Some(Open::File { file, .. }) = self.open.get(&handle) else { return Err(StatusCode::Failure.into()) };
        let f = file.clone();
        let req_len = len.min(256 * 1024) as usize;
        let data = blocking_async(move || -> std::io::Result<Vec<u8>> {
            use std::os::unix::fs::FileExt;
            let mut data = vec![0u8; req_len];
            let n = f.read_at(&mut data, offset)?;
            data.truncate(n);
            Ok(data)
        })
        .await?
        .map_err(code)?;
        if data.is_empty() {
            return Err(StatusCode::Eof.into());
        }
        Ok(Data { id, data })
    }

    async fn write(&mut self, id: u32, handle: String, offset: u64, data: Vec<u8>) -> Result<Status, StatusReply> {
        let Some(Open::File { file, written }) = self.open.get(&handle) else { return Err(StatusCode::Failure.into()) };
        written.store(true, Ordering::Relaxed);
        let f = file.clone();
        blocking_async(move || {
            use std::os::unix::fs::FileExt;
            f.write_all_at(&data, offset)
        })
        .await?
        .map_err(code)?;
        Ok(ok(id))
    }

    async fn close(&mut self, id: u32, handle: String) -> Result<Status, StatusReply> {
        if let Some(Open::File { file, written }) = self.open.remove(&handle)
            && written.load(Ordering::Relaxed)
        {
            let _ = blocking_async(move || file.sync_data()).await;
        }
        Ok(ok(id))
    }

    async fn remove(&mut self, id: u32, filename: String) -> Result<Status, StatusReply> {
        std::fs::remove_file(self.inside(&filename)?).map_err(code)?;
        Ok(ok(id))
    }

    async fn mkdir(&mut self, id: u32, path: String, _: FileAttributes) -> Result<Status, StatusReply> {
        std::fs::create_dir(self.inside(&path)?).map_err(code)?;
        Ok(ok(id))
    }

    async fn rmdir(&mut self, id: u32, path: String) -> Result<Status, StatusReply> {
        std::fs::remove_dir(self.inside(&path)?).map_err(code)?;
        Ok(ok(id))
    }

    async fn rename(&mut self, id: u32, oldpath: String, newpath: String) -> Result<Status, StatusReply> {
        std::fs::rename(self.inside(&oldpath)?, self.inside(&newpath)?).map_err(code)?;
        Ok(ok(id))
    }

    async fn setstat(&mut self, id: u32, path: String, a: FileAttributes) -> Result<Status, StatusReply> {
        let p = self.inside(&path)?;
        if a.size.is_some() || a.mtime.is_some() {
            let f = blocking_async(move || std::fs::File::options().write(true).open(&p)).await?.map_err(code)?;
            set(&f, &a).map_err(code)?;
        }
        Ok(ok(id))
    }

    async fn fsetstat(&mut self, id: u32, handle: String, a: FileAttributes) -> Result<Status, StatusReply> {
        if let Some(Open::File { file, written }) = self.open.get(&handle) {
            written.store(true, Ordering::Relaxed);
            set(file, &a).map_err(code)?;
        }
        Ok(ok(id))
    }

    async fn extended(&mut self, id: u32, request: String, data: Vec<u8>) -> Result<Packet, StatusReply> {
        if request != STATVFS {
            return Err(StatusCode::OpUnsupported.into());
        }
        let ext: StatvfsExtension = russh_sftp::de::from_bytes(&mut data.into()).map_err(|_| StatusReply::from(StatusCode::BadMessage))?;
        let p = self.inside(&ext.path)?;
        let v = rustix::fs::statvfs(&p).map_err(|e| code(e.into()))?;
        let s = Statvfs {
            block_size: v.f_bsize,
            fragment_size: v.f_frsize,
            blocks: v.f_blocks,
            blocks_free: v.f_bfree,
            blocks_avail: v.f_bavail,
            inodes: v.f_files,
            inodes_free: v.f_ffree,
            inodes_avail: v.f_favail,
            fs_id: v.f_fsid,
            flags: v.f_flag.bits(),
            name_max: v.f_namemax,
        };
        let data = russh_sftp::ser::to_bytes(&s).map_err(|_| StatusReply::from(StatusCode::Failure))?.to_vec();
        Ok(Packet::ExtendedReply(ExtendedReply { id, data }))
    }
}

/// Concurrent SFTP server loop replacing sequential `russh_sftp::server::run`.
/// Pipelined `Read`, `Write`, `Stat`, and `Lstat` requests execute concurrently on the
/// blocking pool while replies serialize cleanly back through a single writer task.
async fn run_concurrent<S>(stream: S, mut handler: Sftp)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use russh_sftp::server::Handler as _;
    const MAX_PACKET: usize = 1024 * 1024;
    let (mut reader, mut writer) = tokio::io::split(stream);
    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::channel::<Bytes>(128);
    let sem = Arc::new(tokio::sync::Semaphore::new(32));

    let writer_task = tokio::spawn(async move {
        while let Some(pkt) = reply_rx.recv().await {
            if writer.write_all(&pkt).await.is_err() {
                break;
            }
            while let Ok(more) = reply_rx.try_recv() {
                if writer.write_all(&more).await.is_err() {
                    return;
                }
            }
            if writer.flush().await.is_err() {
                break;
            }
        }
    });

    let err_pkt = |id: u32, reply: StatusReply| -> Packet {
        let StatusReply { status_code, error_message, language_tag } = reply;
        Packet::Status(Status {
            id,
            status_code,
            error_message: error_message.unwrap_or_else(|| status_code.to_string()),
            language_tag: language_tag.unwrap_or_else(|| "en-US".to_string()),
        })
    };

    let mut hdr = [0u8; 4];
    loop {
        if reader.read_exact(&mut hdr).await.is_err() {
            break;
        }
        let len = u32::from_be_bytes(hdr) as usize;
        if len == 0 || len > MAX_PACKET {
            break;
        }
        let mut raw = BytesMut::zeroed(len);
        if reader.read_exact(&mut raw).await.is_err() {
            break;
        }
        let mut frozen = raw.freeze();
        let packet = match Packet::try_from(&mut frozen) {
            Ok(p) => p,
            Err(_) => {
                if let Ok(b) = Bytes::try_from(Packet::error(0, StatusCode::BadMessage)) {
                    let _ = reply_tx.send(b).await;
                }
                continue;
            }
        };

        // Fast concurrent paths for pipelined positioned Read and Write requests.
        match packet {
            Packet::Read(req) => {
                let id = req.id;
                let Some(Open::File { file, .. }) = handler.open.get(&req.handle) else {
                    if let Ok(b) = Bytes::try_from(err_pkt(id, StatusCode::Failure.into())) {
                        let _ = reply_tx.send(b).await;
                    }
                    continue;
                };
                let f = file.clone();
                let tx = reply_tx.clone();
                let permit = match sem.clone().acquire_owned().await {
                    Ok(p) => p,
                    Err(_) => break,
                };
                tokio::spawn(async move {
                    let _permit = permit;
                    let req_len = req.len.min(256 * 1024) as usize;
                    let offset = req.offset;
                    let resp = match blocking_async(move || -> std::io::Result<Vec<u8>> {
                        use std::os::unix::fs::FileExt;
                        let mut data = vec![0u8; req_len];
                        let n = f.read_at(&mut data, offset)?;
                        data.truncate(n);
                        Ok(data)
                    })
                    .await
                    {
                        Ok(Ok(data)) if data.is_empty() => err_pkt(id, StatusCode::Eof.into()),
                        Ok(Ok(data)) => Packet::Data(Data { id, data }),
                        Ok(Err(e)) => err_pkt(id, code(e)),
                        Err(sr) => err_pkt(id, sr),
                    };
                    if let Ok(b) = Bytes::try_from(resp) {
                        let _ = tx.send(b).await;
                    }
                });
                continue;
            }
            Packet::Write(req) => {
                let id = req.id;
                let Some(Open::File { file, written }) = handler.open.get(&req.handle) else {
                    if let Ok(b) = Bytes::try_from(err_pkt(id, StatusCode::Failure.into())) {
                        let _ = reply_tx.send(b).await;
                    }
                    continue;
                };
                written.store(true, Ordering::Relaxed);
                let f = file.clone();
                let tx = reply_tx.clone();
                let permit = match sem.clone().acquire_owned().await {
                    Ok(p) => p,
                    Err(_) => break,
                };
                tokio::spawn(async move {
                    let _permit = permit;
                    let offset = req.offset;
                    let data = req.data;
                    let resp = match blocking_async(move || {
                        use std::os::unix::fs::FileExt;
                        f.write_all_at(&data, offset)
                    })
                    .await
                    {
                        Ok(Ok(())) => Packet::Status(ok(id)),
                        Ok(Err(e)) => err_pkt(id, code(e)),
                        Err(sr) => err_pkt(id, sr),
                    };
                    if let Ok(b) = Bytes::try_from(resp) {
                        let _ = tx.send(b).await;
                    }
                });
                continue;
            }
            other => {
                let id = other.get_request_id();
                let resp: Packet = match other {
                    Packet::Init(p) => match handler.init(p.version, p.extensions).await {
                        Ok(v) => v.into(),
                        Err(e) => err_pkt(id, e),
                    },
                    Packet::Open(p) => match handler.open(p.id, p.filename, p.pflags, p.attrs).await {
                        Ok(v) => v.into(),
                        Err(e) => err_pkt(id, e),
                    },
                    Packet::Close(p) => match handler.close(p.id, p.handle).await {
                        Ok(v) => v.into(),
                        Err(e) => err_pkt(id, e),
                    },
                    Packet::Lstat(p) => match handler.lstat(p.id, p.path).await {
                        Ok(v) => v.into(),
                        Err(e) => err_pkt(id, e),
                    },
                    Packet::Fstat(p) => match handler.fstat(p.id, p.handle).await {
                        Ok(v) => v.into(),
                        Err(e) => err_pkt(id, e),
                    },
                    Packet::SetStat(p) => match handler.setstat(p.id, p.path, p.attrs).await {
                        Ok(v) => v.into(),
                        Err(e) => err_pkt(id, e),
                    },
                    Packet::FSetStat(p) => match handler.fsetstat(p.id, p.handle, p.attrs).await {
                        Ok(v) => v.into(),
                        Err(e) => err_pkt(id, e),
                    },
                    Packet::OpenDir(p) => match handler.opendir(p.id, p.path).await {
                        Ok(v) => v.into(),
                        Err(e) => err_pkt(id, e),
                    },
                    Packet::ReadDir(p) => match handler.readdir(p.id, p.handle).await {
                        Ok(v) => v.into(),
                        Err(e) => err_pkt(id, e),
                    },
                    Packet::Remove(p) => match handler.remove(p.id, p.filename).await {
                        Ok(v) => v.into(),
                        Err(e) => err_pkt(id, e),
                    },
                    Packet::MkDir(p) => match handler.mkdir(p.id, p.path, p.attrs).await {
                        Ok(v) => v.into(),
                        Err(e) => err_pkt(id, e),
                    },
                    Packet::RmDir(p) => match handler.rmdir(p.id, p.path).await {
                        Ok(v) => v.into(),
                        Err(e) => err_pkt(id, e),
                    },
                    Packet::RealPath(p) => match handler.realpath(p.id, p.path).await {
                        Ok(v) => v.into(),
                        Err(e) => err_pkt(id, e),
                    },
                    Packet::Stat(p) => match handler.stat(p.id, p.path).await {
                        Ok(v) => v.into(),
                        Err(e) => err_pkt(id, e),
                    },
                    Packet::Rename(p) => match handler.rename(p.id, p.oldpath, p.newpath).await {
                        Ok(v) => v.into(),
                        Err(e) => err_pkt(id, e),
                    },
                    Packet::Extended(p) => match handler.extended(p.id, p.request, p.data).await {
                        Ok(v) => v,
                        Err(e) => err_pkt(id, e),
                    },
                    _ => Packet::error(id, StatusCode::OpUnsupported),
                };
                if let Ok(b) = Bytes::try_from(resp) {
                    if reply_tx.send(b).await.is_err() {
                        break;
                    }
                }
            }
        }
    }
    drop(reply_tx);
    let _ = writer_task.await;
}

/// Apply a size (truncate or extend) and a modification time from `a`.
fn set(f: &std::fs::File, a: &FileAttributes) -> std::io::Result<()> {
    if let Some(size) = a.size {
        f.set_len(size)?;
    }
    if let Some(mtime) = a.mtime {
        f.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(mtime as u64))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::normal;
    use std::path::{Path, PathBuf};

    #[test]
    fn paths_fold() {
        let base = Path::new("/storage/emulated/0");
        assert_eq!(normal(base, "."), PathBuf::from("/storage/emulated/0"));
        assert_eq!(normal(base, "DCIM/../Download"), PathBuf::from("/storage/emulated/0/Download"));
        assert_eq!(normal(base, "/storage/emulated/0/../../../etc"), PathBuf::from("/etc"));
    }
    #[test]
    fn shared_roots_reject_symlink_escapes() {
        use super::*;
        let root = std::env::temp_dir().join(format!("echo-sftp-test-{}", std::process::id()));
        let shared = root.join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, shared.join("escape")).unwrap();
        let shared = std::fs::canonicalize(&shared).unwrap();
        let server = Sftp { roots: Arc::new(vec![shared.clone()]), open: HashMap::new(), next: 0 };
        assert!(server.inside("escape/private.txt").is_err());
        assert!(server.inside("../outside/private.txt").is_err());
        assert_eq!(server.inside("new.txt").unwrap(), shared.join("new.txt"));
        std::fs::write(shared.join("note.txt"), "hi").unwrap();
        let note = server.inside("note.txt").unwrap();
        assert_eq!(note, std::fs::canonicalize(shared.join("note.txt")).unwrap());
        assert!(std::fs::metadata(&note).is_ok(), "existing files resolve without a trailing slash");
        std::fs::remove_dir_all(root).unwrap();
    }
}
