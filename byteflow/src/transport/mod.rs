//! Reference host I/O for remote Atomic Hop frames — **not** a cluster protocol.
//!
//! Byteflow already defines [`encode_frame`] / [`crate::decode_frame`] and
//! [`crate::Runtime::deliver_frame`]. This module adds a copy-friendly **length-prefixed
//! wire envelope** and small TCP/UDP helpers with **bounded outbound queues**
//! so a slow socket applies backpressure to [`DistributionBridge`] drains.
//!
//! The embedder still owns routing (`OutboundHop::node`), TLS, auth, and
//! retries. See [`crate::docs::remote_transport`].

// Docs ratchet: public items here predate `missing_docs`. Delete this
// allow once they are documented; new files get the lint by default.
#![allow(missing_docs)]

pub mod router;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::encode_frame;
use crate::scheduler::{DistributionBridge, RemoteFrameError};

fn transport_info(msg: impl std::fmt::Display) {
    crate::log::info(format_args!("transport: {msg}"));
}

fn transport_debug(msg: impl std::fmt::Display) {
    crate::log::debug(format_args!("transport: {msg}"));
}

/// Default cap on one length-prefixed payload (typical mailbox byte budget).
pub const DEFAULT_MAX_WIRE_BYTES: u32 = 4 * 1024 * 1024;

const WIRE_MAGIC: [u8; 4] = *b"BFT1";
const WIRE_VERSION: u8 = 1;

/// Why host transport refused or failed an operation.
#[derive(Debug)]
pub enum TransportError {
    Io(std::io::Error),
    Truncated,
    BadMagic,
    BadVersion,
    FrameTooLarge {
        len: u32,
        max: u32,
    },
    TrailingData,
    InvalidConfig(&'static str),
    /// [`NodeRouter::resolve`] has no peer for this host-defined node id.
    UnknownNode {
        node: u64,
    },
    Deliver(RemoteFrameError),
    ThreadJoin,
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "transport io: {e}"),
            Self::Truncated => f.write_str("transport frame truncated"),
            Self::BadMagic => f.write_str("transport bad magic"),
            Self::BadVersion => f.write_str("transport bad version"),
            Self::FrameTooLarge { len, max } => {
                write!(f, "transport frame {len} bytes exceeds max {max}")
            }
            Self::TrailingData => f.write_str("transport frame trailing data"),
            Self::InvalidConfig(msg) => write!(f, "transport config: {msg}"),
            Self::UnknownNode { node } => write!(f, "transport unknown node id {node}"),
            Self::Deliver(e) => write!(f, "deliver_frame: {e}"),
            Self::ThreadJoin => f.write_str("transport thread panicked"),
        }
    }
}

impl std::error::Error for TransportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Deliver(e) => Some(e),
            _ => None,
        }
    }
}

fn check_max_wire(max_wire_bytes: u32) -> Result<(), TransportError> {
    if max_wire_bytes == 0 {
        return Err(TransportError::InvalidConfig(
            "max_wire_bytes must be at least 1",
        ));
    }
    Ok(())
}

impl From<std::io::Error> for TransportError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Default TCP socket read/write timeout for reference transport helpers.
pub const DEFAULT_SOCKET_TIMEOUT: Duration = Duration::from_secs(30);

/// Configuration for [`spawn_tcp_outbound`].
#[derive(Clone, Debug)]
pub struct TcpOutboundConfig {
    /// Bounded queue between bridge drain and the TCP writer (backpressure).
    pub queue_capacity: usize,
    pub max_wire_bytes: u32,
    /// How long [`DistributionBridge::recv_timeout`] waits when the queue is empty.
    pub bridge_poll: Duration,
    pub connect_timeout: Duration,
    /// Applied via [`TcpStream::set_read_timeout`] after connect.
    pub read_timeout: Option<Duration>,
    /// Applied via [`TcpStream::set_write_timeout`] after connect.
    pub write_timeout: Option<Duration>,
}

