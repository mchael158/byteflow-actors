//! Primary API for assembling [`Chunk`] programs in host Rust.
//!
//! Use [`Program`] to define a module and [`Fn`] to emit each function with
//! named registers instead of manual `r0` / `emit_*` bookkeeping.
//!
//! ```rust
//! use byteflow::Program;
//!
//! let mut program = Program::new("count");
//! program.function("main", 0, |f| {
//!     let limit = f.load_int(100);
//!     let counter = f.load_i32(0);
//!     f.while_lt(counter, limit, |f| f.add_imm(counter, 1));
//!     f.return_(counter);
//! });
//! let chunk = program.build();
//! ```

// Docs ratchet: public items here predate `missing_docs`. Delete this
// allow once they are documented; new files get the lint by default.
#![allow(missing_docs)]

use super::builder::ChunkBuilder;

pub use super::builder::Label;
use super::chunk::Chunk;
use super::opcode::Opcode;
use super::value::Value;

/// Function index returned by [`Program::function`].
pub type FuncId = u32;

/// A virtual register in the current function.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Reg(u8);

impl Reg {
    /// Underlying register index in the bytecode function frame.
    pub const fn index(self) -> u8 {
        self.0
    }
}

impl From<Reg> for u8 {
    fn from(r: Reg) -> u8 {
        r.0
    }
}

/// Contiguous register window (e.g. four slots for `make_msg` natives).
#[derive(Clone, Copy, Debug)]
pub struct RegWindow {
    base: Reg,
    len: u8,
}

impl RegWindow {
    /// First register in the window (native result lands here for `make_msg`).
    pub fn base(self) -> Reg {
        self.base
    }

    /// Register at offset `i` within the window (`0 <= i < len`).
    pub fn at(self, i: u8) -> Reg {
        debug_assert!(i < self.len, "RegWindow index out of bounds");
        match self.base.0.checked_add(i) {
            Some(idx) => Reg(idx),
            None => Reg(u8::MAX),
        }
    }
}

/// Assemble one bytecode module.
pub struct Program {
    inner: ChunkBuilder,
}

impl Program {
    /// Start a new module named `name`.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            inner: ChunkBuilder::new(name),
        }
    }

    /// Define a function and run `body` against a fresh [`Fn`] context.
    ///
    /// Returns the function index for [`Fn::spawn`] / [`Fn::call`]
    /// (pass argument registers as `&[Reg]`, not a bare argc).
    pub fn function(
        &mut self,
        name: impl Into<String>,
        arity: u8,
        body: impl FnOnce(&mut Fn<'_>),
    ) -> FuncId {
        let mut f = Fn::open(&mut self.inner, name, arity);
        let id = f.function;
        body(&mut f);
        id
    }

    /// Define a function with an explicit register-file size.
    ///
    /// Useful for fixed register layouts (`reg(255)`) or verification demos
    /// where `num_registers < arity` must fail static checks.
    pub fn function_raw(
        &mut self,
        name: impl Into<String>,
        arity: u8,
        num_registers: u8,
        body: impl FnOnce(&mut Fn<'_>),
    ) -> FuncId {
        let mut f = Fn::open_with(&mut self.inner, name, arity, num_registers);
        let id = f.function;
        body(&mut f);
        id
    }

    /// Look up a function index by name (available before [`Self::build`]).
    pub fn function_index(&self, name: &str) -> Option<FuncId> {
        self.inner.function_index(name)
    }

    /// Finish assembly and produce an immutable [`Chunk`].
    pub fn build(self) -> Chunk {
        self.inner.finish()
    }
}

/// Emit instructions for one bytecode function.
pub struct Fn<'a> {
    b: &'a mut ChunkBuilder,
    function: FuncId,
    next_reg: u8,
}

impl<'a> Fn<'a> {
    fn open(b: &'a mut ChunkBuilder, name: impl Into<String>, arity: u8) -> Self {
        // Parameters occupy `r0..arity`. Locals continue from there, so a
        // 0-arity function starts at `r0` instead of leaving four dead slots.
        Self::open_with(b, name, arity, arity)
    }

    fn open_with(
        b: &'a mut ChunkBuilder,
        name: impl Into<String>,
        arity: u8,
        num_registers: u8,
    ) -> Self {
        let function = b.begin_function(name, arity, num_registers);
        Self {
            b,
            function,
            next_reg: num_registers,
        }
    }

    /// Allocate a fresh local register.
    ///
    /// A frame is at most 255 slots (`num_registers` is a `u8`), so index
    /// 255 is not a real register. One more `local` emits `Trap` and returns
    /// `r0` instead of aliasing an existing slot.
    pub fn local(&mut self) -> Reg {
        if self.next_reg == u8::MAX {
            self.b.emit_trap(0);
            return Reg(0);
        }
        let reg = Reg(self.next_reg);
        self.next_reg += 1;
        self.b.set_num_registers(self.function, self.next_reg);
        reg
    }

    /// Bind to an explicit register index without growing the declared frame.
    pub fn reg(&mut self, index: u8) -> Reg {
        Reg(index)
    }

    /// Ensure the register file is at least `count` slots wide.
    pub fn reserve(&mut self, count: u8) {
        if count > self.next_reg {
            self.next_reg = count;
            self.b.set_num_registers(self.function, self.next_reg);
        }
    }

    /// Allocate `count` contiguous locals; useful before [`Self::native_n`].
    ///
    /// When the window does not fit, one `Trap` is emitted and `next_reg`
    /// stays put. Calling [`Self::local`] for the overflow used to emit a
    /// trap per missing slot and still report the original length.
    pub fn window(&mut self, count: u8) -> RegWindow {
        let base_idx = self.next_reg;
        if count > 0 && u16::from(base_idx) + u16::from(count) > 255 {
            self.b.emit_trap(0);
            return RegWindow {
                base: Reg(base_idx),
                len: count,
            };
        }
        for _ in 0..count {
            let _ = self.local();
        }
        RegWindow {
            base: Reg(base_idx),
            len: count,
        }
    }

