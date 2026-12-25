//! What a change to the source did to one object: which functions are no longer what they were, and all that the new
//! ones need that the kernel does not have.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Context, Result};
use object::elf::RelocationType;

use crate::account::{account, check_ends, colds, is_freed};
use crate::objects::{Code, Kind, Object, PREFIX, Section, Target, branch, unnumbered, width};
use crate::refusal::refuse;
use crate::tree::Unit;

/// The tables the kernel keeps about places in its code, and how long an entry is. Each starts with the place.
const TABLES: [(&str, u64); 8] = [
    (".altinstructions", 14),
    ("__bug_table", 12),
    ("__ex_table", 12),
    ("__jump_table", 16),
    (".smp_locks", 4),
    (".discard.annotate_insn", 8),
    (".discard.annotate_data", 8),
    ("runtime_", 4),
];

/// Tables and sections that say something of a function which its replacement does not need said.
const LEFT_OUT: [&str; 12] = [
    "__patchable_function_entries",
    ".export_symbol",
    ".discard.addressable",
    ".initcall",
    "__ksymtab",
    "___ksymtab",
    ".eh_frame",
    ".debug",
    ".con_initcall",
    ".note",
    /* What a module says of itself, which nobody asks one that is part of the kernel. */
    ".modinfo",
    /* A list of the kernel's messages for whoever reads them by machine. */
    ".printk_index",
];

/// Where new data may be. Elsewhere the kernel does something with it, mostly as it starts.
const PLAIN_DATA: [&str; 11] = [
    "__tracepoint_str",
    ".data.",
    ".bss.",
    ".rodata.",
    ".rodata",
    ".data..read_mostly",
    ".data..once",
    ".data.once",
    ".data..do_once",
    ".data..cacheline_aligned",
    ".data.rel.ro",
];

pub fn entry_length(section: &str) -> Option<u64> {
    TABLES.iter().find(|(name, _)| section == *name || (name.ends_with('_') && section.starts_with(name))).map(|table| table.1)
}

/// A table's entry about a function: the section it is in and where.
#[derive(Clone, Copy, Debug)]
pub struct Entry {
    pub section: usize,
    pub at: u64,
}

pub struct Tables(pub HashMap<usize, Vec<Entry>>);

impl Tables {
    pub fn read(object: &Object) -> Result<Self> {
        let mut entries = HashMap::<_, Vec<_>>::new();
        for (section, table) in object.sections.iter().enumerate() {
            let Some(length) = entry_length(&table.name) else { continue };
            if table.size % length != 0 {
                refuse!(Unknown, "{} has entries of another length than {length}", table.name);
            }
            for at in (0..table.size).step_by(usize::try_from(length)?) {
                let place = table.relocs_in(at, at + 1).first().context("a table's entry names no place")?;
                let (Ok(code), offset) = object.aim(place, None)? else { continue };
                if let Some(owner) = object.thing_at(code, u64::try_from(offset)?) {
                    entries.entry(owner).or_default().push(Entry { section, at });
                }
            }
        }
        Ok(Self(entries))
    }

    pub fn of(&self, function: usize) -> &[Entry] {
        self.0.get(&function).map_or(&[], Vec::as_slice)
    }
}

/// Bytes with a hole wherever the linker writes, and what it is to write there.
#[derive(Debug, PartialEq, Eq)]
struct Shape {
    bytes: Vec<u8>,
    holes: Vec<(u64, RelocationType, Target)>,
}

/// A function's code, and what each table of the kernel says of it: the table's name, the entry, and the code that the
/// entry has put in the function's place.
#[derive(Debug, PartialEq, Eq)]
struct Whole {
    code: Shape,
    tables: Vec<(String, Shape, Option<Shape>)>,
}

pub struct Side<'object> {
    pub object: &'object Object,
    tables: Tables,
    /// Every function by each of its names, as the one that stands for them all.
    pub names: HashMap<String, usize>,
    colds: HashMap<usize, usize>,
}

