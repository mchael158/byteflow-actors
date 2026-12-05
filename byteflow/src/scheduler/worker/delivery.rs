//! Mailbox delivery and parking: deliver a hop, park senders on a full
//! inbox, park `Ask` callers, and the `finish_*` exits of a flow.

use super::*;

pub(super) enum DeliverStatus {
    /// Hop is in the target inbox or was handed off to a waiter.
    Ok,
    /// Inbox refused under `Reject` (caller may park as WAITING_SEND).
    Full,
    /// `OverflowPolicy::DropNewest` discarded this hop — **not** delivered.
    /// Fire-and-forget Send treats this as success; Ask must fail closed.
    Dropped,
    Gone,
    Unavailable,
}

pub(super) fn admit_waiting_on(
    mailbox: &std::sync::Arc<crate::scheduler::mailbox::Mailbox>,
    shared: &Arc<Shared>,
    local: &LocalDeque<Flow>,
) {
    match mailbox.admit_waiting_sender() {
        Ok(AdmitSender::Woken(mut sender)) => {
            if let Err(e) = shared.waiting_send_at.remove(sender.id) {
                report_fault(e);
            }
            let hop = sender.take_hop_charge();
            if hop > 0 {
                sender.quota.free(hop);
            }
            match sender.pending_send.take() {
                Some(PendingSend::Ask {
                    dest_reg,
                    expect_request_id,
                    expect_sender,
                    timeout,
                }) => {
                    let filter = WaitFilter::Correlation {
                        expect_request_id,
                        expect_sender: Some(expect_sender),
                    };
                    park_ask(
                        shared,
                        sender,
                        dest_reg,
                        timeout,
                        filter,
                        flow_id_from_u64(expect_sender),
                    );
                }
                _ => {
                    enqueue_local(shared, local, sender);
                    wake_workers(shared);
                }
            }
        }
        Ok(AdmitSender::Idle) => {}
        Ok(AdmitSender::Undeliverable(mut sender)) => {
            if let Err(e) = shared.waiting_send_at.remove(sender.id) {
                report_fault(e);
            }
            let hop = sender.take_hop_charge();
            if hop > 0 {
                sender.quota.free(hop);
            }
            finish_failed(
                shared,
                *sender,
                "hop larger than target mailbox budget".into(),
            );
        }
        Err(e) => report_fault(e),
    }
}

pub(super) fn deliver(
    shared: &Arc<Shared>,
    local: &LocalDeque<Flow>,
    target: FlowId,
    message: Value,
) -> DeliverStatus {
    let mailbox = match shared.directory.lookup(target) {
        Ok(Some(m)) => m,
        Ok(None) => return DeliverStatus::Gone,
        Err(e) => {
            report_fault(e);
            return DeliverStatus::Unavailable;
        }
    };
    match mailbox.push(message.clone()) {
        Ok(Ok(Delivery::Queued | Delivery::QueuedDropOldest)) => {
            log::debug_sink(
                shared.log_sink.as_ref(),
                format_args!("deliver queued → flow#{target} msg={message}"),
            );
            DeliverStatus::Ok
        }
        Ok(Ok(Delivery::DroppedNewest)) => {
            log::debug_sink(
                shared.log_sink.as_ref(),
                format_args!("deliver drop-newest → flow#{target} msg={message}"),
            );
            DeliverStatus::Dropped
        }
        Ok(Ok(Delivery::Handoff(flow))) => {
            log::debug_sink(
                shared.log_sink.as_ref(),
                format_args!(
                    "deliver handoff → flow#{} msg={}",
                    flow.id.as_u64(),
                    message
                ),
            );
            if let Err(e) = shared.ask_waits.remove_asker(flow.id) {
                report_fault(e);
            }
            match flow.last_receive_dest {
                Some(dest) => {
                    let Some(flow) = resume_or_fail(shared, flow, dest, message) else {
                        return DeliverStatus::Ok;
                    };
                    flow.metrics
                        .messages_received
                        .fetch_add(1, Ordering::Relaxed);
                    enqueue_local(shared, local, flow);
                    wake_workers(shared);
                    DeliverStatus::Ok
                }
                None => {
                    finish_failed(shared, *flow, "handoff missing dest register".into());
                    DeliverStatus::Ok
                }
            }
        }
        Ok(Err(full)) => {
            let reason = full.reason();
            if reason == crate::scheduler::mailbox::MailboxFullReason::Closed {
                return DeliverStatus::Gone;
            }
            log::info_sink(
                shared.log_sink.as_ref(),
                format_args!(
                    "deliver rejected (mailbox full: {reason}) → flow#{target} msg={message}"
                ),
            );
            DeliverStatus::Full
        }
        Err(e) => {
            report_fault(e);
            DeliverStatus::Unavailable
        }
    }
}

