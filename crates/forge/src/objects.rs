//! An object file as the forge reads it: functions and data, each with what it refers to.

use std::collections::{BTreeMap, HashMap};

use anyhow::{Context, Result, ensure};
use iced_x86::{Decoder, DecoderOptions, FlowControl, Instruction, OpKind};
use object::elf;
use object::read::elf::ElfFile64;
use object::{LittleEndian, Object as _, ObjectSection as _, ObjectSymbol as _, RelocationFlags, RelocationTarget};

/// What the compiler puts before a function for the kernel to use: room to patch, never run as it is.
pub const PREFIX: u64 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Function,
    Data,
    Section,
    Other,
}

#[derive(Clone, Debug)]
pub struct Symbol {
    pub name: String,
    /// The section it is in; none when another object has it.
    pub section: Option<usize>,
    pub offset: u64,
    pub size: u64,
    pub kind: Kind,
    pub global: bool,
}

/// A place in a section that the linker fills with the address of something.
#[derive(Clone, Copy, Debug)]
pub struct Reloc {
    pub at: u64,
    pub kind: elf::RelocationType,
    pub symbol: usize,
    pub addend: i64,
}

#[derive(Clone, Debug, Default)]
pub struct Section {
    pub name: String,
    pub flags: elf::SectionFlags,
    pub align: u64,
    /// How long each of its entries is, where all have one length.
    pub entry: u64,
    /// Its bytes; none when it holds only zeroes.
    pub data: Vec<u8>,
    pub size: u64,
    pub zeroes: bool,
    pub relocs: Vec<Reloc>,
}

impl Section {
    pub fn is_code(&self) -> bool {
        self.flags.intersects(elf::SHF_EXECINSTR)
    }

    pub fn is_written(&self) -> bool {
        self.flags.intersects(elf::SHF_WRITE)
    }

    pub fn is_kept(&self) -> bool {
        self.flags.intersects(elf::SHF_ALLOC)
    }

    fn is_strings(&self) -> bool {
        self.flags.intersects(elf::SHF_STRINGS)
    }

    pub fn is_merged(&self) -> bool {
        self.flags.intersects(elf::SHF_MERGE)
    }

    /// The instructions between two offsets.
    pub fn code(&self, from: u64, length: u64) -> Result<Code> {
        let bytes = self.data.get(usize::try_from(from)?..usize::try_from(from + length)?).context("no code is there")?;
        Ok(Code::read(bytes, from))
    }

    /// The relocations between two offsets.
    pub fn relocs_in(&self, from: u64, to: u64) -> &[Reloc] {
        let first = self.relocs.partition_point(|reloc| reloc.at < from);
        let last = self.relocs.partition_point(|reloc| reloc.at < to);
        &self.relocs[first..last.max(first)]
    }
}

/// How many bytes a relocation of this kind fills.
pub fn width(kind: elf::RelocationType) -> Option<u64> {
    match kind {
        elf::R_X86_64_64 | elf::R_X86_64_PC64 => Some(8),
        elf::R_X86_64_PC32 | elf::R_X86_64_PLT32 | elf::R_X86_64_32 | elf::R_X86_64_32S => Some(4),
        _ => None,
    }
}

/// Whether a relocation of this kind holds a distance from where it is.
pub fn is_relative(kind: elf::RelocationType) -> bool {
    matches!(kind, elf::R_X86_64_PC32 | elf::R_X86_64_PLT32 | elf::R_X86_64_PC64)
}

/// A function's instructions, and the place each relocation has in them.
#[derive(Debug)]
pub struct Code {
    pub instructions: Vec<(u64, Instruction)>,
}

impl Code {
    fn read(bytes: &[u8], at: u64) -> Self {
        let mut decoder = Decoder::with_ip(64, bytes, at, DecoderOptions::NONE);
        let mut instructions = Vec::new();
        while decoder.can_decode() {
            let instruction = decoder.decode();
            instructions.push((instruction.ip(), instruction));
        }
        Self { instructions }
    }

    pub fn length(&self) -> u64 {
        self.instructions.iter().map(|(_, instruction)| instruction.len() as u64).sum()
    }

    pub fn holding(&self, at: u64) -> Option<&Instruction> {
        let index = self.instructions.partition_point(|(ip, _)| *ip <= at).checked_sub(1)?;
        Some(&self.instructions[index].1)
    }
}

