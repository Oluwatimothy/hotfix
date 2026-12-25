//! The two kernel modules a fix comes with, made by the kernel's own build: the engine, which is the same for every
//! fix of a kernel, and the fix's code with the table that tells the engine what replaces what.

use std::fmt::Write;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use hotfix_fix::{Import, Module, part_of, undefined};

use crate::emit::{Emitted, Pair};
use crate::kernel::Kernel;
use crate::refusal::refuse;
use crate::tree::Tree;

const ENGINE: &str = include_str!("../../../engine/engine.c");
const HEADER: &str = include_str!("../../../engine/hotfix.h");
const ENDBR64: [u8; 4] = [0xf3, 0x0f, 0x1e, 0xfa];
const JUMP: u64 = 5;

/// Something of the kernel's that a module asks for by name.
pub fn by_name(kernel: &Kernel, name: &str) -> Result<Import> {
    let there = kernel.global(name).with_context(|| format!("the kernel has no {name}"))?;
    Ok(Import { address: there.address, moves: !there.absolute })
}

/// Has the kernel's build make `name`.ko of what is in `at`. What the module uses it is given by address, so it asks for
/// nothing by name, and need not say either whose names it would ask for.
fn make(tree: &Tree, at: &Path, name: &str) -> Result<Vec<u8>> {
    let place = at.canonicalize()?;
    let script = format!(
        "make -s -C {} M={} KBUILD_MODPOST_WARN=1 CONFIG_MODULE_ALLOW_MISSING_NAMESPACE_IMPORTS=y modules && objcopy --strip-debug -R .comment {name}.ko || exit 1\n",
        tree.built.display(),
        place.display()
    )
    .replace(&format!("{name}.ko ||"), &format!("{}/{name}.ko ||", place.display()));
    let output = tree.build(&tree.built, at, &script)?;
    let said = String::from_utf8_lossy(&[&output.stdout[..], &output.stderr[..]].concat()).into_owned();
    ensure!(output.status.success(), "{name}.ko cannot be made: {said}");
    /* objtool reads the finished code as the kernel's unwinder will. What it cannot follow, the engine could not. */
    if let Some(line) = said.lines().find(|line| line.contains("objtool") && !line.contains("ENDBR")) {
        refuse!(Unknown, "the kernel's own checker objects: {line}");
    }
    fs::read(at.join(format!("{name}.ko"))).with_context(|| format!("{name}.ko was not made: {said}"))
}

/// The engine for this kernel, made once.
pub fn engine(tree: &Tree, kernel: &Kernel) -> Result<(Module, Vec<u8>)> {
    let from = part_of(&[HEADER.as_bytes(), ENGINE.as_bytes(), kernel.id.build_id.as_bytes()].concat()).sha256;
    let beside = tree.built.parent().context("the tree is at the root")?;
    let kept = beside.join("before").join(format!("engine-{}.ko", &from[..16]));
    let code = if kept.exists() {
        fs::read(&kept)?
    } else {
        let at = tempfile::tempdir_in(beside)?;
        fs::write(at.path().join("hotfix.h"), HEADER)?;
        fs::write(at.path().join("engine.c"), ENGINE)?;
        fs::write(at.path().join("Kbuild"), "obj-m := hotfix.o\nhotfix-y := engine.o\n")?;
        let code = make(tree, at.path(), "hotfix")?;
        fs::write(at.path().join("kept"), &code)?;
        fs::rename(at.path().join("kept"), &kept)?;
        code
    };
    let imports = undefined(&code)?.into_iter().map(|name| Ok((name.clone(), by_name(kernel, &name)?))).collect::<Result<_>>()?;
    Ok((Module { part: part_of(&code), imports }, code))
}

/// Where in the old function the jump goes, and the bytes that must be there: refuses a function that has no room.
fn room(kernel: &Kernel, pair: &Pair) -> Result<(u64, Vec<u8>, Vec<bool>)> {
    let (from, size) = (pair.old.address, pair.old.size);
    let at = if kernel.bytes(from, 4)? == ENDBR64 { 4 } else { 0 };
    let length = size.max(at + JUMP);
    let bytes = kernel.bytes(from, length)?.to_vec();
    if length > size {
        let padding = &bytes[usize::try_from(size)?..];
        let taken = kernel.symbols.iter().any(|symbol| symbol.address >= from + size && symbol.address < from + length);
        if taken || padding.iter().any(|byte| !matches!(byte, 0x90 | 0xcc)) {
            refuse!(NoRoom, "{} is only {size} bytes long, too short to hold a jump", pair.name);
        }
    }
    let mut own = vec![false; bytes.len()];
    let absolute = pair.old.absolute.iter().map(|&(start, wide)| (start, start + wide));
    for (start, end) in kernel.rewritten(from, from + length).chain(absolute) {
        for byte in start.max(from)..end.min(from + length) {
            own[usize::try_from(byte - from)?] = true;
        }
    }
    /* Were a static key to turn there later, the kernel would find a jump that it did not write, and stop. */
    if kernel.rewritten(from + at, from + at + JUMP).next().is_some() {
        refuse!(NoRoom, "the kernel itself rewrites {} where the jump would go", pair.name);
    }
    Ok((at, bytes, own))
}