impl<'object> Side<'object> {
    fn read(object: &'object Object) -> Result<Self> {
        let mut names = HashMap::new();
        for (at, symbol) in object.symbols.iter().enumerate() {
            if let (Kind::Function, Some(section)) = (symbol.kind, symbol.section) {
                let first = object.thing_at(section, symbol.offset).unwrap_or(at);
                if names.insert(symbol.name.clone(), first).is_some_and(|other| other != first) {
                    refuse!(Unknown, "two functions are named {}, and which is which cannot be told", symbol.name);
                }
            }
        }
        let colds = colds(&names);
        Ok(Self { object, tables: Tables::read(object)?, names, colds })
    }

    /// Where the kernel's tables say that it may go on after instructions of a function, for those that are in it.
    pub fn ways(&self, function: usize) -> Result<Vec<(u64, Option<u64>)>> {
        let mut ways = Vec::new();
        for entry in self.tables.of(function) {
            let table = &self.object.sections[entry.section];
            if !["__jump_table", "__ex_table"].contains(&table.name.as_str()) {
                continue;
            }
            /* Both begin with the place of the instruction and the one to go to, each told by how far off it is. */
            let place = |at: u64| -> Result<Option<(usize, u64)>> {
                let reloc = table.relocs_in(at, at + 1).first().context("a table's entry names no place")?;
                let (Ok(section), offset) = self.object.aim(reloc, None)? else { return Ok(None) };
                Ok(Some((section, u64::try_from(offset)?)))
            };
            let from = place(entry.at)?.context("a table's entry is about another object")?;
            let to = place(entry.at + 4)?.filter(|to| to.0 == from.0 && self.object.thing_at(to.0, to.1) == Some(function));
            ways.push((from.1, to.map(|to| to.1)));
        }
        Ok(ways)
    }

    fn name(&self, symbol: usize) -> &'object str {
        &self.object.symbols[symbol].name
    }

    /// `length` bytes of a section, as they are apart from where everything landed.
    fn shape(
        &self,
        section: &Section,
        from: u64,
        length: u64,
        code: Option<&Code>,
        named: &dyn Fn(usize) -> String,
    ) -> Result<Shape> {
        let mut bytes = if section.zeroes {
            Vec::new()
        } else {
            section.data[usize::try_from(from)?..usize::try_from(from + length)?].to_vec()
        };
        let mut holes = Vec::new();
        for reloc in section.relocs_in(from, from + length) {
            let at = usize::try_from(reloc.at - from)?;
            let wide = usize::try_from(width(reloc.kind).context("a relocation of an unknown kind")?)?;
            bytes[at..at + wide].fill(0);
            holes.push((reloc.at - from, reloc.kind, self.object.target(reloc, code, named)?));
        }
        Ok(Shape { bytes, holes })
    }

    /// A function's code, and all the kernel's tables say of it.
    fn whole(&self, function: usize, named: &dyn Fn(usize) -> String) -> Result<Whole> {
        let symbol = &self.object.symbols[function];
        let (index, section) = self.object.section_of(function).context("a function is nowhere")?;
        let code = self.object.code(function);
        let mut shape = self.shape(section, symbol.offset, symbol.size, Some(&code), named)?;
        /* Between functions that share a section, the assembler has filled jumps in by itself. */
        for (at, instruction) in &code.instructions {
            let Some(to) = branch(instruction) else { continue };
            let end = instruction.next_ip();
            if (symbol.offset..symbol.offset + symbol.size).contains(&to) || !section.relocs_in(*at, end).is_empty() {
                continue;
            }
            let other = self.object.thing_at(index, to).map_or_else(|| "nowhere".into(), named);
            let from = usize::try_from(at - symbol.offset)?;
            shape.bytes[from..usize::try_from(end - symbol.offset)?].fill(0);
            shape.holes.push((at - symbol.offset, RelocationType(u32::MAX), Target::Named(other, 0)));
        }
        let mut tables = Vec::new();
        for entry in self.tables.of(function) {
            let table = &self.object.sections[entry.section];
            let length = entry_length(&table.name).context("a table is not known")?;
            let mut about = self.shape(table, entry.at, length, None, named)?;
            let mut instead = None;
            match table.name.as_str() {
                /* The line a warning is on may move without anything else doing so. */
                "__bug_table" => about.bytes[8..10].fill(0),
                ".altinstructions" => {
                    let reloc = table.relocs_in(entry.at + 4, entry.at + 5).first().context("an alternative has no code")?;
                    let (Ok(at), offset) = self.object.aim(reloc, None)? else {
                        refuse!(Unknown, "an alternative is in another object")
                    };
                    let replacement = &self.object.sections[at];
                    let (from, size) = (u64::try_from(offset)?, u64::from(table.data[usize::try_from(entry.at + 13)?]));
                    instead = Some(self.shape(replacement, from, size, Some(&replacement.code(from, size)?), named)?);
                    about.holes.retain(|(at, ..)| *at != 4);
                }
                _ => {}
            }
            tables.push((table.name.clone(), about, instead));
        }
        Ok(Whole { code: shape, tables })
    }
}