/// Where a near branch goes, when the instruction itself says.
pub fn branch(instruction: &Instruction) -> Option<u64> {
    let near = matches!(
        instruction.flow_control(),
        FlowControl::UnconditionalBranch | FlowControl::ConditionalBranch | FlowControl::Call | FlowControl::XbeginXabortXend
    );
    (near && instruction.op_count() > 0 && instruction.op0_kind() == OpKind::NearBranch64).then(|| instruction.near_branch64())
}

/// What a relocation points at, told apart from how the object says it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Target {
    /// Something with a name, and how far into it.
    Named(String, i64),
    /// A string or a constant, told by what it holds.
    Holds(Vec<u8>),
    /// A few instructions set aside, which the kernel's own patching makes sure are never run.
    Aside(Vec<u8>, Vec<(u64, Target)>),
    /// Somewhere in a section that names nothing there: the section, all it holds, and where.
    Unnamed(String, Vec<u8>, i64),
}

/// Where the test for a processor's feature is that code makes until the kernel has written the answer into it.
const ASIDE: &str = ".altinstr_aux";

#[derive(Debug)]
pub struct Object {
    pub sections: Vec<Section>,
    pub symbols: Vec<Symbol>,
    /// The functions and data of each section, in order.
    within: Vec<Vec<usize>>,
    /// The symbol that stands for all the names of a place.
    first: HashMap<(usize, u64), usize>,
}

