// Docs ratchet: public items here predate `missing_docs`. Delete this
// allow once they are documented; new files get the lint by default.
#![allow(missing_docs)]

use std::fmt;

use super::opcode::Opcode;

/// A single packed instruction word.
///
/// Layout is 8 bytes (`op` + `a`/`b`/`c` + signed `imm`) so a `Vec<Instruction>`
/// stays dense and the interpreter can fetch with a single aligned load.
/// Operand meaning is opcode-specific; see [`Opcode`] and
/// [`Program`](crate::Program) / [`Fn`](crate::Fn).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Instruction {
    pub op: Opcode,
    pub a: u8,
    pub b: u8,
    pub c: u8,
    pub imm: i32,
}

impl Instruction {
    pub fn new(op: Opcode, a: u8, b: u8, c: u8, imm: i32) -> Self {
        Instruction { op, a, b, c, imm }
    }

    pub fn nullary(op: Opcode) -> Self {
        Instruction::new(op, 0, 0, 0, 0)
    }

    pub fn abc(op: Opcode, a: u8, b: u8, c: u8) -> Self {
        Instruction::new(op, a, b, c, 0)
    }

    pub fn a_imm(op: Opcode, a: u8, imm: i32) -> Self {
        Instruction::new(op, a, 0, 0, imm)
    }

    pub fn only_imm(op: Opcode, imm: i32) -> Self {
        Instruction::new(op, 0, 0, 0, imm)
    }
}