/// What became of a piece of data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fate {
    /// The kernel has it: this is what it was before.
    Kept(usize),
    /// The kernel does not have it, or has it with other constants in it: the fix brings its own.
    Brought,
}

/// A function that takes the place of one the kernel has.
#[derive(Clone, Debug)]
pub struct Replaced {
    pub before: usize,
    pub after: usize,
    /// The part of the old one that the compiler moved away.
    pub before_cold: Option<usize>,
}

pub struct Change {
    pub unit: Unit,
    pub before: Object,
    pub after: Object,
    pub replaced: Vec<Replaced>,
    /// Functions the kernel does not have, by what they are after the change.
    pub new: BTreeSet<usize>,
    pub data: BTreeMap<usize, Fate>,
    /// The parts that the compiler moved away, by the functions they are of, after the change.
    colds: HashMap<usize, usize>,
}

/// Goes through both objects and finds what is no longer the same.
pub fn compare(unit: &Unit, before: Object, after: Object) -> Result<Option<Change>> {
    before.check()?;
    after.check()?;
    let (old, new) = (Side::read(&before)?, Side::read(&after)?);
    let data = pair_data(&old, &new)?;

    let old_name = |symbol: usize| old.name(symbol).to_owned();
    /* What is the same thing has its old name on both sides; what is not has one that no old thing has. */
    let new_name = |symbol: usize| match data.get(&symbol) {
        Some(Fate::Kept(before)) => old.name(*before).to_owned(),
        Some(Fate::Brought) => format!("{} of the fix", new.name(symbol)),
        None => new.name(symbol).to_owned(),
    };
    /* A function may have several names, and the compiler gives two that are alike one body: each name counts. */
    let mut were = HashMap::<usize, BTreeSet<usize>>::new();
    for (name, &function) in &new.names {
        if let Some(&was) = old.names.get(name) {
            were.entry(function).or_default().insert(was);
        }
    }
    let (mut replaced, mut brought) = (Vec::new(), BTreeSet::new());
    for function in after.functions() {
        let name = new.name(function);
        if name.ends_with(".cold") {
            continue;
        }
        let Some(were) = were.get(&function) else {
            brought.insert(function);
            continue;
        };
        for &was in were {
            let (was_cold, now_cold) = (old.colds.get(&was).copied(), new.colds.get(&function).copied());
            let same = old.whole(was, &old_name)? == new.whole(function, &new_name)?
                && match (was_cold, now_cold) {
                    (None, None) => true,
                    (Some(was), Some(now)) => old.whole(was, &old_name)? == new.whole(now, &new_name)?,
                    _ => false,
                };
            if !same {
                if after.section_of(function).is_some_and(|(_, section)| is_freed(&section.name)) {
                    refuse!(OnlyAtBoot, "{name}");
                }
                replaced.push(Replaced { before: was, after: function, before_cold: was_cold });
            }
        }
    }
    account(&old, &new, &data, &replaced)?;
    if replaced.is_empty() && brought.is_empty() {
        return Ok(None);
    }
    let colds = new.colds;
    Ok(Some(Change { unit: unit.clone(), before, after, replaced, new: brought, data, colds }))
}

pub fn is_left_out(section: &Section) -> bool {
    !section.is_kept() || LEFT_OUT.iter().any(|name| section.name.starts_with(name))
}

