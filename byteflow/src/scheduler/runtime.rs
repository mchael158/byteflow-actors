//! The [`Runtime`]: M:N scheduler state shared by workers, host-facing
//! spawn/send/deliver entry points, and shutdown.
//!
//! Split by concern: [`config`] (tunables), `control` (capabilities,
//! monitors, links, names, admin, shutdown), `spawn` (the spawn path and
//! [`RuntimeSpawner`]).

// Docs ratchet: public items here predate `missing_docs`. Delete this
// allow once they are documented; new files get the lint by default.
#![allow(missing_docs)]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use crate::bytecode::{Cap, CapRights, CapTarget, Chunk, NativeMask, Value};
use crate::vm::{NativeGate, NativeTable, Vm};

use super::directory::Directory;
use super::error::{RuntimeError, SpawnError};
use super::finalize::finalize_flow;
use super::handle::FlowHandle;
use super::mailbox::{Delivery, Mailbox, MailboxConfig, MailboxFullReason};
use super::metrics::{RuntimeMetrics, RuntimeMetricsSnapshot, RuntimeSnapshot};
use super::monitor::FlowExitReason;
use super::process::{Flow, FlowId, FlowOutcome};
use super::runqueue::{Injector, Stealer, Worker as LocalDeque};
use super::supervisor::SupervisorLink;
use super::timer::TimerWheel;
use super::worker;
use crate::bytecode::RestartPolicy;

mod config;
mod control;
mod spawn;
#[cfg(test)]
mod tests;

#[cfg(feature = "jit")]
pub use self::config::JitConfig;
pub use self::config::{RootAuthorityPolicy, RuntimeConfig, DEFAULT_QUANTUM};
#[cfg(test)]
use self::spawn::bytecode_spawn_arity;
pub use self::spawn::RuntimeSpawner;
pub(crate) use self::spawn::{spawn_on, BytecodeSpawn};

