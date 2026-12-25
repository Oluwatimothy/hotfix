//! Proof that a function compiled here is the one that runs there.
//!
//! The two are not the same bytes: here every function has a section of its own, so jumps are longer and the padding
//! differs, and the linker has filled in every address. So they are read side by side, instruction by instruction.
//! What they agree on is that they are the same code; what is left over says where everything the function uses is.
//! That is how a static is found among the hundreds of its name.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Context, Result};
use iced_x86::{Decoder, DecoderOptions, Instruction, Mnemonic, OpKind};
use object::elf;

use crate::change::Tables;
use crate::kernel::{Kernel, Symbol};
use crate::objects::{Object, Target, branch, width};
use crate::refusal::refuse;
use crate::tree::Unit;

/// A function of the running kernel.
#[derive(Clone, Debug)]
pub struct Found {
    pub address: u64,
    pub size: u64,
    /// Addresses in its code, which differ once the kernel has moved.
    pub absolute: Vec<(u64, u64)>,
    /// Where the things it uses are, by their symbol in the object.
    pub uses: BTreeMap<usize, u64>,
}

fn skipped(instruction: &Instruction) -> bool {
    matches!(instruction.mnemonic(), Mnemonic::Nop | Mnemonic::Int3)
}

/// Finds the function that `function` of `object` became.
pub fn find(kernel: &Kernel, unit: &Unit, object: &Object, tables: &Tables, function: usize) -> Result<Found> {
    let symbol = &object.symbols[function];
    let candidates =
        if symbol.global { kernel.global(&symbol.name).into_iter().collect() } else { kernel.statics(&symbol.name, unit.file()) };
    if candidates.is_empty() {
        refuse!(NotTheRunningCode, "{} is not in the running kernel", symbol.name);
    }
    let mut found = BTreeMap::new();
    let mut why = String::new();
    for candidate in &candidates {
        match agree(kernel, object, tables, function, candidate)? {
            Ok(this) => {
                found.insert(this.address, this);
            }
            Err(reason) => why = reason,
        }
    }
    match found.len() {
        0 => refuse!(NotTheRunningCode, "{} was compiled another way here: {why}", symbol.name),
        1 => found.into_values().next().context("it was there"),
        _ => refuse!(NotTheRunningCode, "{} is in the running kernel more than once", symbol.name),
    }
}

struct Reader<'bytes> {
    decoder: Decoder<'bytes>,
}

impl<'bytes> Reader<'bytes> {
    fn new(bytes: &'bytes [u8], at: u64) -> Self {
        Self { decoder: Decoder::with_ip(64, bytes, at, DecoderOptions::NONE) }
    }

    /// The next instruction that does something, with where its constants are.
    fn next(&mut self) -> Option<(Instruction, iced_x86::ConstantOffsets)> {
        while self.decoder.can_decode() {
            let instruction = self.decoder.decode();
            if !skipped(&instruction) {
                let offsets = self.decoder.get_constant_offsets(&instruction);
                return Some((instruction, offsets));
            }
        }
        None
    }
}

/// Whether two instructions do the same, whatever constants they do it with.
fn alike(a: &Instruction, b: &Instruction) -> bool {
    a.mnemonic() == b.mnemonic()
        && a.op_count() == b.op_count()
        && a.has_lock_prefix() == b.has_lock_prefix()
        && a.has_rep_prefix() == b.has_rep_prefix()
        && a.has_repne_prefix() == b.has_repne_prefix()
        && a.segment_prefix() == b.segment_prefix()
        && (0..a.op_count()).all(|op| {
            let (x, y) = (a.op_kind(op), b.op_kind(op));
            let branch = |kind| matches!(kind, OpKind::NearBranch64 | OpKind::NearBranch32 | OpKind::NearBranch16);
            match x {
                _ if branch(x) => branch(y),
                OpKind::Register => y == x && a.op_register(op) == b.op_register(op),
                OpKind::Memory => {
                    y == x
                        && a.memory_base() == b.memory_base()
                        && a.memory_index() == b.memory_index()
                        && a.memory_index_scale() == b.memory_index_scale()
                        && a.memory_size() == b.memory_size()
                }
                _ => y == x,
            }
        })
}

fn immediates(instruction: &Instruction) -> Vec<u64> {
    (0..instruction.op_count())
        .filter(|&op| {
            matches!(
                instruction.op_kind(op),
                OpKind::Immediate8
                    | OpKind::Immediate8_2nd
                    | OpKind::Immediate16
                    | OpKind::Immediate32
                    | OpKind::Immediate64
                    | OpKind::Immediate8to16
                    | OpKind::Immediate8to32
                    | OpKind::Immediate8to64
                    | OpKind::Immediate32to64
            )
        })
        .map(|op| instruction.immediate(op))
        .collect()
}

