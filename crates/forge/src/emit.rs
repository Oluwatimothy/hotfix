//! Writes what a change needs as an object of its own: the new functions, whatever they bring, what the kernel's
//! tables have to say of them, and a name for each thing of the kernel that they use.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Context, Result};
use hotfix_fix::Import;
use iced_x86::FlowControl;
use object::write::{self, Relocation, SectionId, Symbol, SymbolId, SymbolSection};
use object::{
    Architecture, BinaryFormat, Endianness, RelocationFlags, SectionFlags, SectionKind, SymbolFlags, SymbolKind, SymbolScope, elf,
};

use crate::change::{Change, Fate, Tables, entry_length};
use crate::kernel::Kernel;
use crate::objects::{Code, Kind, Object, Reloc, Target, branch};
use crate::refusal::refuse;
use crate::running::{self, Found};

const UD2: [u8; 2] = [0x0f, 0x0b];

/// What the kernel stops its processors with, writes to its own code with and walks stacks with. The engine is in the
/// middle of it when it puts a jump somewhere.
const AT_WORK: [&str; 6] = [
    "kernel/stop_machine.c",
    "kernel/stacktrace.c",
    "arch/x86/kernel/alternative.c",
    "arch/x86/kernel/stacktrace.c",
    "arch/x86/kernel/static_call.c",
    "arch/x86/kernel/unwind_orc.c",
];

/// What the units of a fix have of each other.
#[derive(Default)]
pub struct Shared {
    /// What one of them brings and another uses.
    pub brought: BTreeSet<String>,
    /// What was one file's own, and is not any more now that others use it. The kernel has it.
    pub opened: BTreeMap<String, Import>,
}

/// What a fix uses of the kernel, by a name that is one thing's alone.
#[derive(Default)]
pub struct Imports(pub BTreeMap<String, Import>);

impl Imports {
    fn name(&mut self, name: &str, import: Import) -> String {
        let mut given = name.to_owned();
        let mut count = 1;
        while self.0.get(&given).is_some_and(|known| *known != import) {
            count += 1;
            given = format!("{name}..{count}");
        }
        self.0.insert(given.clone(), import);
        given
    }
}

/// A constant that the kernel writes into its code as it starts, which here the engine has to.
#[derive(Debug)]
pub struct Constant {
    /// The symbol at the start of the function that it is in.
    pub place: String,
    /// Where it is from there.
    pub at: u64,
    /// The variable that has the value.
    pub from: String,
    pub bytes: u64,
}

/// A replaced function: where the old one is, and the symbol the new one goes by.
#[derive(Debug)]
pub struct Pair {
    pub name: String,
    pub old: Found,
    /// The name the fix knows the old one by.
    pub old_import: String,
    pub cold: Option<(Found, String)>,
    pub new: String,
    pub new_size: u64,
}

pub struct Emitted {
    pub object: Vec<u8>,
    pub pairs: Vec<Pair>,
    pub constants: Vec<Constant>,
}

pub struct Emitter<'fix> {
    kernel: &'fix Kernel,
    change: &'fix Change,
    imports: &'fix mut Imports,
    /// What this unit takes from others.
    shared: &'fix Shared,
    /// What tells this unit's symbols from another's.
    number: usize,
    before_tables: Tables,
    tables: Tables,
    /// Where the kernel has what the old object names.
    evidence: BTreeMap<usize, u64>,

    out: write::Object<'static>,
    placed: HashMap<usize, (SymbolId, SectionId, u64)>,
    strings: HashMap<usize, SymbolId>,
    aside: HashMap<u64, (SymbolId, u64)>,
    imported: HashMap<String, SymbolId>,
    sections: HashMap<String, SectionId>,
    constants: Vec<Constant>,
}

/// A section as the fix has it: what the linker was to make of it, it has made already.
fn plain(flags: elf::SectionFlags) -> SectionFlags {
    let done = elf::SHF_MERGE.with(elf::SHF_STRINGS).with(elf::SHF_LINK_ORDER).with(elf::SHF_INFO_LINK).with(elf::SHF_GROUP);
    SectionFlags::Elf { sh_type: elf::SHT_PROGBITS, sh_flags: flags.without(done) }
}

