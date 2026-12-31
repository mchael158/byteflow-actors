//! Worker threads: drive flows, apply scheduler effects, enforce hop identity
//! and **FlowCap** resolution.
//!
//! # Authenticated Atomic Hop + capabilities
//!
//! Before mailbox delivery, outgoing hops are stamped (`Message.sender`) and
//! granted a **SEND**-only `reply_cap` (stable per recipient→sender pair).
//! `Send` / `Ask` resolve
//! [`Value::Cap`] through [`CapTable`](super::capability::CapTable); raw
//! [`Value::Pid`] is not an address.

use std::cell::Cell;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::capability::{CapError, CapRights};
use super::error::report_fault;
use super::finalize::{
    finalize_flow, finalize_if_killed, finalize_if_killed_waiting_send, kill_outcome_message,
    request_kill, resume_or_fail,
};
use super::link::{LinkId, LinkOutcome, CONSUMED_LINK_ID};
use super::mailbox::{AdmitSender, Delivery, Mailbox, ParkSender, WaitEpoch, WaitFilter};
use super::metrics::RuntimeMetrics;
use super::monitor::{FlowExitReason, MonitorRef};
use super::process::{Flow, FlowId, FlowOutcome, PendingSend};
use super::registry::RegistryName;
use super::runqueue::{Steal, Worker as LocalDeque, INJECTOR_BATCH};
use super::runtime::{
    enqueue_flow, flow_id_from_u64, spawn_on, wake_workers, BytecodeSpawn, Shared,
};
use super::sync_lock;
use crate::bytecode::{CapId, Message, Value};
use crate::log;
use crate::vm::VmResult;

mod delivery;
mod hop;

use self::delivery::*;
use self::hop::*;
pub(crate) use self::hop::{authenticate_host_outgoing_message, mint_host_request_id};

thread_local! {
    /// True while this OS thread is executing inside a Byteflow worker loop.
    static ON_WORKER: Cell<bool> = const { Cell::new(false) };
}

/// RAII flag: join / join_timeout must not run under this guard.
pub(super) struct WorkerGuard;

impl WorkerGuard {
    pub(super) fn enter() -> Self {
        ON_WORKER.with(|state| {
            debug_assert!(!state.get(), "worker TLS entered twice");
            state.set(true);
        });
        Self
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        ON_WORKER.with(|state| {
            state.set(false);
        });
    }
}

/// Whether the current thread is inside a Byteflow worker quantum.
#[inline]
pub(super) fn is_on_worker() -> bool {
    ON_WORKER.with(Cell::get)
}

/// Worker main loop. Panics inside a flow are caught here so one
/// flow's bug cannot take the OS thread down (see `Fault` docs).
pub(super) fn run_worker(shared: Arc<Shared>, local: LocalDeque<Flow>) {
    let _on_worker = WorkerGuard::enter();
    let mut turn = 0u32;
    while !shared.shutdown.load(Ordering::Acquire) {
        turn = turn.wrapping_add(1);
        match find_work(&shared, &local, turn) {
            Some(flow) => drive_process(&shared, &local, flow),
            None => wait_for_work(&shared),
        }
    }
}

/// Every this many turns a worker serves the oldest waiting flow instead of
/// the newest local one. Prime, so it does not fall in step with a periodic
/// workload (Go's scheduler uses the same value).
const FAIRNESS_INTERVAL: u32 = 61;

fn find_work(shared: &Shared, local: &LocalDeque<Flow>, turn: u32) -> Option<Box<Flow>> {
    if turn.is_multiple_of(FAIRNESS_INTERVAL) {
        let local_first = (turn / FAIRNESS_INTERVAL).is_multiple_of(2);
        if let Some(flow) = take_oldest(shared, local, local_first) {
            return Some(flow);
        }
    }

    if let Some(flow) = local.pop() {
        return Some(flow);
    }

    if let Some(flow) = take_injector(shared, local) {
        return Some(flow);
    }

    for stealer in &shared.stealers {
        let mut spins = 0u32;
        loop {
            match stealer.steal() {
                Steal::Success(flow) => {
                    RuntimeMetrics::inc(&shared.metrics.steals);
                    return Some(flow);
                }
                Steal::Empty => break,
                Steal::Retry => {
                    spins += 1;
                    if spins >= 16 {
                        break;
                    }
                }
            }
        }
    }

    None
}