/// Reads a function of the object and one of the kernel side by side. An `Err` inside says where they part.
#[allow(clippy::too_many_lines)]
fn agree(kernel: &Kernel, object: &Object, tables: &Tables, function: usize, there: &Symbol) -> Result<Result<Found, String>> {
    let symbol = &object.symbols[function];
    let end = there.address + there.size;
    let mut ours = Reader::new(object.bytes(function), symbol.offset);
    let mut theirs = Reader::new(kernel.bytes(there.address, there.size)?, there.address);
    /* Where a static key is off, the kernel's build has already taken the jump out. */
    let mut keys = BTreeSet::new();
    for entry in tables.of(function) {
        let table = &object.sections[entry.section];
        if table.name == "__jump_table" {
            let place = table.relocs_in(entry.at, entry.at + 1).first().context("a jump entry has no place")?;
            keys.insert(u64::try_from(object.aim(place, None)?.1)?);
        }
    }

    let mut found = Found { address: there.address, size: there.size, absolute: Vec::new(), uses: BTreeMap::new() };
    let (mut paired, mut inside) = (HashMap::new(), Vec::new());
    let (mut our, mut their) = (ours.next(), theirs.next());
    let code = object.code(function);
    while let Some((a, a_at)) = our {
        /* Its jump is there if the kernel's own list of them has it. The next instruction may well be another jump. */
        let on = |b: &Instruction| kernel.rewritten(b.ip(), b.ip() + 1).next().is_some() && alike(&a, b);
        if keys.contains(&a.ip()) && !their.as_ref().is_some_and(|(b, _)| on(b)) {
            paired.insert(a.ip(), their.as_ref().map_or(end, |(b, _)| b.ip()));
            our = ours.next();
            continue;
        }
        let part = |what: &str| Ok(Err(format!("they part at {:#x}, {what}", a.ip() - symbol.offset)));
        let Some((b, b_at)) = their else { return part("where the running one ends") };
        if !alike(&a, &b) {
            return part(&format!("where the one has {:?} and the other {:?}", a.mnemonic(), b.mnemonic()));
        }
        paired.insert(a.ip(), b.ip());

        let (_, section) = object.section_of(function).context("a function is nowhere")?;
        let holes = section.relocs_in(a.ip(), a.next_ip());
        let (mut displaced, mut immediate, mut branched) = (false, false, false);
        for hole in holes {
            let at = usize::try_from(hole.at - a.ip())?;
            let value = if let (Some(_), Some(to)) = (branch(&a), branch(&b)) {
                branched = true;
                to
            } else if a_at.has_displacement() && at == a_at.displacement_offset() {
                displaced = true;
                if !b.is_ip_rel_memory_operand() {
                    found.absolute.push((b.ip() + b_at.displacement_offset() as u64, b_at.displacement_size() as u64));
                }
                b.memory_displacement64()
            } else if a_at.has_immediate() && at == a_at.immediate_offset() {
                immediate = true;
                found.absolute.push((b.ip() + b_at.immediate_offset() as u64, width(hole.kind).unwrap_or(4)));
                let value = immediates(&b).first().copied().context("an immediate is not there")?;
                if hole.kind == elf::R_X86_64_32S { value as u32 as i32 as u64 } else { value }
            } else {
                refuse!(Unknown, "{} has an address where the forge knows of none", symbol.name);
            };
            let (place, offset) = object.aim(hole, Some(&code))?;
            let thing = match place {
                Err(symbol) => Some((symbol, 0)),
                Ok(section) => match object.target(hole, Some(&code), &|_| String::new())? {
                    Target::Holds(held) => {
                        if kernel.bytes(value, held.len() as u64).ok() != Some(&held) {
                            return part("which uses another constant");
                        }
                        None
                    }
                    _ => object.thing_meant(section, offset).map(|thing| (thing, object.symbols[thing].offset)),
                },
            };
            let Some((thing, start)) = thing else { continue };
            if thing == function {
                /* A jump to this very function that the assembler left to the linker. */
                if branched {
                    inside.push((u64::try_from(offset)?, value));
                }
                continue;
            }
            let address = value.wrapping_add(start).wrapping_add_signed(-offset);
            if *found.uses.entry(thing).or_insert(address) != address {
                return part("which uses something that is elsewhere the other time");
            }
        }
        if !branched && let (Some(x), Some(y)) = (branch(&a), branch(&b)) {
            inside.push((x, y));
        }
        if !displaced && a.is_ip_rel_memory_operand() && b.is_ip_rel_memory_operand() {
            /* The function's own address, which the assembler knew: how the kernel notes down where it was. */
            inside.push((a.ip_rel_memory_address(), b.ip_rel_memory_address()));
        } else if !displaced
            && a.memory_displacement64() != b.memory_displacement64()
            && a.op_kinds().any(|kind| kind == OpKind::Memory)
        {
            return part("which is about another place");
        }
        if !immediate && immediates(&a) != immediates(&b) {
            return part("which has another number");
        }
        (our, their) = (ours.next(), theirs.next());
    }
    if let Some((b, _)) = their {
        return Ok(Err(format!("the running one goes on at {:#x}", b.ip() - there.address)));
    }

    /* Every jump within the one has to be the same jump within the other. */
    let next = |bytes: &[u8], base: u64, at: u64| -> u64 {
        let Some(rest) = at.checked_sub(base).and_then(|from| bytes.get(usize::try_from(from).ok()?..)) else { return at };
        Reader::new(rest, at).next().map_or(base + bytes.len() as u64, |(instruction, _)| instruction.ip())
    };
    for (x, y) in inside {
        let x = next(object.bytes(function), symbol.offset, x);
        let y = next(kernel.bytes(there.address, there.size)?, there.address, y);
        let to = paired.get(&x).copied().unwrap_or(end);
        if to != y {
            return Ok(Err(format!(
                "a jump goes to {:#x} in the one and {:#x} in the other",
                x - symbol.offset,
                y.wrapping_sub(there.address)
            )));
        }
    }
    Ok(Ok(found))
}