    /// Fresh contiguous locals `r[start .. start+count]`, or `None` if that
    /// window would leave the register file.
    ///
    /// A frame holds at most 255 slots, indexes `0..=254`. The exclusive end
    /// `start + count` is therefore at most 255. The old bound allowed 256,
    /// so the last `local` emitted `Trap` and returned `r0` before this
    /// function gave up.
    fn alloc_contig(&mut self, count: u8) -> Option<Reg> {
        if count == 0 {
            return None;
        }
        let start = self.next_reg;
        if u16::from(start) + u16::from(count) > 255 {
            return None;
        }
        for i in 0..count {
            let r = self.local();
            if r.0 != start.saturating_add(i) {
                return None;
            }
        }
        Some(Reg(start))
    }

    fn copy_window(&mut self, base: Reg, args: &[Reg]) {
        for (i, &src) in args.iter().enumerate() {
            let Ok(off) = u8::try_from(i) else {
                self.b.emit_trap(0);
                return;
            };
            let Some(idx) = base.0.checked_add(off) else {
                self.b.emit_trap(0);
                return;
            };
            let slot = Reg(idx);
            if slot != src {
                self.b.emit_move(slot.0, src.0);
            }
        }
    }

    /// Fail-closed pack: Trap so the VM never runs a half-built Call/Spawn.
    fn fail_pack(&mut self) -> Reg {
        self.b.emit_trap(0);
        self.local()
    }

    /// Load a small immediate into a new local.
    pub fn load_i32(&mut self, n: i32) -> Reg {
        let reg = self.local();
        self.b.emit_load_imm(reg.0, n);
        reg
    }

    /// Load a constant-pool integer into a new local.
    pub fn load_int(&mut self, n: i64) -> Reg {
        let konst = self.b.const_(Value::Int(n));
        let reg = self.local();
        self.b.emit_load_const(reg.0, konst);
        reg
    }

    /// Store an immediate into an existing register.
    pub fn set(&mut self, reg: Reg, imm: i32) {
        self.b.emit_load_imm(reg.0, imm);
    }

    /// `dst = src`
    pub fn mov(&mut self, dst: Reg, src: Reg) {
        self.b.emit_move(dst.0, src.0);
    }

    fn binop(&mut self, op: Opcode, lhs: Reg, rhs: Reg) -> Reg {
        let dst = self.local();
        self.b.emit_binop(op, dst.0, lhs.0, rhs.0);
        dst
    }

    /// `dst = lhs + rhs` into a new local.
    pub fn add(&mut self, lhs: Reg, rhs: Reg) -> Reg {
        self.binop(Opcode::Add, lhs, rhs)
    }

    /// `dst += imm` in place. One [`Opcode::AddImm`], no scratch register.
    pub fn add_imm(&mut self, dst: Reg, imm: i32) {
        self.b.emit_add_imm(dst.0, dst.0, imm);
    }

    /// `dst -= imm` in place. One [`Opcode::SubImm`].
    pub fn sub_imm(&mut self, dst: Reg, imm: i32) {
        self.b.emit_sub_imm(dst.0, dst.0, imm);
    }

    /// `lhs < imm` as `Bool`, in a fresh local. One [`Opcode::LtImm`].
    pub fn lt_imm(&mut self, lhs: Reg, imm: i32) -> Reg {
        let dst = self.local();
        self.b.emit_lt_imm(dst.0, lhs.0, imm);
        dst
    }

    /// `dst *= imm` in place. One [`Opcode::MulImm`]. Integer multiply wraps.
    pub fn mul_imm(&mut self, dst: Reg, imm: i32) {
        self.b.emit_mul_imm(dst.0, dst.0, imm);
    }

    /// `lhs <= imm` as `Bool`, in a fresh local. One [`Opcode::LeImm`].
    pub fn le_imm(&mut self, lhs: Reg, imm: i32) -> Reg {
        let dst = self.local();
        self.b.emit_le_imm(dst.0, lhs.0, imm);
        dst
    }

    /// `lhs & rhs` into a new local. Both operands must be `Int` at runtime.
    pub fn bit_and(&mut self, lhs: Reg, rhs: Reg) -> Reg {
        self.bitop(Opcode::BitAnd, lhs, rhs)
    }

    /// `lhs | rhs` into a new local.
    pub fn bit_or(&mut self, lhs: Reg, rhs: Reg) -> Reg {
        self.bitop(Opcode::BitOr, lhs, rhs)
    }

    /// `lhs ^ rhs` into a new local.
    pub fn bit_xor(&mut self, lhs: Reg, rhs: Reg) -> Reg {
        self.bitop(Opcode::BitXor, lhs, rhs)
    }

    /// `!src` into a new local.
    pub fn bit_not(&mut self, src: Reg) -> Reg {
        let dst = self.local();
        self.b.emit_bit_not(dst.0, src.0);
        dst
    }

    /// `lhs << rhs` into a new local. The count keeps its low 6 bits.
    pub fn shl(&mut self, lhs: Reg, rhs: Reg) -> Reg {
        self.bitop(Opcode::Shl, lhs, rhs)
    }

    /// Arithmetic `lhs >> rhs` into a new local. The count keeps its low 6 bits.
    pub fn shr(&mut self, lhs: Reg, rhs: Reg) -> Reg {
        self.bitop(Opcode::Shr, lhs, rhs)
    }

    fn bitop(&mut self, op: Opcode, lhs: Reg, rhs: Reg) -> Reg {
        let dst = self.local();
        self.b.emit_bit_binop(op, dst.0, lhs.0, rhs.0);
        dst
    }

    /// Pack `items` into a new list local.
    ///
    /// `items` must be contiguous (`rN, rN+1, …`), at most
    /// [`crate::MAX_LIST_LEN`] long, and inside indexes `0..=254`. A gap is
    /// not packed from the first register: that used to read whatever sat
    /// between the holes. The failure is a `Trap`, same as an unbound label.
    pub fn list_pack(&mut self, items: &[Reg]) -> Reg {
        self.pack_sequence(items, crate::MAX_LIST_LEN, true)
    }

    pub fn list_get(&mut self, list: Reg, index: i32) -> Reg {
        let dst = self.local();
        self.b.emit_list_get(dst.0, list.0, index);
        dst
    }

    pub fn list_len(&mut self, list: Reg) -> Reg {
        let dst = self.local();
        self.b.emit_list_len(dst.0, list.0);
        dst
    }

    /// Pack contiguous registers into a positional record. Same layout rules
    /// as [`Self::list_pack`]. At most [`crate::MAX_RECORD_LEN`] fields.
    pub fn record_pack(&mut self, fields: &[Reg]) -> Reg {
        self.pack_sequence(fields, crate::MAX_RECORD_LEN, false)
    }