impl<'fix> Emitter<'fix> {
    pub fn new(
        kernel: &'fix Kernel,
        change: &'fix Change,
        imports: &'fix mut Imports,
        shared: &'fix Shared,
        number: usize,
    ) -> Result<Self> {
        Ok(Self {
            kernel,
            change,
            imports,
            shared,
            number,
            before_tables: Tables::read(&change.before)?,
            tables: Tables::read(&change.after)?,
            evidence: BTreeMap::new(),
            out: write::Object::new(BinaryFormat::Elf, Architecture::X86_64, Endianness::Little),
            placed: HashMap::new(),
            strings: HashMap::new(),
            aside: HashMap::new(),
            imported: HashMap::new(),
            sections: HashMap::new(),
            constants: Vec::new(),
        })
    }

    pub fn emit(mut self, needs: &BTreeSet<usize>) -> Result<Emitted> {
        let old = self.find_replaced()?;
        for &thing in needs {
            self.place(thing)?;
        }
        for &thing in needs {
            self.fill(thing)?;
        }
        let mut pairs = Vec::new();
        for ((old, cold), replaced) in old.into_iter().zip(&self.change.replaced) {
            let symbol = &self.change.after.symbols[replaced.after];
            let (id, section, offset) = self.placed[&replaced.after];
            /* As it was written: of two names of one place with two sizes, the kernel's checker makes two functions. */
            let size = self.out.symbol(id).size;
            let new = format!("hotfix_new_{}_{}", self.number, pairs.len());
            self.symbol(&new, SymbolKind::Text, Some((section, offset, size)), true);
            let mut import =
                |found: &Found, name: String| self.imports.name(&name, Import { address: found.address, moves: true });
            let old_import = import(&old, format!("{}..old", symbol.name));
            let cold = cold.map(|cold| {
                let name = import(&cold, format!("{}.cold..old", symbol.name));
                (cold, name)
            });
            pairs.push(Pair { name: symbol.name.clone(), old, old_import, cold, new, new_size: symbol.size });
        }
        Ok(Emitted { object: self.out.write()?, pairs, constants: self.constants })
    }

    /// Finds the functions to be replaced in the running kernel, and with them all that they use.
    fn find_replaced(&mut self) -> Result<Vec<(Found, Option<Found>)>> {
        let mut all = Vec::new();
        for replaced in &self.change.replaced {
            let old = self.find(replaced.before)?;
            if self.kernel.is_untouchable(old.address) || AT_WORK.contains(&self.change.unit.source.as_str()) {
                let name = &self.change.before.symbols[replaced.before].name;
                refuse!(Untouchable, "{name} runs while the engine is at work, or some task is always inside it");
            }
            let cold = replaced.before_cold.map(|cold| self.find(cold)).transpose()?;
            all.push((old, cold));
        }
        Ok(all)
    }

    fn find(&mut self, function: usize) -> Result<Found> {
        let before = &self.change.before;
        let found = running::find(self.kernel, &self.change.unit, before, &self.before_tables, function)?;
        for (&thing, &address) in &found.uses {
            if *self.evidence.entry(thing).or_insert(address) != address {
                refuse!(NotTheRunningCode, "{} is in two places", before.symbols[thing].name);
            }
        }
        Ok(found)
    }

    /// Where the kernel has something that the old object defines.
    fn locate(&mut self, before: usize) -> Result<Import> {
        let object = &self.change.before;
        let symbol = &object.symbols[before];
        let by_name = if symbol.global {
            self.kernel.global(&symbol.name).into_iter().collect()
        } else {
            self.kernel.statics(&symbol.name, self.change.unit.file())
        };
        let addresses = by_name.iter().map(|symbol| symbol.address).collect::<BTreeSet<_>>();
        if !self.evidence.contains_key(&before) && addresses.len() != 1 {
            /* Whoever else in this file uses it says where it is. */
            for function in object.functions() {
                if object.refers(function)?.contains_key(&before)
                    && self.find(function).is_ok()
                    && self.evidence.contains_key(&before)
                {
                    break;
                }
            }
        }
        let address = match self.evidence.get(&before) {
            Some(address) => *address,
            None if addresses.len() == 1 => addresses.first().copied().context("it was there")?,
            None => refuse!(NotTheRunningCode, "which {} of the kernel's is meant cannot be told", symbol.name),
        };
        if !addresses.is_empty() && !addresses.contains(&address) {
            refuse!(NotTheRunningCode, "{} is not where its name says", symbol.name);
        }
        Ok(Import { address, moves: !by_name.iter().any(|symbol| symbol.absolute) })
    }