fn list(bytes: impl IntoIterator<Item = u8>) -> String {
    bytes.into_iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte},");
        text
    })
}

fn table(kernel: &Kernel, id: &str, emitted: &[Emitted]) -> Result<String> {
    let mut externs = String::new();
    let mut bytes = String::new();
    let mut funcs = String::new();
    let mut constants = String::new();
    let pairs = emitted.iter().flat_map(|emitted| &emitted.pairs);
    for (number, pair) in pairs.enumerate() {
        let (at, code, own) = room(kernel, pair)?;
        writeln!(externs, "extern char old_{number}[] asm(\"{}\"), new_{number}[] asm(\"{}\");", pair.old_import, pair.new)?;
        writeln!(bytes, "static const u8 code_{number}[] = {{{}}};", list(code.iter().copied()))?;
        writeln!(bytes, "static const u8 own_{number}[] = {{{}}};", list(own.iter().map(|&own| u8::from(own))))?;
        write!(
            funcs,
            "\t{{ .name = \"{}\", .old = (unsigned long)old_{number}, .old_end = (unsigned long)old_{number} + {}, .new = new_{number}, \
             .at = {at}, .len = {}, .code = code_{number}, .own = own_{number}",
            pair.name,
            pair.old.size,
            code.len()
        )?;
        if let Some((cold, import)) = &pair.cold {
            writeln!(externs, "extern char cold_{number}[] asm(\"{import}\");")?;
            write!(funcs, ", .cold = (unsigned long)cold_{number}, .cold_end = (unsigned long)cold_{number} + {}", cold.size)?;
        }
        writeln!(funcs, " }},")?;
    }
    for (number, constant) in emitted.iter().flat_map(|emitted| &emitted.constants).enumerate() {
        writeln!(
            externs,
            "extern char place_{number}[] asm(\"{}\"), from_{number}[] asm(\"{}\");",
            constant.place, constant.from
        )?;
        writeln!(
            constants,
            "\t{{ .place = place_{number} + {}, .from = from_{number}, .bytes = {} }},",
            constant.at, constant.bytes
        )?;
    }
    Ok(format!(
        "// SPDX-License-Identifier: GPL-2.0-only\n/* Made by the forge. */\n#include \"hotfix.h\"\n\n{externs}\n{bytes}\n\
         static struct hotfix_func funcs[] = {{\n{funcs}}};\n\n\
         static const struct hotfix_constant constants[] = {{\n{constants}}};\n\n\
         static struct hotfix fix = {{\n\t.name = \"{id}\",\n\t.module = THIS_MODULE,\n\t.funcs = funcs,\n\t.count = ARRAY_SIZE(funcs),\n\
         \t.constants = constants,\n\t.nr_constants = ARRAY_SIZE(constants),\n}};\n\n\
         static int __init begin(void)\n{{\n\treturn hotfix_know_1(&fix);\n}}\nmodule_init(begin);\n\
         MODULE_LICENSE(\"GPL\");\nMODULE_DESCRIPTION(\"A fix, made by hotfix\");\n"
    ))
}

/// The module of a fix.
pub fn fix(tree: &Tree, kernel: &Kernel, id: &str, emitted: &[Emitted]) -> Result<Vec<u8>> {
    let table = table(kernel, id, emitted)?;
    let at = tempfile::tempdir_in(tree.built.parent().context("the tree is at the root")?)?;
    fs::write(at.path().join("hotfix.h"), HEADER)?;
    fs::write(at.path().join("table.c"), table)?;
    let mut objects = String::from("table.o");
    let mut rules = String::new();
    for (number, emitted) in emitted.iter().enumerate() {
        fs::write(at.path().join(format!("code_{number}.o_shipped")), &emitted.object)?;
        fs::write(at.path().join(format!(".code_{number}.o.cmd")), "")?;
        write!(objects, " code_{number}.o")?;
        /* The kernel has a rule for what is shipped, but make does not find it from a module's own directory. */
        writeln!(rules, "$(obj)/code_{number}.o: $(obj)/code_{number}.o_shipped\n\t$(call cmd,copy)")?;
    }
    fs::write(at.path().join("Kbuild"), format!("obj-m := {id}.o\n{id}-y := {objects}\n{rules}"))?;
    make(tree, at.path(), id)
}