    pub fn record_get(&mut self, record: Reg, index: i32) -> Reg {
        let dst = self.local();
        self.b.emit_record_get(dst.0, record.0, index);
        dst
    }

    pub fn record_len(&mut self, record: Reg) -> Reg {
        let dst = self.local();
        self.b.emit_record_len(dst.0, record.0);
        dst
    }

    /// Pack `pairs` into a map. Each pair is `(key, value)` already in
    /// registers, laid out as `key, value, key, value` from the first key.
    /// Keys are `Int` or `Str`. At most [`crate::MAX_MAP_LEN`] pairs.
    ///
    /// A hole or a value that is not the next register traps. The previous
    /// encoding counted the pairs and started at the first key, so the
    /// instruction read the registers in between.
    pub fn map_pack(&mut self, pairs: &[(Reg, Reg)]) -> Reg {
        if !contiguous_pairs(pairs) {
            return self.fail_pack();
        }
        let dst = self.local();
        let base = match pairs.first() {
            Some((key, _)) => key.0,
            None => 0,
        };
        let count = match i32::try_from(pairs.len()) {
            Ok(n) => n,
            Err(_) => return self.fail_pack(),
        };
        self.b.emit_map_pack(dst.0, base, count);
        dst
    }

    fn pack_sequence(&mut self, items: &[Reg], max_len: usize, list: bool) -> Reg {
        if items.len() > max_len || !contiguous_regs(items) {
            return self.fail_pack();
        }
        let dst = self.local();
        let base = match items.first() {
            Some(reg) => reg.0,
            None => 0,
        };
        let count = match i32::try_from(items.len()) {
            Ok(n) => n,
            Err(_) => return self.fail_pack(),
        };
        if list {
            self.b.emit_list_pack(dst.0, base, count);
        } else {
            self.b.emit_record_pack(dst.0, base, count);
        }
        dst
    }

    pub fn map_get(&mut self, map: Reg, key: Reg) -> Reg {
        let dst = self.local();
        self.b.emit_map_get(dst.0, map.0, key.0);
        dst
    }

    pub fn map_len(&mut self, map: Reg) -> Reg {
        let dst = self.local();
        self.b.emit_map_len(dst.0, map.0);
        dst
    }

    /// Open this flow's table and return its Cap (`SEND` and `RECV`).
    pub fn table_open(&mut self, name: Reg) -> Reg {
        let dst = self.local();
        self.b.emit_table_open(dst.0, name.0);
        dst
    }

    /// Read `key` from `table`. Missing key yields `Unit`.
    pub fn table_get(&mut self, table: Reg, key: Reg) -> Reg {
        let dst = self.local();
        self.b.emit_table_get(dst.0, table.0, key.0);
        dst
    }

    /// Store `value` at `key` in `table`.
    pub fn table_put(&mut self, table: Reg, key: Reg, value: Reg) {
        self.b.emit_table_put(table.0, key.0, value.0);
    }

    pub fn sub(&mut self, lhs: Reg, rhs: Reg) -> Reg {
        self.binop(Opcode::Sub, lhs, rhs)
    }

    pub fn mul(&mut self, lhs: Reg, rhs: Reg) -> Reg {
        self.binop(Opcode::Mul, lhs, rhs)
    }

    pub fn div(&mut self, lhs: Reg, rhs: Reg) -> Reg {
        self.binop(Opcode::Div, lhs, rhs)
    }

    pub fn modulo(&mut self, lhs: Reg, rhs: Reg) -> Reg {
        self.binop(Opcode::Mod, lhs, rhs)
    }

    pub fn neg(&mut self, src: Reg) -> Reg {
        let dst = self.local();
        self.b.emit_neg(dst.0, src.0);
        dst
    }

    pub fn eq(&mut self, lhs: Reg, rhs: Reg) -> Reg {
        self.binop(Opcode::Eq, lhs, rhs)
    }

    /// `lhs == imm` as `Bool`, in a fresh local. One [`Opcode::EqImm`].
    ///
    /// The immediate is an `Int`. A float in `lhs` compares unequal.
    pub fn eq_imm(&mut self, lhs: Reg, imm: i32) -> Reg {
        let dst = self.local();
        self.b.emit_eq_imm(dst.0, lhs.0, imm);
        dst
    }

    pub fn lt(&mut self, lhs: Reg, rhs: Reg) -> Reg {
        self.binop(Opcode::Lt, lhs, rhs)
    }

    pub fn le(&mut self, lhs: Reg, rhs: Reg) -> Reg {
        self.binop(Opcode::Le, lhs, rhs)
    }