pub(super) fn park_ask(
    shared: &Arc<Shared>,
    flow: Box<Flow>,
    dest_reg: u8,
    timeout: Option<Duration>,
    filter: WaitFilter,
    target: FlowId,
) {
    let asker = flow.id;
    let rid = match &filter {
        WaitFilter::Correlation {
            expect_request_id, ..
        } => *expect_request_id,
        WaitFilter::TaggedCorrelation {
            expect_request_id, ..
        } => *expect_request_id,
        _ => 0,
    };
    match shared.ask_waits.insert(asker, target, rid) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            finish_failed(shared, *flow, e.to_string());
            return;
        }
        Err(e) => {
            report_fault(e);
            finish_failed(shared, *flow, "ask-wait index".into());
            return;
        }
    }
    let mailbox = flow.mailbox.clone();
    match mailbox.park_filter(flow, filter) {
        Ok(Ok(epoch)) => {
            if finalize_if_killed(shared, &mailbox, asker) {
                return;
            }
            // Close insert→park race with `wake_orphaned_asks`: finalize may
            // have already `take_waiters_of`'d us while `take_parked` was
            // still `None`. Membership gone ⇒ self-wake with TAG_SYS_EXIT.
            // Still indexed but target unregistered ⇒ same (insert after
            // finalize's take_waiters missed us). Stale timeouts are safe
            // via WaitEpoch if finalize wins the race after this check.
            let still_waiting = matches!(
                shared.ask_waits.target_of(asker),
                Ok(Some(t)) if t == target
            );
            let target_alive = matches!(shared.directory.lookup(target), Ok(Some(_)));
            if !still_waiting || !target_alive {
                resume_ask_target_gone(shared, &mailbox, asker, dest_reg, target);
                return;
            }
            if let Some(delay) = timeout {
                let armed = shared.timer.schedule_receive_timeout(
                    delay,
                    asker,
                    mailbox.clone(),
                    dest_reg,
                    epoch,
                );
                if !armed {
                    fail_unarmed_timeout(shared, &mailbox, epoch);
                }
            }
        }
        Ok(Err(mut flow)) => {
            let _ = shared.ask_waits.remove_asker(asker);
            if let Some(msg) = flow.pending_message.take() {
                let Some(f) = resume_or_fail(shared, flow, dest_reg, msg) else {
                    return;
                };
                flow = f;
                flow.metrics
                    .messages_received
                    .fetch_add(1, Ordering::Relaxed);
            }
            enqueue_flow(shared, flow);
            wake_workers(shared);
        }
        Err((e, flow)) => {
            let _ = shared.ask_waits.remove_asker(asker);
            report_fault(e);
            finish_failed(shared, *flow, "mailbox unavailable".into());
        }
    }
}

/// Unpark an Ask whose target exited (or whose ask-wait membership was
/// cleared) before / while parking, and resume with `TAG_SYS_EXIT`.
pub(super) fn resume_ask_target_gone(
    shared: &Arc<Shared>,
    mailbox: &Mailbox,
    asker: FlowId,
    dest_reg: u8,
    target: FlowId,
) {
    if let Ok(Some(parked)) = mailbox.take_parked() {
        let _ = shared.ask_waits.remove_asker(asker);
        let hop = Value::Message(Message::linked_exit(
            target.as_u64(),
            FlowExitReason::Fault.as_u64(),
        ));
        let Some(parked) = resume_or_fail(shared, parked, dest_reg, hop) else {
            return;
        };
        parked
            .metrics
            .messages_received
            .fetch_add(1, Ordering::Relaxed);
        enqueue_flow(shared, parked);
        wake_workers(shared);
    }
}

pub(super) fn park_on_mailbox(
    shared: &Arc<Shared>,
    flow: Box<Flow>,
    dest_reg: u8,
    timeout: Option<Duration>,
    filter: WaitFilter,
) {
    let mailbox = flow.mailbox.clone();
    let pid = flow.id;

    match mailbox.park_filter(flow, filter) {
        Ok(Ok(epoch)) => {
            if finalize_if_killed(shared, &mailbox, pid) {
                return;
            }
            if let Some(delay) = timeout {
                let armed = shared.timer.schedule_receive_timeout(
                    delay,
                    pid,
                    mailbox.clone(),
                    dest_reg,
                    epoch,
                );
                if !armed {
                    fail_unarmed_timeout(shared, &mailbox, epoch);
                }
            }
        }
        Ok(Err(mut flow)) => {
            if let Some(msg) = flow.pending_message.take() {
                let Some(f) = resume_or_fail(shared, flow, dest_reg, msg) else {
                    return;
                };
                flow = f;
                flow.metrics
                    .messages_received
                    .fetch_add(1, Ordering::Relaxed);
            }
            enqueue_flow(shared, flow);
            wake_workers(shared);
        }
        Err((e, flow)) => {
            report_fault(e);
            finish_failed(shared, *flow, "mailbox unavailable".into());
        }
    }
}