    fn symbol(&mut self, name: &str, kind: SymbolKind, at: Option<(SectionId, u64, u64)>, global: bool) -> SymbolId {
        let (section, value, size) = at
            .map_or((SymbolSection::Undefined, 0, 0), |(section, offset, size)| (SymbolSection::Section(section), offset, size));
        self.out.add_symbol(Symbol {
            name: name.as_bytes().to_vec(),
            value,
            size,
            kind,
            scope: if global { SymbolScope::Linkage } else { SymbolScope::Compilation },
            weak: false,
            section,
            flags: SymbolFlags::None,
        })
    }

    fn import(&mut self, name: &str, import: Import) -> Result<SymbolId> {
        if import.moves && self.kernel.is_freed(import.address) {
            refuse!(OnlyAtBoot, "the changed code uses {name}, which was there only as the kernel started: it");
        }
        let name = self.imports.name(name, import);
        if let Some(&known) = self.imported.get(&name) {
            return Ok(known);
        }
        let symbol = self.symbol(&name, SymbolKind::Unknown, None, true);
        self.imported.insert(name, symbol);
        Ok(symbol)
    }

    fn import_named(&mut self, name: &str) -> Result<SymbolId> {
        if self.shared.brought.contains(name) {
            if let Some(&known) = self.imported.get(name) {
                return Ok(known);
            }
            let symbol = self.symbol(name, SymbolKind::Unknown, None, true);
            self.imported.insert(name.to_owned(), symbol);
            return Ok(symbol);
        }
        let there = self.kernel.global(name).map(|there| Import { address: there.address, moves: !there.absolute });
        let Some(import) = there.or_else(|| self.shared.opened.get(name).cloned()) else {
            refuse!(NotTheRunningCode, "the changed code uses {name}, which this kernel does not have");
        };
        /* The kernel turns a static call into a plain one where it knows whose it is, so its key comes along. */
        if let Some(call) = name.strip_prefix("__SCT__") {
            self.import_named(&format!("__SCK__{call}"))?;
        }
        self.import(name, import)
    }

    fn section(&mut self, name: &str, flags: elf::SectionFlags) -> SectionId {
        if let Some(&known) = self.sections.get(name) {
            return known;
        }
        let kind = if flags.intersects(elf::SHF_EXECINSTR) { SectionKind::Text } else { SectionKind::Data };
        let section = self.out.add_section(Vec::new(), name.as_bytes().to_vec(), kind);
        self.out.section_mut(section).flags = plain(flags);
        self.sections.insert(name.to_owned(), section);
        section
    }

    /// Gives a function or a piece of data its place, before anything refers to it.
    fn place(&mut self, thing: usize) -> Result<()> {
        let after = &self.change.after;
        let symbol = &after.symbols[thing];
        let (_, from) = after.section_of(thing).context("something is nowhere")?;
        if symbol.kind == Kind::Function {
            let prefix = self.change.prefix(thing);
            let section = self.section(if symbol.name.ends_with(".cold") { ".text.unlikely" } else { ".text" }, from.flags);
            let mut bytes =
                from.data[usize::try_from(symbol.offset - prefix)?..usize::try_from(symbol.offset + symbol.size)?].to_vec();
            /* It may end with a call of something that does not return. The kernel's checker knows that of what it sees
             * the code of or has on its list, and of anything else wants to know what comes after. */
            let ends_calling =
                after.code(thing).instructions.last().is_some_and(|(_, last)| last.flow_control() == FlowControl::Call);
            if ends_calling {
                bytes.extend(UD2);
            }
            let size = bytes.len() as u64 - prefix;
            let offset = self.out.append_section_data(section, &bytes, 16) + prefix;
            let global = self.change.new.contains(&thing) && symbol.global;
            let id = self.symbol(&symbol.name, SymbolKind::Text, Some((section, offset, size)), global);
            self.placed.insert(thing, (id, section, offset));
            return Ok(());
        }
        let section = self.section(&from.name, from.flags);
        let offset = if from.zeroes {
            self.out.append_section_data(section, &vec![0; usize::try_from(symbol.size)?], from.align.max(1))
        } else {
            self.out.append_section_data(section, after.bytes(thing), from.align.max(1))
        };
        let id =
            self.symbol(&symbol.name, SymbolKind::Data, Some((section, offset, symbol.size)), self.data_is_new_global(thing));
        self.placed.insert(thing, (id, section, offset));
        Ok(())
    }

