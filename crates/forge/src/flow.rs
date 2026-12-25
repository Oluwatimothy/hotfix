//! Follows an address through a function, to tell whether the function only looks at what is there or gives the address
//! to somebody: a caller, a function it calls, or memory. It errs on the side of the latter.

use std::collections::{BTreeMap, BTreeSet};

use iced_x86::{FlowControl, Instruction, InstructionInfoFactory, Mnemonic, OpAccess, OpKind, Register};

use crate::objects::{Code, branch};

/// Registers, a bit for each.
type Holding = u16;

/// What a function that is called may read or overwrite: all but rbx, rbp, rsp and r12 to r15.
const CALLED: Holding = 0b0000_1111_1100_0111;
/// What a function gives back: rax and rdx.
const RETURNED: Holding = 0b0000_0000_0000_0101;

/// The bit of a general register, whatever part of it is meant.
fn bit(register: Register) -> Holding {
    let full = register.full_register();
    if full.is_gpr64() { 1 << full.number() } else { 0 }
}

/// Whether any of an instruction's operands that are registers and that it reads may hold the address.
fn reads(instruction: &Instruction, factory: &mut InstructionInfoFactory, holding: Holding) -> bool {
    let info = factory.info(instruction);
    (0..instruction.op_count()).any(|at| {
        instruction.op_kind(at) == OpKind::Register
            && !matches!(info.op_access(at), OpAccess::None | OpAccess::Write | OpAccess::CondWrite | OpAccess::NoMemAccess)
            && bit(instruction.op_register(at)) & holding != 0
    })
}

enum Then {
    /// The registers that may hold the address after the instruction.
    Goes(Holding),
    Leaves,
}

/// What an instruction does with the address, which `holding` may hold before it, and which it has in it if it `names` it.
fn step(instruction: &Instruction, factory: &mut InstructionInfoFactory, holding: Holding, names: bool) -> Then {
    use Mnemonic as M;
    let to = if instruction.op_count() > 0 && instruction.op0_kind() == OpKind::Register {
        bit(instruction.op0_register())
    } else {
        0
    };
    let whole = to != 0 && instruction.op0_register().size() >= 4;
    let has = names || reads(instruction, factory, holding);
    let writes_memory = instruction.op_count() > 0 && instruction.op0_kind() == OpKind::Memory;
    let set = |has: bool| {
        Then::Goes(if has {
            holding | to
        } else if whole {
            holding & !to
        } else {
            holding
        })
    };
    match instruction.flow_control() {
        FlowControl::Next => {}
        FlowControl::Call | FlowControl::IndirectCall => {
            return if has || holding & CALLED != 0 { Then::Leaves } else { Then::Goes(holding & !CALLED) };
        }
        FlowControl::Return => return if holding & RETURNED != 0 { Then::Leaves } else { Then::Goes(0) },
        /* Where these go is for whoever follows them. */
        _ => return if has { Then::Leaves } else { Then::Goes(holding) },
    }
    match instruction.mnemonic() {
        M::Cmp | M::Test | M::Nop | M::Endbr64 => Then::Goes(holding),
        M::Xor | M::Sub
            if to != 0
                && instruction.op1_kind() == OpKind::Register
                && instruction.op0_register() == instruction.op1_register() =>
        {
            set(false)
        }
        _ if has && writes_memory => Then::Leaves,
        M::Mov | M::Movzx | M::Movsx | M::Movsxd if to != 0 => set(has),
        M::Lea => set(names || bit(instruction.memory_base()) & holding != 0 || bit(instruction.memory_index()) & holding != 0),
        M::Add | M::Sub | M::Inc | M::Dec | M::And | M::Or | M::Shl | M::Shr | M::Sar | M::Neg | M::Not if to != 0 => set(has),
        M::Imul if to != 0 && instruction.op_count() > 1 => set(has),
        M::Pop => set(false),
        /* Whatever else there is, it may do anything with a register it reads, but not with one it only finds a place by. */
        _ => {
            let by = bit(instruction.memory_base()) | bit(instruction.memory_index());
            let info = factory.info(instruction);
            let read =
                info.used_registers().iter().filter(|used| !matches!(used.access(), OpAccess::Write | OpAccess::CondWrite));
            let read = read.fold(0, |read, used| read | bit(used.register()));
            if has || read & holding & !by != 0 { Then::Leaves } else { Then::Goes(holding) }
        }
    }
}

/// What there is to know of a function besides its instructions.
#[derive(Debug, Default)]
pub struct Around {
    /// The instructions that have the address in them.
    pub named: BTreeSet<u64>,
    /// The branches that the linker fills in, all of which leave the function.
    pub out: BTreeSet<u64>,
    /// Where the kernel may go on after an instruction by its own tables, if that is in the function: it turns some
    /// into jumps and back, and has a place to go to for each that may fault.
    pub ways: Vec<(u64, Option<u64>)>,
}

/// Whether an address may still be somewhere when the function is done.
pub fn leaves(code: &Code, around: &Around) -> bool {
    let mut factory = InstructionInfoFactory::new();
    let place = code.instructions.iter().enumerate().map(|(index, (at, _))| (*at, index)).collect::<BTreeMap<_, _>>();
    let mut before = vec![0; code.instructions.len()];
    let mut left = (0..code.instructions.len()).rev().collect::<Vec<_>>();
    while let Some(index) = left.pop() {
        let (at, instruction) = &code.instructions[index];
        let Then::Goes(after) = step(instruction, &mut factory, before[index], around.named.contains(at)) else { return true };
        let flow = instruction.flow_control();
        let mut next = Vec::new();
        let ends = matches!(flow, FlowControl::UnconditionalBranch | FlowControl::IndirectBranch | FlowControl::Return);
        let ways = around.ways.iter().filter(|(from, _)| from == at).map(|(_, to)| *to).collect::<Vec<_>>();
        if !ends || !ways.is_empty() {
            next.push(Some(index + 1));
        }
        /* What faults has not done anything yet, but it does no harm to take it for done as well. */
        next.extend(ways.into_iter().map(|to| to.and_then(|to| place.get(&to).copied())));
        if flow == FlowControl::IndirectBranch {
            next.push(None);
        } else if flow != FlowControl::Call
            && let Some(to) = branch(instruction)
        {
            next.push(place.get(&to).copied().filter(|_| !around.out.contains(at)));
        }
        let goes = if around.ways.iter().any(|(from, _)| from == at) { after | before[index] } else { after };
        for to in next {
            let Some(to) = to else {
                if goes != 0 {
                    return true;
                }
                continue;
            };
            /* Past the end there is nothing: the compiler knew that nobody gets there. */
            if let Some(known) = before.get_mut(to)
                && *known | goes != *known
            {
                *known |= goes;
                left.push(to);
            }
        }
    }
    false
}
