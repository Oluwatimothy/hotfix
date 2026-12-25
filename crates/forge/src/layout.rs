//! What types look like in memory, from what the compiler tells debuggers.
//!
//! A fixed function meets values that unfixed ones made. If the change moved a member, grew a structure or renumbered
//! an enumeration, the two would not agree on what is where, and nothing in the code itself would show it.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Context, Result};
use gimli::{AttributeValue, DebuggingInformationEntry, EndianSlice, LittleEndian, Unit, UnitOffset};
use object::read::elf::ElfFile64;
use object::{Object as _, ObjectSection as _, ObjectSymbol as _, RelocationTarget};

type Slice<'bytes> = EndianSlice<'bytes, LittleEndian>;
type Entry<'bytes> = DebuggingInformationEntry<Slice<'bytes>>;

/// The types of an object by their names. There may be several of one name, each in a place of its own, and each is a
/// line for every thing about it that matters to code that uses it.
type Types = BTreeMap<String, BTreeSet<Vec<String>>>;

/// Where the numbers of all enumerations are that have no name.
const NAMELESS: &str = "enum without a name";

fn debug_section(file: &ElfFile64<'_, object::LittleEndian>, name: &str) -> Result<Vec<u8>> {
    let Some(section) = file.section_by_name(name) else { return Ok(Vec::new()) };
    let mut data = section.uncompressed_data()?.into_owned();
    for (at, reloc) in section.relocations() {
        let RelocationTarget::Symbol(symbol) = reloc.target() else { continue };
        let value = file.symbol_by_index(symbol)?.address().wrapping_add_signed(reloc.addend());
        let at = usize::try_from(at)?;
        let width = usize::from(reloc.size() / 8);
        if let Some(place) = data.get_mut(at..at + width) {
            place.copy_from_slice(&value.to_le_bytes()[..width]);
        }
    }
    Ok(data)
}

struct Reading<'read, 'bytes> {
    dwarf: &'read gimli::Dwarf<Slice<'bytes>>,
    unit: &'read Unit<Slice<'bytes>>,
    described: HashMap<UnitOffset, String>,
}

impl<'bytes> Reading<'_, 'bytes> {
    fn name(&self, entry: &Entry<'bytes>) -> Result<Option<String>> {
        let Some(value) = entry.attr_value(gimli::DW_AT_name) else { return Ok(None) };
        Ok(Some(self.dwarf.attr_string(self.unit, value)?.to_string_lossy().into_owned()))
    }

    fn number(entry: &Entry<'bytes>, which: gimli::DwAt) -> Option<i128> {
        let value = entry.attr_value(which)?;
        value.udata_value().map(i128::from).or_else(|| value.sdata_value().map(i128::from))
    }

    /// A type in a few words, enough to tell it from another where it is a member.
    fn describe(&mut self, entry: &Entry<'bytes>, deep: u32) -> Result<String> {
        let Some(AttributeValue::UnitRef(at)) = entry.attr_value(gimli::DW_AT_type) else { return Ok("void".into()) };
        if let Some(known) = self.described.get(&at) {
            return Ok(known.clone());
        }
        let to = self.unit.entry(at)?;
        let name = self.name(&to)?;
        let text = match (to.tag(), name) {
            (gimli::DW_TAG_structure_type, Some(name)) => format!("struct {name}"),
            (gimli::DW_TAG_union_type, Some(name)) => format!("union {name}"),
            (gimli::DW_TAG_enumeration_type, Some(name)) => format!("enum {name}"),
            (gimli::DW_TAG_structure_type | gimli::DW_TAG_union_type | gimli::DW_TAG_enumeration_type, None) => {
                format!("{{{}}}", self.members(at, deep + 1)?.join(", "))
            }
            (gimli::DW_TAG_base_type, name) => name.unwrap_or_default(),
            (gimli::DW_TAG_pointer_type, _) => format!("pointer to {}", self.pointee(&to)?),
            (gimli::DW_TAG_subroutine_type, _) => "function".into(),
            (gimli::DW_TAG_array_type, _) => {
                let mut lengths = String::new();
                let mut tree = self.unit.entries_tree(Some(at))?;
                let mut children = tree.root()?.children();
                while let Some(child) = children.next()? {
                    let length = Self::number(child.entry(), gimli::DW_AT_count)
                        .or_else(|| Self::number(child.entry(), gimli::DW_AT_upper_bound).map(|bound| bound + 1));
                    lengths += &length.map_or("[]".into(), |length| format!("[{length}]"));
                }
                format!("{}{lengths}", self.describe(&to, deep + 1)?)
            }
            /* typedef, const, volatile, restrict, atomic: what they stand for is what is in memory. */
            _ => self.describe(&to, deep + 1)?,
        };
        self.described.insert(at, text.clone());
        Ok(text)
    }

    /// What a pointer is to, by its name alone: what that looks like is said where it is itself.
    fn pointee(&self, pointer: &Entry<'bytes>) -> Result<String> {
        let mut entry = pointer.clone();
        loop {
            let Some(AttributeValue::UnitRef(at)) = entry.attr_value(gimli::DW_AT_type) else { return Ok("void".into()) };
            let to = self.unit.entry(at)?;
            let name = self.name(&to)?;
            return Ok(match (to.tag(), name) {
                (gimli::DW_TAG_structure_type, Some(name)) => format!("struct {name}"),
                (gimli::DW_TAG_union_type, Some(name)) => format!("union {name}"),
                (gimli::DW_TAG_enumeration_type, Some(name)) => format!("enum {name}"),
                (gimli::DW_TAG_base_type, Some(name)) => name,
                (gimli::DW_TAG_pointer_type, _) => "a pointer".into(),
                (gimli::DW_TAG_subroutine_type, _) => "a function".into(),
                (gimli::DW_TAG_array_type, _) => "an array".into(),
                (gimli::DW_TAG_structure_type | gimli::DW_TAG_union_type | gimli::DW_TAG_enumeration_type, None) => {
                    "what has no name".into()
                }
                _ => {
                    entry = to;
                    continue;
                }
            });
        }
    }

    fn members(&mut self, at: UnitOffset, deep: u32) -> Result<Vec<String>> {
        let entry = self.unit.entry(at)?;
        let mut lines = vec![format!("{} bytes", Self::number(&entry, gimli::DW_AT_byte_size).unwrap_or(0))];
        let mut children = Vec::new();
        let mut tree = self.unit.entries_tree(Some(at))?;
        let mut each = tree.root()?.children();
        while let Some(child) = each.next()? {
            children.push(child.entry().clone());
        }
        for child in children {
            let name = self.name(&child)?.unwrap_or_default();
            match child.tag() {
                gimli::DW_TAG_enumerator => {
                    let value = Self::number(&child, gimli::DW_AT_const_value).unwrap_or(0);
                    lines.push(format!("{name} is {value}"));
                }
                gimli::DW_TAG_member => {
                    let bits = Self::number(&child, gimli::DW_AT_data_bit_offset);
                    let place = match bits {
                        Some(bit) => format!("bit {bit}, {} wide", Self::number(&child, gimli::DW_AT_bit_size).unwrap_or(0)),
                        None => format!("byte {}", Self::number(&child, gimli::DW_AT_data_member_location).unwrap_or(0)),
                    };
                    let what = self.describe(&child, deep)?;
                    lines.push(format!("{name} is {what} at {place}"));
                }
                _ => {}
            }
        }
        Ok(lines)
    }
}