    fn data_is_new_global(&self, thing: usize) -> bool {
        self.change.after.symbols[thing].global && self.change.data.get(&thing) == Some(&Fate::Brought)
    }

    /// Points everything a thing refers to at where that now is.
    fn fill(&mut self, thing: usize) -> Result<()> {
        let after = &self.change.after;
        let symbol = &after.symbols[thing];
        let (_, section, offset) = self.placed[&thing];
        let code = (symbol.kind == Kind::Function).then(|| after.code(thing));
        for reloc in after.relocs(thing) {
            let to = self.point(after, reloc, code.as_ref(), false)?;
            self.relocate(section, offset + (reloc.at - symbol.offset), reloc.kind, to)?;
        }
        for entry in self.tables.of(thing).to_vec() {
            let table = &after.sections[entry.section];
            let length = entry_length(&table.name).context("a table is not known")?;
            if table.name.starts_with("runtime_") {
                self.constant(&table.name, table.relocs_in(entry.at, entry.at + 1).first().context("a constant has no place")?)?;
                continue;
            }
            let bytes = &table.data[usize::try_from(entry.at)?..usize::try_from(entry.at + length)?];
            let into = self.section(&table.name, table.flags);
            let at = self.out.append_section_data(into, bytes, 1);
            for reloc in table.relocs_in(entry.at, entry.at + length) {
                let within = reloc.at - entry.at;
                let to = if table.name == ".altinstructions" && within == 4 {
                    self.replacement(after, reloc, u64::from(bytes[13]))?
                } else {
                    self.point(after, reloc, None, true)?
                };
                self.relocate(into, at + within, reloc.kind, to)?;
            }
        }
        Ok(())
    }

    fn relocate(
        &mut self,
        section: SectionId,
        offset: u64,
        kind: elf::RelocationType,
        (symbol, addend): (SymbolId, i64),
    ) -> Result<()> {
        let flags = RelocationFlags::Elf { r_type: kind };
        Ok(self.out.add_relocation(section, Relocation { offset, symbol, addend, flags })?)
    }

    /// The instructions of an alternative, which are run somewhere else than where they are.
    fn replacement(&mut self, after: &Object, reloc: &Reloc, length: u64) -> Result<(SymbolId, i64)> {
        let (Ok(at), from) = after.aim(reloc, None)? else { refuse!(Unknown, "an alternative is in another object") };
        let (from, section) = (u64::try_from(from)?, &after.sections[at]);
        let into = self.section(".altinstr_replacement", section.flags);
        let bytes = &section.data[usize::try_from(from)?..usize::try_from(from + length)?];
        let offset = self.out.append_section_data(into, bytes, 1);
        let code = section.code(from, length)?;
        for reloc in section.relocs_in(from, from + length) {
            let to = self.point(after, reloc, Some(&code), true)?;
            self.relocate(into, offset + (reloc.at - from), reloc.kind, to)?;
        }
        Ok((self.out.section_symbol(into), i64::try_from(offset)?))
    }

    /// Brings instructions that are set aside, once for all that use them.
    fn set_aside(&mut self, after: &Object, section: usize, from: u64, code: &Code) -> Result<(SymbolId, u64)> {
        if let Some(&known) = self.aside.get(&from) {
            return Ok(known);
        }
        let whole = &after.sections[section];
        let to = from + code.length();
        let into = self.section(&whole.name, whole.flags);
        let now = self.out.append_section_data(into, &whole.data[usize::try_from(from)?..usize::try_from(to)?], 1);
        let known = (self.out.section_symbol(into), now);
        self.aside.insert(from, known);
        for reloc in whole.relocs_in(from, to) {
            let to = self.point(after, reloc, Some(code), false)?;
            self.relocate(into, now + (reloc.at - from), reloc.kind, to)?;
        }
        Ok(known)
    }