pub(super) fn finish_ok(shared: &Shared, flow: Flow, value: Value) {
    match shared.host_await_failures.commit_success(flow.id) {
        Ok(Some(msg)) => {
            let _ = shared.kill_signals.take(flow.id);
            finalize_flow(
                shared,
                flow,
                FlowOutcome::Failed(msg),
                FlowExitReason::Fault,
            );
        }
        Ok(None) => {
            finalize_flow(
                shared,
                flow,
                FlowOutcome::Completed(value),
                FlowExitReason::Normal,
            );
        }
        Err(err) => {
            report_fault(err);
            finalize_flow(
                shared,
                flow,
                FlowOutcome::Failed("HostAwait failure table unavailable".into()),
                FlowExitReason::Fault,
            );
        }
    }
}

pub(super) fn note_message_sent(shared: &Shared, flow: &Flow) {
    RuntimeMetrics::inc(&shared.metrics.messages_sent);
    flow.metrics.messages_sent.fetch_add(1, Ordering::Relaxed);
}

/// The timeout could not be armed. The flow is already parked; take that
/// park back and fail it so the wait cannot sit forever.
pub(super) fn fail_unarmed_timeout(shared: &Shared, mailbox: &Mailbox, epoch: WaitEpoch) {
    match mailbox.take_parked_at(epoch) {
        Ok(Some(flow)) => finish_failed(shared, *flow, "timer unavailable".into()),
        Ok(None) => {}
        Err(e) => report_fault(e),
    }
}

pub(super) fn finish_failed(shared: &Shared, flow: Flow, msg: String) {
    finalize_flow(
        shared,
        flow,
        FlowOutcome::Failed(msg),
        FlowExitReason::Fault,
    );
}

pub(super) fn finish_quota(shared: &Shared, flow: Flow, err: crate::scheduler::quota::QuotaError) {
    crate::scheduler::runtime::record_quota_exceeded(shared, err);
    finish_failed(shared, flow, err.to_string());
}

pub(super) fn finish_spawn_err(
    shared: &Shared,
    flow: Flow,
    err: crate::scheduler::error::SpawnError,
) {
    if matches!(err, crate::scheduler::error::SpawnError::SpawnRateExceeded) {
        crate::scheduler::runtime::record_quota_exceeded(
            shared,
            crate::scheduler::quota::QuotaError::SpawnRateExceeded,
        );
    }
    finish_failed(shared, flow, err.to_string());
}

/// `Some` means the hop landed before the sender parked, so the caller
/// keeps running `flow`. `None` means the flow was parked or finalized.
pub(super) fn park_waiting_send(
    shared: &Shared,
    mut flow: Box<Flow>,
    target: FlowId,
    stamped: Value,
    pending: PendingSend,
) -> Option<Box<Flow>> {
    flow.pending_send = Some(pending);
    flow.hop_charge = crate::vm::in_flight_hop_charge(&stamped);
    if let Err(e) = shared.waiting_send_at.insert(flow.id, target) {
        report_fault(e);
        finalize_flow(
            shared,
            *flow,
            FlowOutcome::Failed("waiting-send index".into()),
            FlowExitReason::Fault,
        );
        return None;
    }
    let sender = flow.id;
    let Some(mailbox) = (match shared.directory.lookup(target) {
        Ok(m) => m,
        Err(e) => {
            report_fault(e);
            let _ = shared.waiting_send_at.remove(flow.id);
            finalize_flow(
                shared,
                *flow,
                FlowOutcome::Failed("send target gone".into()),
                FlowExitReason::Fault,
            );
            return None;
        }
    }) else {
        let _ = shared.waiting_send_at.remove(flow.id);
        finalize_flow(
            shared,
            *flow,
            FlowOutcome::Failed("send target gone".into()),
            FlowExitReason::Fault,
        );
        return None;
    };
    match mailbox.park_sender(flow, stamped) {
        ParkSender::Parked => {
            let _ = finalize_if_killed_waiting_send(shared, &mailbox, sender);
            None
        }
        ParkSender::Delivered(mut flow) => {
            let _ = shared.waiting_send_at.remove(flow.id);
            let hop = flow.take_hop_charge();
            if hop > 0 {
                flow.quota.free(hop);
            }
            flow.pending_send = None;
            Some(flow)
        }
        ParkSender::Closed(flow) => {
            let _ = shared.waiting_send_at.remove(flow.id);
            finalize_flow(
                shared,
                *flow,
                FlowOutcome::Failed("send target gone".into()),
                FlowExitReason::Fault,
            );
            None
        }
        ParkSender::Undeliverable(flow) => {
            let _ = shared.waiting_send_at.remove(flow.id);
            finalize_flow(
                shared,
                *flow,
                FlowOutcome::Failed("hop larger than target mailbox budget".into()),
                FlowExitReason::Fault,
            );
            None
        }
    }
}