/// State shared by every worker thread and the timer thread. Everything in
/// here is either internally synchronized (`Injector`, `Directory`,
/// `CapTable`, `TimerWheel`, the `RuntimeMetrics` atomics) or immutable after
/// construction (`stealers`, `quantum`) — there is no top-level lock
/// covering the whole runtime, by design: a global lock is exactly what an
/// M:N scheduler exists to avoid.
pub(crate) struct Shared {
    pub(crate) injector: Injector<Box<Flow>>,
    pub(crate) stealers: Vec<Stealer<Flow>>,
    /// FlowId → mailbox (delivery after Cap resolution).
    pub(crate) directory: Directory,
    /// CapId → { holder, target, rights, native_mask, epoch } (FlowCap).
    pub(crate) caps: super::capability::CapTable,
    pub(crate) timer: Arc<TimerWheel>,
    pub(crate) notify: (Mutex<()>, Condvar),
    pub(crate) metrics: RuntimeMetrics,
    pub(crate) shutdown: AtomicBool,
    pub(crate) quantum: u32,
    pub(crate) mailbox: MailboxConfig,
    /// Atomic live-flow budget (`max_flows == 0` → unlimited).
    pub(crate) flow_limit: super::flow_limit::FlowLimit,
    pub(crate) memory: Arc<crate::MemoryBudget>,
    pub(crate) quota: super::quota::QuotaConfig,
    pub(crate) quotas: super::quota::QuotaTable,
    pub(crate) monitors: super::monitor::MonitorStore,
    pub(crate) links: super::link::LinkStore,
    pub(crate) registry: super::registry::RegistryStore,
    pub(crate) kill_signals: super::finalize::KillSignals,
    pub(crate) trap_exits: super::finalize::TrapExitFlags,
    pub(crate) waiting_send_at: super::finalize::WaitingSendIndex,
    pub(crate) ask_waits: super::finalize::AskWaitIndex,
    /// In-flight `Opcode::HostAwait` tickets. The flow stays on a worker
    /// or in its mailbox; completion arrives as a host hop.
    pub(crate) host_awaits: super::host_await::HostAwaitIndex,
    /// Host async bridge (`None` ⇒ HostAwait fails closed).
    pub(crate) host_await_bridge: Option<Arc<dyn super::host_await::HostAwaitBridge>>,
    /// Recorded order for host completions. `None` delivers immediately.
    pub(crate) host_replay: Mutex<Option<super::deterministic::HostReplayGate>>,
    /// Host `fail` text the worker reads before committing a success.
    pub(crate) host_await_failures: super::host_await::HostAwaitFailures,
    /// `SendRemote` queue. `None` fails the opcode.
    pub(crate) distribution: Option<Arc<super::distribution::DistributionBridge>>,
    /// Optional replay filter for inbound remote frames.
    pub(crate) remote_dedup: Option<Arc<super::distribution::RemoteFrameDedup>>,
    /// Embedder copy of scheduler diagnostics. `None` leaves stderr gating
    /// in [`crate::log`] unchanged.
    pub(crate) log_sink: Option<Arc<dyn crate::log::LogSink>>,
    /// One named table per flow. Empty until `TableOpen`.
    pub(crate) tables: super::table::FlowTables,
    /// Supervisors started by bytecode `StartSupervisor`. Joined from
    /// [`Runtime::shutdown`] after workers stop.
    pub(crate) flow_supervisors: Mutex<Vec<super::supervisor::Supervisor>>,
    /// Correlation ids for host `Runtime::send` when `request_id == 0`.
    /// Starts at 1; `0` stays the unset sentinel.
    pub(crate) host_next_request_id: AtomicU64,
    /// Shared trace JIT state (`feature = "jit"`).
    #[cfg(feature = "jit")]
    pub(crate) jit: Option<std::sync::Arc<crate::jit::JitRuntime>>,
    /// Sandbox observability (host-only; bytecode cannot mutate).
    pub(crate) security: Arc<super::sandbox::SecurityCounters>,
    pub(crate) security_audit: Option<Arc<dyn super::sandbox::SecurityAuditSink>>,
    pub(crate) policy: super::sandbox::PolicyFingerprint,
    pub(crate) trust: crate::bytecode::TrustLevel,
    pub(crate) root_authority: RootAuthorityPolicy,
}

/// A running Byteflow runtime: worker pool + timer thread over one shared
/// [`Chunk`].
///
/// Owns M:N scheduling for **flows** (spawn, yield, sleep, mailboxes,
/// FlowCap resolution, supervised restarts). Optional trace JIT when built
/// with `feature = "jit"` and enabled in `RuntimeConfig`'s `jit` field.
///
/// Construct with [`Runtime::new`] (no natives) or
/// [`Runtime::with_natives`] when the chunk uses `CallNative` /
/// [`crate::std_native_table`].
pub struct Runtime {
    shared: Arc<Shared>,
    chunk: Arc<Chunk>,
    natives: Arc<NativeTable>,
    workers: Vec<JoinHandle<()>>,
    timer_thread: Option<JoinHandle<()>>,
    audit_worker: Option<super::sandbox::AuditWorkerHandle>,
    trust: crate::bytecode::TrustLevel,
}

impl Runtime {
    /// Convenience constructor for chunks that never call out through
    /// `Opcode::CallNative`. Equivalent to
    /// `Runtime::with_natives(chunk, NativeTable::empty())`.
    ///
    /// Returns [`SpawnError`] instead of panicking: verify failures and OS
    /// thread-spawn refusals are category-A errors (see
    /// [`docs::error_model`](crate::docs::error_model)).
    pub fn new(chunk: Chunk) -> Result<Self, SpawnError> {
        Self::with_config(chunk, RuntimeConfig::default())
    }

    /// Construct a runtime whose flows can call into `natives` via
    /// `Opcode::CallNative` — the host FFI boundary.
    pub fn with_natives(chunk: Chunk, natives: Arc<NativeTable>) -> Result<Self, SpawnError> {
        Self::with_natives_and_config(chunk, natives, RuntimeConfig::default())
    }