/// Finds for each piece of data what it was before the change. Data that the kernel uses and that would now start
/// out another way ends it: the kernel has long since started.
fn pair_data(old: &Side<'_>, new: &Side<'_>) -> Result<BTreeMap<usize, Fate>> {
    let group = |side: &Side<'_>| -> BTreeMap<String, Vec<usize>> {
        let mut groups = BTreeMap::<_, Vec<_>>::new();
        for thing in side.object.data() {
            let Some((_, section)) = side.object.section_of(thing) else { continue };
            if !is_left_out(section) {
                groups.entry(unnumbered(side.name(thing)).to_owned()).or_default().push(thing);
            }
        }
        groups
    };
    let shape = |side: &Side<'_>, thing: usize| -> Result<(Shape, u64)> {
        let symbol = &side.object.symbols[thing];
        let (_, section) = side.object.section_of(thing).context("data is nowhere")?;
        let named = |symbol: usize| unnumbered(side.name(symbol)).to_owned();
        Ok((side.shape(section, symbol.offset, symbol.size, None, &named)?, symbol.size))
    };
    /* Who uses what. The compiler numbers statics of one name, but it does not number their users. */
    let users = |side: &Side<'_>| -> Result<HashMap<usize, BTreeSet<String>>> {
        let mut users = HashMap::<_, BTreeSet<_>>::new();
        for function in side.object.functions() {
            for thing in side.object.refers(function)?.into_keys() {
                users.entry(thing).or_default().insert(side.name(function).trim_end_matches(".cold").to_owned());
            }
        }
        Ok(users)
    };
    let (used, uses) = (users(old)?, users(new)?);
    let share = |before: usize, after: usize| match (used.get(&before), uses.get(&after)) {
        (Some(then), Some(now)) => !then.is_disjoint(now),
        (then, now) => then.is_none() && now.is_none(),
    };

    let (was, is) = (group(old), group(new));
    let mut fates = BTreeMap::new();
    for (name, things) in &is {
        let mut left = was.get(name).cloned().unwrap_or_default();
        let alone = things.len() == 1 && left.len() <= 1;
        for &thing in things {
            let (_, section) = new.object.section_of(thing).context("data is nowhere")?;
            let now = shape(new, thing)?;
            let harmless = throwaway(name, &section.name);
            let mut twins = Vec::new();
            for (at, &candidate) in left.iter().enumerate() {
                if shape(old, candidate)? == now {
                    twins.push(at);
                }
            }
            let shared = twins.iter().copied().find(|&at| share(left[at], thing));
            /* What nobody writes to is as good as another of its kind. What is written to has to be the very one, which
             * its name says if nothing else has it, and otherwise who uses it. */
            let any = alone || !section.is_written() || harmless;
            if let Some(at) = shared.or_else(|| twins.first().copied().filter(|_| any)) {
                fates.insert(thing, Fate::Kept(left.remove(at)));
                continue;
            }
            if section.is_written() && !left.is_empty() && !harmless {
                if alone {
                    refuse!(Data, "{name} would start out as something else, and the kernel has used it since it started");
                }
                refuse!(Unknown, "several statics are named {name}, and which is which cannot be told");
            }
            fates.insert(thing, Fate::Brought);
        }
    }
    /* Constants that changed are the fix's own, which only code can be told of. */
    for (&thing, _) in fates.iter().filter(|(_, fate)| **fate == Fate::Brought) {
        for (index, section) in new.object.sections.iter().enumerate() {
            if section.is_code() || is_left_out(section) || entry_length(&section.name).is_some() {
                continue;
            }
            for reloc in &section.relocs {
                let (Ok(place), offset) = new.object.aim(reloc, None)? else { continue };
                if new.object.thing_meant(place, offset) != Some(thing) {
                    continue;
                }
                let user = new.object.thing_at(index, reloc.at);
                if user.is_none_or(|user| matches!(fates.get(&user), Some(Fate::Kept(_)) | None)) {
                    let user = user.map_or(section.name.as_str(), |user| new.name(user));
                    refuse!(Data, "{user} would point to a new {}, and the kernel has used it since it started", new.name(thing));
                }
            }
        }
    }
    Ok(fates)
}

/// Data that only says whether, or how often, something has been said, and data that a tracer reads names from: a second
/// one does no harm.
pub fn throwaway(name: &str, section: &str) -> bool {
    name == "_rs"
        || name == "__func__"
        || [".data..once", ".data.once", "__tracepoint_str"].iter().any(|known| section.starts_with(known))
}