/// The flow that has waited longest, from the injector or from the bottom of
/// this worker's deque; the other queue is the fallback.
///
/// Owner pop is LIFO and comes before the injector, so flows that keep
/// requeuing themselves or waking each other would otherwise hold the worker
/// forever. The two queues alternate so that neither can starve the other.
fn take_oldest(shared: &Shared, local: &LocalDeque<Flow>, local_first: bool) -> Option<Box<Flow>> {
    let from_injector = || shared.injector.steal_batch(1).pop();
    // A lost race means a peer took the task, so it is not starving.
    let from_local = || match local.stealer().steal() {
        Steal::Success(flow) => Some(flow),
        Steal::Empty | Steal::Retry => None,
    };
    if local_first {
        from_local().or_else(from_injector)
    } else {
        from_injector().or_else(from_local)
    }
}

/// Pull a batch off the injector. The oldest task runs now; the rest land
/// on the local deque in FIFO order (owner pop is LIFO, so push newest first).
fn take_injector(shared: &Shared, local: &LocalDeque<Flow>) -> Option<Box<Flow>> {
    let mut batch = shared.injector.steal_batch(INJECTOR_BATCH);
    if batch.is_empty() {
        return None;
    }
    let first = batch.remove(0);
    for flow in batch.into_iter().rev() {
        if let Err(flow) = local.push(flow) {
            enqueue_flow(shared, flow);
        }
    }
    Some(first)
}

/// Local ring first. A full ring spills to the injector. Spill wakes a
/// worker: this thread may keep running the task it already holds and not
/// look at the injector again until that task blocks.
fn enqueue_local(shared: &Shared, local: &LocalDeque<Flow>, flow: Box<Flow>) {
    if let Err(flow) = local.push(flow) {
        enqueue_flow(shared, flow);
        wake_workers(shared);
    }
}

fn wait_for_work(shared: &Shared) {
    let (lock, cvar) = &shared.notify;
    let guard = match sync_lock::lock(lock, "worker::wait_for_work") {
        Ok(g) => g,
        Err(e) => {
            report_fault(e);
            return;
        }
    };
    if shared.shutdown.load(Ordering::Acquire) {
        return;
    }
    if let Err(e) = sync_lock::wait_timeout(
        cvar,
        guard,
        Duration::from_millis(50),
        "worker::wait_timeout",
    ) {
        report_fault(e);
    }
}

