//! What types look like in memory, from what the compiler tells debuggers.
//!
//! A fixed function meets values that unfixed ones made. If the change moved a member, grew a structure or renumbered
//! an enumeration, the two would not agree on what is where, and nothing in the code itself would show it.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};

use anyhow::{Context, Result};
use gimli::{AttributeValue, DebuggingInformationEntry, EndianSlice, LittleEndian, Unit, UnitOffset};
use object::read::elf::ElfFile64;
use object::{Object as _, ObjectSection as _, ObjectSymbol as _, RelocationTarget};

type Slice<'bytes> = EndianSlice<'bytes, LittleEndian>;
type Entry<'bytes> = DebuggingInformationEntry<Slice<'bytes>>;

/// Every named type of an object: its name, then a line for each thing about it that matters to code that uses it.
pub type Types = BTreeMap<String, Vec<String>>;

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
            (gimli::DW_TAG_pointer_type, _) if deep > 8 => "pointer".into(),
            (gimli::DW_TAG_pointer_type, _) => "pointer".into(),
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
pub fn types(object: &[u8]) -> Result<Types> {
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
            let word = match entry.tag() {
                gimli::DW_TAG_structure_type => "struct",
                gimli::DW_TAG_union_type => "union",
                gimli::DW_TAG_enumeration_type => "enum",
                _ => continue,
            };
            if entry.attr_value(gimli::DW_AT_declaration).is_none() {
                found.push((word, entry.offset()));
            }
        }
        let mut reading = Reading { dwarf: &dwarf, unit: &unit, described: HashMap::new() };
        for (word, at) in found {
            let entry = unit.entry(at)?;
            let Some(name) = reading.name(&entry)? else { continue };
            let lines = reading.members(at, 0).with_context(|| format!("{word} {name}"))?;
            types.entry(format!("{word} {name}")).or_insert(lines);
        }
    }
    Ok(types)
}

/// The first way in which two objects do not agree on a type both have.
pub fn difference(before: &Types, after: &Types) -> Option<String> {
    before.iter().find_map(|(name, old)| {
        let new = after.get(name)?;
        if old == new {
            return None;
        }
        /* A new number in an enumeration is one that nothing in memory has yet. */
        let gone = old.iter().find(|line| !new.contains(line));
        if name.starts_with("enum ") && gone.is_none() {
            return None;
        }
        let line = gone.or_else(|| new.iter().find(|line| !old.contains(line)))?;
        Some(match gone {
            Some(_) => format!("in {name}, \"{line}\" is so no longer"),
            None => format!("in {name}, \"{line}\" is new"),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn types(lines: &[(&str, &[&str])]) -> Types {
        lines.iter().map(|(name, lines)| ((*name).into(), lines.iter().map(|&line| line.into()).collect())).collect()
    }

    #[test]
    fn a_member_that_moved_is_a_difference() {
        let before = types(&[("struct a", &["8 bytes", "x is int at byte 0"])]);
        let after = types(&[("struct a", &["8 bytes", "x is int at byte 4"])]);
        assert!(difference(&before, &after).unwrap().contains("struct a"));
        assert_eq!(difference(&before, &before), None);
    }

    #[test]
    fn an_enumeration_may_gain_numbers_but_not_change_them() {
        let before = types(&[("enum e", &["4 bytes", "A is 0", "B is 1"])]);
        let more = types(&[("enum e", &["4 bytes", "A is 0", "B is 1", "C is 2"])]);
        let moved = types(&[("enum e", &["4 bytes", "A is 0", "C is 1", "B is 2"])]);
        assert_eq!(difference(&before, &more), None);
        assert!(difference(&before, &moved).is_some());
    }
}
