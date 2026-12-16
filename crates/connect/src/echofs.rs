//! Binary `EchoFS` server over `ef_echoproto::FrameMux` (replaces SFTP's 32 KiB SSH
//! framing with direct stateless positioned `pread`/`pwrite` and batched `ReadDirPlus`).

use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ef_echoproto::fs::{EchoAttr, EchoDirEntry, EchoStatFs, FsRequest, FsResponse};
use ef_echoproto::mux::FrameMux;
use ef_echoproto::quic::{self, QuicIdentity};
use ef_echoproto::{Frame, FrameKind};
use tokio::sync::mpsc;

fn join_under_root(roots: &[PathBuf], rel: &str) -> Result<PathBuf, FsResponse> {
    let base = roots.first().ok_or_else(|| FsResponse::Err {
        errno: rustix::io::Errno::NOENT.raw_os_error(),
        message: "no root".into(),
    })?;
    let mut out = base.clone();
    for c in Path::new(rel.trim_start_matches('/')).components() {
        match c {
            Component::Normal(x) => out.push(x),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(FsResponse::Err {
                    errno: rustix::io::Errno::ACCESS.raw_os_error(),
                    message: "invalid path".into(),
                });
            }
        }
    }
    Ok(out)
}

fn safe_path(roots: &[PathBuf], rel: &str) -> Result<PathBuf, FsResponse> {
    let out = join_under_root(roots, rel)?;
    // Verify canonicalized existing ancestor stays inside an allowed root.
    let mut anc = out.as_path();
    while !anc.exists() {
        if std::fs::symlink_metadata(anc).is_ok() {
            return Err(FsResponse::Err {
                errno: rustix::io::Errno::ACCESS.raw_os_error(),
                message: "dangling symlink".into(),
            });
        }
        anc = anc.parent().ok_or_else(|| FsResponse::Err {
            errno: rustix::io::Errno::ACCESS.raw_os_error(),
            message: "escape".into(),
        })?;
    }
    let resolved = std::fs::canonicalize(anc).map_err(io_err)?;
    let rest = out.strip_prefix(anc).map_err(|_| FsResponse::Err {
        errno: rustix::io::Errno::ACCESS.raw_os_error(),
        message: "escape".into(),
    })?;
    let target = if rest.as_os_str().is_empty() { resolved } else { resolved.join(rest) };
    if roots.iter().any(|r| target.starts_with(r)) {
        Ok(target)
    } else {
        Err(FsResponse::Err {
            errno: rustix::io::Errno::ACCESS.raw_os_error(),
            message: "outside shared roots".into(),
        })
    }
}

/// Resolve `rel` without following a symlink at the final path component (for `lstat`,
/// `unlink`, and `rename` so operations act on the symlink itself rather than its target).
fn safe_path_nofollow(roots: &[PathBuf], rel: &str) -> Result<PathBuf, FsResponse> {
    let out = join_under_root(roots, rel)?;
    let Some(base) = roots.first() else {
        return Err(FsResponse::Err {
            errno: rustix::io::Errno::NOENT.raw_os_error(),
            message: "no root".into(),
        });
    };
    if out == *base {
        return safe_path(roots, rel);
    }
    let (Some(parent), Some(leaf)) = (out.parent(), out.file_name()) else {
        return Err(FsResponse::Err {
            errno: rustix::io::Errno::ACCESS.raw_os_error(),
            message: "invalid path".into(),
        });
    };
    let mut anc = parent;
    while !anc.exists() {
        anc = anc.parent().ok_or_else(|| FsResponse::Err {
            errno: rustix::io::Errno::ACCESS.raw_os_error(),
            message: "escape".into(),
        })?;
    }
    let resolved_parent = std::fs::canonicalize(anc).map_err(io_err)?;
    let parent_rest = parent.strip_prefix(anc).map_err(|_| FsResponse::Err {
        errno: rustix::io::Errno::ACCESS.raw_os_error(),
        message: "escape".into(),
    })?;
    let safe_parent = if parent_rest.as_os_str().is_empty() { resolved_parent } else { resolved_parent.join(parent_rest) };
    if !roots.iter().any(|r| safe_parent.starts_with(r)) {
        return Err(FsResponse::Err {
            errno: rustix::io::Errno::ACCESS.raw_os_error(),
            message: "outside shared roots".into(),
        });
    }
    Ok(safe_parent.join(leaf))
}