impl Change {
    /// Everything the fix has to bring for its functions: they themselves, what they call or use that is not in the
    /// kernel, and so on.
    pub fn needs(&self, also: &BTreeSet<usize>) -> Result<BTreeSet<usize>> {
        let mut needs = BTreeSet::new();
        let mut left = self.replaced.iter().map(|replaced| replaced.after).chain(also.iter().copied()).collect::<Vec<_>>();
        while let Some(thing) = left.pop() {
            if !needs.insert(thing) {
                continue;
            }
            let symbol = &self.after.symbols[thing];
            let (index, section) = self.after.section_of(thing).context("something is nowhere")?;
            match symbol.kind {
                Kind::Function => self.check_function(thing, index)?,
                _ => check_data(&symbol.name, section)?,
            }
            for &other in self.after.refers(thing)?.keys() {
                let to = &self.after.symbols[other];
                let cold = self.colds.get(&thing) == Some(&other);
                if to.section.is_some() && (cold || self.new.contains(&other) || self.data.get(&other) == Some(&Fate::Brought)) {
                    left.push(other);
                }
            }
        }
        Ok(needs)
    }

    /// Whether the forge knows all there is to know about a function that the fix brings.
    fn check_function(&self, function: usize, section: usize) -> Result<()> {
        check_ends(&self.after, function)?;
        let symbol = &self.after.symbols[function];
        let name = &symbol.name;
        for (at, instruction) in &self.after.code(function).instructions {
            let Some(to) = branch(instruction) else { continue };
            let filled = self.after.sections[section].relocs_in(*at, instruction.next_ip()).is_empty();
            if filled && !(symbol.offset..symbol.offset + symbol.size).contains(&to) {
                refuse!(Unknown, "{name} jumps into its neighbour, which the forge cannot take apart");
            }
        }
        for (index, other) in self.after.sections.iter().enumerate() {
            if other.is_code() || entry_length(&other.name).is_some() || is_left_out(other) && !other.name.starts_with(".discard")
            {
                continue;
            }
            if LEFT_OUT.iter().any(|left_out| other.name.starts_with(left_out)) {
                continue;
            }
            for reloc in &other.relocs {
                let (Ok(place), offset) = self.after.aim(reloc, None)? else { continue };
                let about = self.after.thing_meant(place, offset);
                /* Whoever has the address of a function that there was goes on having the old one, which leads here. */
                let address = u64::try_from(offset).ok() == Some(symbol.offset) && !self.new.contains(&function);
                if about == Some(function) && !address && self.after.thing_at(index, reloc.at).is_none() {
                    refuse!(Unknown, "{} says something of {name} that the forge does not know", other.name);
                }
            }
        }
        Ok(())
    }

    /// What the change brings under this name, if the kernel does not have it.
    pub fn brings(&self, name: &str) -> Option<usize> {
        let brought = self.data.iter().filter(|(_, fate)| **fate == Fate::Brought).map(|(thing, _)| thing);
        self.new.iter().chain(brought).copied().find(|&thing| self.after.symbols[thing].name == name)
    }

    /// How far before a function its own bytes start.
    pub fn prefix(&self, function: usize) -> u64 {
        let symbol = &self.after.symbols[function];
        let Some((index, _)) = self.after.section_of(function) else { return 0 };
        let free = symbol.offset >= PREFIX && self.after.thing_at(index, symbol.offset - PREFIX).is_none();
        if free { PREFIX } else { 0 }
    }
}

fn check_data(name: &str, section: &Section) -> Result<()> {
    if section.name.starts_with(".data..percpu") {
        refuse!(Data, "it brings {name}, of which each processor would need its own");
    }
    let special = section.name.starts_with(".data..") || section.name.starts_with(".rodata..");
    let plain = PLAIN_DATA.iter().any(|plain| section.name.starts_with(plain) && (!special || plain.contains("..")));
    if !plain {
        refuse!(Data, "it brings {name} into {}, which the kernel only reads as it starts", section.name);
    }
    Ok(())
}

impl Change {
    /// The function of this name before the change.
    pub fn before_function(&self, name: &str) -> Option<usize> {
        let at = self
            .before
            .symbols
            .iter()
            .position(|symbol| symbol.kind == Kind::Function && symbol.section.is_some() && symbol.name == name)?;
        let symbol = &self.before.symbols[at];
        self.before.thing_at(symbol.section?, symbol.offset)
    }
}