impl Object {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let file = ElfFile64::<LittleEndian>::parse(bytes).context("the compiler made no object")?;
        let mut sections = Vec::new();
        let mut index = HashMap::new();
        for section in file.sections() {
            index.insert(section.index(), sections.len());
            let object::SectionFlags::Elf { sh_flags, .. } = section.flags() else { continue };
            sections.push(Section {
                name: section.name()?.to_owned(),
                flags: sh_flags,
                align: section.align(),
                entry: section.elf_section_header().sh_entsize.get(LittleEndian),
                data: section.data()?.to_vec(),
                size: section.size(),
                zeroes: section.kind().is_bss(),
                relocs: Vec::new(),
            });
        }
        let mut symbols = Vec::new();
        let mut symbol_index = HashMap::new();
        for symbol in file.symbols() {
            symbol_index.insert(symbol.index(), symbols.len());
            symbols.push(Symbol {
                name: symbol.name()?.to_owned(),
                section: symbol.section_index().and_then(|section| index.get(&section).copied()),
                offset: symbol.address(),
                size: symbol.size(),
                kind: match symbol.kind() {
                    object::SymbolKind::Text => Kind::Function,
                    object::SymbolKind::Data | object::SymbolKind::Tls => Kind::Data,
                    object::SymbolKind::Section => Kind::Section,
                    _ => Kind::Other,
                },
                global: symbol.is_global(),
            });
        }
        for (at, section) in file.sections().enumerate() {
            let mut relocs = Vec::new();
            for (offset, reloc) in section.relocations() {
                let RelocationFlags::Elf { r_type } = reloc.flags() else { continue };
                let RelocationTarget::Symbol(symbol) = reloc.target() else { continue };
                relocs.push(Reloc {
                    at: offset,
                    kind: r_type,
                    symbol: *symbol_index.get(&symbol).context("a relocation names no symbol")?,
                    addend: reloc.addend(),
                });
            }
            relocs.sort_by_key(|reloc| reloc.at);
            sections[at].relocs = relocs;
        }
        let mut object = Self { within: vec![Vec::new(); sections.len()], sections, symbols, first: HashMap::new() };
        object.index();
        Ok(object)
    }

    fn index(&mut self) {
        for (at, symbol) in self.symbols.iter().enumerate() {
            let (Some(section), Kind::Function | Kind::Data) = (symbol.section, symbol.kind) else { continue };
            self.within[section].push(at);
        }
        for (section, within) in self.within.iter_mut().enumerate() {
            /* A place with many names goes by a global one, and by the first of those. */
            within.sort_by_key(|&at| {
                let symbol = &self.symbols[at];
                (symbol.offset, !symbol.global, symbol.name.clone())
            });
            for &at in within.iter() {
                self.first.entry((section, self.symbols[at].offset)).or_insert(at);
            }
        }
    }

    /// The functions, each once, whatever number of names it has.
    pub fn functions(&self) -> impl Iterator<Item = usize> + '_ {
        self.things(Kind::Function)
    }

    pub fn data(&self) -> impl Iterator<Item = usize> + '_ {
        self.things(Kind::Data)
    }

    fn things(&self, kind: Kind) -> impl Iterator<Item = usize> + '_ {
        self.symbols.iter().enumerate().filter_map(move |(at, symbol)| {
            let section = symbol.section?;
            (symbol.kind == kind && self.first.get(&(section, symbol.offset)) == Some(&at)).then_some(at)
        })
    }

    pub fn section_of(&self, symbol: usize) -> Option<(usize, &Section)> {
        let at = self.symbols[symbol].section?;
        Some((at, &self.sections[at]))
    }

    /// The function or data at an offset of a section.
    pub fn thing_at(&self, section: usize, offset: u64) -> Option<usize> {
        let within = &self.within[section];
        let after = within.partition_point(|&at| self.symbols[at].offset <= offset);
        let symbol = &self.symbols[*within.get(after.checked_sub(1)?)?];
        let end = symbol.offset + symbol.size.max(1);
        (offset < end || (offset == end && symbol.kind == Kind::Data)).then(|| self.first[&(section, symbol.offset)])
    }

    /// Where the functions and data of a section are, in order. They may lie within each other.
    pub fn spans(&self, section: usize) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.within[section].iter().map(|&at| (self.symbols[at].offset, self.symbols[at].offset + self.symbols[at].size))
    }

    /// The data of a section that ends right before an offset.
    pub fn ending_at(&self, section: usize, offset: u64) -> Option<usize> {
        let ends = |&&at: &&usize| {
            let symbol = &self.symbols[at];
            symbol.kind == Kind::Data && symbol.size > 0 && symbol.offset + symbol.size == offset
        };
        self.within[section].iter().find(ends).copied()
    }

    /// What an address is of, given where it points. It may point beside what it is of: a loop over a table is made to
    /// start before it or to end after it. Where a section holds just one thing, there is only that one to mean.
    pub fn thing_meant(&self, section: usize, offset: i64) -> Option<usize> {
        let at = u64::try_from(offset).ok().and_then(|offset| self.thing_at(section, offset));
        let only = || {
            let (first, last) = (self.within[section].first()?, self.within[section].last()?);
            let offset = self.symbols[*first].offset;
            (offset == self.symbols[*last].offset && self.symbols[*first].kind == Kind::Data)
                .then(|| self.first[&(section, offset)])
        };
        at.or_else(only)
    }

    pub fn bytes(&self, symbol: usize) -> &[u8] {
        let Some((_, section)) = self.section_of(symbol) else { return &[] };
        let symbol = &self.symbols[symbol];
        let range = usize::try_from(symbol.offset).ok().zip(usize::try_from(symbol.offset + symbol.size).ok());
        range.and_then(|(from, to)| section.data.get(from..to)).unwrap_or(&[])
    }

    pub fn relocs(&self, symbol: usize) -> &[Reloc] {
        let Some((_, section)) = self.section_of(symbol) else { return &[] };
        let symbol = &self.symbols[symbol];
        section.relocs_in(symbol.offset, symbol.offset + symbol.size)
    }

    pub fn code(&self, symbol: usize) -> Code {
        Code::read(self.bytes(symbol), self.symbols[symbol].offset)
    }

    /// Where a relocation points: a section and an offset in it, or a symbol of another object and an offset from it.
    pub fn aim(&self, reloc: &Reloc, code: Option<&Code>) -> Result<(Result<usize, usize>, i64)> {
        let symbol = &self.symbols[reloc.symbol];
        let mut offset = reloc.addend;
        /* A processor counts from the end of the instruction, which the addend makes up for. */
        if is_relative(reloc.kind)
            && let Some(code) = code
        {
            let holding = code.holding(reloc.at).context("a relocation is in no instruction")?;
            offset += i64::try_from(holding.next_ip() - reloc.at)?;
        }
        Ok(match symbol.section {
            Some(section) => (Ok(section), offset + i64::try_from(symbol.offset)?),
            None => (Err(reloc.symbol), offset),
        })
    }

    /// The instructions set aside at a place, up to the jump back: where they start, and they themselves.
    pub fn aside(&self, section: usize, offset: i64) -> Result<Option<(u64, Code)>> {
        let kept = &self.sections[section];
        if kept.name != ASIDE {
            return Ok(None);
        }
        let from = u64::try_from(offset)?;
        let mut code = Code::read(kept.data.get(usize::try_from(from)?..).context("nothing is set aside there")?, from);
        let last =
            code.instructions.iter().position(|(_, instruction)| instruction.flow_control() == FlowControl::UnconditionalBranch);
        code.instructions.truncate(last.context("what is set aside does not come back")? + 1);
        Ok(Some((from, code)))
    }

    /// What a relocation points at, by content or by the name `named` gives it.
    pub fn target(&self, reloc: &Reloc, code: Option<&Code>, named: &dyn Fn(usize) -> String) -> Result<Target> {
        let (place, offset) = self.aim(reloc, code)?;
        let section = match place {
            Err(symbol) => return Ok(Target::Named(self.symbols[symbol].name.clone(), offset)),
            Ok(section) => section,
        };
        let within = u64::try_from(offset).ok();
        let kept = &self.sections[section];
        if let Some(offset) = within
            && kept.is_merged()
            && let Some(rest) = usize::try_from(offset).ok().and_then(|offset| kept.data.get(offset..))
        {
            /* The characters of a string may be wider than a byte, and then so is the zero that ends it. */
            let entry = usize::try_from(kept.entry)?.max(1);
            let length = if kept.is_strings() {
                rest.chunks(entry).position(|one| one.iter().all(|&byte| byte == 0)).map_or(rest.len(), |end| (end + 1) * entry)
            } else {
                rest.len().min(entry.max(usize::try_from(kept.align)?))
            };
            return Ok(Target::Holds(rest[..length].to_vec()));
        }
        if let Some((from, code)) = self.aside(section, offset)? {
            let to = from + code.length();
            let mut bytes = kept.data[usize::try_from(from)?..usize::try_from(to)?].to_vec();
            let mut points = Vec::new();
            for reloc in kept.relocs_in(from, to) {
                let at = usize::try_from(reloc.at - from)?;
                bytes[at..at + usize::try_from(width(reloc.kind).context("a relocation of an unknown kind")?)?].fill(0);
                points.push((reloc.at - from, self.target(reloc, Some(&code), named)?));
            }
            return Ok(Target::Aside(bytes, points));
        }
        if let Some(thing) = self.thing_meant(section, offset) {
            let symbol = &self.symbols[thing];
            return Ok(Target::Named(named(thing), offset - i64::try_from(symbol.offset)?));
        }
        Ok(Target::Unnamed(kept.name.clone(), kept.data.clone(), offset))
    }

    /// The things a function refers to, and by which of its relocations.
    pub fn refers(&self, symbol: usize) -> Result<BTreeMap<usize, Vec<Reloc>>> {
        let code = (self.symbols[symbol].kind == Kind::Function).then(|| self.code(symbol));
        let mut refers = BTreeMap::<_, Vec<_>>::new();
        for reloc in self.relocs(symbol) {
            let (place, offset) = self.aim(reloc, code.as_ref())?;
            let thing = match place {
                Err(symbol) => Some(symbol),
                Ok(section) => self.thing_meant(section, offset),
            };
            if let Some(thing) = thing {
                refers.entry(thing).or_default().push(*reloc);
            }
        }
        Ok(refers)
    }

    pub fn check(&self) -> Result<()> {
        for section in self.sections.iter().filter(|section| section.is_kept()) {
            for reloc in &section.relocs {
                ensure!(width(reloc.kind).is_some(), "{} has a relocation of kind {}", section.name, reloc.kind);
            }
        }
        Ok(())
    }
}