fn io_err(e: std::io::Error) -> FsResponse {
    FsResponse::Err { errno: e.raw_os_error().unwrap_or(rustix::io::Errno::IO.raw_os_error()), message: e.to_string() }
}

fn attr_from_meta(m: &std::fs::Metadata) -> EchoAttr {
    EchoAttr {
        size: m.len(),
        mtime_secs: m.mtime(),
        mtime_nanos: m.mtime_nsec().clamp(0, 999_999_999) as u32,
        mode: m.mode(),
        is_dir: m.is_dir(),
        is_symlink: m.file_type().is_symlink(),
    }
}

fn attr_from_stat(st: &rustix::fs::Stat) -> EchoAttr {
    let mode = st.st_mode as u32;
    let ft = rustix::fs::FileType::from_raw_mode(st.st_mode);
    EchoAttr {
        size: st.st_size.max(0) as u64,
        mtime_secs: st.st_mtime as i64,
        mtime_nanos: st.st_mtime_nsec.clamp(0, 999_999_999) as u32,
        mode,
        is_dir: ft == rustix::fs::FileType::Directory,
        is_symlink: ft == rustix::fs::FileType::Symlink,
    }
}

/// Handle a single `FsRequest` synchronously (runs inside `tokio::task::spawn_blocking`).
pub fn handle_request(roots: &[PathBuf], req: FsRequest) -> FsResponse {
    match req {
        FsRequest::Stat { path, follow_symlinks } => {
            let p = match if follow_symlinks { safe_path(roots, &path) } else { safe_path_nofollow(roots, &path) } {
                Ok(p) => p,
                Err(e) => return e,
            };
            let meta = if follow_symlinks { std::fs::metadata(&p) } else { std::fs::symlink_metadata(&p) };
            match meta {
                Ok(m) => FsResponse::Attr(attr_from_meta(&m)),
                Err(e) => io_err(e),
            }
        }
        FsRequest::ReadDirPlus { path, cursor, limit } => {
            let p = match safe_path(roots, &path) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let rd = match std::fs::read_dir(&p) {
                Ok(r) => r,
                Err(e) => return io_err(e),
            };
            let mut names: Vec<std::ffi::OsString> = rd.flatten().map(|e| e.file_name()).collect();
            let take = (limit as usize).clamp(1, 4000);
            if names.len() > take {
                names.sort_unstable();
            }
            let start = (cursor as usize).min(names.len());
            let end = (start + take).min(names.len());
            let dirfd = rustix::fs::open(
                &p,
                rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            )
            .ok();
            let mut entries = Vec::with_capacity(end - start);
            for name in &names[start..end] {
                let attr = if let Some(ref dfd) = dirfd {
                    match rustix::fs::statat(dfd, name.as_os_str(), rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                        Ok(st) => attr_from_stat(&st),
                        Err(_) => continue,
                    }
                } else {
                    match std::fs::symlink_metadata(p.join(name)) {
                        Ok(m) => attr_from_meta(&m),
                        Err(_) => continue,
                    }
                };
                entries.push(EchoDirEntry { name: name.to_string_lossy().into_owned(), attr });
            }
            let next_cursor = (end < names.len()).then_some(end as u32);
            FsResponse::DirEntries { entries, next_cursor }
        }
        FsRequest::ReadRange { path, offset, len } => {
            let p = match safe_path(roots, &path) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let f = match std::fs::File::open(&p) {
                Ok(f) => f,
                Err(e) => return io_err(e),
            };
            let want = (len as usize).min(1024 * 1024);
            let mut data = vec![0u8; want];
            match f.read_at(&mut data, offset) {
                Ok(n) => {
                    data.truncate(n);
                    FsResponse::Data { eof: n < want, data }
                }
                Err(e) => io_err(e),
            }
        }
        FsRequest::WriteRange { path, offset, data, truncate } => {
            let p = match safe_path(roots, &path) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let f = match std::fs::OpenOptions::new().write(true).create(true).truncate(truncate).open(&p) {
                Ok(f) => f,
                Err(e) => return io_err(e),
            };
            match f.write_all_at(&data, offset) {
                Ok(()) => FsResponse::Written(data.len() as u32),
                Err(e) => io_err(e),
            }
        }
        FsRequest::Create { path, exclusive } => {
            let p = match safe_path(roots, &path) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true);
            if exclusive {
                opts.create_new(true);
            } else {
                opts.create(true);
            }
            match opts.open(&p).and_then(|f| f.metadata()) {
                Ok(m) => FsResponse::Attr(attr_from_meta(&m)),
                Err(e) => io_err(e),
            }
        }
        FsRequest::Mkdir { path } => match safe_path(roots, &path).and_then(|p| std::fs::create_dir(&p).map_err(io_err)) {
            Ok(()) => FsResponse::Ok,
            Err(e) => e,
        },
        FsRequest::Rename { from, to, noreplace } => {
            let (a, b) = match (safe_path_nofollow(roots, &from), safe_path_nofollow(roots, &to)) {
                (Ok(a), Ok(b)) => (a, b),
                (Err(e), _) | (_, Err(e)) => return e,
            };
            if noreplace && std::fs::symlink_metadata(&b).is_ok() {
                return FsResponse::Err { errno: rustix::io::Errno::EXIST.raw_os_error(), message: "target exists".into() };
            }
            match std::fs::rename(a, b) {
                Ok(()) => FsResponse::Ok,
                Err(e) => io_err(e),
            }
        }
        FsRequest::Unlink { path, is_dir } => {
            let p = match safe_path_nofollow(roots, &path) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let res = if is_dir { std::fs::remove_dir(&p) } else { std::fs::remove_file(&p) };
            match res {
                Ok(()) => FsResponse::Ok,
                Err(e) => io_err(e),
            }
        }
        FsRequest::Truncate { path, size } => {
            let p = match safe_path(roots, &path) {
                Ok(p) => p,
                Err(e) => return e,
            };
            match std::fs::OpenOptions::new().write(true).open(&p).and_then(|f| f.set_len(size)) {
                Ok(()) => FsResponse::Ok,
                Err(e) => io_err(e),
            }
        }
        FsRequest::SetMtime { path, mtime_secs, mtime_nanos } => {
            let p = match safe_path(roots, &path) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let spec = rustix::fs::Timespec {
                tv_sec: mtime_secs.max(0) as _,
                tv_nsec: mtime_nanos.min(999_999_999) as _,
            };
            let ts = rustix::fs::Timestamps { last_access: spec, last_modification: spec };
            match rustix::fs::utimensat(rustix::fs::CWD, &p, &ts, rustix::fs::AtFlags::empty()) {
                Ok(()) => FsResponse::Ok,
                Err(e) => io_err(e.into()),
            }
        }
        FsRequest::StatFs { path } => {
            let p = match safe_path(roots, &path) {
                Ok(p) => p,
                Err(e) => return e,
            };
            match rustix::fs::statvfs(&p) {
                Ok(v) => {
                    let bs = v.f_frsize.max(v.f_bsize).max(1);
                    FsResponse::StatFs(EchoStatFs {
                        total_bytes: v.f_blocks.saturating_mul(bs),
                        free_bytes: v.f_bfree.saturating_mul(bs),
                        avail_bytes: v.f_bavail.saturating_mul(bs),
                        block_size: bs.min(u32::MAX as u64) as u32,
                    })
                }
                Err(e) => io_err(e.into()),
            }
        }
        FsRequest::Auth { .. } => FsResponse::Err {
            errno: rustix::io::Errno::ACCESS.raw_os_error(),
            message: "authentication must run on connection handshake".into(),
        },
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Serve incoming `FsReq` frames concurrently over `mux`.
pub async fn serve(roots: Arc<Vec<PathBuf>>, mux: FrameMux, mut incoming: mpsc::Receiver<Frame>) {
    let sem = Arc::new(tokio::sync::Semaphore::new(32));
    while let Some(frame) = incoming.recv().await {
        if frame.kind != FrameKind::FsReq {
            continue;
        }
        let Ok(permit) = sem.clone().acquire_owned().await else { break };
        let roots = roots.clone();
        let mux = mux.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let resp = match frame.decode_value::<FsRequest>() {
                Ok(req) => tokio::task::spawn_blocking(move || handle_request(&roots, req))
                    .await
                    .unwrap_or_else(|_| FsResponse::Err {
                        errno: rustix::io::Errno::IO.raw_os_error(),
                        message: "worker failed".into(),
                    }),
                Err(e) => FsResponse::Err {
                    errno: rustix::io::Errno::INVAL.raw_os_error(),
                    message: e.to_string(),
                },
            };
            if let Ok(reply) = Frame::encode_value(FrameKind::FsResp, frame.stream_id, &resp) {
                let _ = mux.send(reply).await;
            }
        });
    }
}