fn drive_process(shared: &Arc<Shared>, local: &LocalDeque<Flow>, mut flow: Box<Flow>) {
    if let Some(msg) = flow.pending_message.take() {
        match flow.last_receive_dest {
            Some(dest) => {
                let Some(f) = resume_or_fail(shared, flow, dest, msg) else {
                    return;
                };
                flow = f;
                flow.metrics
                    .messages_received
                    .fetch_add(1, Ordering::Relaxed);
            }
            None => {
                finish_failed(shared, *flow, "pending hop missing dest register".into());
                return;
            }
        }
    }

    let Some(mut flow) = super::host_await::park_flow_if_host_failed(shared, flow) else {
        return;
    };
    match shared.kill_signals.take(flow.id) {
        Ok(Some(reason)) => {
            let msg = super::host_await::message_or_kill(shared, flow.id, reason);
            finalize_flow(shared, *flow, FlowOutcome::Failed(msg), reason);
            return;
        }
        Ok(None) => {}
        Err(e) => {
            report_fault(e);
            finish_failed(shared, *flow, "kill-signal table unavailable".into());
            return;
        }
    }

    loop {
        let Some(kept) = super::host_await::park_flow_if_host_failed(shared, flow) else {
            return;
        };
        flow = kept;
        if shared.shutdown.load(Ordering::Acquire) {
            finalize_flow(
                shared,
                *flow,
                FlowOutcome::Failed("runtime shutdown".into()),
                FlowExitReason::Shutdown,
            );
            return;
        }

        let remaining = flow.quota.remaining_cpu();
        if remaining <= 0 {
            finish_quota(shared, *flow, super::quota::QuotaError::CpuExhausted);
            return;
        }
        let slice = (shared.quantum as i64).min(remaining) as u32;
        let before = flow.vm.instructions_executed();
        let ran = panic::catch_unwind(AssertUnwindSafe(|| {
            super::quantum::run_slice(&mut flow, shared, slice)
        }));
        let delta = flow.vm.instructions_executed().saturating_sub(before);
        if delta > 0 {
            if let Err(e) = flow.quota.charge_cpu(delta as i64) {
                finish_quota(shared, *flow, e);
                return;
            }
        }
        flow.metrics
            .instructions
            .store(flow.vm.instructions_executed(), Ordering::Relaxed);

        let result = match ran {
            Ok(r) => r,
            Err(_) => {
                finish_failed(shared, *flow, "flow panicked".into());
                return;
            }
        };
        let Some(kept) = super::host_await::park_flow_if_host_failed(shared, flow) else {
            return;
        };
        flow = kept;

        match result {
            VmResult::Complete(value) => {
                finish_ok(shared, *flow, value);
                return;
            }
            VmResult::Trap(fault) => {
                if let crate::Fault::NativeDenied(ref err) = fault {
                    let index = match err {
                        crate::NativeCallError::IndexNotAllowlisted(i)
                        | crate::NativeCallError::IndexOutOfRange(i) => *i,
                        crate::NativeCallError::NoNativeRight | crate::NativeCallError::Revoked => {
                            0
                        }
                    };
                    crate::scheduler::runtime::record_security_event(
                        shared,
                        &crate::scheduler::sandbox::SecurityEvent::NativeDenied { index },
                    );
                    crate::scheduler::runtime::record_security_event(
                        shared,
                        &crate::scheduler::sandbox::SecurityEvent::AccessDenied {
                            reason: "native_denied",
                        },
                    );
                }
                finish_failed(shared, *flow, fault.to_string());
                return;
            }
            VmResult::Yield => {
                RuntimeMetrics::inc(&shared.metrics.reschedules);
                flow.metrics.reschedules.fetch_add(1, Ordering::Relaxed);
                // Owner pop is LIFO. Pushing here when siblings are already
                // queued would run this flow again and leave them waiting.
                // With an empty deque the same worker resumes it without a
                // trip through the injector; `FAIRNESS_INTERVAL` bounds how
                // long that can keep injector flows waiting.
                if local.has_tasks() {
                    enqueue_flow(shared, flow);
                    wake_workers(shared);
                } else {
                    enqueue_local(shared, local, flow);
                }
                return;
            }
            VmResult::Sleep(delay) => {
                if let Err(flow) = shared.timer.schedule_sleep(delay, flow) {
                    finish_failed(shared, *flow, "timer unavailable".into());
                }
                return;
            }
            VmResult::SelfPid { dest_reg } => {
                match shared.caps.mint(flow.id, flow.id, CapRights::ADDRESSING) {
                    Ok(cap) => {
                        let Some(f) = resume_or_fail(shared, flow, dest_reg, Value::Cap(cap))
                        else {
                            return;
                        };
                        flow = f;
                    }
                    Err(e) => {
                        finish_failed(shared, *flow, e.to_string());
                        return;
                    }
                }
            }
            VmResult::Spawn {
                function,
                args,
                dest_reg,
                requested_rights,
            } => {
                let ctx = BytecodeSpawn {
                    authority: &flow.authority,
                    cell: flow.cell.as_ref(),
                    quota: flow.quota.as_ref(),
                    requested_rights,
                };
                match spawn_on(
                    shared,
                    &flow.vm.chunk_arc(),
                    &flow.vm.natives_arc(),
                    function,
                    &args,
                    flow.restart_policy,
                    None,
                    Some(flow.id),
                    Some(ctx),
                    None,
                ) {
                    Ok(child) => {
                        let child_id = child.id();
                        log::info_sink(
                            shared.log_sink.as_ref(),
                            format_args!(
                                "spawn parent=flow#{} child=flow#{} fn={}",
                                flow.id.as_u64(),
                                child_id.as_u64(),
                                function
                            ),
                        );
                        match shared.caps.mint(flow.id, child_id, CapRights::ADDRESSING) {
                            Ok(cap) => {
                                let Some(f) =
                                    resume_or_fail(shared, flow, dest_reg, Value::Cap(cap))
                                else {
                                    return;
                                };
                                flow = f;
                            }
                            Err(e) => {
                                request_kill(shared, child_id, FlowExitReason::Killed);
                                finish_failed(shared, *flow, e.to_string());
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        finish_spawn_err(shared, *flow, e);
                        return;
                    }
                }
            }
            VmResult::Send {
                target_cap,
                message,
            } => {
                let Some(msg) = message.as_message().cloned() else {
                    finish_failed(
                        shared,
                        *flow,
                        "Send invariant broken: hop is not Value::Message".into(),
                    );
                    return;
                };
                let target = match resolve_cap_held(shared, target_cap, flow.id, CapRights::SEND) {
                    Ok(id) => id,
                    Err(e) => {
                        finish_failed(shared, *flow, e.to_string());
                        return;
                    }
                };
                let stamped =
                    match authenticate_outgoing_message(shared, flow.id, target, msg, &mut flow.vm)
                    {
                        Ok(m) => Value::Message(m),
                        Err(e) => {
                            finish_failed(shared, *flow, e.to_string());
                            return;
                        }
                    };
                if let Err(e) = flow.quota.check_send() {
                    finish_quota(shared, *flow, e);
                    return;
                }
                let hop_cost = crate::vm::in_flight_hop_charge(&stamped);
                if let Err(e) = flow.quota.alloc(hop_cost) {
                    finish_quota(shared, *flow, e);
                    return;
                }
                log::info_sink(
                    shared.log_sink.as_ref(),
                    format_args!(
                        "send from=flow#{} to=flow#{} via={} msg={}",
                        flow.id.as_u64(),
                        target.as_u64(),
                        target_cap,
                        stamped
                    ),
                );
                match deliver(shared, local, target, stamped.clone()) {
                    DeliverStatus::Ok | DeliverStatus::Dropped => {
                        // Fire-and-forget: DropNewest is intentional loss,
                        // not a hang. Free the hop charge either way.
                        note_message_sent(shared, &flow);
                        flow.quota.free(hop_cost);
                    }
                    DeliverStatus::Full => {
                        note_message_sent(shared, &flow);
                        match park_waiting_send(
                            shared,
                            flow,
                            target,
                            stamped,
                            PendingSend::FireAndForget,
                        ) {
                            Some(resumed) => flow = resumed,
                            None => return,
                        }
                    }
                    DeliverStatus::Gone => {
                        flow.quota.free(hop_cost);
                        finish_failed(shared, *flow, "send target gone".into());
                        return;
                    }
                    DeliverStatus::Unavailable => {
                        flow.quota.free(hop_cost);
                        finish_failed(shared, *flow, "mailbox unavailable".into());
                        return;
                    }
                }
            }
            VmResult::Receive {
                dest_reg,
                timeout,
                match_tag,
                match_request_id,
                match_payload_kind,
                match_payload_eq,
                match_payload_value,
                match_payload_cmp,
            } => {
                if !flow.authority.rights().contains(CapRights::RECV) {
                    finish_failed(
                        shared,
                        *flow,
                        "receive denied: flow lacks RECV right".into(),
                    );
                    return;
                }
                flow.last_receive_dest = Some(dest_reg);
                let filter = receive_filter(
                    match_tag,
                    match_request_id,
                    match_payload_kind,
                    match_payload_eq,
                    match_payload_value,
                    match_payload_cmp,
                );
                match flow.mailbox.try_pop_filter(filter.clone()) {
                    Ok(Some(msg)) => {
                        flow.metrics
                            .messages_received
                            .fetch_add(1, Ordering::Relaxed);
                        log::info_sink(
                            shared.log_sink.as_ref(),
                            format_args!(
                                "recv flow#{} filter={filter:?} msg={}",
                                flow.id.as_u64(),
                                msg
                            ),
                        );
                        let Some(f) = resume_or_fail(shared, flow, dest_reg, msg) else {
                            return;
                        };
                        flow = f;
                        admit_waiting_on(&flow.mailbox, shared, local);
                    }
                    Ok(None) => {
                        log::debug_sink(
                            shared.log_sink.as_ref(),
                            format_args!(
                            "park flow#{} waiting mailbox filter={filter:?} timeout={timeout:?}",
                            flow.id.as_u64(),
                        ),
                        );
                        park_on_mailbox(shared, flow, dest_reg, timeout, filter);
                        return;
                    }
                    Err(e) => {
                        report_fault(e);
                        finish_failed(shared, *flow, "mailbox unavailable".into());
                        return;
                    }
                }
            }
            VmResult::Ask {
                dest_reg,
                target_cap,
                request,
                timeout,
            } => {
                let Some(req_msg) = request.as_message().cloned() else {
                    finish_failed(
                        shared,
                        *flow,
                        "Ask invariant broken: request is not Value::Message".into(),
                    );
                    return;
                };
                let target = match resolve_cap_held(shared, target_cap, flow.id, CapRights::ASK) {
                    Ok(id) => id,
                    Err(e) => {
                        finish_failed(shared, *flow, e.to_string());
                        return;
                    }
                };
                let stamped_msg = match authenticate_outgoing_message(
                    shared,
                    flow.id,
                    target,
                    req_msg,
                    &mut flow.vm,
                ) {
                    Ok(m) => m,
                    Err(e) => {
                        finish_failed(shared, *flow, e.to_string());
                        return;
                    }
                };
                if let Err(e) = flow.quota.check_send() {
                    finish_quota(shared, *flow, e);
                    return;
                }
                let request_id = stamped_msg.request_id;
                let stamped = Value::Message(stamped_msg);
                let hop_cost = crate::vm::in_flight_hop_charge(&stamped);
                if let Err(e) = flow.quota.alloc(hop_cost) {
                    finish_quota(shared, *flow, e);
                    return;
                }
                // S2: expect FlowId of the Cap target (not CapId).
                let filter = WaitFilter::Correlation {
                    expect_request_id: request_id,
                    expect_sender: Some(target.as_u64()),
                };
                flow.last_receive_dest = Some(dest_reg);
                log::info_sink(shared.log_sink.as_ref(), format_args!(
                    "ask from=flow#{} to=flow#{} via={} req={request_id} msg={stamped} wait={filter:?}",
                    flow.id.as_u64(),
                    target.as_u64(),
                    target_cap,
                ));
                // Order: deliver request to *target*, then wait on *our*
                // mailbox. park_filter re-checks under the same mutex if the
                // reply raced ahead (anti lost-wakeup on the caller's inbox).
                match deliver(shared, local, target, stamped.clone()) {
                    DeliverStatus::Ok => {
                        note_message_sent(shared, &flow);
                        flow.quota.free(hop_cost);
                    }
                    DeliverStatus::Dropped => {
                        flow.quota.free(hop_cost);
                        finish_failed(
                            shared,
                            *flow,
                            "ask not delivered (mailbox DropNewest)".into(),
                        );
                        return;
                    }
                    DeliverStatus::Full => {
                        note_message_sent(shared, &flow);
                        match park_waiting_send(
                            shared,
                            flow,
                            target,
                            stamped,
                            PendingSend::Ask {
                                dest_reg,
                                expect_request_id: request_id,
                                expect_sender: target.as_u64(),
                                timeout,
                            },
                        ) {
                            Some(resumed) => flow = resumed,
                            None => return,
                        }
                    }
                    DeliverStatus::Gone => {
                        flow.quota.free(hop_cost);
                        finish_failed(shared, *flow, "send target gone".into());
                        return;
                    }
                    DeliverStatus::Unavailable => {
                        flow.quota.free(hop_cost);
                        finish_failed(shared, *flow, "mailbox unavailable".into());
                        return;
                    }
                }
                match flow.mailbox.try_pop_filter(filter.clone()) {
                    Ok(Some(reply)) => {
                        flow.metrics
                            .messages_received
                            .fetch_add(1, Ordering::Relaxed);
                        log::info_sink(
                            shared.log_sink.as_ref(),
                            format_args!("ask-reply ready flow#{} msg={}", flow.id.as_u64(), reply),
                        );
                        let Some(f) = resume_or_fail(shared, flow, dest_reg, reply) else {
                            return;
                        };
                        flow = f;
                    }
                    Ok(None) => {
                        log::debug_sink(
                            shared.log_sink.as_ref(),
                            format_args!("ask park flow#{} filter={filter:?}", flow.id.as_u64()),
                        );
                        park_ask(shared, flow, dest_reg, timeout, filter, target);
                        return;
                    }
                    Err(e) => {
                        report_fault(e);
                        finish_failed(shared, *flow, "mailbox unavailable".into());
                        return;
                    }
                }
            }
            VmResult::Monitor {
                dest_reg,
                target_cap,
            } => {
                let target =
                    match resolve_relation_cap(shared, target_cap, flow.id, CapRights::MONITOR) {
                        Ok(id) => id,
                        Err(e) => {
                            finish_failed(shared, *flow, e.to_string());
                            return;
                        }
                    };
                if target == flow.id {
                    finish_failed(shared, *flow, "cannot monitor self".into());
                    return;
                }
                match shared.monitors.create(flow.id, target) {
                    Ok(Ok(mon)) => {
                        let Ok(ref_i) = i64::try_from(mon.as_u64()) else {
                            finish_failed(shared, *flow, "monitor id exceeds Int".into());
                            return;
                        };
                        let Some(f) = resume_or_fail(shared, flow, dest_reg, Value::Int(ref_i))
                        else {
                            return;
                        };
                        flow = f;
                    }
                    Ok(Err(e)) => {
                        finish_failed(shared, *flow, e.to_string());
                        return;
                    }
                    Err(e) => {
                        finish_failed(shared, *flow, e.to_string());
                        return;
                    }
                }
            }
            VmResult::Demonitor { monitor_reg } => {
                let raw = match flow
                    .vm
                    .top_registers()
                    .and_then(|r| r.get(monitor_reg as usize))
                {
                    Some(Value::Int(n)) if *n >= 0 => *n as u64,
                    _ => {
                        finish_failed(shared, *flow, "demonitor: expected Int ref".into());
                        return;
                    }
                };
                match shared
                    .monitors
                    .remove_owned(flow.id, MonitorRef::from_u64(raw))
                {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        finish_failed(shared, *flow, e.to_string());
                        return;
                    }
                    Err(e) => {
                        finish_failed(shared, *flow, e.to_string());
                        return;
                    }
                }
            }
            VmResult::Link {
                dest_reg,
                target_cap,
            } => {
                let target =
                    match resolve_relation_cap(shared, target_cap, flow.id, CapRights::LINK) {
                        Ok(id) => id,
                        Err(e) => {
                            finish_failed(shared, *flow, e.to_string());
                            return;
                        }
                    };
                if target == flow.id {
                    finish_failed(shared, *flow, "cannot link self".into());
                    return;
                }
                match shared.links.link_if_live(flow.id, target, |id| {
                    shared.directory.lookup(id).map(|m| m.is_some())
                }) {
                    Ok(Ok(LinkOutcome::Linked(id))) => {
                        let Ok(ref_i) = i64::try_from(id.as_u64()) else {
                            finish_failed(shared, *flow, "link id exceeds Int".into());
                            return;
                        };
                        let Some(f) = resume_or_fail(shared, flow, dest_reg, Value::Int(ref_i))
                        else {
                            return;
                        };
                        flow = f;
                    }
                    Ok(Ok(LinkOutcome::Consumed { .. })) => {
                        let Some(f) = resume_or_fail(
                            shared,
                            flow,
                            dest_reg,
                            Value::Int(CONSUMED_LINK_ID as i64),
                        ) else {
                            return;
                        };
                        flow = f;
                    }
                    Ok(Err(e)) => {
                        finish_failed(shared, *flow, e.to_string());
                        return;
                    }
                    Err(e) => {
                        finish_failed(shared, *flow, e.to_string());
                        return;
                    }
                }
            }
            VmResult::Unlink { link_reg } => {
                let raw = match flow
                    .vm
                    .top_registers()
                    .and_then(|r| r.get(link_reg as usize))
                {
                    Some(Value::Int(n)) if *n >= 0 => *n as u64,
                    _ => {
                        finish_failed(shared, *flow, "unlink: expected Int id".into());
                        return;
                    }
                };
                if raw != CONSUMED_LINK_ID {
                    match shared.links.unlink_owned(flow.id, LinkId::from_u64(raw)) {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => {
                            finish_failed(shared, *flow, e.to_string());
                            return;
                        }
                        Err(e) => {
                            finish_failed(shared, *flow, e.to_string());
                            return;
                        }
                    }
                }
            }
            VmResult::SetTrapExit { enabled } => {
                if let Err(e) = shared.trap_exits.set(flow.id, enabled) {
                    finish_failed(shared, *flow, e.to_string());
                    return;
                }
            }
            VmResult::SetRestartPolicy { policy } => {
                match crate::bytecode::RestartPolicy::from_u8(policy) {
                    Some(p) => flow.restart_policy = p,
                    None => {
                        finish_failed(
                            shared,
                            *flow,
                            "SetRestartPolicy: invalid policy immediate".into(),
                        );
                        return;
                    }
                }
            }
            VmResult::TableOpen { dest_reg, name } => {
                match shared.tables.open(shared, flow.id, name.as_ref()) {
                    Ok(cap) => match flow.vm.set_register(dest_reg, crate::Value::Cap(cap)) {
                        Ok(()) => {}
                        Err(fault) => {
                            shared.tables.close_owner(shared, flow.id);
                            finish_failed(shared, *flow, fault.to_string());
                            return;
                        }
                    },
                    Err(msg) => {
                        finish_failed(shared, *flow, msg);
                        return;
                    }
                }
            }
            VmResult::TableGet { dest_reg, cap, key } => {
                match shared.tables.get(shared, flow.id, cap, &key) {
                    Ok(value) => match flow.vm.set_register(dest_reg, value) {
                        Ok(()) => {}
                        Err(fault) => {
                            finish_failed(shared, *flow, fault.to_string());
                            return;
                        }
                    },
                    Err(msg) => {
                        finish_failed(shared, *flow, msg);
                        return;
                    }
                }
            }
            VmResult::TablePut { cap, key, value } => {
                if let Err(msg) = shared.tables.put(shared, flow.id, cap, &key, value) {
                    finish_failed(shared, *flow, msg);
                    return;
                }
            }
            VmResult::HostAwait { dest_reg, op, args } => {
                let Some(bridge) = shared.host_await_bridge.as_ref() else {
                    finish_failed(shared, *flow, "HostAwait: no bridge".into());
                    return;
                };
                let flow_id = flow.id;
                let registered = match shared.host_awaits.register(flow_id, op) {
                    Ok(Ok(registered)) => registered,
                    Ok(Err(err)) => {
                        finish_failed(shared, *flow, err.to_string());
                        return;
                    }
                    Err(err) => {
                        report_fault(err);
                        finish_failed(shared, *flow, "HostAwait index".into());
                        return;
                    }
                };
                let Some(resumed) =
                    resume_or_fail(shared, flow, dest_reg, Value::Int(registered.id as i64))
                else {
                    return;
                };
                flow = resumed;
                let done = super::host_await::HostAwaitCompleter::new(
                    Arc::clone(shared),
                    registered.id,
                    registered.cancelled,
                );
                bridge.submit(
                    super::host_await::HostAwaitRequest {
                        flow: flow_id,
                        op,
                        args,
                    },
                    done,
                );
                let Some(kept) = super::host_await::park_flow_if_host_failed(shared, flow) else {
                    return;
                };
                flow = kept;
                match shared.kill_signals.take(flow.id) {
                    Ok(Some(reason)) => {
                        let msg = super::host_await::message_or_kill(shared, flow.id, reason);
                        finalize_flow(shared, *flow, FlowOutcome::Failed(msg), reason);
                        return;
                    }
                    Ok(None) => {}
                    Err(err) => {
                        report_fault(err);
                        finish_failed(shared, *flow, "kill-signal table unavailable".into());
                        return;
                    }
                }
            }
            VmResult::RegisterName { name } => {
                if !flow.authority.rights().contains(CapRights::SEND) {
                    finish_failed(
                        shared,
                        *flow,
                        "register_name denied: flow lacks SEND right".into(),
                    );
                    return;
                }
                if name.is_empty() {
                    finish_failed(
                        shared,
                        *flow,
                        "register_name: name must be non-empty".into(),
                    );
                    return;
                }
                let cap = match shared.caps.mint(flow.id, flow.id, CapRights::ADDRESSING) {
                    Ok(id) => id,
                    Err(e) => {
                        finish_failed(shared, *flow, e.to_string());
                        return;
                    }
                };
                match shared
                    .registry
                    .register(RegistryName::from(name.as_ref()), cap, flow.id)
                {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        finish_failed(shared, *flow, e.to_string());
                        return;
                    }
                    Err(e) => {
                        finish_failed(shared, *flow, e.to_string());
                        return;
                    }
                }
            }
            VmResult::Whereis { dest_reg, name } => {
                let target = match shared.registry.target(name.as_ref()) {
                    Ok(Some(id)) => id,
                    Ok(None) => {
                        let Some(f) = resume_or_fail(shared, flow, dest_reg, Value::Unit) else {
                            return;
                        };
                        flow = f;
                        continue;
                    }
                    Err(e) => {
                        finish_failed(shared, *flow, e.to_string());
                        return;
                    }
                };
                match shared.directory.lookup(target) {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        let Some(f) = resume_or_fail(shared, flow, dest_reg, Value::Unit) else {
                            return;
                        };
                        flow = f;
                        continue;
                    }
                    Err(e) => {
                        finish_failed(shared, *flow, e.to_string());
                        return;
                    }
                }
                match shared.caps.mint_or_reuse(flow.id, target, CapRights::SEND) {
                    Ok(cap) => {
                        let Some(f) = resume_or_fail(shared, flow, dest_reg, Value::Cap(cap))
                        else {
                            return;
                        };
                        flow = f;
                    }
                    Err(e) => {
                        finish_failed(shared, *flow, e.to_string());
                        return;
                    }
                }
            }
            VmResult::IsAlive {
                dest_reg,
                target_cap,
            } => {
                let live = match shared.caps.resolve(target_cap, flow.id, CapRights::empty()) {
                    Ok(entry) => match entry.target() {
                        Some(id) => match shared.directory.lookup(id) {
                            Ok(m) => m.is_some(),
                            Err(e) => {
                                finish_failed(shared, *flow, e.to_string());
                                return;
                            }
                        },
                        None => false,
                    },
                    Err(
                        CapError::Unknown
                        | CapError::NotHolder
                        | CapError::WrongTarget
                        | CapError::InsufficientRights,
                    ) => false,
                    Err(e) => {
                        finish_failed(shared, *flow, e.to_string());
                        return;
                    }
                };
                let Some(f) = resume_or_fail(shared, flow, dest_reg, Value::Bool(live)) else {
                    return;
                };
                flow = f;
            }
            VmResult::ExitSignal { target_cap, reason } => {
                let Some(reason) = FlowExitReason::from_u64(reason) else {
                    finish_failed(shared, *flow, "exit: bad reason".into());
                    return;
                };
                let target =
                    match resolve_relation_cap(shared, target_cap, flow.id, CapRights::LINK) {
                        Ok(id) => id,
                        Err(e) => {
                            finish_failed(shared, *flow, e.to_string());
                            return;
                        }
                    };
                if reason.is_abnormal() && target == flow.id {
                    let trapping = match shared.trap_exits.is_enabled(flow.id) {
                        Ok(v) => v,
                        Err(e) => {
                            finish_failed(shared, *flow, e.to_string());
                            return;
                        }
                    };
                    if trapping && reason != FlowExitReason::Killed {
                        super::finalize::signal_exit(shared, flow.id, target, reason);
                    } else {
                        finalize_flow(
                            shared,
                            *flow,
                            FlowOutcome::Failed(kill_outcome_message(reason)),
                            reason,
                        );
                        return;
                    }
                } else if reason.is_abnormal() {
                    super::finalize::signal_exit(shared, flow.id, target, reason);
                }
            }
            VmResult::SendRemote {
                node,
                name,
                message,
            } => {
                if let Err(e) = super::distribution::deliver(shared, &mut flow, node, name, message)
                {
                    finish_failed(shared, *flow, e);
                    return;
                }
            }
            VmResult::StartSupervisor { strategy } => {
                if let Err(e) = super::flow_supervisor::start(shared, &mut flow, strategy) {
                    finish_failed(shared, *flow, e);
                    return;
                }
            }
            VmResult::StartChild {
                dest_reg,
                function,
                policy,
            } => {
                let Some(policy) = crate::RestartPolicy::from_u8(policy) else {
                    finish_failed(shared, *flow, "start_child: bad restart policy".into());
                    return;
                };
                match flow.vm.chunk_arc().function(function) {
                    Some(def) if def.arity == 0 => {}
                    Some(def) => {
                        finish_failed(
                            shared,
                            *flow,
                            format!(
                                "start_child: function {function} has arity {}, the opcode passes none",
                                def.arity
                            ),
                        );
                        return;
                    }
                    None => {
                        finish_failed(
                            shared,
                            *flow,
                            format!("start_child: function {function} is not in the chunk"),
                        );
                        return;
                    }
                }
                let Some(link) = super::flow_supervisor::link_for(&flow) else {
                    finish_failed(
                        shared,
                        *flow,
                        "start_child: flow was not started by a supervisor".into(),
                    );
                    return;
                };
                let handle =
                    match link.start_child(crate::ChildSpec::new("", function).restart(policy)) {
                        Ok(h) => h,
                        Err(e) => {
                            finish_spawn_err(shared, *flow, e);
                            return;
                        }
                    };
                let child = handle.id();
                match shared.caps.mint(flow.id, child, CapRights::ADDRESSING) {
                    Ok(cap) => {
                        let Some(f) = resume_or_fail(shared, flow, dest_reg, Value::Cap(cap))
                        else {
                            return;
                        };
                        flow = f;
                    }
                    Err(e) => {
                        finish_failed(shared, *flow, e.to_string());
                        return;
                    }
                }
            }
            VmResult::Delegate {
                dest_reg,
                src_cap,
                want_rights,
                want_native_cap,
            } => {
                let want_native = match want_native_cap {
                    None => None,
                    Some(id) => match shared.caps.resolve(id, flow.id, CapRights::NATIVE) {
                        Ok(entry) => entry.cap.native_mask().cloned(),
                        Err(e) => {
                            finish_failed(shared, *flow, e.to_string());
                            return;
                        }
                    },
                };
                match shared.caps.attenuate(
                    src_cap,
                    flow.id,
                    flow.id,
                    want_rights,
                    want_native.as_ref(),
                ) {
                    Ok(new_id) => {
                        crate::scheduler::runtime::record_security_event(
                            shared,
                            &crate::scheduler::sandbox::SecurityEvent::CapabilityDelegated {
                                from: flow.id.as_u64(),
                                to: flow.id.as_u64(),
                            },
                        );
                        let Some(f) = resume_or_fail(shared, flow, dest_reg, Value::Cap(new_id))
                        else {
                            return;
                        };
                        flow = f;
                    }
                    Err(e) => {
                        finish_failed(shared, *flow, e.to_string());
                        return;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mint_host_request_id;
    use std::sync::atomic::AtomicU64;

    #[test]
    fn host_request_ids_pin_after_wrap_instead_of_reusing_one() {
        use std::sync::atomic::Ordering;

        let counter = AtomicU64::new(1);
        assert_eq!(mint_host_request_id(&counter), Some(1));
        assert_eq!(mint_host_request_id(&counter), Some(2));

        let counter = AtomicU64::new(0);
        assert_eq!(mint_host_request_id(&counter), None);

        let counter = AtomicU64::new(u64::MAX);
        assert_eq!(mint_host_request_id(&counter), Some(u64::MAX));
        assert_eq!(counter.load(Ordering::Relaxed), 0);
        assert_eq!(mint_host_request_id(&counter), None);
    }
}