/// The types an object was compiled with.
fn types(object: &[u8]) -> Result<Types> {
    let file = ElfFile64::parse(object)?;
    let sections = gimli::DwarfSections::load(|id| debug_section(&file, id.name()).map(Cow::<[u8]>::Owned))?;
    let dwarf = sections.borrow(|section| EndianSlice::new(section, LittleEndian));
    let mut types = Types::new();
    let mut units = dwarf.units();
    while let Some(header) = units.next()? {
        let unit = dwarf.unit(header)?;
        let mut found = Vec::new();
        let mut entries = unit.entries();
        while let Some(entry) = entries.next_dfs()? {
            /* A type without a name of its own goes by the one that a typedef gives it. */
            let (named, of) = if entry.tag() == gimli::DW_TAG_typedef {
                let Some(AttributeValue::UnitRef(at)) = entry.attr_value(gimli::DW_AT_type) else { continue };
                let to = unit.entry(at)?;
                if to.attr_value(gimli::DW_AT_name).is_some() {
                    continue;
                }
                (entry.offset(), to)
            } else {
                (entry.offset(), entry.clone())
            };
            let word = match of.tag() {
                gimli::DW_TAG_structure_type => "struct",
                gimli::DW_TAG_union_type => "union",
                gimli::DW_TAG_enumeration_type => "enum",
                _ => continue,
            };
            if of.attr_value(gimli::DW_AT_declaration).is_none() {
                found.push((word, named, of.offset()));
            }
        }
        let mut reading = Reading { dwarf: &dwarf, unit: &unit, described: HashMap::new() };
        let mut numbers = BTreeSet::new();
        for (word, named, at) in found {
            let name = reading.name(&unit.entry(named)?)?;
            if name.is_none() && word != "enum" {
                /* It is a member of something, which says what it looks like, or no more than a variable's. */
                continue;
            }
            let lines = reading.members(at, 0).with_context(|| format!("{word} {}", name.as_deref().unwrap_or_default()))?;
            match name {
                Some(name) => drop(types.entry(format!("{word} {name}")).or_default().insert(lines)),
                None => numbers.extend(lines.into_iter().skip(1)),
            }
        }
        types.entry(NAMELESS.into()).or_default().insert(numbers.into_iter().collect());
    }
    Ok(types)
}