    pub fn with_config(chunk: Chunk, config: RuntimeConfig) -> Result<Self, SpawnError> {
        Self::with_natives_and_config(chunk, NativeTable::empty(), config)
    }

    /// Decode a `.bf` buffer only if its integrity fingerprint matches
    /// `expected_digest`, then verify and start the runtime.
    ///
    /// Digest mismatch / decode failure → [`SpawnError::Attestation`].
    /// Semantic verify failure → [`SpawnError::VerifyFailed`].
    pub fn with_attested(
        bytes: &[u8],
        expected_digest: [u8; 32],
        natives: Arc<NativeTable>,
        config: RuntimeConfig,
    ) -> Result<Self, SpawnError> {
        let chunk =
            crate::decode_attested(bytes, &expected_digest).map_err(SpawnError::Attestation)?;
        Self::with_natives_and_config(chunk, natives, config)
    }

    /// Like [`Runtime::with_config`] but wires [`crate::std_native_table_with`]
    /// using [`RuntimeConfig::output`] for the `print` native.
    pub fn with_std_natives_and_config(
        chunk: Chunk,
        config: RuntimeConfig,
    ) -> Result<Self, SpawnError> {
        Self::with_natives_and_config(
            chunk,
            crate::std_native_table_with(Arc::clone(&config.output)),
            config,
        )
    }

    /// Verify `chunk`, spawn the worker pool + timer thread, and return a
    /// live [`Runtime`].
    ///
    /// Failures here mean the runtime was **never** started (no orphan
    /// threads): either the bytecode is invalid
    /// ([`SpawnError::VerifyFailed`]) or the OS refused a thread
    /// ([`SpawnError::ThreadSpawnFailed`]). Partial spawn failure rolls
    /// back: already-started workers/timer are shut down and joined before
    /// the error is returned.
    pub fn with_natives_and_config(
        chunk: Chunk,
        natives: Arc<NativeTable>,
        config: RuntimeConfig,
    ) -> Result<Self, SpawnError> {
        if let Err(err) = crate::bytecode::verify_with(
            &chunk,
            crate::bytecode::VerifyConfig {
                trust: config.trust,
            },
        ) {
            if let Some(sink) = config.security_audit.as_ref() {
                // Sync notify before workers exist — verify never starts the pool.
                sink.record(&super::sandbox::SecurityEvent::ModuleRejected {
                    reason: "verify_failed",
                });
            }
            return Err(SpawnError::VerifyFailed(err));
        }
        let chunk = Arc::new(chunk);
        let workers_n = config.workers.max(1);
        let quantum = config.quantum.max(1);

        let (security_audit, audit_worker) = match config.security_audit.clone() {
            Some(sink) => {
                let (queued, handle) =
                    super::sandbox::wrap_audit_sink(sink, super::sandbox::DEFAULT_AUDIT_QUEUE);
                (Some(queued), Some(handle))
            }
            None => (None, None),
        };

        let locals: Vec<LocalDeque<Flow>> = (0..workers_n).map(|_| LocalDeque::new()).collect();
        let stealers: Vec<Stealer<Flow>> = locals.iter().map(|l| l.stealer()).collect();

        #[cfg(feature = "jit")]
        let jit = if config.jit.enabled {
            Some(super::jit::new_runtime(
                chunk.clone(),
                config.jit.hot_threshold,
            ))
        } else {
            None
        };

        let shared = Arc::new(Shared {
            injector: Injector::new(),
            stealers,
            directory: Directory::new(),
            caps: super::capability::CapTable::new(),
            timer: TimerWheel::new(),
            notify: (Mutex::new(()), Condvar::new()),
            metrics: RuntimeMetrics::default(),
            shutdown: AtomicBool::new(false),
            quantum,
            mailbox: config.mailbox,
            flow_limit: super::flow_limit::FlowLimit::new(config.max_flows),
            memory: Arc::new(crate::MemoryBudget::new(config.max_runtime_bytes)),
            quota: config.quota,
            quotas: super::quota::QuotaTable::new(),
            monitors: super::monitor::MonitorStore::new(config.max_monitors),
            links: super::link::LinkStore::new(config.max_links),
            registry: super::registry::RegistryStore::new(config.max_registry_names),
            kill_signals: super::finalize::KillSignals::new(),
            trap_exits: super::finalize::TrapExitFlags::new(),
            waiting_send_at: super::finalize::WaitingSendIndex::new(),
            ask_waits: super::finalize::AskWaitIndex::new(config.max_ask_waits),
            host_awaits: super::host_await::HostAwaitIndex::new(config.max_host_awaits),
            host_await_bridge: config.host_await.clone(),
            host_replay: Mutex::new(None),
            host_await_failures: super::host_await::HostAwaitFailures::new(),
            distribution: config.distribution.clone(),
            remote_dedup: if config.remote_dedup_window == 0 {
                None
            } else {
                Some(super::distribution::RemoteFrameDedup::new(
                    config.remote_dedup_window as usize,
                ))
            },
            log_sink: config.log.clone(),
            tables: super::table::FlowTables::new(),
            flow_supervisors: Mutex::new(Vec::new()),
            host_next_request_id: AtomicU64::new(1),
            #[cfg(feature = "jit")]
            jit,
            security: Arc::new(super::sandbox::SecurityCounters::default()),
            security_audit,
            policy: config.policy_fingerprint(),
            trust: config.trust,
            root_authority: config.root_authority,
        });

        let mut workers = Vec::with_capacity(workers_n);
        for local in locals {
            let shared_w = shared.clone();
            match std::thread::Builder::new()
                .name("byteflow-worker".into())
                .spawn(move || worker::run_worker(shared_w, local))
            {
                Ok(handle) => workers.push(handle),
                Err(e) => {
                    abort_startup(&shared, workers, None);
                    return Err(SpawnError::ThreadSpawnFailed(e.to_string()));
                }
            }
        }

        let shared_timer = shared.clone();
        let timer_thread = match std::thread::Builder::new()
            .name("byteflow-timer".into())
            .spawn(move || shared_timer.timer.clone().drive(&shared_timer))
        {
            Ok(handle) => handle,
            Err(e) => {
                abort_startup(&shared, workers, None);
                return Err(SpawnError::ThreadSpawnFailed(e.to_string()));
            }
        };

        Ok(Runtime {
            shared,
            chunk,
            natives,
            workers,
            timer_thread: Some(timer_thread),
            audit_worker,
            trust: config.trust,
        })
    }

