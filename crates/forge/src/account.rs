//! Accounts for all that is not the same in two objects. What the forge replaces or brings is one thing; what it would
//! leave out is another, and nobody would hear of it. So whatever changed has to be something the fix takes along, or
//! something that cannot matter to a kernel that is running, and anything else ends it here.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Context, Result};
use iced_x86::OpKind;
use object::{Object as _, ObjectSection as _, ObjectSymbol as _};

use crate::change::{Fate, Replaced, Side, entry_length, is_left_out, throwaway};
use crate::flow::{Around, leaves};
use crate::objects::{Kind, Object, Section, Target, branch, unnumbered, width};
use crate::refusal::refuse;

/// What becomes of a section once the kernel runs, which a thing that stays the same cannot change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    /// Given back once the kernel has started: what was there is no more.
    Freed,
    /// Written as the kernel starts, and then never again.
    Sealed,
    PerProcessor,
    Written,
    Constant,
    Code,
}

fn class(section: &Section) -> Class {
    let name = section.name.as_str();
    if is_freed(name) {
        Class::Freed
    } else if section.is_code() {
        Class::Code
    } else if name.starts_with(".data..ro_after_init") {
        Class::Sealed
    } else if name.starts_with(".data..percpu") {
        Class::PerProcessor
    } else if section.is_written() {
        Class::Written
    } else {
        Class::Constant
    }
}

pub fn is_freed(section: &str) -> bool {
    [".init.", ".exit.", ".head.", ".meminit.", ".con_initcall", ".initcall"].iter().any(|name| section.starts_with(name))
}

/// Whether the kernel goes through a section by itself, so that something may matter there that nothing names.
fn is_walked(section: &Section) -> bool {
    ![".data", ".rodata", ".bss", "__tracepoint_str"].iter().any(|name| section.name.starts_with(name))
}

