//! The kernel as it was linked: where everything is, and which of its own bytes it changes as it runs.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use hotfix_fix as fix;
use object::read::elf::ElfFile64;
use object::{LittleEndian, Object as _, ObjectSection as _, ObjectSymbol as _};

use crate::objects::Kind;

#[derive(Clone, Debug)]
pub struct Symbol {
    pub name: String,
    pub address: u64,
    pub size: u64,
    pub kind: Kind,
    pub global: bool,
    /// The source file whose static it is, as its last part: all the linker keeps of it.
    pub file: Option<u32>,
    pub absolute: bool,
}

struct Mapped {
    from: u64,
    data: Vec<u8>,
}

pub struct Kernel {
    pub id: fix::Kernel,
    pub symbols: Vec<Symbol>,
    files: Vec<String>,
    named: HashMap<String, Vec<usize>>,
    mapped: Vec<Mapped>,
    /// Where the kernel writes over its own code: as it starts, as a static key turns, as it gains a processor.
    rewritten: Vec<(u64, u64)>,
    /// Functions a probe may not be put in, so neither may a jump.
    untouchable: BTreeSet<u64>,
    /// What was given back once the kernel had started.
    freed: (u64, u64),
    /// What each processor has a copy of. The one that this is a copy of goes, but its address is what theirs are told by.
    of_each: (u64, u64),
}

/// Functions that tasks sleep in for as long as they live, so that some task is always inside.
const NEVER_LEFT: [&str; 13] = [
    "__schedule",
    "schedule",
    "schedule_idle",
    "do_idle",
    "cpu_startup_entry",
    "kthread",
    "kthread_worker_fn",
    "worker_thread",
    "rescuer_thread",
    "process_one_work",
    "smpboot_thread_fn",
    "rcu_gp_kthread",
    "kswapd",
];

impl Kernel {
    /// Reads `vmlinux`, as the kernel's build leaves it.
    pub fn read(vmlinux: &Path, release: &str) -> Result<Self> {
        let bytes = std::fs::read(vmlinux).with_context(|| format!("{} is not there", vmlinux.display()))?;
        let file = ElfFile64::<LittleEndian>::parse(&*bytes)?;
        let build_id = fix::hex(file.build_id()?.context("the kernel has no build id")?);
        let mapped = file
            .sections()
            .filter(|section| section.address() != 0 && !section.kind().is_bss())
            .map(|section| Ok(Mapped { from: section.address(), data: section.data()?.to_vec() }))
            .collect::<Result<_>>()?;

        let (mut symbols, mut files, mut current) = (Vec::new(), Vec::new(), None);
        let mut named = HashMap::<_, Vec<_>>::new();
        for symbol in file.symbols() {
            let name = symbol.name()?.to_owned();
            if symbol.kind() == object::SymbolKind::File {
                current = Some(u32::try_from(files.len())?);
                files.push(name);
                continue;
            }
            if name.is_empty() || symbol.is_undefined() {
                continue;
            }
            named.entry(name.clone()).or_default().push(symbols.len());
            symbols.push(Symbol {
                name,
                address: symbol.address(),
                size: symbol.size(),
                kind: match symbol.kind() {
                    object::SymbolKind::Text => Kind::Function,
                    object::SymbolKind::Data => Kind::Data,
                    _ => Kind::Other,
                },
                global: symbol.is_global(),
                file: if symbol.is_global() { None } else { current },
                absolute: symbol.section() == object::SymbolSection::Absolute,
            });
        }
        let mut kernel = Self {
            id: fix::Kernel { release: release.to_owned(), build_id },
            symbols,
            files,
            named,
            mapped,
            rewritten: Vec::new(),
            untouchable: BTreeSet::new(),
            freed: (0, 0),
            of_each: (0, 0),
        };
        let edge = |name: &str| kernel.global(name).map(|symbol| symbol.address);
        let freed = edge("__init_begin").zip(edge("__init_end")).context("the kernel does not say what it gives back")?;
        let of_each = edge("__per_cpu_start").zip(edge("__per_cpu_end")).context("the kernel does not say what is per CPU")?;
        (kernel.freed, kernel.of_each) = (freed, of_each);
        let sites =
            |name: &str| file.section_by_name(name).map(|section| (section.address(), section.address() + section.size()));
        kernel.find_rewritten(&sites)?;
        kernel.find_untouchable()?;
        Ok(kernel)
    }

    pub fn bytes(&self, address: u64, length: u64) -> Result<&[u8]> {
        let mapped = self
            .mapped
            .iter()
            .find(|mapped| address >= mapped.from && address - mapped.from < mapped.data.len() as u64)
            .with_context(|| format!("nothing of the kernel is at {address:#x}"))?;
        let from = usize::try_from(address - mapped.from)?;
        mapped.data.get(from..from + usize::try_from(length)?).context("that is past the end of a section")
    }

    fn word(&self, address: u64) -> Result<i64> {
        Ok(i64::from(i32::from_le_bytes(self.bytes(address, 4)?.try_into()?)))
    }

    /// The one global of this name.
    pub fn global(&self, name: &str) -> Option<&Symbol> {
        self.all(name).find(|symbol| symbol.global)
    }