    /// Spawn a top-level flow starting at `function` in this runtime's
    /// chunk, returning a [`FlowHandle`] the caller can `.join()`.
    ///
    /// Host authority follows [`RuntimeConfig::root_authority`] (default
    /// trusted ROOT). For untrusted admission see [`Self::spawn_untrusted`].
    ///
    /// Returns [`SpawnError::BadFunction`] if `function` is out of range.
    pub fn spawn(&self, function: u32, args: &[Value]) -> Result<FlowHandle, SpawnError> {
        spawn_on(
            &self.shared,
            &self.chunk,
            &self.natives,
            function,
            args,
            RestartPolicy::Never,
            None,
            None,
            None,
            None,
        )
    }

    /// Like [`Self::spawn`], but forces [`RootAuthorityPolicy::Untrusted`]
    /// (no Cap rights, empty native mask) regardless of config.
    pub fn spawn_untrusted(&self, function: u32, args: &[Value]) -> Result<FlowHandle, SpawnError> {
        spawn_on(
            &self.shared,
            &self.chunk,
            &self.natives,
            function,
            args,
            RestartPolicy::Never,
            None,
            None,
            None,
            Some(RootAuthorityPolicy::Untrusted),
        )
    }

    /// A cheap, `Send + Sync` handle that can spawn flows into this
    /// runtime from any thread, independent of `Runtime`'s own lifetime
    /// bookkeeping (worker `JoinHandle`s). Used by [`super::supervisor::Supervisor`].
    pub fn spawner(&self) -> RuntimeSpawner {
        RuntimeSpawner {
            shared: self.shared.clone(),
            chunk: self.chunk.clone(),
            natives: self.natives.clone(),
        }
    }