impl Default for TcpOutboundConfig {
    fn default() -> Self {
        Self {
            queue_capacity: 256,
            max_wire_bytes: DEFAULT_MAX_WIRE_BYTES,
            bridge_poll: Duration::from_millis(50),
            connect_timeout: Duration::from_secs(5),
            read_timeout: Some(DEFAULT_SOCKET_TIMEOUT),
            write_timeout: Some(DEFAULT_SOCKET_TIMEOUT),
        }
    }
}

/// Stops [`spawn_tcp_outbound`] and joins its worker threads.
pub struct TcpOutboundHandle {
    stop: Arc<AtomicBool>,
    joins: Vec<JoinHandle<()>>,
    wire_pending: Arc<AtomicUsize>,
}

impl TcpOutboundHandle {
    /// Frames queued for the TCP writer but not yet written.
    pub fn wire_pending(&self) -> usize {
        self.wire_pending.load(Ordering::Acquire)
    }

    /// Poll until [`Self::wire_pending`] is zero or `timeout` elapses.
    pub fn wait_wire_drained(&self, timeout: Duration) -> Result<(), TransportError> {
        let deadline = Instant::now() + timeout;
        while self.wire_pending.load(Ordering::Acquire) > 0 {
            if Instant::now() >= deadline {
                return Err(TransportError::InvalidConfig("wire queue drain timed out"));
            }
            thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    pub fn stop(self) -> Result<(), TransportError> {
        self.stop.store(true, Ordering::Relaxed);
        for join in self.joins {
            join.join().map_err(|_| TransportError::ThreadJoin)?;
        }
        Ok(())
    }
}

const SESSION_DRAIN: Duration = Duration::from_secs(5);

/// Drains `bridge`, encodes each [`crate::OutboundHop`], and writes length-prefixed
/// frames to `peer`. When the outbound queue is full, the pump **blocks**, so
/// [`DistributionBridge`] fills and bytecode `SendRemote` eventually fails closed.
///
/// Same as [`spawn_tcp_outbound_routed`] with [`FixedPeerRouter`] (ignores hop node id).
pub fn spawn_tcp_outbound(
    bridge: Arc<DistributionBridge>,
    peer: SocketAddr,
    config: TcpOutboundConfig,
) -> Result<TcpOutboundHandle, TransportError> {
    spawn_tcp_outbound_routed(bridge, Arc::new(router::FixedPeerRouter(peer)), config)
}

/// Drains `bridge`, resolves each hop's [`crate::OutboundHop::node`] through `router`, and
/// writes length-prefixed frames to the matching TCP peer.
///
/// When routing or `encode_frame` fails, the pump stops fail-closed (same as the
/// single-peer outbound). Unknown node ids surface as [`TransportError::UnknownNode`]
/// on the pump thread via logs; the hop is not retried automatically.
pub fn spawn_tcp_outbound_routed(
    bridge: Arc<DistributionBridge>,
    router: Arc<dyn router::NodeRouter>,
    config: TcpOutboundConfig,
) -> Result<TcpOutboundHandle, TransportError> {
    check_max_wire(config.max_wire_bytes)?;
    if config.queue_capacity == 0 {
        return Err(TransportError::InvalidConfig(
            "queue_capacity must be at least 1",
        ));
    }
    let stop = Arc::new(AtomicBool::new(false));
    let stop_writer = Arc::clone(&stop);
    let stop_pump = Arc::clone(&stop);
    let (wire_tx, wire_rx) = sync_channel(config.queue_capacity);
    let wire_pending = Arc::new(AtomicUsize::new(0));
    let pending_pump = Arc::clone(&wire_pending);
    let pending_writer = Arc::clone(&wire_pending);
    let max_wire = config.max_wire_bytes;
    let connect_timeout = config.connect_timeout;
    let read_timeout = config.read_timeout;
    let write_timeout = config.write_timeout;

    let writer = thread::Builder::new()
        .name("byteflow-tcp-out".into())
        .spawn(move || {
            let _ = run_tcp_routed_writer(
                connect_timeout,
                read_timeout,
                write_timeout,
                max_wire,
                wire_rx,
                stop_writer,
                pending_writer,
            );
        })
        .map_err(TransportError::Io)?;

    let bridge_poll = config.bridge_poll;
    let pump = thread::Builder::new()
        .name("byteflow-bridge-pump".into())
        .spawn(move || {
            pump_bridge_to_routed_channel(
                &bridge,
                router,
                wire_tx,
                bridge_poll,
                stop_pump,
                pending_pump,
            );
        })
        .map_err(TransportError::Io)?;

    Ok(TcpOutboundHandle {
        stop,
        joins: vec![pump, writer],
        wire_pending,
    })
}

fn pump_bridge_to_routed_channel(
    bridge: &DistributionBridge,
    router: Arc<dyn router::NodeRouter>,
    wire_tx: SyncSender<(SocketAddr, Vec<u8>)>,
    poll: Duration,
    stop: Arc<AtomicBool>,
    wire_pending: Arc<AtomicUsize>,
) {
    while !stop.load(Ordering::Relaxed) {
        match bridge.recv_timeout(poll) {
            Ok(Some(hop)) => {
                let peer = match router::resolve_hop_peer(&hop, router.as_ref()) {
                    Ok(p) => p,
                    Err(e) => {
                        transport_info(format_args!(
                            "node resolve failed; stopping outbound pump: {e}"
                        ));
                        break;
                    }
                };
                match encode_frame(&hop) {
                    Ok(bytes) => match wire_tx.send((peer, bytes)) {
                        Ok(()) => {
                            wire_pending.fetch_add(1, Ordering::Release);
                        }
                        Err(_) => break,
                    },
                    Err(e) => {
                        transport_info(format_args!(
                            "encode_frame failed; stopping outbound pump: {e}"
                        ));
                        break;
                    }
                }
            }
            Ok(None) => {}
            Err(e) => {
                transport_info(format_args!("bridge recv failed: {e}"));
                break;
            }
        }
    }
}

fn run_tcp_routed_writer(
    connect_timeout: Duration,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
    max_wire: u32,
    wire_rx: std::sync::mpsc::Receiver<(SocketAddr, Vec<u8>)>,
    stop: Arc<AtomicBool>,
    wire_pending: Arc<AtomicUsize>,
) -> Result<(), TransportError> {
    let mut retry_frame: Option<(SocketAddr, Vec<u8>)> = None;
    let mut stream: Option<TcpStream> = None;
    let mut connected_peer: Option<SocketAddr> = None;

    while !stop.load(Ordering::Relaxed) {
        let (peer, bytes) = if let Some(frame) = retry_frame.take() {
            frame
        } else {
            match wire_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(item) => item,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            }
        };

        if connected_peer != Some(peer) || stream.is_none() {
            stream = None;
            connected_peer = None;
            match TcpStream::connect_timeout(&peer, connect_timeout) {
                Ok(s) => {
                    if s.set_nodelay(true).is_ok()
                        && apply_socket_timeouts(&s, read_timeout, write_timeout).is_ok()
                    {
                        connected_peer = Some(peer);
                        stream = Some(s);
                    } else {
                        retry_frame = Some((peer, bytes));
                        thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                }
                Err(e) => {
                    transport_debug(format_args!("connect {peer} failed: {e}"));
                    retry_frame = Some((peer, bytes));
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }
            }
        }

        let Some(active) = stream.as_mut() else {
            retry_frame = Some((peer, bytes));
            continue;
        };

        if let Err(e) = write_wire_frame(active, &bytes, max_wire) {
            transport_info(format_args!("write to {peer} failed: {e}"));
            retry_frame = Some((peer, bytes));
            stream = None;
            connected_peer = None;
            continue;
        }
        wire_pending.fetch_sub(1, Ordering::Release);
    }
    Ok(())
}

fn apply_socket_timeouts(
    stream: &TcpStream,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
) -> Result<(), TransportError> {
    stream.set_read_timeout(read_timeout)?;
    stream.set_write_timeout(write_timeout)?;
    Ok(())
}

/// Poll until [`DistributionBridge::try_recv`] returns `None` or `timeout` elapses.
///
/// Use after the sending runtime has finished bytecode work so the outbound
/// pump can encode and queue wire frames before [`TcpOutboundHandle::stop`].
pub fn wait_bridge_drained(
    bridge: &DistributionBridge,
    timeout: Duration,
) -> Result<(), TransportError> {
    let deadline = Instant::now() + timeout;
    loop {
        match bridge.try_recv() {
            Ok(None) => return Ok(()),
            Ok(Some(_)) => {}
            Err(_) => {
                return Err(TransportError::InvalidConfig(
                    "distribution bridge unavailable",
                ));
            }
        }
        if Instant::now() >= deadline {
            return Err(TransportError::InvalidConfig("bridge drain timed out"));
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Configuration for [`spawn_tcp_inbound`].
#[derive(Clone, Debug)]
pub struct TcpInboundConfig {
    pub max_wire_bytes: u32,
    /// Concurrent TCP session threads. `0` means no limit.
    pub max_sessions: usize,
    /// Applied via [`TcpStream::set_read_timeout`] on each accepted session.
    pub read_timeout: Option<Duration>,
    /// Applied via [`TcpStream::set_write_timeout`] on each accepted session.
    pub write_timeout: Option<Duration>,
}

impl Default for TcpInboundConfig {
    fn default() -> Self {
        Self {
            max_wire_bytes: DEFAULT_MAX_WIRE_BYTES,
            max_sessions: 64,
            read_timeout: Some(DEFAULT_SOCKET_TIMEOUT),
            write_timeout: Some(DEFAULT_SOCKET_TIMEOUT),
        }
    }
}

/// Accepts TCP connections and delivers each wire frame through `deliver`.
///
/// [`spawn_tcp_inbound`] sets the listener non-blocking before the accept
/// thread starts. A blocking `accept` would ignore [`TcpInboundHandle::stop`]
/// until the next connection.
pub struct TcpInboundHandle {
    stop: Arc<AtomicBool>,
    join: JoinHandle<()>,
    active_sessions: Arc<AtomicUsize>,
    registry: Arc<SessionRegistry>,
}

impl TcpInboundHandle {
    /// Signal stop, **shutdown every live session socket**, join the accept
    /// thread, then wait for session threads to exit (at most 5 seconds).
    pub fn stop(self) -> Result<(), TransportError> {
        self.stop.store(true, Ordering::Relaxed);
        self.registry.shutdown_all();
        self.join.join().map_err(|_| TransportError::ThreadJoin)?;
        let deadline = Instant::now() + SESSION_DRAIN;
        while self.active_sessions.load(Ordering::Acquire) > 0 {
            if Instant::now() >= deadline {
                return Err(TransportError::InvalidConfig(
                    "inbound sessions did not finish",
                ));
            }
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }
}

/// Accept length-prefixed frames and pass each payload to `deliver`.
///
/// Sets `listener` non-blocking before the accept thread starts.
/// [`TransportError::Io`] if that fails; no thread is spawned. A blocking
/// listener would ignore [`TcpInboundHandle::stop`] until the next connection.
pub fn spawn_tcp_inbound<F>(
    listener: TcpListener,
    deliver: Arc<F>,
    config: TcpInboundConfig,
) -> Result<TcpInboundHandle, TransportError>
where
    F: Fn(&[u8]) -> Result<(), RemoteFrameError> + Send + Sync + 'static,
{
    check_max_wire(config.max_wire_bytes)?;
    // Fail before spawning. If this is ignored, `stop` cannot interrupt
    // `accept` and shutdown waits on the next peer.
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_accept = Arc::clone(&stop);
    let active_sessions = Arc::new(AtomicUsize::new(0));
    let sessions_accept = Arc::clone(&active_sessions);
    let registry = Arc::new(SessionRegistry::new());
    let registry_accept = Arc::clone(&registry);
    let max_wire = config.max_wire_bytes;
    let max_sessions = config.max_sessions;
    let read_timeout = config.read_timeout;
    let write_timeout = config.write_timeout;
    let join = thread::Builder::new()
        .name("byteflow-tcp-in".into())
        .spawn(move || {
            accept_inbound_loop(
                listener,
                deliver,
                InboundLoopState {
                    max_wire,
                    max_sessions,
                    read_timeout,
                    write_timeout,
                    stop: stop_accept,
                    active_sessions: sessions_accept,
                    registry: registry_accept,
                },
            );
        })
        .map_err(TransportError::Io)?;
    Ok(TcpInboundHandle {
        stop,
        join,
        active_sessions,
        registry,
    })
}

struct InboundLoopState {
    max_wire: u32,
    max_sessions: usize,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
    stop: Arc<AtomicBool>,
    active_sessions: Arc<AtomicUsize>,
    registry: Arc<SessionRegistry>,
}

fn accept_inbound_loop<F>(listener: TcpListener, deliver: Arc<F>, state: InboundLoopState)
where
    F: Fn(&[u8]) -> Result<(), RemoteFrameError> + Send + Sync + 'static,
{
    let InboundLoopState {
        max_wire,
        max_sessions,
        read_timeout,
        write_timeout,
        stop,
        active_sessions,
        registry,
    } = state;
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, peer)) => {
                let deliver = Arc::clone(&deliver);
                let sessions = Arc::clone(&active_sessions);
                let registry = Arc::clone(&registry);
                let stop_session = Arc::clone(&stop);
                let Ok(guard) = SessionGuard::try_start(sessions, max_sessions) else {
                    transport_info(format_args!(
                        "inbound session limit ({max_sessions}) reached; refusing {peer}"
                    ));
                    let _ = stream.shutdown(Shutdown::Both);
                    continue;
                };
                if apply_socket_timeouts(&stream, read_timeout, write_timeout).is_err() {
                    transport_info(format_args!("inbound {peer}: set socket timeouts failed"));
                    let _ = stream.shutdown(Shutdown::Both);
                    continue;
                }
                let Some(session_id) = registry.register(&stream) else {
                    transport_info(format_args!("inbound {peer}: session registry failed"));
                    let _ = stream.shutdown(Shutdown::Both);
                    continue;
                };
                let registry_session = Arc::clone(&registry);
                if thread::Builder::new()
                    .name("byteflow-tcp-session".into())
                    .spawn(move || {
                        let _guard = guard;
                        let _reg = SessionRegistration {
                            id: session_id,
                            registry: registry_session,
                        };
                        if let Err(e) =
                            serve_tcp_connection(stream, &*deliver, max_wire, stop_session)
                        {
                            transport_info(format_args!("session from {peer} ended: {e}"));
                        }
                    })
                    .is_err()
                {
                    registry.unregister(session_id);
                    transport_info("inbound session thread spawn failed");
                    continue;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// Cloned peer sockets so [`TcpInboundHandle::stop`] can unblock `read_exact`.
struct SessionRegistry {
    next_id: AtomicUsize,
    sockets: Mutex<HashMap<usize, TcpStream>>,
}

impl SessionRegistry {
    fn new() -> Self {
        Self {
            next_id: AtomicUsize::new(1),
            sockets: Mutex::new(HashMap::new()),
        }
    }

    fn register(&self, stream: &TcpStream) -> Option<usize> {
        let clone = stream.try_clone().ok()?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.sockets.lock().ok()?.insert(id, clone);
        Some(id)
    }

    fn unregister(&self, id: usize) {
        if let Ok(mut g) = self.sockets.lock() {
            g.remove(&id);
        }
    }

    fn shutdown_all(&self) {
        let Ok(mut g) = self.sockets.lock() else {
            return;
        };
        for (_, sock) in g.drain() {
            let _ = sock.shutdown(Shutdown::Both);
        }
    }
}

struct SessionRegistration {
    id: usize,
    registry: Arc<SessionRegistry>,
}

impl Drop for SessionRegistration {
    fn drop(&mut self) {
        self.registry.unregister(self.id);
    }
}

struct SessionGuard(Arc<AtomicUsize>);

impl SessionGuard {
    fn try_start(active: Arc<AtomicUsize>, max_sessions: usize) -> Result<Self, ()> {
        if max_sessions == 0 {
            active.fetch_add(1, Ordering::Relaxed);
            return Ok(Self(active));
        }
        loop {
            let current = active.load(Ordering::Acquire);
            if current >= max_sessions {
                return Err(());
            }
            if active
                .compare_exchange_weak(current, current + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Ok(Self(active));
            }
        }
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

fn serve_tcp_connection<F>(
    mut stream: TcpStream,
    deliver: &F,
    max_wire: u32,
    stop: Arc<AtomicBool>,
) -> Result<(), TransportError>
where
    F: Fn(&[u8]) -> Result<(), RemoteFrameError>,
{
    while !stop.load(Ordering::Relaxed) {
        let frame = match read_wire_frame(&mut stream, max_wire) {
            Ok(f) => f,
            Err(TransportError::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::WouldBlock
                ) =>
            {
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        if let Err(e) = deliver(&frame) {
            transport_info(format_args!("deliver_frame failed: {e}"));
            return Err(TransportError::Deliver(e));
        }
    }
    Ok(())
}

/// One datagram carries exactly one wire frame (`BFT1` header + BFH1 body).
pub fn send_wire_frame_udp(
    sock: &UdpSocket,
    addr: SocketAddr,
    bfh1_payload: &[u8],
    max_wire_bytes: u32,
) -> Result<(), TransportError> {
    let wire = encode_wire_bytes(bfh1_payload, max_wire_bytes)?;
    sock.send_to(&wire, addr)?;
    Ok(())
}

/// Reads one datagram wire frame. Returns the inner BFH1 bytes and the sender.
pub fn recv_wire_frame_udp(
    sock: &UdpSocket,
    buf: &mut [u8],
    max_wire_bytes: u32,
) -> Result<(Vec<u8>, SocketAddr), TransportError> {
    let (n, from) = sock.recv_from(buf)?;
    decode_wire_bytes(&buf[..n], max_wire_bytes).map(|inner| (inner.to_vec(), from))
}

/// Write `BFT1 | u8 ver | u32 le len | payload` where `payload` is an [`encode_frame`] blob.
pub fn write_wire_frame(
    writer: &mut impl Write,
    bfh1_payload: &[u8],
    max_wire_bytes: u32,
) -> Result<(), TransportError> {
    let wire = encode_wire_bytes(bfh1_payload, max_wire_bytes)?;
    writer.write_all(&wire)?;
    Ok(())
}

/// Read one length-prefixed frame and return the inner BFH1 bytes.
pub fn read_wire_frame(
    reader: &mut impl Read,
    max_wire_bytes: u32,
) -> Result<Vec<u8>, TransportError> {
    let mut header = [0u8; 9];
    read_exact(reader, &mut header)?;
    let len = wire_payload_len(&header, max_wire_bytes)?;
    if len == 0 {
        return Err(TransportError::InvalidConfig("empty remote hop payload"));
    }
    let mut body = vec![0u8; len as usize];
    read_exact(reader, &mut body)?;
    Ok(body)
}

pub use router::{resolve_hop_peer, FixedPeerRouter, NodeRouter, StaticNodeRouter};

fn encode_wire_bytes(bfh1_payload: &[u8], max_wire_bytes: u32) -> Result<Vec<u8>, TransportError> {
    let len = u32::try_from(bfh1_payload.len()).map_err(|_| TransportError::FrameTooLarge {
        len: u32::MAX,
        max: max_wire_bytes,
    })?;
    if len > max_wire_bytes {
        return Err(TransportError::FrameTooLarge {
            len,
            max: max_wire_bytes,
        });
    }
    let mut out = Vec::with_capacity(9 + bfh1_payload.len());
    out.extend_from_slice(&WIRE_MAGIC);
    out.push(WIRE_VERSION);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(bfh1_payload);
    Ok(out)
}

fn decode_wire_bytes(wire: &[u8], max_wire_bytes: u32) -> Result<&[u8], TransportError> {
    let len = wire_payload_len(wire, max_wire_bytes)?;
    let body_start = 9usize;
    let body_end = body_start
        .checked_add(len as usize)
        .ok_or(TransportError::Truncated)?;
    if body_end > wire.len() {
        return Err(TransportError::Truncated);
    }
    if body_end < wire.len() {
        return Err(TransportError::TrailingData);
    }
    Ok(&wire[body_start..body_end])
}

fn wire_payload_len(header: &[u8], max_wire_bytes: u32) -> Result<u32, TransportError> {
    if header.len() < 9 {
        return Err(TransportError::Truncated);
    }
    if header[..4] != WIRE_MAGIC {
        return Err(TransportError::BadMagic);
    }
    if header[4] != WIRE_VERSION {
        return Err(TransportError::BadVersion);
    }
    let len = u32::from_le_bytes([header[5], header[6], header[7], header[8]]);
    if len > max_wire_bytes {
        return Err(TransportError::FrameTooLarge {
            len,
            max: max_wire_bytes,
        });
    }
    Ok(len)
}

fn read_exact(reader: &mut impl Read, buf: &mut [u8]) -> Result<(), TransportError> {
    reader.read_exact(buf)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn wire_round_trips_bfh1_payload() -> Result<(), TransportError> {
        let inner = b"BFH1-payload-bytes".to_vec();
        let mut buf = Vec::new();
        write_wire_frame(&mut buf, &inner, DEFAULT_MAX_WIRE_BYTES)?;
        let mut cursor = Cursor::new(buf);
        let back = read_wire_frame(&mut cursor, DEFAULT_MAX_WIRE_BYTES)?;
        if back != inner {
            return Err(TransportError::InvalidConfig("round trip mismatch"));
        }
        Ok(())
    }

    #[test]
    fn wire_rejects_oversized_length_prefix() {
        let mut wire = Vec::new();
        wire.extend_from_slice(&WIRE_MAGIC);
        wire.push(WIRE_VERSION);
        wire.extend_from_slice(&(DEFAULT_MAX_WIRE_BYTES + 1).to_le_bytes());
        assert!(matches!(
            decode_wire_bytes(&wire, DEFAULT_MAX_WIRE_BYTES),
            Err(TransportError::FrameTooLarge { .. })
        ));
    }

    #[test]
    fn wire_rejects_trailing_bytes() -> Result<(), TransportError> {
        let inner = b"hop";
        let mut wire = encode_wire_bytes(inner, DEFAULT_MAX_WIRE_BYTES)?;
        wire.push(0);
        assert!(matches!(
            decode_wire_bytes(&wire, DEFAULT_MAX_WIRE_BYTES),
            Err(TransportError::TrailingData)
        ));
        Ok(())
    }

    #[test]
    fn session_limit_rejects_when_full() {
        let active = Arc::new(AtomicUsize::new(0));
        let first = match SessionGuard::try_start(Arc::clone(&active), 1) {
            Ok(guard) => guard,
            Err(()) => panic!("first slot"),
        };
        assert!(SessionGuard::try_start(active, 1).is_err());
        drop(first);
    }
}