/// Whether two objects say word for word the same of their types.
fn says_the_same(before: &[u8], after: &[u8]) -> Result<bool> {
    let (before, after) = (ElfFile64::parse(before)?, ElfFile64::parse(after)?);
    for name in [".debug_info", ".debug_abbrev", ".debug_str"] {
        if debug_section(&before, name)? != debug_section(&after, name)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The first way in which two objects do not agree on a type both have.
///
/// # Errors
///
/// When what they say of their types cannot be read.
pub fn disagreement(before: &[u8], after: &[u8]) -> Result<Option<String>> {
    if says_the_same(before, after)? {
        return Ok(None);
    }
    Ok(difference(&types(before)?, &types(after)?))
}

fn difference(before: &Types, after: &Types) -> Option<String> {
    before.iter().find_map(|(name, old)| {
        let new = after.get(name)?;
        if name.starts_with("enum ") {
            return renumbered(name, old, new);
        }
        let was = old.difference(new).next()?;
        let is = new.difference(old).next()?;
        let (had, has) = (was.iter().collect::<BTreeSet<_>>(), is.iter().collect::<BTreeSet<_>>());
        Some(match was.iter().find(|line| !has.contains(line)) {
            Some(line) => format!("in {name}, \"{line}\" is so no longer"),
            None => format!("in {name}, \"{}\" is new", is.iter().find(|line| !had.contains(line))?),
        })
    })
}

/// The first word of an enumeration that stands for another number than it did. A word that is new or gone is one that
/// nothing in memory was ever told by, and the compiler does not mention what a file has no use for.
fn renumbered(name: &str, old: &BTreeSet<Vec<String>>, new: &BTreeSet<Vec<String>>) -> Option<String> {
    let numbers = |lines: &BTreeSet<Vec<String>>| {
        let mut numbers = BTreeMap::<String, BTreeSet<String>>::new();
        for line in lines.iter().flatten() {
            /* Its size has no word, and is under the empty one. */
            let (word, number) = line.rsplit_once(" is ").unwrap_or(("", line));
            numbers.entry(word.to_owned()).or_default().insert(number.to_owned());
        }
        numbers
    };
    let (old, new) = (numbers(old), numbers(new));
    old.into_iter().find_map(|(word, was)| {
        let is = new.get(&word)?;
        let (gone, came) = (was.difference(is).next()?, is.difference(&was).next()?);
        let word = if word.is_empty() { "its size" } else { &word };
        Some(format!("in {name}, {word} was {gone} and now is {came}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn types(lines: &[(&str, &[&str])]) -> Types {
        let mut types = Types::new();
        for (name, lines) in lines {
            types.entry((*name).into()).or_default().insert(lines.iter().map(|&line| line.into()).collect());
        }
        types
    }

    #[test]
    fn a_member_that_moved_is_a_difference() {
        let before = types(&[("struct a", &["8 bytes", "x is int at byte 0"])]);
        let after = types(&[("struct a", &["8 bytes", "x is int at byte 4"])]);
        assert!(difference(&before, &after).unwrap().contains("struct a"));
        assert_eq!(difference(&before, &before), None);
    }

    #[test]
    fn a_member_in_what_was_only_room_is_a_difference() {
        let before = types(&[("struct a", &["16 bytes", "x is int at byte 0", "y is pointer to void at byte 8"])]);
        let after =
            types(&[("struct a", &["16 bytes", "x is int at byte 0", "z is int at byte 4", "y is pointer to void at byte 8"])]);
        assert!(difference(&before, &after).unwrap().contains("z is int at byte 4\" is new"));
    }

    #[test]
    fn of_two_types_with_one_name_each_counts() {
        let before = types(&[("struct a", &["4 bytes"]), ("struct a", &["8 bytes"])]);
        let after = types(&[("struct a", &["4 bytes"]), ("struct a", &["12 bytes"])]);
        assert!(difference(&before, &after).is_some());
        assert_eq!(difference(&before, &types(&[("struct a", &["4 bytes"])])), None, "that one is used no more");
    }

    #[test]
    fn an_enumeration_may_gain_numbers_but_not_change_them() {
        for name in ["enum e", NAMELESS] {
            let before = types(&[(name, &["4 bytes", "A is 0", "B is 1"])]);
            let more = types(&[(name, &["4 bytes", "A is 0", "B is 1", "C is 2"])]);
            let moved = types(&[(name, &["4 bytes", "A is 0", "C is 1", "B is 2"])]);
            assert_eq!(difference(&before, &more), None);
            assert_eq!(difference(&more, &before), None, "what is gone may only be used no more");
            assert!(difference(&before, &moved).unwrap().contains("B was 1 and now is 2"));
        }
    }
}