/// A name without the number the compiler ends it with to tell a static of one function from another's. The number is
/// a count of everything the compiler has seen, so any change moves it. `foo.cold`, `foo.isra.0` and the like are
/// names in their own right.
pub fn unnumbered(name: &str) -> &str {
    if name.starts_with("__UNIQUE_ID_") {
        return name.trim_end_matches(|last: char| last.is_ascii_digit());
    }
    match name.rsplit_once('.') {
        Some((base, number)) if number.bytes().all(|byte| byte.is_ascii_digit()) && !number.is_empty() => {
            match base.rsplit_once('.') {
                Some((_, "isra" | "constprop" | "part" | "llvm")) => name,
                _ => base,
            }
        }
        _ => name,
    }
}

#[cfg(test)]
mod tests {
    use super::unnumbered;

    #[test]
    fn only_a_static_s_number_is_dropped() {
        assert_eq!(unnumbered("__already_done.123"), "__already_done");
        assert_eq!(unnumbered("tcp_ack"), "tcp_ack");
        assert_eq!(unnumbered("tcp_ack.cold"), "tcp_ack.cold");
        assert_eq!(unnumbered("walk.isra.0"), "walk.isra.0");
        assert_eq!(unnumbered("walk.constprop.12"), "walk.constprop.12");
        assert_eq!(unnumbered("__UNIQUE_ID_addressable_tcp_v4_41"), "__UNIQUE_ID_addressable_tcp_v4_");
    }
}