    /// A [`super::supervisor::Supervisor`] bound to this runtime, ready to
    /// take supervised children (design notes §15).
    pub fn supervisor(&self) -> Result<super::supervisor::Supervisor, SpawnError> {
        super::supervisor::Supervisor::new(self.spawner())
    }

    /// Look up a function by name in the runtime's chunk — convenience for
    /// callers that built their chunk with [`crate::Program`]
    /// and don't want to thread raw indices through their own code.
    pub fn function_index(&self, name: &str) -> Option<u32> {
        self.chunk
            .functions
            .iter()
            .position(|f| f.name == name)
            .map(|i| i as u32)
    }

    pub fn metrics(&self) -> RuntimeMetricsSnapshot {
        self.shared.metrics.snapshot()
    }

    /// Sandbox security counters (host-only).
    pub fn security_counters(&self) -> super::sandbox::SecurityCountersSnapshot {
        self.shared.security.snapshot()
    }

    /// Policy fingerprint recorded at construction.
    pub fn policy_fingerprint(&self) -> super::sandbox::PolicyFingerprint {
        self.shared.policy
    }

    /// Trust level used for constant-pool verification at construction.
    pub fn trust_level(&self) -> crate::bytecode::TrustLevel {
        self.trust
    }

    /// Host attestation of Caps currently held by `flow`.
    pub fn attest_capabilities(
        &self,
        flow: FlowId,
    ) -> Result<super::sandbox::CapabilityAttestation, RuntimeError> {
        super::sandbox::CapabilityAttestation::from_table(
            &self.shared.caps,
            flow,
            self.trust,
            self.shared.policy,
        )
    }

    /// Point-in-time view for dashboards and debug tooling.
    pub fn snapshot(&self) -> RuntimeSnapshot {
        RuntimeSnapshot {
            metrics: self.metrics(),
            live_flows: self.live_flows(),
            flow_limit_live: self.shared.flow_limit.reserved_live(),
            max_flows: self.shared.flow_limit.max_flows(),
            distribution_pending: self
                .shared
                .distribution
                .as_ref()
                .and_then(|b| b.outbound_pending().ok()),
            memory: self.memory_snapshot(),
            workers: self.worker_count(),
        }
    }

    /// Approximate number of flows currently registered in the directory.
    ///
    /// Sharded sum without a global snapshot — fine for dashboards
    /// ([`Self::metrics`]), **not** for admission control (see
    /// the flow limit / `max_flows`).
    pub fn live_flows(&self) -> usize {
        self.shared.directory.len()
    }

    /// Process-wide heap accounting snapshot (`max_runtime_bytes` ceiling).
    pub fn memory_snapshot(&self) -> crate::MemorySnapshot {
        self.shared.memory.snapshot()
    }

    pub fn worker_count(&self) -> usize {
        self.workers.len()
    }