    /// While `counter < limit` (interpreter `Branch` skips on falsy).
    pub fn while_lt<F>(&mut self, counter: Reg, limit: Reg, body: F)
    where
        F: FnOnce(&mut Fn<'_>),
    {
        let head = self.b.new_label();
        let done = self.b.new_label();
        let cond = self.local();
        self.b.bind_label(head);
        self.b.emit_binop(Opcode::Lt, cond.0, counter.0, limit.0);
        self.b.emit_branch(cond.0, done);
        body(self);
        self.b.emit_jump(head);
        self.b.bind_label(done);
    }

    pub fn label(&mut self) -> Label {
        self.b.new_label()
    }

    pub fn bind(&mut self, label: Label) {
        self.b.bind_label(label);
    }

    pub fn move_reg(&mut self, dst: Reg, src: Reg) {
        self.b.emit_move(dst.0, src.0);
    }

    pub fn jump(&mut self, label: Label) {
        self.b.emit_jump(label);
    }

    /// Branch when `cond` is falsy (`0`).
    pub fn branch_if_falsy(&mut self, cond: Reg, target: Label) {
        self.b.emit_branch(cond.0, target);
    }

    pub fn return_(&mut self, value: Reg) {
        self.b.emit_return(value.0);
    }

    /// Call `function` with `args` packed into a fresh `Call` window.
    ///
    /// The ISA reads `r[dst .. dst+argc]` and writes the result to `r[dst]`.
    /// This copies `args` into that window so `call(fn, &[a, b])` after
    /// `load_i32` actually passes those values — a bare argc does not.
    pub fn call(&mut self, function: FuncId, args: &[Reg]) -> Reg {
        let Some(argc) = u8::try_from(args.len()).ok() else {
            return self.fail_pack();
        };
        let dst = if argc == 0 {
            self.local()
        } else {
            match self.alloc_contig(argc) {
                Some(base) => {
                    self.copy_window(base, args);
                    base
                }
                None => return self.fail_pack(),
            }
        };
        self.b.emit_call(dst.0, function, argc);
        dst
    }

    pub fn halt(&mut self) {
        self.b.emit_halt();
    }

    pub fn yield_(&mut self) {
        self.b.emit_yield();
    }

    pub fn sleep(&mut self, millis: Reg) {
        self.b.emit_sleep(millis.0);
    }

    pub fn exit(&mut self, reg: Reg) {
        self.b.emit_exit(reg.0);
    }

    /// Self Cap ([`CapRights::ADDRESSING`](crate::CapRights::ADDRESSING):
    /// `SEND|ASK|LINK|MONITOR` for this flow).
    ///
    /// Despite the opcode name (`SelfPid`), the value is a [`crate::Value::Cap`],
    /// not a Pid. In BEAM terms this is closer to a **reply address** grant
    /// than to `self()` — use [`Self::hop_sender`] on a *delivered* hop for
    /// authenticated origin identity.
    pub fn self_cap(&mut self) -> Reg {
        let cap = self.local();
        self.b.emit_self_pid(cap.0);
        cap
    }

    /// Alias for [`Self::self_cap`] — preferred name when coming from BEAM.
    pub fn self_address(&mut self) -> Reg {
        self.self_cap()
    }

    /// Spawn `function` with `args` packed into `r[cap+1 .. cap+1+argc]`.
    ///
    /// The ISA writes the child Cap into `r[cap]` and reads arguments from
    /// the following slots — not from the registers you just `load_*`'d.
    /// This allocates that window and copies `args` into it.
    pub fn spawn(&mut self, function: FuncId, args: &[Reg]) -> Reg {
        self.spawn_with_rights(function, args, crate::bytecode::CapRights::FLOW)
    }

    /// Spawn a child that receives only `rights` ⊆ parent authority.
    pub fn spawn_with_rights(
        &mut self,
        function: FuncId,
        args: &[Reg],
        rights: crate::bytecode::CapRights,
    ) -> Reg {
        let Some(argc) = u8::try_from(args.len()).ok() else {
            return self.fail_pack();
        };
        let Some(window) = argc.checked_add(1) else {
            return self.fail_pack();
        };
        let Some(cap) = self.alloc_contig(window) else {
            return self.fail_pack();
        };
        self.copy_window(Reg(cap.0.saturating_add(1)), args);
        self.b.emit_spawn_with_rights(cap.0, function, argc, rights);
        cap
    }

    /// Spawn with `rights = NONE` (confined by default).
    pub fn spawn_confined(&mut self, function: FuncId, args: &[Reg]) -> Reg {
        self.spawn_with_rights(function, args, crate::bytecode::CapRights::NONE)
    }

    /// Spawn into an explicit destination. Args must already sit in
    /// `r[dst+1 .. dst+1+argc]` (see [`Self::window`]). Prefer [`Self::spawn`].
    pub fn spawn_at(&mut self, dst: Reg, function: FuncId, argc: u8) {
        self.b.emit_spawn(dst.0, function, argc);
    }

    /// Spawn into `dst` with an explicit rights mask. Same packing contract
    /// as [`Self::spawn_at`].
    pub fn spawn_at_with_rights(
        &mut self,
        dst: Reg,
        function: FuncId,
        argc: u8,
        rights: crate::bytecode::CapRights,
    ) {
        self.b.emit_spawn_with_rights(dst.0, function, argc, rights);
    }

    /// Attenuate `src` into a new Cap (rights mask is an immediate).
    /// Native mask is unchanged (`Delegate.c = 255`).
    pub fn delegate(&mut self, src: Reg, rights: crate::bytecode::CapRights) -> Reg {
        let dst = self.local();
        self.b.emit_delegate(dst.0, src.0, rights);
        dst
    }

    /// Like [`Self::delegate`], but AND the native mask from `native_cap`
    /// (`Delegate.c` is that register, not 255). `native_cap` must carry
    /// [`crate::CapRights::NATIVE`].
    pub fn delegate_with_native(
        &mut self,
        src: Reg,
        rights: crate::bytecode::CapRights,
        native_cap: Reg,
    ) -> Reg {
        let dst = self.local();
        self.b
            .emit_delegate_with_native(dst.0, src.0, rights, Some(native_cap.0));
        dst
    }

    pub fn send(&mut self, target_cap: Reg, msg: Reg) {
        self.b.emit_send(target_cap.0, msg.0);
    }

    /// Fire-and-forget hop (BEAM `!` / `gen_server:cast`).
    pub fn cast(&mut self, target_cap: Reg, msg: Reg) {
        self.send(target_cap, msg);
    }

    pub fn receive(&mut self) -> Reg {
        let msg = self.local();
        self.b.emit_receive(msg.0);
        msg
    }

    pub fn receive_timeout(&mut self, millis: Reg) -> Reg {
        let msg = self.local();
        self.b.emit_receive_timeout(msg.0, millis.0);
        msg
    }

    pub fn receive_match(&mut self, tag: Reg) -> Reg {
        let msg = self.local();
        self.b.emit_receive_match(msg.0, tag.0);
        msg
    }

    pub fn receive_match_imm(&mut self, tag: u16) -> Reg {
        let msg = self.local();
        self.b.emit_receive_match_imm(msg.0, tag);
        msg
    }

    /// Selective receive with BEAM `after`: `Unit` if `millis` elapses first.
    pub fn receive_match_timeout(&mut self, tag: Reg, millis: Reg) -> Reg {
        let msg = self.local();
        self.b.emit_receive_match_timeout(msg.0, tag.0, millis.0);
        msg
    }

    /// Immediate-tag selective receive with BEAM `after`.
    pub fn receive_match_imm_timeout(&mut self, tag: u16, millis: Reg) -> Reg {
        let msg = self.local();
        self.b.emit_receive_match_imm_timeout(msg.0, tag, millis.0);
        msg
    }

    /// BEAM `is_process_alive/1` for a Cap this flow holds.
    pub fn is_alive(&mut self, cap: Reg) -> Reg {
        let dst = self.local();
        self.b.emit_is_alive(dst.0, cap.0);
        dst
    }

    /// BEAM `exit/2`. `reason` is a [`crate::FlowExitReason`] as `Int` (`0..=6`).
    /// Needs `LINK` on `cap`. `Normal` does nothing. `Killed` ignores `trap_exit`.
    pub fn exit_signal(&mut self, cap: Reg, reason: Reg) {
        self.b.emit_exit_signal(cap.0, reason.0);
    }

    /// Process dictionary `put/2`. Returns the previous value or `Unit`.
    /// The value is a scalar, `Str`, or `Bytes`. Heap values stay charged
    /// after the source register is overwritten.
    pub fn dict_put(&mut self, key: Reg, value: Reg) -> Reg {
        let dst = self.local();
        self.b.emit_dict_put(dst.0, key.0, value.0);
        dst
    }

    /// Process dictionary `get/1`. Missing key → `Unit`.
    pub fn dict_get(&mut self, key: Reg) -> Reg {
        let dst = self.local();
        self.b.emit_dict_get(dst.0, key.0);
        dst
    }

    /// Process dictionary `erase/1`. Returns the removed value or `Unit`.
    pub fn dict_erase(&mut self, key: Reg) -> Reg {
        let dst = self.local();
        self.b.emit_dict_erase(dst.0, key.0);
        dst
    }

    /// Selective receive: tag and an `Int` payload compared with `bound`.
    ///
    /// `Eq`, `Lt`, and `Le` use signed integers. A hop whose payload is not
    /// that `Int`, or that fails the comparison, stays in the mailbox.
    pub fn receive_match_cmp(&mut self, tag: Reg, bound: Reg, cmp: crate::bytecode::IntCmp) -> Reg {
        let msg = self.local();
        self.b.emit_receive_match_cmp(msg.0, tag.0, bound.0, cmp);
        msg
    }

    /// Selective receive: application tag **and** `Int` payload equality.
    pub fn receive_match_eq(&mut self, tag: Reg, payload: Reg) -> Reg {
        let msg = self.local();
        self.b.emit_receive_match_eq(msg.0, tag.0, payload.0);
        msg
    }

    /// Selective receive: tag **and** structural equality with `payload`.
    ///
    /// `payload` may be any value (`Str`, `Bytes`, `Bool`, `Float`, nested
    /// hop). Non-matching hops stay queued.
    pub fn receive_match_value(&mut self, tag: Reg, payload: Reg) -> Reg {
        let msg = self.local();
        self.b.emit_receive_match_value(msg.0, tag.0, payload.0);
        msg
    }

    /// Deliver `msg` to `name` on `node` via [`crate::DistributionBridge`].
    pub fn send_remote(&mut self, node: Reg, name: Reg, msg: Reg) {
        self.b.emit_send_remote(node.0, name.0, msg.0);
    }

    /// Start a supervisor for this flow. Later [`Self::start_child`] attaches
    /// to it. `strategy` is one-for-one, one-for-all, or rest-for-one.
    pub fn start_supervisor(&mut self, strategy: crate::RestartStrategy) {
        let byte = match strategy {
            crate::RestartStrategy::OneForOne => 0,
            crate::RestartStrategy::OneForAll => 1,
            crate::RestartStrategy::RestForOne => 2,
        };
        self.b.emit_start_supervisor(byte);
    }

    /// OTP child of this flow's supervisor. Caller must have been started
    /// by [`crate::Supervisor`]. `policy` is Always / OnFailure / Never.
    pub fn start_child(&mut self, function: FuncId, policy: crate::RestartPolicy) -> Reg {
        let dst = self.local();
        self.b.emit_start_child(dst.0, function, policy.as_u8());
        dst
    }

    /// Server loop: `receive_match_imm(tag)` → `body` → jump back.
    pub fn actor_loop(&mut self, tag: u16, mut body: impl FnMut(&mut Self, Reg)) {
        let loop_lbl = self.label();
        self.bind(loop_lbl);
        let req = self.receive_match_imm(tag);
        body(self, req);
        self.jump(loop_lbl);
    }

    /// Next per-flow correlation id (`Int`, starts at 1).
    pub fn fresh_request_id(&mut self) -> Reg {
        let dst = self.local();
        self.b.emit_fresh_request_id(dst.0);
        dst
    }

    /// Wait for `tag == tag_reg` and `request_id == id_reg` (FIFO skip).
    pub fn receive_match_corr(&mut self, tag: Reg, request_id: Reg) -> Reg {
        let msg = self.local();
        self.b.emit_receive_match_corr(msg.0, tag.0, request_id.0);
        msg
    }

    /// Wait for immediate `tag` and `request_id == id_reg` (FIFO skip).
    pub fn receive_match_corr_imm(&mut self, tag: u16, request_id: Reg) -> Reg {
        let msg = self.local();
        self.b.emit_receive_match_corr_imm(msg.0, tag, request_id.0);
        msg
    }

    /// Wait for a hop whose `payload.wire_tag() == kind` (`0..=10`, FIFO skip).
    pub fn receive_match_kind(&mut self, kind: u8) -> Reg {
        let msg = self.local();
        self.b.emit_receive_match_kind(msg.0, kind);
        msg
    }

    /// Build a hop with a freshly minted `request_id`.
    ///
    /// The id is written straight into the `make_msg` window, so the usual
    /// copy from a temporary register is not emitted.
    pub fn hop_fresh(&mut self, tag: i32, payload: Reg) -> Reg {
        let w = self.window(3);
        self.b.emit_fresh_request_id(w.at(0).0);
        self.fill_msg_window(
            w,
            w.at(0),
            tag,
            payload,
            crate::natives::std_native::MAKE_MSG,
        )
    }

    /// RPC hop: deliver `msg` to `target_cap`, wait for correlated reply.
    ///
    /// If the target exits first, dest is a [`crate::TAG_SYS_EXIT`] hop
    /// (not a hang).
    pub fn ask(&mut self, target_cap: Reg, msg: Reg) -> Reg {
        let reply = self.local();
        self.b.emit_ask(reply.0, target_cap.0, msg.0);
        reply
    }

    /// Like [`Self::ask`], but writes `Unit` into the dest if `millis` elapses.
    pub fn ask_timeout(&mut self, target_cap: Reg, msg: Reg, millis: Reg) -> Reg {
        let reply = self.local();
        self.b
            .emit_ask_timeout(reply.0, target_cap.0, msg.0, millis.0);
        reply
    }

    /// One-way watch: when the flow addressed by `target_cap` exits, this
    /// flow receives a [`crate::TAG_SYS_DOWN`] hop. Returns a monitor ref (`Int`).
    pub fn monitor(&mut self, target_cap: Reg) -> Reg {
        let dst = self.local();
        self.b.emit_monitor(dst.0, target_cap.0);
        dst
    }

    pub fn demonitor(&mut self, monitor: Reg) {
        self.b.emit_demonitor(monitor.0);
    }

    /// Bidirectional link: without `trap_exit`, abnormal exit of either side
    /// kills the peer. With [`Self::set_trap_exit`] on a peer, that peer gets
    /// [`crate::TAG_SYS_EXIT`] hops instead (including `Normal`).
    pub fn link(&mut self, target_cap: Reg) -> Reg {
        let dst = self.local();
        self.b.emit_link(dst.0, target_cap.0);
        dst
    }

    pub fn unlink(&mut self, link: Reg) {
        self.b.emit_unlink(link.0);
    }

    /// BEAM `process_flag(trap_exit, enabled)`. Truthy `enabled` converts
    /// linked exits into [`crate::TAG_SYS_EXIT`] hops (including `Normal`)
    /// instead of killing this flow / silently dropping the link.
    pub fn set_trap_exit(&mut self, enabled: Reg) {
        self.b.emit_set_trap_exit(enabled.0);
    }

    /// Set this flow's supervisor restart policy (bytecode slice of OTP
    /// `child_spec` restart). Takes effect for the **current** incarnation;
    /// the dying flow's policy is what the supervisor consults on exit.
    pub fn set_restart_policy(&mut self, policy: super::RestartPolicy) {
        self.b.emit_set_restart_policy(policy.as_u8());
    }

    /// Register a host operation and return the register that holds its ticket (`Int`).
    ///
    /// `op` is an opaque host discriminator (`imm`). `args` is a single
    /// [`crate::Value`] handed to the bridge. The flow keeps running. The
    /// host's result arrives later as a [`crate::TAG_SYS_AWAIT`] hop
    /// (`request_id` = ticket); read it with [`Self::receive`].
    pub fn host_await(&mut self, op: u32, args: Reg) -> Reg {
        let dst = self.local();
        self.b.emit_host_await(dst.0, args.0, op);
        dst
    }

    /// Load a UTF-8 constant into a new local.
    pub fn load_str(&mut self, s: impl AsRef<str>) -> Reg {
        let konst = self.b.const_(Value::str(s));
        let reg = self.local();
        self.b.emit_load_const(reg.0, konst);
        reg
    }

    /// Load a byte-buffer constant into a new local.
    pub fn load_bytes(&mut self, bytes: impl AsRef<[u8]>) -> Reg {
        let konst = self.b.const_(Value::bytes(bytes.as_ref()));
        let reg = self.local();
        self.b.emit_load_const(reg.0, konst);
        reg
    }

    /// Publish `name` (`Str`) as this flow. Requires `SEND` on self-authority.
    pub fn register_name(&mut self, name: Reg) {
        self.b.emit_register_name(name.0);
    }

    /// Look up `name` (`Str`): SEND Cap for the caller, or `Unit`.
    pub fn whereis(&mut self, name: Reg) -> Reg {
        let dst = self.local();
        self.b.emit_whereis(dst.0, name.0);
        dst
    }

    pub fn trap(&mut self, code: i32) {
        self.b.emit_trap(code);
    }

    /// Copy `src`, call a one-arg native, return the result in a new local.
    ///
    /// The source register is preserved (`CallNative` clobbers its argument slot).
    pub fn native1_from(&mut self, src: Reg, native: u32) -> Reg {
        let dst = self.local();
        self.b.emit_native1_from(dst.0, src.0, native);
        dst
    }

    /// Side-effect native on a copy of `src` (e.g. `print`).
    pub fn native1_on(&mut self, src: Reg, native: u32) {
        let tmp = self.local();
        self.b.emit_native1_from(tmp.0, src.0, native);
    }

    /// `CallNative` with `argc` args already at `base..base+argc`.
    pub fn native_n(&mut self, base: Reg, native: u32, argc: u8) {
        self.b.emit_native_n(base.0, native, argc);
    }

    /// Call a native with `argc` args already in `base..base+argc`.
    pub fn call_native(&mut self, base: Reg, native: u32, argc: u8) {
        self.native_n(base, native, argc);
    }

    /// Call a zero-arg native; returns the result register.
    pub fn call_native0(&mut self, native: u32) -> Reg {
        let dst = self.local();
        self.b.emit_call_native(dst.0, native, 0);
        dst
    }

    /// Build an outgoing Atomic Hop (`request_id`, `tag`, `payload`).
    ///
    /// The scheduler overwrites `sender` and attaches `reply_cap` on [`Self::send`]
    /// / [`Self::ask`]. Prefer [`Self::hop_fresh`] so `request_id` is unique.
    /// Do not forge a sender (see [`crate::docs::security`]).
    pub fn hop(&mut self, request_id: Reg, tag: i32, payload: Reg) -> Reg {
        self.make_msg(
            crate::natives::std_native::MAKE_MSG,
            request_id,
            tag,
            payload,
        )
    }

    /// Extract authenticated origin from a delivered hop (`Value::Pid`).
    pub fn hop_sender(&mut self, msg: Reg) -> Reg {
        self.native1_from(msg, crate::natives::std_native::MSG_SENDER)
    }

    pub fn hop_request_id(&mut self, msg: Reg) -> Reg {
        self.native1_from(msg, crate::natives::std_native::MSG_REQUEST_ID)
    }

    pub fn hop_tag(&mut self, msg: Reg) -> Reg {
        self.native1_from(msg, crate::natives::std_native::MSG_TAG)
    }

    pub fn hop_payload(&mut self, msg: Reg) -> Reg {
        self.native1_from(msg, crate::natives::std_native::MSG_PAYLOAD)
    }

    /// Reply address grant minted for the original sender (`Value::Cap`).
    pub fn hop_reply_cap(&mut self, msg: Reg) -> Reg {
        self.native1_from(msg, crate::natives::std_native::MSG_REPLY_CAP)
    }

    /// Build a reply hop echoing `request_id` from `req`.
    pub fn reply_to(&mut self, req: Reg, tag: i32, payload: Reg) -> Reg {
        let req_id = self.hop_request_id(req);
        self.hop(req_id, tag, payload)
    }

    /// Reply to `req` via its `reply_cap` (typical server pattern).
    pub fn send_reply(&mut self, req: Reg, tag: i32, payload: Reg) {
        let reply_cap = self.hop_reply_cap(req);
        let reply = self.reply_to(req, tag, payload);
        self.send(reply_cap, reply);
    }

    /// Build a [`Value::Message`] via `make_msg` at `native_index`.
    ///
    /// There is no sender operand — the scheduler stamps identity on `Send`.
    /// A 4-arg legacy encoding is still accepted by the native (first arg
    /// discarded) so forged-sender regressions keep compiling.
    pub fn make_msg(&mut self, native_index: u32, request_id: Reg, tag: i32, payload: Reg) -> Reg {
        let w = self.window(3);
        self.fill_msg_window(w, request_id, tag, payload, native_index)
    }

    /// Pack `(request_id, tag, payload)` into `w` and call `make_msg`.
    ///
    /// A copy onto the same register is omitted, which is how
    /// [`Self::hop_fresh`] plants the new id in `w[0]` without a `Move`.
    fn fill_msg_window(
        &mut self,
        w: RegWindow,
        request_id: Reg,
        tag: i32,
        payload: Reg,
        native_index: u32,
    ) -> Reg {
        self.mov(w.at(0), request_id);
        self.set(w.at(1), tag);
        self.mov(w.at(2), payload);
        self.native_n(w.base(), native_index, 3);
        w.base()
    }

    /// Legacy 4-arg `make_msg` (sender slot is ignored by the native).
    pub fn make_msg_legacy_sender(
        &mut self,
        native_index: u32,
        sender: Reg,
        request_id: Reg,
        tag: i32,
        payload: Reg,
    ) -> Reg {
        let w = self.window(4);
        self.mov(w.at(0), sender);
        self.mov(w.at(1), request_id);
        self.set(w.at(2), tag);
        self.mov(w.at(3), payload);
        self.native_n(w.base(), native_index, 4);
        w.base()
    }
}

/// `r[start], r[start+1], …` with every index in `0..=254`.
fn contiguous_regs(regs: &[Reg]) -> bool {
    if regs.is_empty() {
        return true;
    }
    if regs.len() > 255 {
        return false;
    }
    let start = u16::from(regs[0].0);
    for (i, reg) in regs.iter().enumerate() {
        let expect = start + i as u16;
        if u16::from(reg.0) != expect || expect > 254 {
            return false;
        }
    }
    true
}

/// Pairs occupy `r[start], r[start+1], r[start+2], r[start+3], …`.
fn contiguous_pairs(pairs: &[(Reg, Reg)]) -> bool {
    if pairs.is_empty() {
        return true;
    }
    if pairs.len() > crate::MAX_MAP_LEN {
        return false;
    }
    let start = u16::from(pairs[0].0 .0);
    for (i, (key, value)) in pairs.iter().enumerate() {
        let Some(step) = u16::try_from(i).ok().and_then(|n| n.checked_mul(2)) else {
            return false;
        };
        let Some(key_at) = start.checked_add(step) else {
            return false;
        };
        let Some(val_at) = key_at.checked_add(1) else {
            return false;
        };
        if u16::from(key.0) != key_at || u16::from(value.0) != val_at || val_at > 254 {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NativeTable, Value, Vm, VmResult};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn count_to(n: i64) -> Chunk {
        let mut program = Program::new("count");
        program.function("main", 0, |f| {
            let limit = f.load_int(n);
            let counter = f.load_i32(0);
            f.while_lt(counter, limit, |f| f.add_imm(counter, 1));
            f.return_(counter);
        });
        program.build()
    }

    #[test]
    fn local_past_the_register_file_traps() {
        let mut program = Program::new("full");
        program.function("main", 0, |f| {
            // Arity 0 starts at r0; fill through r254, then one more.
            while f.next_reg < u8::MAX {
                let _ = f.local();
            }
            let _ = f.local();
        });
        let chunk = program.build();
        assert!(
            chunk.code.iter().any(|instr| instr.op == Opcode::Trap),
            "the 256th register must not alias an existing slot"
        );
    }

    #[test]
    fn function_raw_keeps_declared_register_file_for_verify() -> TestResult {
        let mut program = Program::new("malformed");
        program.function_raw("main", 3, 1, |f| {
            let r0 = f.reg(0);
            f.return_(r0);
        });
        let chunk = program.build();
        assert_eq!(chunk.functions[0].arity, 3);
        assert_eq!(chunk.functions[0].num_registers, 1);
        assert!(matches!(
            crate::verify(&chunk),
            Err(crate::VerifyError::ArityExceedsRegisters {
                function: 0,
                arity: 3,
                num_registers: 1,
            })
        ));
        Ok(())
    }

    #[test]
    fn add_imm_is_one_instruction_and_frame_starts_at_r0() -> TestResult {
        let mut program = Program::new("compact");
        program.function("main", 0, |f| {
            let n = f.load_i32(1);
            f.add_imm(n, 41);
            f.return_(n);
        });
        let chunk = program.build();
        assert_eq!(chunk.functions[0].num_registers, 1);
        assert_eq!(chunk.code.len(), 3);
        assert_eq!(chunk.code[0].op, Opcode::LoadImm);
        assert_eq!(chunk.code[0].a, 0);
        assert_eq!(chunk.code[1].op, Opcode::AddImm);
        assert_eq!(chunk.code[1].a, 0);
        assert_eq!(chunk.code[1].b, 0);
        assert_eq!(chunk.code[1].imm, 41);
        let mut vm = Vm::new(std::sync::Arc::new(chunk), NativeTable::empty(), 0, &[])?;
        assert!(matches!(vm.run(10_000), VmResult::Complete(Value::Int(42))));
        Ok(())
    }

    #[test]
    fn eq_imm_and_bitwise_are_single_instructions() -> TestResult {
        let mut program = Program::new("bits");
        program.function("main", 0, |f| {
            let n = f.load_i32(6);
            f.mul_imm(n, 7);
            let _same = f.eq_imm(n, 42);
            let one = f.load_i32(1);
            let shifted = f.shl(n, one);
            let _mask = f.bit_and(shifted, n);
            f.return_(n);
        });
        let chunk = program.build();
        assert!(chunk.code.iter().any(|instr| instr.op == Opcode::MulImm));
        assert!(chunk.code.iter().any(|instr| instr.op == Opcode::EqImm));
        assert!(chunk.code.iter().any(|instr| instr.op == Opcode::Shl));
        assert!(chunk.code.iter().any(|instr| instr.op == Opcode::BitAnd));
        assert!(!chunk
            .code
            .iter()
            .any(|instr| instr.op == Opcode::LoadImm && instr.imm == 42));
        let mut vm = Vm::new(std::sync::Arc::new(chunk), NativeTable::empty(), 0, &[])?;
        assert!(matches!(vm.run(10_000), VmResult::Complete(Value::Int(42))));
        Ok(())
    }

    #[test]
    fn count_loop_returns_n() -> TestResult {
        let chunk = count_to(100);
        let mut vm = Vm::new(std::sync::Arc::new(chunk), NativeTable::empty(), 0, &[])?;
        assert!(matches!(
            vm.run(10_000),
            VmResult::Complete(Value::Int(100))
        ));
        Ok(())
    }

    #[test]
    fn ping_pong_shape() -> TestResult {
        let chunk = crate::samples::ping_pong();
        crate::verify(&chunk)?;
        assert!(chunk.functions.iter().any(|f| f.name == "main"));
        assert!(chunk.functions.iter().any(|f| f.name == "pong"));
        Ok(())
    }

    #[test]
    fn call_passes_loaded_ints() -> TestResult {
        let mut program = Program::new("call-args");
        let add = program.function("add", 2, |f| {
            let a = f.reg(0);
            let b = f.reg(1);
            let sum = f.add(a, b);
            f.return_(sum);
        });
        let main = program.function("main", 0, |f| {
            let a = f.load_i32(10);
            let b = f.load_i32(32);
            let out = f.call(add, &[a, b]);
            f.return_(out);
        });
        let chunk = program.build();
        crate::verify(&chunk)?;
        let mut vm = Vm::new(std::sync::Arc::new(chunk), NativeTable::empty(), main, &[])?;
        assert!(matches!(vm.run(10_000), VmResult::Complete(Value::Int(42))));
        Ok(())
    }

    #[test]
    fn spawn_gathers_loaded_ints() -> TestResult {
        let mut program = Program::new("spawn-args");
        let child = program.function("child", 2, |f| {
            let a = f.reg(0);
            f.return_(a);
        });
        let main = program.function("main", 0, |f| {
            let a = f.load_i32(10);
            let b = f.load_i32(32);
            let _cap = f.spawn(child, &[a, b]);
            f.halt();
        });
        let chunk = program.build();
        crate::verify(&chunk)?;
        let mut vm = Vm::new(std::sync::Arc::new(chunk), NativeTable::empty(), main, &[])?;
        match vm.run(10_000) {
            VmResult::Spawn { function, args, .. } => {
                assert_eq!(function, child);
                assert_eq!(args, vec![Value::Int(10), Value::Int(32)]);
            }
            other => return Err(format!("expected Spawn, got {other:?}").into()),
        }
        Ok(())
    }

    #[test]
    fn delegate_with_native_sets_c() -> TestResult {
        let mut program = Program::new("delegate-native");
        program.function("main", 0, |f| {
            let src = f.self_cap();
            let native = f.self_cap();
            let _rights_only = f.delegate(src, crate::bytecode::CapRights::SEND);
            let _narrowed = f.delegate_with_native(src, crate::bytecode::CapRights::SEND, native);
            f.return_(src);
        });
        let chunk = program.build();
        let delegates: Vec<_> = chunk
            .code
            .iter()
            .filter(|i| i.op == Opcode::Delegate)
            .collect();
        assert_eq!(delegates.len(), 2);
        assert_eq!(delegates[0].c, 255);
        assert_ne!(delegates[1].c, 255);
        Ok(())
    }

    #[test]
    fn list_and_map_pack_refuse_a_hole() {
        let mut program = Program::new("hole");
        program.function("main", 0, |f| {
            let a = f.load_i32(1);
            let b = f.load_i32(2);
            let c = f.load_i32(3);
            let _ = f.list_pack(&[a, c]);
            let _ = f.record_pack(&[a, c]);
            let k2 = f.load_i32(4);
            let v2 = f.load_i32(5);
            let _ = f.map_pack(&[(a, b), (k2, v2)]);
            f.return_(b);
        });
        let chunk = program.build();
        assert!(chunk.code.iter().any(|instr| instr.op == Opcode::Trap));
        assert!(chunk.code.iter().all(|instr| !matches!(
            instr.op,
            Opcode::ListPack | Opcode::RecordPack | Opcode::MapPack
        )));
    }

    #[test]
    fn contiguous_pack_still_emits_the_window() -> TestResult {
        let mut program = Program::new("packed");
        program.function("main", 0, |f| {
            let a = f.load_i32(1);
            let b = f.load_i32(2);
            let packed = f.list_pack(&[a, b]);
            f.return_(packed);
        });
        let chunk = program.build();
        crate::verify(&chunk)?;
        assert!(chunk.code.iter().any(|instr| instr.op == Opcode::ListPack));
        Ok(())
    }

    #[test]
    fn spawn_window_that_does_not_fit_traps_once() {
        let mut program = Program::new("edge");
        let child = program.function("child", 0, |f| {
            let n = f.load_i32(1);
            f.return_(n);
        });
        program.function("main", 0, |f| {
            while f.next_reg < 254 {
                let _ = f.local();
            }
            let arg = f.reg(0);
            let _ = f.spawn(child, &[arg]);
            f.halt();
        });
        let chunk = program.build();
        let traps = chunk
            .code
            .iter()
            .filter(|instr| instr.op == Opcode::Trap)
            .count();
        assert_eq!(traps, 1);
        assert!(chunk.code.iter().all(|instr| instr.op != Opcode::Spawn));
    }

    #[test]
    fn window_past_the_file_does_not_grow_the_frame() {
        let mut program = Program::new("window");
        program.function("main", 0, |f| {
            while f.next_reg < 254 {
                let _ = f.local();
            }
            let _ = f.window(2);
            f.halt();
        });
        let chunk = program.build();
        let main = chunk.functions.iter().find(|def| def.name == "main");
        assert_eq!(main.map(|def| def.num_registers), Some(254));
        let traps = chunk
            .code
            .iter()
            .filter(|instr| instr.op == Opcode::Trap)
            .count();
        assert_eq!(traps, 1);
    }
}