    fn constant(&mut self, table: &str, reloc: &Reloc) -> Result<()> {
        let after = &self.change.after;
        let (Ok(section), offset) = after.aim(reloc, None)? else { refuse!(Unknown, "a constant is in another object") };
        let offset = u64::try_from(offset)?;
        let owner = after.thing_at(section, offset).context("a constant is in no function")?;
        let (_, into, start) = self.placed[&owner];
        let place = format!("hotfix_constant_{}_{}", self.number, self.constants.len());
        /* The hole is inside an instruction, where the kernel's checker allows no name, so what gets one is the function. */
        self.symbol(&place, SymbolKind::Label, Some((into, start, 0)), true);
        let at = offset - after.symbols[owner].offset;
        let (from, bytes) = match (table.strip_prefix("runtime_ptr_"), table.strip_prefix("runtime_shift_")) {
            (Some(name), _) => (name, 8),
            (_, Some(name)) => (name, 1),
            _ => refuse!(Unknown, "{table} is a constant of an unknown kind"),
        };
        let Some(there) = self.kernel.global(from).or_else(|| self.kernel.all(from).next()) else {
            refuse!(NotTheRunningCode, "the running kernel has no {from}");
        };
        let from = self.imports.name(from, Import { address: there.address, moves: !there.absolute });
        self.constants.push(Constant { place, at, from, bytes });
        Ok(())
    }

    /// Where a relocation of the changed object points in the fix. `about` is for the kernel's tables, which speak of
    /// the new code; code itself reaches a replaced function's new version by calling it, but takes its old address,
    /// so that the kernel has one address for it and none that ends with the fix.
    fn point(&mut self, after: &Object, reloc: &Reloc, code: Option<&Code>, about: bool) -> Result<(SymbolId, i64)> {
        let named = &after.symbols[reloc.symbol];
        let Some(section) = named.section else {
            return Ok((self.import_named(&named.name)?, reloc.addend));
        };
        if let Target::Holds(_) = after.target(reloc, code, &|_| String::new())? {
            let whole = &after.sections[section];
            let symbol = if let Some(&known) = self.strings.get(&section) {
                known
            } else {
                let into = self.out.add_section(Vec::new(), whole.name.as_bytes().to_vec(), SectionKind::ReadOnlyData);
                self.out.section_mut(into).flags = plain(whole.flags);
                self.out.append_section_data(into, &whole.data, whole.align.max(1));
                let symbol = self.out.section_symbol(into);
                self.strings.insert(section, symbol);
                symbol
            };
            return Ok((symbol, reloc.addend + i64::try_from(named.offset)?));
        }
        let (_, offset) = after.aim(reloc, code)?;
        if let Some((from, instructions)) = after.aside(section, offset)? {
            let (symbol, now) = self.set_aside(after, section, from, &instructions)?;
            return Ok((symbol, reloc.addend + i64::try_from(named.offset)? - i64::try_from(from)? + i64::try_from(now)?));
        }
        let Some(thing) = after.thing_meant(section, offset) else {
            refuse!(Unknown, "{} is used where nothing has a name", after.sections[section].name);
        };
        let symbol = &after.symbols[thing];
        let addend = reloc.addend + i64::try_from(named.offset)? - i64::try_from(symbol.offset)?;
        let calls = || code.and_then(|code| code.holding(reloc.at)).is_some_and(|instruction| branch(instruction).is_some());
        let within = symbol.name.ends_with(".cold") || self.change.new.contains(&thing) || symbol.kind != Kind::Function;
        if let Some(&(placed, into, start)) = self.placed.get(&thing)
            && (within || about || calls())
        {
            /* Said the way the compiler said it: to the kernel's checker, a jump into a function that names it is a
             * call of it, and one that names the section is a jump. */
            return Ok(match named.kind {
                Kind::Section => (self.out.section_symbol(into), addend + i64::try_from(start)?),
                _ => (placed, addend),
            });
        }
        /* The checker finds the key of a static call by the call's own name. */
        if symbol.name.starts_with("__SCT__") && self.kernel.global(&symbol.name).is_some() {
            return Ok((self.import_named(&symbol.name)?, addend));
        }
        let before = match self.change.data.get(&thing) {
            Some(Fate::Kept(before)) => Some(*before),
            Some(Fate::Brought) => None,
            None => self.change.before_function(&symbol.name),
        };
        let Some(before) = before else {
            refuse!(Unknown, "{} is needed and was not brought", symbol.name);
        };
        let import = self.locate(before)?;
        let old = if symbol.kind == Kind::Function {
            format!("{}..old", symbol.name)
        } else {
            self.change.before.symbols[before].name.clone()
        };
        Ok((self.import(&old, import)?, addend))
    }
}