    /// Deliver an **Atomic Hop** (`Value::Message`) to `target` from the
    /// embedder (not from bytecode).
    ///
    /// # Host trust boundary
    ///
    /// This path takes a [`FlowId`] directly — **no Cap required**. The host
    /// is trusted; bytecode must use `Value::Cap` via `Opcode::Send` /
    /// `Ask`. The hop still goes through the same authentication choke-point
    /// as bytecode: `sender` is stamped [`FlowId::HOST`] (`0`), `request_id`
    /// is minted when unset, and payload Caps are reissued to the recipient.
    /// The host has no mailbox, so `reply_cap` is [`crate::bytecode::CapId::NONE`].
    /// Bare scalars are rejected ([`SendError::NotAHop`]).
    pub fn send(&self, target: FlowId, message: Value) -> Result<(), SendError> {
        let Some(msg) = message.as_message().cloned() else {
            return Err(SendError::NotAHop {
                got: message.type_name(),
            });
        };
        let mailbox = match self.shared.directory.lookup(target) {
            Ok(Some(m)) => m,
            Ok(None) => return Err(SendError::NoSuchFlow(target)),
            Err(e) => {
                super::error::report_fault(e);
                return Err(SendError::Unavailable);
            }
        };
        let stamped = match worker::authenticate_host_outgoing_message(&self.shared, target, msg) {
            Ok(m) => Value::Message(m),
            Err(_) => return Err(SendError::Capability),
        };
        match mailbox.push(stamped.clone()) {
            // Host `send` is fire-and-forget: DropNewest means the hop was
            // intentionally discarded under policy, not an infrastructure
            // error. Bytecode `Ask` treats DropNewest as hard failure in
            // `worker::deliver` (must not park waiting for a reply).
            Ok(Ok(Delivery::Queued | Delivery::QueuedDropOldest | Delivery::DroppedNewest)) => {
                Ok(())
            }
            Ok(Ok(Delivery::Handoff(flow))) => {
                let _ = self.shared.ask_waits.remove_asker(flow.id);
                match flow.last_receive_dest {
                    Some(dest) => {
                        let Some(flow) =
                            super::finalize::resume_or_fail(&self.shared, flow, dest, stamped)
                        else {
                            return Err(SendError::Unavailable);
                        };
                        enqueue_flow(&self.shared, flow);
                        wake_workers(&self.shared);
                        Ok(())
                    }
                    None => {
                        super::error::report_fault(super::error::RuntimeError::PoisonedLock(
                            "Runtime::send handoff missing dest register",
                        ));
                        finalize_flow(
                            &self.shared,
                            *flow,
                            FlowOutcome::Failed("handoff missing dest register".into()),
                            FlowExitReason::Fault,
                        );
                        Err(SendError::Unavailable)
                    }
                }
            }
            Ok(Err(full)) => {
                if full.reason() == MailboxFullReason::Closed {
                    return Err(SendError::NoSuchFlow(target));
                }
                Err(SendError::MailboxFull {
                    flow: target,
                    reason: full.reason(),
                })
            }
            Err(e) => {
                super::error::report_fault(e);
                Err(SendError::Unavailable)
            }
        }
    }

