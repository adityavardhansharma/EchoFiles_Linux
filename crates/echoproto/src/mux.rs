//! Single-connection bidirectional frame multiplexer for EchoProto v1.
//!
//! Multiplexes concurrent RPC streams (`FsReq`/`FsResp`, `MediaReq`/`MediaResp`,
//! `TransferChunk`, and pushed `FsInvalidate`) over one authenticated stream without
//! per-transfer ephemeral ports or head-of-line request serialization.

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use bytes::BytesMut;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

use crate::{Frame, FrameKind};

/// Handle to a multiplexed EchoProto connection. Cheaply cloneable and `Send + Sync`.
#[derive(Clone)]
pub struct FrameMux {
    tx: mpsc::Sender<Frame>,
    pending: Arc<Mutex<HashMap<u32, oneshot::Sender<Frame>>>>,
    next_stream: Arc<AtomicU32>,
}

impl FrameMux {
    /// Start background reader & writer tasks over `io`.
    ///
    /// Incoming frames that do not match an in-flight RPC `stream_id` (for example server-side
    /// requests or pushed `FsInvalidate` frames) are delivered to the returned `mpsc::Receiver`.
    pub fn spawn<S>(io: S) -> (Self, mpsc::Receiver<Frame>)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (mut reader, mut writer) = tokio::io::split(io);
        let (out_tx, mut out_rx) = mpsc::channel::<Frame>(256);
        let (in_tx, in_rx) = mpsc::channel::<Frame>(256);
        let pending: Arc<Mutex<HashMap<u32, oneshot::Sender<Frame>>>> = Arc::new(Mutex::new(HashMap::new()));

        // Writer task: drains outbound frames and batches coalesced writes into a single buffer.
        tokio::spawn(async move {
            let mut buf = BytesMut::with_capacity(64 * 1024);
            while let Some(first) = out_rx.recv().await {
                buf.clear();
                if first.write_into(&mut buf).is_err() {
                    continue;
                }
                // Coalesce any immediately queued frames into one syscall!
                while buf.len() < 256 * 1024 {
                    match out_rx.try_recv() {
                        Ok(f) => {
                            let _ = f.write_into(&mut buf);
                        }
                        Err(_) => break,
                    }
                }
                if writer.write_all(&buf).await.is_err() {
                    break;
                }
                if writer.flush().await.is_err() {
                    break;
                }
            }
        });

        // Reader task: parses binary frames and dispatches either to a waiting RPC caller or `in_tx`.
        let pending_reader = pending.clone();
        tokio::spawn(async move {
            let mut buf = BytesMut::with_capacity(64 * 1024);
            loop {
                match Frame::decode_from(&mut buf) {
                    Ok(Some(frame)) => {
                        let waiter = if matches!(frame.kind, FrameKind::FsResp | FrameKind::MediaResp | FrameKind::Pong) {
                            pending_reader.lock().unwrap().remove(&frame.stream_id)
                        } else {
                            None
                        };
                        if let Some(tx) = waiter {
                            let _ = tx.send(frame);
                        } else if in_tx.send(frame).await.is_err() {
                            break;
                        }
                    }
                    Ok(None) => match reader.read_buf(&mut buf).await {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(_) => break,
                    },
                    Err(_) => break,
                }
            }
            // Fail all remaining in-flight RPCs promptly when the connection drops.
            pending_reader.lock().unwrap().clear();
        });

        (
            Self {
                tx: out_tx,
                pending,
                next_stream: Arc::new(AtomicU32::new(1)),
            },
            in_rx,
        )
    }

    /// Allocate a fresh non-zero stream ID.
    pub fn alloc_stream(&self) -> u32 {
        loop {
            let id = self.next_stream.fetch_add(1, Ordering::Relaxed);
            if id != 0 {
                return id;
            }
        }
    }

    /// Send a one-way frame (or reply matching an incoming `stream_id`).
    pub async fn send(&self, frame: Frame) -> io::Result<()> {
        self.tx.send(frame).await.map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "EchoProto mux closed"))
    }

    /// Perform an asynchronous request/response RPC over a fresh stream ID.
    pub async fn call(&self, kind: FrameKind, payload: bytes::Bytes) -> io::Result<Frame> {
        let stream_id = self.alloc_stream();
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(stream_id, tx);
        if let Err(e) = self.send(Frame::new(kind, stream_id, payload)).await {
            self.pending.lock().unwrap().remove(&stream_id);
            return Err(e);
        }
        rx.await.map_err(|_| io::Error::new(io::ErrorKind::ConnectionReset, "EchoProto peer disconnected"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{EchoAttr, FsRequest, FsResponse};

    #[tokio::test]
    async fn concurrent_multiplexed_rpcs() {
        let (a, b) = tokio::io::duplex(256 * 1024);
        let (client, _client_push) = FrameMux::spawn(a);
        let (server, mut server_in) = FrameMux::spawn(b);

        // EchoFS responder task.
        tokio::spawn(async move {
            while let Some(frame) = server_in.recv().await {
                if frame.kind == FrameKind::FsReq {
                    let req: FsRequest = frame.decode_value().unwrap();
                    let size = match req {
                        FsRequest::Stat { path, .. } => path.len() as u64,
                        _ => 0,
                    };
                    let resp = FsResponse::Attr(EchoAttr {
                        size,
                        mtime_secs: 42,
                        mtime_nanos: 0,
                        mode: 0o100644,
                        is_dir: false,
                        is_symlink: false,
                    });
                    let out = Frame::encode_value(FrameKind::FsResp, frame.stream_id, &resp).unwrap();
                    let _ = server.send(out).await;
                }
            }
        });

        let mut handles = Vec::new();
        for i in 0..32u32 {
            let c = client.clone();
            handles.push(tokio::spawn(async move {
                let path = format!("DCIM/photo_{i:04}.jpg");
                let req = Frame::encode_value(FrameKind::FsReq, 0, &FsRequest::Stat { path: path.clone(), follow_symlinks: true }).unwrap();
                let reply = c.call(FrameKind::FsReq, req.payload).await.unwrap();
                let resp: FsResponse = reply.decode_value().unwrap();
                match resp {
                    FsResponse::Attr(a) => assert_eq!(a.size, path.len() as u64),
                    other => panic!("unexpected response: {other:?}"),
                }
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
    }
}