    pub fn all<'kernel>(&'kernel self, name: &str) -> impl Iterator<Item = &'kernel Symbol> + use<'kernel> {
        self.named.get(name).into_iter().flatten().map(|&at| &self.symbols[at])
    }

    /// The statics of this name in source files of that name.
    pub fn statics(&self, name: &str, file: &str) -> Vec<&Symbol> {
        self.all(name).filter(|symbol| symbol.file.is_some_and(|at| self.files[at as usize] == file)).collect()
    }

    /// The bytes in a span that the kernel may have changed by now.
    pub fn rewritten(&self, from: u64, to: u64) -> impl Iterator<Item = (u64, u64)> + '_ {
        let first = self.rewritten.partition_point(|&(_, end)| end <= from);
        self.rewritten[first..].iter().copied().take_while(move |&(start, _)| start < to)
    }

    pub fn is_untouchable(&self, address: u64) -> bool {
        self.untouchable.contains(&address)
    }

    /// Whether what was at this address is there no more now that the kernel runs.
    pub fn is_freed(&self, address: u64) -> bool {
        (self.freed.0..self.freed.1).contains(&address) && !(self.of_each.0..self.of_each.1).contains(&address)
    }

    fn between(&self, section: &str) -> Option<(u64, u64)> {
        let edge = |edge: &str| self.global(&format!("{edge}{section}")).map(|symbol| symbol.address);
        edge("__start_").zip(edge("__stop_"))
    }

    fn instruction(&self, at: u64) -> Result<u64> {
        let bytes = (1..=15).rev().find_map(|length| self.bytes(at, length).ok()).context("no code is there")?;
        let mut decoder = iced_x86::Decoder::with_ip(64, bytes, at, iced_x86::DecoderOptions::NONE);
        Ok(decoder.decode().len() as u64)
    }

    /// The kernel keeps lists of the places in its code that it rewrites. Every entry starts with how far away one is.
    fn find_rewritten(&mut self, section: &dyn Fn(&str) -> Option<(u64, u64)>) -> Result<()> {
        let mut found = Vec::new();
        let mut each = |name: &str, span: Option<(u64, u64)>, entry: usize, length: &dyn Fn(u64, u64) -> Result<u64>| {
            /* A list that is not where it was looked for is places not known about, so it ends everything here. */
            let (from, to) = span.with_context(|| format!("the kernel has no list {name}"))?;
            ensure!((to - from).is_multiple_of(entry as u64), "{name} is no list of entries of {entry} bytes");
            for at in (from..to).step_by(entry) {
                let site = at.wrapping_add_signed(self.word(at)?);
                found.push((site, site + length(at, site)?));
            }
            anyhow::Ok(())
        };
        /* struct alt_instr: how long the replaced instructions are is its 13th byte. */
        each("altinstructions", section(".altinstructions"), 14, &|at, _| Ok(u64::from(self.bytes(at + 12, 1)?[0])))?;
        each("jump_table", self.between("__jump_table"), 16, &|_, site| self.instruction(site))?;
        each("static_call_sites", self.between("static_call_sites"), 8, &|_, _| Ok(5))?;
        each("smp_locks", section(".smp_locks").map(|span| self.locks(span)).transpose()?, 4, &|_, _| Ok(1))?;
        each("retpoline_sites", section(".retpoline_sites"), 4, &|_, site| Ok(self.instruction(site)?.max(5)))?;
        each("return_sites", section(".return_sites"), 4, &|_, _| Ok(5))?;
        each("call_sites", section(".call_sites"), 4, &|_, _| Ok(5))?;
        each("ibt_endbr_seal", section(".ibt_endbr_seal"), 4, &|_, _| Ok(4))?;
        let constants = self
            .symbols
            .iter()
            .filter_map(|symbol| symbol.name.strip_prefix("__start_runtime_"))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        for name in constants {
            let length = if name.starts_with("ptr_") { 8 } else { 1 };
            each(&name, self.between(&format!("runtime_{name}")), 4, &|_, _| Ok(length))?;
        }
        found.sort_unstable();
        found.dedup();
        self.rewritten = found;
        Ok(())
    }

    /// `.smp_locks` fills its last page with zeroes, which are no entries.
    fn locks(&self, (from, to): (u64, u64)) -> Result<(u64, u64)> {
        let mut end = to;
        while end > from && self.word(end - 4)? == 0 {
            end -= 4;
        }
        Ok((from, end))
    }

    fn find_untouchable(&mut self) -> Result<()> {
        let mut found = BTreeSet::new();
        let (from, to) = self.between("kprobe_blacklist").context("the kernel has no list kprobe_blacklist")?;
        for at in (from..to).step_by(8) {
            found.insert(u64::from_le_bytes(self.bytes(at, 8)?.try_into()?));
        }
        for (from, to) in [
            ("__noinstr_text_start", "__noinstr_text_end"),
            ("__entry_text_start", "__entry_text_end"),
            ("__softirqentry_text_start", "__softirqentry_text_end"),
            ("__irqentry_text_start", "__irqentry_text_end"),
        ] {
            let edge = |name| self.global(name).map(|symbol: &Symbol| symbol.address);
            let (from, to) = edge(from).zip(edge(to)).with_context(|| format!("the kernel has no {from}"))?;
            found.extend(
                self.symbols
                    .iter()
                    .filter(|symbol| symbol.kind == Kind::Function && (from..to).contains(&symbol.address))
                    .map(|symbol| symbol.address),
            );
        }
        found.extend(NEVER_LEFT.iter().flat_map(|name| self.all(name)).map(|symbol| symbol.address));
        self.untouchable = found;
        Ok(())
    }
}