    /// Deliver a hop the host read off its own socket.
    ///
    /// The frame's sender is kept. This path does not restamp it as the local
    /// host (`0`). A `Cap` or `Pid` in the frame is refused. The name must
    /// already be registered on this node; the host still owns the socket.
    ///
    /// When [`RuntimeConfig::remote_dedup_window`] is set, acceptance is
    /// transactional: a failed delivery (unknown name, full mailbox) rolls
    /// back the reservation so the host may retransmit the same
    /// `(sender, request_id)`.
    pub fn deliver_frame(&self, bytes: &[u8]) -> Result<(), super::distribution::RemoteFrameError> {
        let hop = super::distribution::decode_frame(bytes)?;
        let reservation = if hop.message.request_id != 0 {
            if let Some(dedup) = self.shared.remote_dedup.as_ref() {
                match dedup
                    .reserve(hop.sender.as_u64(), hop.message.request_id)
                    .map_err(|_| super::distribution::RemoteFrameError::Unavailable)?
                {
                    super::distribution::DedupTicket::Duplicate => return Ok(()),
                    super::distribution::DedupTicket::Fresh { sender, request_id } => {
                        Some((sender, request_id))
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        let outcome = self.deliver_frame_after_dedup(hop);
        if let Some((sender, request_id)) = reservation {
            if let Some(dedup) = self.shared.remote_dedup.as_ref() {
                match &outcome {
                    // Mailbox accepted the hop (queued or handoff taken).
                    Ok(()) | Err(DeliverAcceptError::AfterAccept(_)) => {
                        let _ = dedup.commit(sender, request_id);
                    }
                    Err(DeliverAcceptError::BeforeAccept(_)) => {
                        let _ = dedup.rollback(sender, request_id);
                    }
                }
            }
        }
        match outcome {
            Ok(()) => Ok(()),
            Err(DeliverAcceptError::BeforeAccept(e) | DeliverAcceptError::AfterAccept(e)) => Err(e),
        }
    }

    fn deliver_frame_after_dedup(
        &self,
        hop: super::distribution::OutboundHop,
    ) -> Result<(), DeliverAcceptError> {
        let cap = match self.shared.registry.whereis(hop.name.as_ref()) {
            Ok(Some(cap)) => cap,
            Ok(None) => {
                return Err(DeliverAcceptError::BeforeAccept(
                    super::distribution::RemoteFrameError::NoSuchName,
                ))
            }
            Err(err) => {
                super::error::report_fault(err);
                return Err(DeliverAcceptError::BeforeAccept(
                    super::distribution::RemoteFrameError::Unavailable,
                ));
            }
        };
        let target = match self.shared.caps.lookup(cap) {
            Ok(Some(entry)) => match entry.target() {
                Some(id) => id,
                None => {
                    return Err(DeliverAcceptError::BeforeAccept(
                        super::distribution::RemoteFrameError::NoSuchName,
                    ))
                }
            },
            Ok(None) => {
                return Err(DeliverAcceptError::BeforeAccept(
                    super::distribution::RemoteFrameError::NoSuchName,
                ))
            }
            Err(err) => {
                super::error::report_fault(err);
                return Err(DeliverAcceptError::BeforeAccept(
                    super::distribution::RemoteFrameError::Unavailable,
                ));
            }
        };
        let mailbox = match self.shared.directory.lookup(target) {
            Ok(Some(mailbox)) => mailbox,
            Ok(None) => {
                return Err(DeliverAcceptError::BeforeAccept(
                    super::distribution::RemoteFrameError::NoSuchName,
                ))
            }
            Err(err) => {
                super::error::report_fault(err);
                return Err(DeliverAcceptError::BeforeAccept(
                    super::distribution::RemoteFrameError::Unavailable,
                ));
            }
        };
        let stamped = Value::Message(hop.message);
        match mailbox.push(stamped.clone()) {
            Ok(Ok(Delivery::Queued | Delivery::QueuedDropOldest | Delivery::DroppedNewest)) => {
                Ok(())
            }
            Ok(Ok(Delivery::Handoff(flow))) => {
                let _ = self.shared.ask_waits.remove_asker(flow.id);
                match flow.last_receive_dest {
                    Some(dest) => {
                        let Some(flow) =
                            super::finalize::resume_or_fail(&self.shared, flow, dest, stamped)
                        else {
                            return Err(DeliverAcceptError::AfterAccept(
                                super::distribution::RemoteFrameError::Unavailable,
                            ));
                        };
                        enqueue_flow(&self.shared, flow);
                        wake_workers(&self.shared);
                        Ok(())
                    }
                    None => {
                        super::finalize::finalize_flow(
                            &self.shared,
                            *flow,
                            FlowOutcome::Failed("handoff missing dest register".into()),
                            FlowExitReason::Fault,
                        );
                        Err(DeliverAcceptError::AfterAccept(
                            super::distribution::RemoteFrameError::Unavailable,
                        ))
                    }
                }
            }
            Ok(Err(full)) => Err(DeliverAcceptError::BeforeAccept(
                super::distribution::RemoteFrameError::Mailbox(full.reason()),
            )),
            Err(err) => {
                super::error::report_fault(err);
                Err(DeliverAcceptError::BeforeAccept(
                    super::distribution::RemoteFrameError::Unavailable,
                ))
            }
        }
    }
}

/// Internal split for remote dedup: rollback only when the mailbox never
/// accepted the hop.
enum DeliverAcceptError {
    BeforeAccept(super::distribution::RemoteFrameError),
    AfterAccept(super::distribution::RemoteFrameError),
}

/// A convenience Pid constructor for embedders that stored a raw `u64`
/// (e.g. round-tripped through `Value::Pid`) and need a [`FlowId`] to
/// call APIs that take one.
pub fn flow_id_from_u64(raw: u64) -> FlowId {
    FlowId(raw)
}

/// Why [`Runtime::send`] could not deliver a hop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendError {
    NoSuchFlow(FlowId),
    /// Atomic Hop rule: only [`crate::Value::Message`] may cross `Send`.
    NotAHop {
        got: &'static str,
    },
    /// Target inbox is at one of its logical bounds
    /// ([`OverflowPolicy::Reject`](crate::OverflowPolicy::Reject)). `reason` says which — see
    /// [`MailboxFullReason`].
    MailboxFull {
        flow: FlowId,
        reason: MailboxFullReason,
    },
    /// Host hop authentication failed (payload Cap reissue).
    Capability,
    /// Directory / mailbox mutex poisoned — not "no such flow".
    Unavailable,
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SendError::NoSuchFlow(id) => write!(f, "no live flow {id}"),
            SendError::NotAHop { got } => {
                write!(f, "atomic hop requires Value::Message, got {got}")
            }
            SendError::MailboxFull { flow, reason } => {
                write!(f, "mailbox full for {flow} ({reason})")
            }
            SendError::Capability => {
                write!(f, "host send could not reissue a capability in the hop")
            }
            SendError::Unavailable => write!(f, "runtime table unavailable (poisoned lock)"),
        }
    }
}

impl std::error::Error for SendError {}

/// Park `flow` on the global injector.
///
/// A poisoned injector is cleared inside [`Injector::push`]. The flow stays
/// queued with whatever was already there.
pub(crate) fn enqueue_flow(shared: &Shared, flow: Box<Flow>) {
    shared.injector.push(flow);
}

pub(crate) fn wake_workers(shared: &Shared) {
    let (lock, cvar) = &shared.notify;
    match super::sync_lock::lock(lock, "wake_workers") {
        Ok(_g) => cvar.notify_one(),
        Err(e) => super::error::report_fault(e),
    }
}

/// Signal shutdown and join any threads already started during construction
/// failure — keeps the "no orphan threads" contract of
/// [`Runtime::with_natives_and_config`].
pub(crate) fn record_security_event(shared: &Shared, event: &super::sandbox::SecurityEvent) {
    use super::sandbox::{SecurityCounters, SecurityEvent};
    match event {
        SecurityEvent::AccessDenied { .. } => {
            SecurityCounters::inc(&shared.security.denied_operations);
        }
        SecurityEvent::QuotaExceeded { .. } => {
            SecurityCounters::inc(&shared.security.quota_exceeded);
        }
        SecurityEvent::CapabilityCreated { .. } => {
            SecurityCounters::inc(&shared.security.capabilities_created);
        }
        SecurityEvent::CapabilityRevoked { .. } => {
            SecurityCounters::inc(&shared.security.capabilities_revoked);
        }
        SecurityEvent::ModuleRejected { .. } => {
            SecurityCounters::inc(&shared.security.invalid_modules);
        }
        SecurityEvent::NativeDenied { .. } => {
            SecurityCounters::inc(&shared.security.native_denied);
        }
        SecurityEvent::CapabilityDelegated { .. } | SecurityEvent::FlowFinalized { .. } => {}
    }
    if let Some(sink) = shared.security_audit.as_ref() {
        // Queued: never blocks the worker on a slow host sink.
        sink.record(event);
    }
}

pub(crate) fn record_quota_exceeded(shared: &Shared, err: super::quota::QuotaError) {
    record_security_event(
        shared,
        &super::sandbox::SecurityEvent::QuotaExceeded {
            kind: err.audit_kind(),
        },
    );
}

fn abort_startup(
    shared: &Arc<Shared>,
    workers: Vec<std::thread::JoinHandle<()>>,
    timer: Option<std::thread::JoinHandle<()>>,
) {
    shared.shutdown.store(true, Ordering::Release);
    shared.timer.shutdown();
    let (lock, cvar) = &shared.notify;
    match super::sync_lock::lock(lock, "abort_startup") {
        Ok(_g) => cvar.notify_all(),
        Err(e) => super::error::report_fault(e),
    }
    for w in workers {
        let _ = w.join();
    }
    if let Some(t) = timer {
        let _ = t.join();
    }
}