impl fmt::Display for Instruction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.op {
            Opcode::Halt | Opcode::Yield | Opcode::Nop => write!(f, "{}", self.op),
            Opcode::LoadConst => write!(f, "{} r{}, const[{}]", self.op, self.a, self.imm),
            Opcode::Move => write!(f, "{} r{}, r{}", self.op, self.a, self.b),
            Opcode::LoadImm => write!(f, "{} r{}, {}", self.op, self.a, self.imm),
            Opcode::Add
            | Opcode::Sub
            | Opcode::Mul
            | Opcode::Div
            | Opcode::Mod
            | Opcode::Eq
            | Opcode::Ne
            | Opcode::Lt
            | Opcode::Le
            | Opcode::Gt
            | Opcode::Ge
            | Opcode::BitAnd
            | Opcode::BitOr
            | Opcode::BitXor
            | Opcode::Shl
            | Opcode::Shr
            | Opcode::Ushr => {
                write!(f, "{} r{}, r{}, r{}", self.op, self.a, self.b, self.c)
            }
            Opcode::AddImm
            | Opcode::SubImm
            | Opcode::MulImm
            | Opcode::EqImm
            | Opcode::NeImm
            | Opcode::LtImm
            | Opcode::LeImm
            | Opcode::GtImm
            | Opcode::GeImm => {
                write!(f, "{} r{}, r{}, {}", self.op, self.a, self.b, self.imm)
            }
            Opcode::ListPack | Opcode::RecordPack => {
                write!(
                    f,
                    "{} r{}, r{}, count={}",
                    self.op, self.a, self.b, self.imm
                )
            }
            Opcode::ListGet | Opcode::RecordGet => {
                write!(f, "{} r{}, r{}, {}", self.op, self.a, self.b, self.imm)
            }
            Opcode::ListLen
            | Opcode::MapLen
            | Opcode::RecordLen
            | Opcode::StrLen
            | Opcode::BytesLen => {
                write!(f, "{} r{}, r{}", self.op, self.a, self.b)
            }
            Opcode::MapPack => write!(
                f,
                "{} r{}, r{}, pairs={}",
                self.op, self.a, self.b, self.imm
            ),
            Opcode::MapGet | Opcode::TableGet => {
                write!(f, "{} r{}, r{}, r{}", self.op, self.a, self.b, self.c)
            }
            Opcode::TableOpen => write!(f, "{} r{}, r{}", self.op, self.a, self.b),
            Opcode::TablePut => write!(f, "{} r{}, r{}, r{}", self.op, self.a, self.b, self.c),
            Opcode::ReceiveMatchCmp => write!(
                f,
                "{} r{}, tag=r{}, bound=r{}, cmp={}",
                self.op, self.a, self.b, self.c, self.imm
            ),
            Opcode::Neg | Opcode::BitNot => write!(f, "{} r{}, r{}", self.op, self.a, self.b),
            Opcode::Jump => write!(f, "{} {:+}", self.op, self.imm),
            Opcode::Branch | Opcode::BranchTrue => {
                write!(f, "{} r{}, {:+}", self.op, self.a, self.imm)
            }
            Opcode::Call | Opcode::TailCall => {
                write!(
                    f,
                    "{} r{}, fn[{}], argc={}",
                    self.op, self.a, self.imm, self.b
                )
            }
            Opcode::CallNative => {
                write!(
                    f,
                    "{} r{}, native[{}], argc={}",
                    self.op, self.a, self.imm, self.b
                )
            }
            Opcode::CallNativeFrom => {
                write!(
                    f,
                    "{} r{}, r{}, native[{}]",
                    self.op, self.a, self.b, self.imm
                )
            }
            Opcode::Return
            | Opcode::Exit
            | Opcode::Sleep
            | Opcode::Receive
            | Opcode::SelfPid
            | Opcode::FreshRequestId => {
                write!(f, "{} r{}", self.op, self.a)
            }
            Opcode::Spawn => write!(
                f,
                "{} r{}, fn[{}], argc={}, rights={:#x}",
                self.op, self.a, self.imm, self.b, self.c
            ),
            Opcode::Send => write!(f, "{} r{}, r{}", self.op, self.a, self.b),
            Opcode::ReceiveTimeout | Opcode::ReceiveMatch => {
                write!(f, "{} r{}, r{}", self.op, self.a, self.b)
            }
            Opcode::ReceiveMatchImm => write!(f, "{} r{}, tag={}", self.op, self.a, self.imm),
            Opcode::ReceiveMatchTimeout => write!(
                f,
                "{} r{}, tag=r{}, timeout=r{}",
                self.op, self.a, self.b, self.c
            ),
            Opcode::ReceiveMatchImmTimeout => write!(
                f,
                "{} r{}, tag={}, timeout=r{}",
                self.op, self.a, self.imm, self.b
            ),
            Opcode::IsAlive => write!(f, "{} r{}, r{}", self.op, self.a, self.b),
            Opcode::ExitSignal => write!(f, "{} r{}, r{}", self.op, self.a, self.b),
            Opcode::DictPut => {
                write!(
                    f,
                    "{} r{}, key=r{}, val=r{}",
                    self.op, self.a, self.b, self.c
                )
            }
            Opcode::DictGet | Opcode::DictErase => {
                write!(f, "{} r{}, key=r{}", self.op, self.a, self.b)
            }
            Opcode::ReceiveMatchEq => write!(
                f,
                "{} r{}, tag=r{}, payload=r{}",
                self.op, self.a, self.b, self.c
            ),
            Opcode::StartChild => write!(
                f,
                "{} r{}, fn[{}], policy={}",
                self.op, self.a, self.imm, self.b
            ),
            Opcode::ReceiveMatchValue => write!(
                f,
                "{} r{}, tag=r{}, payload=r{}",
                self.op, self.a, self.b, self.c
            ),
            Opcode::SendRemote => write!(
                f,
                "{} node=r{}, name=r{}, msg=r{}",
                self.op, self.a, self.b, self.c
            ),
            Opcode::StartSupervisor => write!(f, "{} strategy={}", self.op, self.imm),
            Opcode::ReceiveMatchKind => {
                write!(f, "{} r{}, kind={}", self.op, self.a, self.imm)
            }
            Opcode::ReceiveMatchCorr => write!(
                f,
                "{} r{}, tag=r{}, id=r{}",
                self.op, self.a, self.b, self.c
            ),
            Opcode::ReceiveMatchCorrImm => write!(
                f,
                "{} r{}, tag={}, id=r{}",
                self.op, self.a, self.imm, self.b
            ),
            Opcode::Ask => write!(f, "{} r{}, r{}, r{}", self.op, self.a, self.b, self.c),
            Opcode::AskTimeout => write!(
                f,
                "{} r{}, r{}, r{}, timeout=r{}",
                self.op, self.a, self.b, self.c, self.imm
            ),
            Opcode::Monitor | Opcode::Link => {
                write!(f, "{} r{}, r{}", self.op, self.a, self.b)
            }
            Opcode::Demonitor | Opcode::Unlink | Opcode::RegisterName | Opcode::SetTrapExit => {
                write!(f, "{} r{}", self.op, self.a)
            }
            Opcode::Whereis => write!(f, "{} r{}, r{}", self.op, self.a, self.b),
            Opcode::Delegate => {
                if self.c == 255 {
                    write!(
                        f,
                        "{} r{}, r{}, rights={:#x}",
                        self.op, self.a, self.b, self.imm as u32
                    )
                } else {
                    write!(
                        f,
                        "{} r{}, r{}, rights={:#x}, native=r{}",
                        self.op, self.a, self.b, self.imm as u32, self.c
                    )
                }
            }
            Opcode::SetRestartPolicy => write!(f, "{} {}", self.op, self.imm),
            Opcode::HostAwait => write!(f, "{} r{}, r{}, op={}", self.op, self.a, self.b, self.imm),
            Opcode::Trap => write!(f, "{} {}", self.op, self.imm),
        }
    }
}