/// Persistent `EchoFS` server over `quinn` QUIC (replaces `russh` + `russh-sftp`).
///
/// Serves every `FsRequest` on its own 0-RTT-capable QUIC bidi stream so concurrent reads,
/// directory listings, and writes never head-of-line block each other.
pub struct QuicFsServer {
    port: u16,
    user: String,
    password: String,
    fingerprint: String,
    endpoint: quic::Endpoint,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    rt: Option<tokio::runtime::Runtime>,
}

fn load_or_create_quic_id(dir: &Path) -> Result<QuicIdentity, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let cert_path = dir.join("echofs-cert.der");
    let key_path = dir.join("echofs-key.der");
    if let (Ok(cert), Ok(key)) = (std::fs::read(&cert_path), std::fs::read(&key_path))
        && !cert.is_empty()
        && !key.is_empty()
    {
        return Ok(QuicIdentity::from_der(cert, key));
    }
    let id = QuicIdentity::generate("echoconnect-fs").map_err(|e| e.to_string())?;
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::write(&cert_path, id.cert_der.as_ref());
    if let Ok(mut f) = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&key_path) {
        use std::io::Write;
        let _ = f.write_all(&id.key_der);
    }
    Ok(id)
}

fn random_token() -> String {
    let mut b = [0u8; 16];
    let _ = getrandom::fill(&mut b);
    let mut s = String::with_capacity(32);
    for x in b {
        use std::fmt::Write;
        let _ = write!(&mut s, "{x:02x}");
    }
    s
}