/// Whether anybody may have the address of this function or data once the functions that name it are done.
fn is_handed_on(side: &Side<'_>, thing: usize) -> Result<bool> {
    let object = side.object;
    for function in object.functions() {
        let refers = object.refers(function)?;
        let Some(relocs) = refers.get(&thing) else { continue };
        let code = object.code(function);
        let mut around = Around { ways: side.ways(function)?, ..Around::default() };
        for reloc in object.relocs(function) {
            let instruction = code.holding(reloc.at).context("a relocation is in no instruction")?;
            if branch(instruction).is_some() {
                around.out.insert(instruction.ip());
            }
        }
        for reloc in relocs {
            let instruction = code.holding(reloc.at).context("a relocation is in no instruction")?;
            if branch(instruction).is_none() && !accesses(instruction, reloc.at) {
                around.named.insert(instruction.ip());
            }
        }
        if !around.named.is_empty() && leaves(&code, &around) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether what is at `at` in an instruction is where it reads or writes, and not a number that it has in it.
fn accesses(instruction: &iced_x86::Instruction, at: u64) -> bool {
    (0..instruction.op_count()).any(|at| instruction.op_kind(at) == OpKind::Memory)
        && instruction.mnemonic() != iced_x86::Mnemonic::Lea
        /* A number beside a place in memory is what is written there. */
        && !is_immediate(instruction, at)
}

/// Whether data is words that end with a zero, as a string is, which nobody can do more with than read them.
fn is_text(object: &Object, thing: usize) -> bool {
    let is_readable = |byte: &u8| byte.is_ascii_graphic() || byte.is_ascii_whitespace();
    let text = object.bytes(thing).split_last().filter(|(end, text)| **end == 0 && !text.is_empty());
    object.relocs(thing).is_empty() && text.is_some_and(|(_, text)| text.iter().all(is_readable))
}

/// Whether data has the address of anything that can be told apart from another of its kind, as strings cannot.
fn has_pointers(object: &Object, thing: usize) -> Result<bool> {
    for reloc in object.relocs(thing) {
        if !matches!(object.target(reloc, None, &|_| String::new())?, Target::Holds(_)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether what is at `at` is the last part of an instruction: a number, and no place.
fn is_immediate(instruction: &iced_x86::Instruction, at: u64) -> bool {
    let has = (0..instruction.op_count()).any(|at| {
        matches!(
            instruction.op_kind(at),
            OpKind::Immediate32 | OpKind::Immediate64 | OpKind::Immediate32to64 | OpKind::Immediate8to32 | OpKind::Immediate8to64
        )
    });
    has && at + 4 == instruction.next_ip()
}

/// What is in the allocated sections of an object that no function and no data has, by section: the bytes with a hole
/// where the linker writes, and what it writes there.
type Unnamed = BTreeMap<String, Vec<(Vec<u8>, Vec<(u64, Target)>)>>;

fn unnamed(object: &Object) -> Result<Unnamed> {
    let mut found = Unnamed::new();
    for (index, section) in object.sections.iter().enumerate() {
        let compared_by_who_uses_it = section.is_merged()
            || section.zeroes
            || entry_length(&section.name).is_some()
            || section.name.starts_with(".altinstr");
        if is_left_out(section) && !is_freed(&section.name) || compared_by_who_uses_it {
            continue;
        }
        let mut from = 0;
        let mut spans = Vec::new();
        for (start, end) in object.spans(index) {
            if start > from {
                spans.push((from, start));
            }
            from = from.max(end);
        }
        if from < section.size {
            spans.push((from, section.size));
        }
        for (from, to) in spans {
            let mut bytes = section.data[usize::try_from(from)?..usize::try_from(to)?].to_vec();
            let mut holes = Vec::new();
            for reloc in section.relocs_in(from, to) {
                let at = usize::try_from(reloc.at - from)?;
                bytes[at..at + usize::try_from(width(reloc.kind).context("a relocation of an unknown kind")?)?].fill(0);
                let named = |symbol: usize| unnumbered(&object.symbols[symbol].name).to_owned();
                holes.push((reloc.at - from, object.target(reloc, None, &named)?));
            }
            /* What only fills up to the next thing says nothing. */
            let fills = if section.is_code() { &[0x90, 0xcc, 0][..] } else { &[0][..] };
            if !holes.is_empty() || bytes.iter().any(|byte| !fills.contains(byte)) {
                found.entry(section.name.clone()).or_default().push((bytes, holes));
            }
        }
    }
    found.values_mut().for_each(|entries| entries.sort());
    Ok(found)
}

/// A section of an object of any kind, as it goes into the kernel: its name, what it holds, how long it is, and what the
/// linker writes where.
type Raw = (String, Vec<u8>, u64, Vec<(u64, String, String)>);

/// Whether two objects are the same in all that goes into the kernel. It is for those that are not taken apart, some of
/// which are made for another mode of the processor.
pub fn is_same(before: &[u8], after: &[u8]) -> Result<bool> {
    Ok(before == after || raw(before)? == raw(after)?)
}

fn raw(bytes: &[u8]) -> Result<Vec<Raw>> {
    let file = object::File::parse(bytes).context("the compiler made no object")?;
    let is_kept = |section: &object::Section<'_, '_>| matches!(section.flags(), object::SectionFlags::Elf { sh_flags, .. } if sh_flags.intersects(object::elf::SHF_ALLOC));
    let mut sections = Vec::new();
    for section in file.sections().filter(is_kept) {
        let mut holes = Vec::new();
        for (at, reloc) in section.relocations() {
            let to = match reloc.target() {
                object::RelocationTarget::Symbol(symbol) => {
                    let symbol = file.symbol_by_index(symbol)?;
                    let place = symbol.section_index().map(|at| file.section_by_index(at)).transpose()?;
                    format!(
                        "{} {:?} {}",
                        symbol.name()?,
                        place.map(|place| place.name().map(str::to_owned)).transpose()?,
                        symbol.address()
                    )
                }
                other => format!("{other:?}"),
            };
            holes.push((at, to, format!("{:?} {}", reloc.flags(), reloc.addend())));
        }
        sections.push((section.name()?.to_owned(), section.data()?.to_vec(), section.size(), holes));
    }
    Ok(sections)
}

/// Goes through all that the two sides do not have in common.
pub fn account(old: &Side<'_>, new: &Side<'_>, fates: &BTreeMap<usize, Fate>, replaced: &[Replaced]) -> Result<()> {
    let (before, after) = (old.object, new.object);
    let (had, has) = (unnamed(before)?, unnamed(after)?);
    if let Some(name) = had.keys().chain(has.keys()).find(|name| had.get(*name) != has.get(*name)) {
        if is_freed(name) {
            refuse!(OnlyAtBoot, "what changes in {name}");
        }
        refuse!(Unknown, "{name} changes in a place that has no name");
    }
    functions(old, new, replaced)?;
    data(old, new, fates)
}

fn functions(old: &Side<'_>, new: &Side<'_>, replaced: &[Replaced]) -> Result<()> {
    let (before, after) = (old.object, new.object);
    for (name, &now) in &new.names {
        let is = after.section_of(now).map_or(Class::Code, |(_, section)| class(section));
        match old.names.get(name) {
            None if is == Class::Freed => refuse!(OnlyAtBoot, "{name}, which is new,"),
            Some(&was)
                if before.section_of(was).map(|(_, section)| class(section)) == Some(Class::Freed) && is != Class::Freed =>
            {
                refuse!(OnlyAtBoot, "{name} was there only as the kernel started, and now is to stay: it")
            }
            _ => {}
        }
    }
    /* What had several names may be one function to the compiler no longer. A jump there would lead all of them to one. */
    for pair in replaced {
        for (name, _) in old.names.iter().filter(|(_, was)| **was == pair.before) {
            if new.names.get(name).is_some_and(|&now| now != pair.after) {
                let other = &after.symbols[pair.after].name;
                refuse!(Unknown, "{name} and {other} were the same code, and are not any more");
            }
        }
        for (name, _) in new.names.iter().filter(|(_, now)| **now == pair.after) {
            if old.names.get(name).is_some_and(|&was| was != pair.before) {
                let other = &after.symbols[pair.after].name;
                refuse!(Unknown, "{name} and {other} were two functions, and now are one");
            }
        }
    }
    for (name, &was) in old.names.iter().filter(|(name, _)| !new.names.contains_key(*name)) {
        let freed = before.section_of(was).is_some_and(|(_, section)| class(section) == Class::Freed);
        if !freed && !name.ends_with(".cold") && is_handed_on(old, was)? {
            refuse!(Unknown, "{name} is gone, and whoever has its address would go on calling it");
        }
    }
    Ok(())
}

fn data(old: &Side<'_>, new: &Side<'_>, fates: &BTreeMap<usize, Fate>) -> Result<()> {
    let (before, after) = (old.object, new.object);
    let name = |object: &Object, thing: usize| unnumbered(&object.symbols[thing].name).to_owned();
    let kept =
        fates.values().filter_map(|fate| if let Fate::Kept(was) = fate { Some(*was) } else { None }).collect::<BTreeSet<_>>();
    /* What the kernel has that the changed source has no use for, or has as something else. */
    let mut gone = Vec::new();
    for thing in before.data() {
        let Some((_, section)) = before.section_of(thing) else { continue };
        let name = name(before, thing);
        if !kept.contains(&thing) && !is_left_out(section) && !throwaway(&name, &section.name) && class(section) != Class::Freed {
            gone.push((thing, name, class(section)));
        }
    }
    for (&thing, fate) in fates {
        let (_, section) = after.section_of(thing).context("data is nowhere")?;
        let name = name(after, thing);
        let is = class(section);
        if let Fate::Kept(was) = fate {
            let had = before.section_of(*was).map(|(_, section)| class(section)).context("data is nowhere")?;
            match (had, is) {
                _ if had == is => {}
                (Class::Freed, _) => refuse!(OnlyAtBoot, "{name} was there only as the kernel started, and now is to stay: it"),
                (_, Class::Freed) => {}
                (Class::Sealed | Class::Constant, _) => {
                    refuse!(Data, "{name} is to be written to from now on, where the kernel no longer lets anybody write")
                }
                (Class::PerProcessor, _) | (_, Class::PerProcessor) => {
                    refuse!(Data, "{name} is one for all processors on one side of the change, and one for each on the other")
                }
                /* What nobody is to write to any more can stay where it can be written to. */
                _ => {}
            }
            continue;
        }
        if throwaway(&name, &section.name) {
            continue;
        }
        if is == Class::Freed {
            refuse!(OnlyAtBoot, "{name} in {}", section.name);
        }
        if is_walked(section) {
            refuse!(Data, "{name} goes into {}, which the kernel only reads as it starts", section.name);
        }
        if gone.iter().any(|(_, was, _)| *was == name) {
            if after.symbols[thing].global {
                refuse!(Data, "{name} is no longer what it was, and other files use it");
            }
            if !is_text(after, thing) && (has_pointers(after, thing)? || is_handed_on(new, thing)?) {
                refuse!(Data, "{name} is no longer what it was, and whoever has its address goes on with the old one");
            }
            continue;
        }
        /* One that is gone and one that is new may be the same under another name. The kernel would have two. */
        for (other, called, had) in &gone {
            let is_constant = (is == Class::Constant, *had == Class::Constant);
            if is_constant == (false, false)
                || is_constant == (true, true) && has_pointers(before, *other)? && has_pointers(after, thing)?
            {
                refuse!(Data, "{called} is gone and {name} is new, and what the kernel has in the one would not be in the other");
            }
        }
    }
    Ok(())
}

/// Refuses an address that may be the end of one thing as well as the start of the next: in the fix the two are no longer
/// side by side. Only a loop over the first would have its end, and only by its address: what is read or written there
/// is the second.
pub fn check_ends(object: &Object, function: usize) -> Result<()> {
    let code = object.code(function);
    for reloc in object.relocs(function) {
        if object.symbols[reloc.symbol].kind != Kind::Section {
            continue;
        }
        let (Ok(section), offset) = object.aim(reloc, Some(&code))? else { continue };
        let Ok(offset) = u64::try_from(offset) else { continue };
        let instruction = code.holding(reloc.at).context("a relocation is in no instruction")?;
        /* Nobody has a loop end at the address of what each processor has its own of. */
        let is_of_each = class(&object.sections[section]) == Class::PerProcessor;
        if is_of_each || accesses(instruction, reloc.at) || branch(instruction).is_some() {
            continue;
        }
        let Some(thing) = object.thing_at(section, offset).filter(|&thing| object.symbols[thing].offset == offset) else {
            continue;
        };
        if let Some(before) = object.ending_at(section, offset).filter(|&before| object.symbols[before].size > 8) {
            let (name, first, second) =
                (&object.symbols[function].name, &object.symbols[before].name, &object.symbols[thing].name);
            refuse!(Unknown, "{name} uses an address that may be the end of {first} or the start of {second}");
        }
    }
    Ok(())
}

/// The part of a function that the compiler moved away, under whichever of the function's names it did.
pub fn colds(names: &HashMap<String, usize>) -> HashMap<usize, usize> {
    let parts = names.iter().filter_map(|(name, &part)| Some((*names.get(name.strip_suffix(".cold")?)?, part)));
    parts.collect()
}

/// Each of these is a change that an earlier forge took for less than it is. They are compiled as the kernel is.
#[cfg(test)]
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod tests {
    use std::fs;
    use std::process::Command;

    use super::*;
    use crate::Refusal;
    use crate::change::{Change, compare};
    use crate::layout::disagreement;
    use crate::tree::Unit;

    const WORDS: &str = "typedef unsigned long ulong;\n\
        #define __init __attribute__((__section__(\".init.text\"), __cold__))\n\
        #define __initdata __attribute__((__section__(\".init.data\")))\n\
        #define __ro_after_init __attribute__((__section__(\".data..ro_after_init\")))\n\
        #define __read_mostly __attribute__((__section__(\".data..read_mostly\")))\n\
        #define __used __attribute__((__used__))\n\
        #define noinline __attribute__((__noinline__))\n\
        #define initcall(fn) asm(\".section .initcall6.init, \\\"a\\\"\\n__initcall_\" #fn \": .long \" #fn \" - .\\n.previous\")\n\
        struct ops { int (*read)(int); int (*write)(int); };\n\
        extern void use(const void *), put(int); extern int take(void);\n";

    fn object(source: &str) -> Vec<u8> {
        let place = tempfile::tempdir().unwrap();
        let (from, to) = (place.path().join("a.c"), place.path().join("a.o"));
        fs::write(&from, format!("{WORDS}{source}\n")).unwrap();
        let output = Command::new("cc")
            .args(["-O2", "-g", "-std=gnu11", "-fno-pic", "-mcmodel=kernel", "-mno-sse", "-ffreestanding", "-fno-common"])
            .args(["-fno-asynchronous-unwind-tables", "-fcf-protection=none", "-fno-strict-aliasing", "-fshort-wchar"])
            .args(["-fno-stack-protector", "-ffunction-sections", "-fdata-sections", "-c", "-o"])
            .args([&to, &from])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        fs::read(to).unwrap()
    }

    fn change(before: &str, after: &str) -> Result<Option<Change>> {
        let unit = Unit { object: "a.o".into(), source: "a.c".into() };
        let (before, after) = (object(before), object(after));
        if let Some(what) = disagreement(&before, &after)? {
            refuse!(Layout, "{what}");
        }
        compare(&unit, Object::parse(&before)?, Object::parse(&after)?)
    }

    fn refused(before: &str, after: &str) -> Refusal {
        match change(before, after) {
            Ok(None) => panic!("taken for no change at all"),
            Ok(Some(change)) => match change.needs(&BTreeSet::new()) {
                Ok(_) => panic!("taken for a change to {:?}", change.replaced),
                Err(error) => error.downcast().unwrap(),
            },
            Err(error) => error.downcast().unwrap(),
        }
    }

    #[test]
    fn what_is_no_change_is_none_and_what_is_a_plain_one_is_made() {
        let source = "static int count; int f(int x) { return x + ++count; } int g(void) { return f(1); }";
        assert!(change(source, source).unwrap().is_none());
        let fixed = change(source, &source.replace("x + ++count", "x < 0 ? -1 : x + ++count")).unwrap().unwrap();
        assert!(!fixed.replaced.is_empty() && fixed.new.is_empty());
        assert!(fixed.data.values().all(|fate| matches!(fate, Fate::Kept(_))));
        let other = "static int count; static noinline int h(int x) { return x * 3; } \
                     int f(int x) { return h(x) + ++count; } int g(void) { return f(1); }";
        assert!(!change(source, other).unwrap().unwrap().new.is_empty());
    }

    #[test]
    fn a_constant_that_others_use_is_not_passed_over() {
        let global = |value: u8| format!("const unsigned char policy[4] = {{1, {value}, 3, 4}};");
        assert!(matches!(refused(&global(2), &global(9)), Refusal::Data(_)));
        let table = |mode: &str| {
            format!(
                "struct param {{ const char *name; short mode; }}; \
                     static const struct param __used __attribute__((__section__(\"__param\"))) p = {{\"x\", {mode}}};"
            )
        };
        assert!(matches!(refused(&table("0644"), &table("0444")), Refusal::Data(_)));
    }

    #[test]
    fn what_was_given_back_after_the_start_is_not_used() {
        let with = |init: &str| format!("{init} noinline void setup(int x) {{ put(x * 7); }} void resume(void) {{ put(1); }}");
        let after = with("").replace("put(1)", "setup(2)");
        assert!(matches!(refused(&with("__init"), &after), Refusal::OnlyAtBoot(_)));
        let with = |init: &str, add: &str| format!("static int {init} seed = 5; int f(void) {{ return ++seed{add}; }}");
        assert!(matches!(refused(&with("__initdata", ""), &with("", " + 1")), Refusal::OnlyAtBoot(_)));
        assert!(matches!(refused(&with("__ro_after_init", ""), &with("", " + 1")), Refusal::Data(_)), "nobody may write there");
    }

    #[test]
    fn what_would_run_at_the_start_is_not_passed_over() {
        let before = "static int queue; int f(void) { return queue; }";
        let after = "static int queue; static int __used make(void) { queue = take(); return 0; } initcall(make); \
                     int f(void) { return queue + 1; }";
        assert!(matches!(refused(before, after), Refusal::OnlyAtBoot(_)));
        let after = "static int queue; int __init make(void) { queue = take(); return 0; } int f(void) { return queue + 1; }";
        assert!(matches!(refused(before, after), Refusal::OnlyAtBoot(_)));
    }

    #[test]
    fn what_is_written_to_is_not_split_under_a_new_name() {
        let with = |name: &str| {
            format!("static ulong {name}[2]; void add(ulong x) {{ {name}[0] += x; }} ulong sum(void) {{ return {name}[0]; }}")
        };
        assert!(matches!(refused(&with("pending"), &with("pending_items")), Refusal::Data(_)));
    }

    #[test]
    fn a_function_that_is_gone_is_not_left_to_who_has_its_address() {
        let with =
            |name: &str, by: i32| format!("static int {name}(int x) {{ return x + {by}; }} void arm(void) {{ use({name}); }}");
        assert!(matches!(refused(&with("work", 1), &with("work_fn", 2)), Refusal::Unknown(_)));
    }

    #[test]
    fn two_names_of_one_code_that_part_are_found() {
        let one = "int foo(int x) { return x * 31 + take(); } extern int bar(int) __attribute__((alias(\"foo\")));";
        let two = "int foo(int x) { return x * 33 + take(); } int bar(int x) { return x * 31 + take(); }";
        assert!(matches!(refused(one, two), Refusal::Unknown(_)));
        assert!(matches!(refused(two, one), Refusal::Unknown(_)));
        let both = one.replace("31", "33");
        assert_eq!(change(one, &both).unwrap().unwrap().replaced.len(), 1, "changed together they are one still");
    }

    #[test]
    fn what_a_string_or_a_nameless_constant_holds_counts() {
        let wide = |text: &str| format!("int f(void) {{ use(u\"{text}\"); return 0; }}");
        assert!(change(&wide("SetupMode"), &wide("SecureBoot")).unwrap().is_some());
        let block = |value: u8| {
            format!(
                "asm(\".section .rodata\\n.LK: .long {value}, 2, 3\\n.previous\"); int f(void) {{ int x; asm(\"movl .LK(%%rip), %0\" : \"=r\"(x)); return x; }}"
            )
        };
        assert!(matches!(refused(&block(1), &block(7)), Refusal::Unknown(_)));
    }

    #[test]
    fn a_table_of_functions_does_not_get_a_second_address() {
        let with = |write: &str| {
            format!(
                "static int r(int x) {{ return x; }} static int w(int x) {{ return x + 1; }} \
                     static const struct ops ops = {{ r, {write} }}; int is(const void *x) {{ return x == &ops; }} void set(void) {{ use(&ops); }}"
            )
        };
        assert!(matches!(refused(&with("0"), &with("w")), Refusal::Data(_)));
    }

    #[test]
    fn a_constant_goes_along_only_with_all_who_use_it() {
        let read =
            |value: i32| format!("static const int limits[4] = {{1, 2, {value}, 4}}; int f(int x) {{ return limits[x & 3]; }}");
        assert_eq!(change(&read(3), &read(30)).unwrap().unwrap().replaced.len(), 1);
        let given = |value: i32| format!("static const int limits[4] = {{1, 2, {value}, 4}}; void f(void) {{ use(limits); }}");
        assert!(matches!(refused(&given(3), &given(30)), Refusal::Data(_)), "whoever was given it has the old one");
    }

    #[test]
    fn types_are_compared_whatever_they_are_called() {
        let nameless = |more: &str| format!("enum {{ RUNNING, {more} STOPPED }}; int f(int x) {{ return x == STOPPED; }}");
        assert!(matches!(refused(&nameless(""), &nameless("PAUSED,")), Refusal::Layout(_)));
        let typed =
            |more: &str| format!("typedef struct {{ int a; {more} ulong b; }} ctx_t; ulong f(ctx_t *x) {{ return x->b; }}");
        assert!(matches!(refused(&typed(""), &typed("int more;")), Refusal::Layout(_)), "in what was only room");
        let pointer = |to: &str| {
            format!(
                "struct a {{ int x; }}; struct b {{ int y; }}; struct c {{ struct {to} *p; }}; int f(struct c *c) {{ return *(int *)c->p; }}"
            )
        };
        assert!(matches!(refused(&pointer("a"), &pointer("b")), Refusal::Layout(_)));
    }

    #[test]
    fn the_end_of_one_table_is_not_taken_for_the_next() {
        /* The compiler lays statics out last first. */
        let with = |more: &str, start: &str, count: &str| {
            format!(
                "static int more __read_mostly = 1; static int table[4] __read_mostly = {{1, 2, 3, 4}}; {more} \
                 int f(void) {{ int n = {start}; for (int *at = table; at != table + 4; at++) n += *at; return n; }} \
                 int set(int i) {{ {count} return table[i & 3]++; }} int g(void) {{ return more++; }}"
            )
        };
        assert!(matches!(refused(&with("", "0", ""), &with("", "more", "")), Refusal::Unknown(_)));
        assert_eq!(change(&with("", "0", ""), &with("", "0", "more++;")).unwrap().unwrap().replaced.len(), 1, "it has no end");
    }

    #[test]
    fn a_table_that_is_only_gone_through_goes_along() {
        let with = |name: &str, body: &str| {
            format!(
                "struct quirk {{ const char *name; int most; }}; extern int is(const char *, const char *); \
                 static int key; static const struct quirk quirks[] = {{{{\"one\", 1}}, {{\"{name}\", 2}}, {{\"three\", 3}}}}; {body}"
            )
        };
        let through =
            "int f(const char *x) { for (int i = 0; i < 3; i++) if (is(quirks[i].name, x)) return quirks[i].most; return 0; }";
        assert_eq!(change(&with("two", through), &with("2", through)).unwrap().unwrap().replaced.len(), 1);
        let out = [
            "const void *f(int i) { return &quirks[i]; }",
            "void f(int i) { use(&quirks[i]); }",
            "const void *kept; void f(int i) { if (take()) kept = &quirks[i]; }",
            "void f(const void **to) { const struct quirk *at = quirks; while (!is(at->name, \"x\")) at++; *to = at; }",
            /* Only a jump that the kernel is still to write leads to where it is given away. */
            "int f(void) { const struct quirk *at = quirks; while (!is(at->name, \"x\")) at++; \
             asm goto(\"1: nopl 0(%%rax,%%rax,1)\\n .pushsection __jump_table, \\\"aw\\\"\\n .long 1b - ., %l[l] - .\\n .quad key - .\\n .popsection\" \
             :::: l); return at->most; l: use(at); return 0; }",
        ];
        for body in out {
            assert!(matches!(refused(&with("two", body), &with("2", body)), Refusal::Data(_)), "{body}");
        }
    }

    #[test]
    fn what_is_not_taken_apart_is_the_same_only_to_the_last_byte() {
        let made = |mode: &str, source: &str| {
            let place = tempfile::tempdir().unwrap();
            let (from, to) = (place.path().join("a.c"), place.path().join("a.o"));
            fs::write(&from, source).unwrap();
            let how = [mode, "-O2", "-g", "-ffreestanding", "-fno-pic", "-c", "-o"];
            let done = Command::new("cc").args(how).args([&to, &from]).status().unwrap();
            assert!(done.success());
            fs::read(to).unwrap()
        };
        for mode in ["-m16", "-m32", "-m64"] {
            let source = "extern int more(int); int f(int x) { return more(x) + 1; }";
            let one = made(mode, source);
            assert!(is_same(&one, &made(mode, &format!("\n\n{source}"))).unwrap(), "only the lines are others");
            assert!(!is_same(&one, &made(mode, &source.replace("+ 1", "+ 2"))).unwrap());
            assert!(!is_same(&one, &made(mode, &source.replace("more", "less"))).unwrap());
        }
    }

    #[test]
    fn words_may_change() {
        let with = |text: &str| format!("void f(void) {{ static const char message[] = \"{text}\"; use(message); }}");
        assert_eq!(change(&with("unknown device"), &with("this device is unknown")).unwrap().unwrap().replaced.len(), 1);
        let with = |more: &str| format!("static const char codes[] = {{1, 2, {more} 0}}; void f(void) {{ use(codes); }}");
        assert!(matches!(refused(&with(""), &with("3,")), Refusal::Data(_)), "these are numbers");
    }

    #[test]
    fn a_function_that_gets_another_name_is_still_compared() {
        let before = "int foo(int x) { return x * 31 + take(); }";
        let after = "int foo(int x) { return x * 33 + take(); } extern int also(int) __attribute__((alias(\"foo\")));";
        assert_eq!(change(before, after).unwrap().unwrap().replaced.len(), 1);
    }
}
