//! A first cut to exercise the forge: forge TREE IMAGE NAME OUT PATCH...
use anyhow::{Context, Result};
use hotfix_fix::{Commit, Key};
use hotfix_forge::{Forge, Patch};

fn main() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let [tree, image, name, out, patches @ ..] = &args[..] else { anyhow::bail!("forge TREE IMAGE NAME OUT PATCH...") };
    let begun = std::time::Instant::now();
    let forge = Forge::open(tree.as_ref(), image)?;
    eprintln!("opened {} {} in {:?}", forge.kernel.id.release, forge.kernel.id.build_id, begun.elapsed());
    let patches = patches
        .iter()
        .map(|path| {
            let text = std::fs::read_to_string(path).with_context(|| path.clone())?;
            Ok(Patch { commit: Commit { id: path.clone(), title: String::new(), needed: false }, text })
        })
        .collect::<Result<Vec<_>>>()?;
    let begun = std::time::Instant::now();
    let fix = forge.forge(name, &patches, None)?;
    eprintln!("forged {} in {:?}: {} bytes, {} imports", fix.manifest.id, begun.elapsed(), fix.code.len(), fix.manifest.code.imports.len());
    for function in &fix.manifest.functions {
        println!("{} ({}) {:#x} {} -> {} bytes", function.name, function.file, function.address, function.size, function.new_size);
    }
    std::fs::write(out, fix.seal(&Key::from_bytes([7; 32]))?)?;
    Ok(())
}