impl QuicFsServer {
    pub fn start(roots: Vec<String>, state_dir: &Path) -> Result<Self, String> {
        let canonical_roots: Vec<PathBuf> = roots
            .into_iter()
            .filter_map(|r| std::fs::canonicalize(&r).ok().or_else(|| Some(PathBuf::from(r))))
            .collect();
        if canonical_roots.is_empty() {
            return Err("no roots to serve".into());
        }
        let id = load_or_create_quic_id(state_dir)?;
        let fingerprint = id.fingerprint.clone();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("echofs-quic")
            .build()
            .map_err(|e| e.to_string())?;
        let endpoint = rt
            .block_on(async { quic::bind_server("[::]:0".parse().unwrap(), &id).or_else(|_| quic::bind_server("0.0.0.0:0".parse().unwrap(), &id)) })
            .map_err(|e| format!("couldn't bind EchoFS QUIC endpoint: {e}"))?;
        let port = endpoint.local_addr().map_err(|e| e.to_string())?.port();
        let password = random_token();
        let expected_token = Arc::new(password.clone());
        let endpoint_task = endpoint.clone();
        let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
        let roots_arc = Arc::new(canonical_roots);
        rt.spawn(async move {
            let sem = Arc::new(tokio::sync::Semaphore::new(64));
            const AUTH_TIMEOUT: Duration = Duration::from_secs(5);
            const STREAM_READ_TIMEOUT: Duration = Duration::from_secs(15);
            loop {
                tokio::select! {
                    _ = &mut rx => break,
                    incoming = endpoint_task.accept() => {
                        let Some(incoming) = incoming else { break };
                        let roots = roots_arc.clone();
                        let sem = sem.clone();
                        let expected_token = expected_token.clone();
                        tokio::spawn(async move {
                            let Ok(Ok(conn)) = tokio::time::timeout(AUTH_TIMEOUT, incoming).await else { return };
                            // Authenticate the very first bidi stream before entering the concurrent
                            // RPC loop and before consuming any permit from the global worker semaphore.
                            let Ok(Ok((mut auth_send, mut auth_recv))) =
                                tokio::time::timeout(AUTH_TIMEOUT, conn.accept_bi()).await
                            else {
                                conn.close(1u32.into(), b"auth timeout");
                                return;
                            };
                            let Ok(Ok(auth_frame)) =
                                tokio::time::timeout(AUTH_TIMEOUT, quic::read_frame(&mut auth_recv)).await
                            else {
                                conn.close(1u32.into(), b"auth read timeout");
                                return;
                            };
                            if auth_frame.kind != FrameKind::FsReq {
                                conn.close(1u32.into(), b"unexpected frame");
                                return;
                            }
                            let (authed_ok, auth_resp) = match auth_frame.decode_value::<FsRequest>() {
                                Ok(FsRequest::Auth { token }) if ct_eq(token.as_bytes(), expected_token.as_bytes()) => {
                                    (true, FsResponse::Ok)
                                }
                                Ok(FsRequest::Auth { .. }) => (
                                    false,
                                    FsResponse::Err {
                                        errno: rustix::io::Errno::ACCESS.raw_os_error(),
                                        message: "authentication failed".into(),
                                    },
                                ),
                                Ok(_) => (
                                    false,
                                    FsResponse::Err {
                                        errno: rustix::io::Errno::ACCESS.raw_os_error(),
                                        message: "authentication required".into(),
                                    },
                                ),
                                Err(e) => (
                                    false,
                                    FsResponse::Err {
                                        errno: rustix::io::Errno::INVAL.raw_os_error(),
                                        message: e.to_string(),
                                    },
                                ),
                            };
                            if let Ok(reply) = Frame::encode_value(FrameKind::FsResp, auth_frame.stream_id, &auth_resp) {
                                let _ = quic::write_frame(&mut auth_send, &reply).await;
                                let _ = auth_send.finish();
                                if !authed_ok {
                                    // Allow the error frame to flush before closing the QUIC connection.
                                    let _ = tokio::time::timeout(Duration::from_millis(100), auth_send.stopped()).await;
                                }
                            }
                            if !authed_ok {
                                conn.close(1u32.into(), b"unauthorized");
                                return;
                            }
                            while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                                let Ok(permit) = sem.clone().acquire_owned().await else { break };
                                let roots = roots.clone();
                                tokio::spawn(async move {
                                    let _permit = permit;
                                    let Ok(Ok(frame)) =
                                        tokio::time::timeout(STREAM_READ_TIMEOUT, quic::read_frame(&mut recv)).await
                                    else {
                                        return;
                                    };
                                    if frame.kind != FrameKind::FsReq {
                                        return;
                                    }
                                    let resp = match frame.decode_value::<FsRequest>() {
                                        Ok(FsRequest::Auth { .. }) => FsResponse::Ok,
                                        Ok(req) => tokio::task::spawn_blocking(move || handle_request(&roots, req))
                                            .await
                                            .unwrap_or_else(|_| FsResponse::Err {
                                                errno: rustix::io::Errno::IO.raw_os_error(),
                                                message: "worker failed".into(),
                                            }),
                                        Err(e) => FsResponse::Err {
                                            errno: rustix::io::Errno::INVAL.raw_os_error(),
                                            message: e.to_string(),
                                        },
                                    };
                                    let reply = Frame::encode_value(FrameKind::FsResp, frame.stream_id, &resp).or_else(|e| {
                                        Frame::encode_value(
                                            FrameKind::FsResp,
                                            frame.stream_id,
                                            &FsResponse::Err {
                                                errno: rustix::io::Errno::MSGSIZE.raw_os_error(),
                                                message: e.to_string(),
                                            },
                                        )
                                    });
                                    if let Ok(reply) = reply {
                                        let _ = quic::write_frame(&mut send, &reply).await;
                                        let _ = send.finish();
                                    }
                                });
                            }
                        });
                    }
                }
            }
            endpoint_task.close(0u32.into(), b"shutdown");
        });
        Ok(Self {
            port,
            user: "echofs".into(),
            password,
            fingerprint,
            endpoint,
            shutdown: Some(tx),
            rt: Some(rt),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn user(&self) -> &str {
        &self.user
    }

    pub fn password(&self) -> &str {
        &self.password
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
}

impl Drop for QuicFsServer {
    fn drop(&mut self) {
        self.endpoint.close(0u32.into(), b"shutdown");
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}
