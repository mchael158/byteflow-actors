//! Door flow: an ordered chain of supplement Caps in front of an owner.
//!
//! The owner answers `DELIVER` by adding 1 and replying `REPLACE`, so a
//! finished enter is visible as `payload + supplements + 1`. A reject or a
//! dead supplement stops before that add.

use std::time::Duration;

use byteflow::supplement::{
    install_supplement_door, supplement_attach, supplement_detach, supplement_enter,
    TAG_SUPP_FOLLOW, TAG_SUPP_REJECT, TAG_SUPP_REPLACE,
};
use byteflow::{
    std_native_table, FlowHandle, FlowOutcome, Program, Runtime, RuntimeConfig, Value,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const NAME: &str = "front";

fn owner(program: &mut Program) -> u32 {
    program.function("owner", 0, |f| {
        let again = f.label();
        f.bind(again);
        let msg = f.receive();
        let payload = f.hop_payload(msg);
        f.add_imm(payload, 1);
        f.send_reply(msg, i32::from(TAG_SUPP_REPLACE), payload);
        f.jump(again);
    })
}

fn reply_const(program: &mut Program, name: &str, tag: u16, value: i32) -> u32 {
    program.function(name, 0, |f| {
        let again = f.label();
        f.bind(again);
        let msg = f.receive();
        let payload = f.load_i32(value);
        f.send_reply(msg, i32::from(tag), payload);
        f.jump(again);
    })
}

fn reply_follow(program: &mut Program, name: &str) -> u32 {
    program.function(name, 0, |f| {
        let again = f.label();
        f.bind(again);
        let msg = f.receive();
        let payload = f.hop_payload(msg);
        f.send_reply(msg, i32::from(TAG_SUPP_FOLLOW), payload);
        f.jump(again);
    })
}

fn runtime(chunk: byteflow::Chunk) -> Result<Runtime, Box<dyn std::error::Error>> {
    Ok(Runtime::with_natives_and_config(
        chunk,
        std_native_table(),
        RuntimeConfig {
            workers: 4,
            ..RuntimeConfig::default()
        },
    )?)
}

fn wait_door(
    rt: &Runtime,
    door: &FlowHandle,
    name: &str,
) -> Result<byteflow::CapId, Box<dyn std::error::Error>> {
    for _ in 0..100 {
        if let Some(cap) = rt.whereis(name)? {
            return Ok(cap);
        }
        if let Some(outcome) = door.try_join() {
            return Err(format!("door stopped before register_name: {outcome:?}").into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Err(format!("door {name} did not register").into())
}

fn completed(handle: &FlowHandle) -> Result<Value, Box<dyn std::error::Error>> {
    match handle.join_timeout(Duration::from_secs(5)) {
        Some(FlowOutcome::Completed(value)) => Ok(value),
        Some(FlowOutcome::Failed(reason)) => Err(reason.into()),
        None => Err("flow still running after 5s".into()),
    }
}

fn record(value: Value) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    match value {
        Value::Record(fields) => Ok(fields.iter().cloned().collect()),
        other => Err(format!("expected record, got {other:?}").into()),
    }
}

fn as_int(value: &Value) -> Result<i64, Box<dyn std::error::Error>> {
    match value {
        Value::Int(n) => Ok(*n),
        other => Err(format!("expected int, got {other:?}").into()),
    }
}

fn pack(f: &mut byteflow::Fn<'_>, regs: &[byteflow::Reg]) -> byteflow::Reg {
    let Some(len) = u8::try_from(regs.len()).ok() else {
        return f.load_i32(0);
    };
    let window = f.window(len);
    for (i, reg) in regs.iter().enumerate() {
        let Ok(offset) = u8::try_from(i) else {
            continue;
        };
        f.mov(window.at(offset), *reg);
    }
    let mut ordered = Vec::with_capacity(regs.len());
    for i in 0..len {
        ordered.push(window.at(i));
    }
    f.record_pack(&ordered)
}

struct Door {
    rt: Runtime,
    handle: FlowHandle,
    cap: byteflow::CapId,
}

fn spawn_door(
    chunk: byteflow::Chunk,
    door_fn: u32,
    owner_fn: u32,
) -> Result<Door, Box<dyn std::error::Error>> {
    let rt = runtime(chunk)?;
    let owner = rt.spawn(owner_fn, &[])?;
    let owner_cap = rt.mint_cap(owner.id())?;
    let handle = rt.spawn(door_fn, &[Value::Cap(owner_cap)])?;
    let cap = wait_door(&rt, &handle, NAME)?;
    Ok(Door { rt, handle, cap })
}

#[test]
fn follow_keeps_the_value_and_the_owner_still_runs() -> TestResult {
    let mut program = Program::new("follow");
    let owner_fn = owner(&mut program);
    let follow = reply_follow(&mut program, "follow");
    let door_fn = install_supplement_door(&mut program, NAME)?;
    let client = program.function("client", 3, |f| {
        let door = f.reg(0);
        let first = f.reg(1);
        let second = f.reg(2);
        let five = f.load_i32(5);
        let bare = supplement_enter(f, door, five);
        let bare_tag = f.hop_tag(bare);
        let bare_body = f.hop_payload(bare);
        let zero = f.load_i32(0);
        let one = f.load_i32(1);
        let _attached = supplement_attach(f, door, zero, first);
        let _attached = supplement_attach(f, door, one, second);
        let five = f.load_i32(5);
        let chained = supplement_enter(f, door, five);
        let chained_tag = f.hop_tag(chained);
        let chained_body = f.hop_payload(chained);
        let packed = pack(f, &[bare_tag, bare_body, chained_tag, chained_body]);
        f.return_(packed);
    });
    let chunk = program.build();
    let door = spawn_door(chunk, door_fn, owner_fn)?;
    let left = door.rt.spawn(follow, &[])?;
    let right = door.rt.spawn(follow, &[])?;
    let left_cap = door.rt.mint_cap(left.id())?;
    let right_cap = door.rt.mint_cap(right.id())?;
    let handle = door.rt.spawn(
        client,
        &[
            Value::Cap(door.cap),
            Value::Cap(left_cap),
            Value::Cap(right_cap),
        ],
    )?;
    let fields = record(completed(&handle)?)?;
    assert_eq!(as_int(&fields[0])?, i64::from(TAG_SUPP_FOLLOW));
    assert_eq!(as_int(&fields[1])?, 6);
    assert_eq!(as_int(&fields[2])?, i64::from(TAG_SUPP_FOLLOW));
    assert_eq!(as_int(&fields[3])?, 6);
    Ok(())
}

#[test]
fn replace_order_follows_attach_and_detach() -> TestResult {
    let mut program = Program::new("order");
    let owner_fn = owner(&mut program);
    let ten = reply_const(&mut program, "ten", TAG_SUPP_REPLACE, 10);
    let twenty = reply_const(&mut program, "twenty", TAG_SUPP_REPLACE, 20);
    let door_fn = install_supplement_door(&mut program, NAME)?;
    let client = program.function("client", 3, |f| {
        let door = f.reg(0);
        let cap_a = f.reg(1);
        let cap_b = f.reg(2);
        let zero = f.load_i32(0);
        let one = f.load_i32(1);
        let _ack = supplement_attach(f, door, zero, cap_a);
        let _ack = supplement_attach(f, door, one, cap_b);
        let start = f.load_i32(0);
        let entered = supplement_enter(f, door, start);
        let first = f.hop_payload(entered);
        let _ack = supplement_detach(f, door, one);
        let start = f.load_i32(0);
        let entered = supplement_enter(f, door, start);
        let second = f.hop_payload(entered);
        let _ack = supplement_attach(f, door, zero, cap_b);
        let start = f.load_i32(0);
        let entered = supplement_enter(f, door, start);
        let third = f.hop_payload(entered);
        let packed = pack(f, &[first, second, third]);
        f.return_(packed);
    });
    let chunk = program.build();
    let door = spawn_door(chunk, door_fn, owner_fn)?;
    let flow_a = door.rt.spawn(ten, &[])?;
    let flow_b = door.rt.spawn(twenty, &[])?;
    let cap_a = door.rt.mint_cap(flow_a.id())?;
    let cap_b = door.rt.mint_cap(flow_b.id())?;
    let handle = door.rt.spawn(
        client,
        &[Value::Cap(door.cap), Value::Cap(cap_a), Value::Cap(cap_b)],
    )?;
    let fields = record(completed(&handle)?)?;
    // A then B: B writes 20, owner adds 1.
    assert_eq!(as_int(&fields[0])?, 21);
    // B detached: A writes 10, owner adds 1.
    assert_eq!(as_int(&fields[1])?, 11);
    // B inserted at 0, then A: A writes 10, owner adds 1.
    assert_eq!(as_int(&fields[2])?, 11);
    Ok(())
}

#[test]
fn reject_stops_before_the_owner() -> TestResult {
    let mut program = Program::new("reject");
    let owner_fn = owner(&mut program);
    let rejector = reply_const(&mut program, "rejector", TAG_SUPP_REJECT, 0);
    let later = reply_const(&mut program, "later", TAG_SUPP_REPLACE, 20);
    let door_fn = install_supplement_door(&mut program, NAME)?;
    let client = program.function("client", 3, |f| {
        let door = f.reg(0);
        let cap_a = f.reg(1);
        let cap_b = f.reg(2);
        let zero = f.load_i32(0);
        let one = f.load_i32(1);
        let _ack = supplement_attach(f, door, zero, cap_a);
        let _ack = supplement_attach(f, door, one, cap_b);
        let five = f.load_i32(5);
        let reply = supplement_enter(f, door, five);
        let tag = f.hop_tag(reply);
        let body = f.hop_payload(reply);
        let packed = pack(f, &[tag, body]);
        f.return_(packed);
    });
    let chunk = program.build();
    let door = spawn_door(chunk, door_fn, owner_fn)?;
    let flow_a = door.rt.spawn(rejector, &[])?;
    let flow_b = door.rt.spawn(later, &[])?;
    let cap_a = door.rt.mint_cap(flow_a.id())?;
    let cap_b = door.rt.mint_cap(flow_b.id())?;
    let handle = door.rt.spawn(
        client,
        &[Value::Cap(door.cap), Value::Cap(cap_a), Value::Cap(cap_b)],
    )?;
    let fields = record(completed(&handle)?)?;
    assert_eq!(as_int(&fields[0])?, i64::from(TAG_SUPP_REJECT));
    assert_eq!(as_int(&fields[1])?, 5);
    Ok(())
}
