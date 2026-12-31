//! Fairness: a runnable flow gets a turn even when every worker is busy with
//! flows that never finish.
//!
//! Regression: a worker looked at the global queue only once its own deque
//! was empty, and that deque is LIFO. A flow that kept requeuing itself, or
//! two flows that kept waking each other, held the worker forever.
//!
//! One worker makes "every worker is busy" deterministic.

use std::time::{Duration, Instant};

use byteflow::{std_native_table, FlowOutcome, FuncId, Program, Runtime, RuntimeConfig, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const PATIENCE: Duration = Duration::from_secs(5);
const TAG_READY: i32 = 1;
const TAG_GO: i32 = 2;
const TAG_PING: i32 = 3;
const TAG_PONG: i32 = 4;

fn single_worker(program: Program) -> Result<Runtime, Box<dyn std::error::Error>> {
    Ok(Runtime::with_natives_and_config(
        program.build(),
        std_native_table(),
        RuntimeConfig {
            workers: 1,
            ..Default::default()
        },
    )?)
}

/// Answers every hop, forever.
fn add_pong(p: &mut Program) -> FuncId {
    p.function("pong", 0, |f| {
        let one = f.load_i32(1);
        let top = f.label();
        f.bind(top);
        let msg = f.receive();
        f.send_reply(msg, TAG_PONG, one);
        f.jump(top);
    })
}

fn add_quick(p: &mut Program) {
    p.function("quick", 0, |f| {
        let n = f.load_i32(7);
        f.return_(n);
    });
}

/// Starts `busy`, lets it settle, then expects `quick` to finish beside it.
fn quick_finishes_beside(program: Program) -> TestResult {
    let rt = single_worker(program)?;
    let busy = rt.function_index("busy").ok_or("missing busy")?;
    let quick = rt.function_index("quick").ok_or("missing quick")?;
    let busy = rt.spawn(busy, &[])?;
    std::thread::sleep(Duration::from_millis(50));
    let outcome = rt.spawn(quick, &[])?.join_timeout(PATIENCE);
    let still_busy = busy.try_join().is_none();
    rt.shutdown();
    assert!(still_busy, "the busy flow ended, so nothing was contended");
    assert!(
        matches!(outcome, Some(FlowOutcome::Completed(Value::Int(7)))),
        "quick flow was starved: {outcome:?}"
    );
    Ok(())
}

#[test]
fn a_spinning_flow_does_not_starve_a_new_flow() -> TestResult {
    let mut p = Program::new("spin");
    p.function("busy", 0, |f| {
        let top = f.label();
        f.bind(top);
        f.jump(top);
    });
    add_quick(&mut p);
    quick_finishes_beside(p)
}

#[test]
fn two_chatting_flows_do_not_starve_a_new_flow() -> TestResult {
    let mut p = Program::new("chat");
    let pong = add_pong(&mut p);
    p.function("busy", 0, |f| {
        let peer = f.spawn(pong, &[]);
        let one = f.load_i32(1);
        let top = f.label();
        f.bind(top);
        let ping = f.hop_fresh(TAG_PING, one);
        f.send(peer, ping);
        f.receive();
        f.jump(top);
    });
    add_quick(&mut p);
    quick_finishes_beside(p)
}

/// `waiter` is woken onto the worker's own deque, below two flows that keep
/// waking each other.
#[test]
fn two_chatting_flows_do_not_starve_a_flow_queued_below_them() -> TestResult {
    let mut p = Program::new("buried");
    let pong = add_pong(&mut p);
    let waiter = p.function("waiter", 1, |f| {
        let hub = f.reg(0);
        let one = f.load_i32(1);
        let ready = f.hop_fresh(TAG_READY, one);
        f.send(hub, ready);
        f.receive_match_imm(TAG_GO as u16);
        f.return_(one);
    });
    p.function("busy", 0, |f| {
        let me = f.self_cap();
        let one = f.load_i32(1);
        let peer = f.spawn(pong, &[]);
        let waiter = f.spawn(waiter, &[me]);
        f.receive_match_imm(TAG_READY as u16);
        let go = f.hop_fresh(TAG_GO, one);
        f.send(waiter, go);
        let top = f.label();
        f.bind(top);
        let ping = f.hop_fresh(TAG_PING, one);
        f.send(peer, ping);
        f.receive_match_imm(TAG_PONG as u16);
        f.jump(top);
    });

    let rt = single_worker(p)?;
    let busy = rt.function_index("busy").ok_or("missing busy")?;
    let busy = rt.spawn(busy, &[])?;
    let deadline = Instant::now() + PATIENCE;
    // `waiter` is the only flow here that ever completes.
    while rt.metrics().processes_completed == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let completed = rt.metrics().processes_completed;
    let still_busy = busy.try_join().is_none();
    rt.shutdown();
    assert!(still_busy, "the busy flow ended, so nothing was contended");
    assert_eq!(completed, 1, "the woken flow was starved");
    Ok(())
}
