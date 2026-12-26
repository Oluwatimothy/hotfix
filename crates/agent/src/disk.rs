//! What the agent writes to the machine's disk. That may take no writes for as long as it likes: virtax has those of a
//! machine wait while the worker's own disk or its pool is nearly full. A kernel is to be fixed all the same. So one thread
//! does all of the writing, in the order in which it is asked for, and nobody waits for it for longer than a moment.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use anyhow::{Context, Error, Result, anyhow};

use crate::many::at_once;

/// The longest that anybody waits for the disk. A few hundred files take a good second where much else is going on.
const PATIENCE: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 3000 });

type Work = Box<dyn FnOnce() -> Result<()> + Send>;

pub fn takes_no_writes() -> Error {
    anyhow!("the machine's disk takes no writes. The disk of its worker may be nearly full, or the pool on it")
}

pub struct Disk {
    works: Sender<Work>,
    done: Receiver<Result<()>>,
    /// How much was asked for and is not done.
    behind: usize,
}

impl Default for Disk {
    fn default() -> Self {
        let (works, asked) = channel::<Work>();
        let (says, done) = channel();
        std::thread::spawn(move || asked.into_iter().try_for_each(|work| says.send(work())));
        Self { works, done, behind: 0 }
    }
}

impl Disk {
    /// Whether it has yet to do what it was asked for, for longer than anybody waited.
    pub fn is_behind(&mut self) -> bool {
        self.behind -= self.done.try_iter().count();
        self.behind > 0
    }

    /// Has it do this after all that it was asked for before. When it is not done in time that is an error, but it is done
    /// later on, once the disk takes writes again.
    fn work(&mut self, work: impl FnOnce() -> Result<()> + Send + 'static) -> Result<()> {
        let is_behind = self.is_behind();
        self.works.send(Box::new(work)).map_err(|_| anyhow!("nobody writes to it any more"))?;
        self.behind += 1;
        /* Whoever comes after one that has waited in vain need not do so as well. */
        let done = if is_behind { None } else { self.done.recv_timeout(PATIENCE).ok() };
        self.behind -= usize::from(done.is_some());
        done.unwrap_or_else(|| Err(takes_no_writes()))
    }

    /// Writes files into this directory so that each is there whole or not at all, whenever the machine stops.
    pub fn keep(&mut self, place: &Path, files: Vec<(String, Arc<Vec<u8>>)>) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let place = place.to_owned();
        self.work(move || {
            fs::create_dir_all(&place)?;
            let new = |name: &str| place.join(format!(".{name}.new"));
            at_once(&files, false, |(name, bytes)| {
                let mut file = fs::File::create(new(name))?;
                file.write_all(bytes)?;
                Ok(file.sync_all()?)
            })?;
            files.iter().try_for_each(|(name, _)| fs::rename(new(name), place.join(name)))?;
            Ok(fs::File::open(&place)?.sync_all()?)
        })
    }

    /// Takes files of one directory away, if they are there, so that they stay away if the memory is lost right after that:
    /// a machine that sleeps can be stopped without it running once more.
    pub fn remove(&mut self, files: Vec<PathBuf>) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        self.work(move || {
            let mut place = None;
            for file in &files {
                match fs::remove_file(file) {
                    Ok(()) => place = file.parent(),
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => return Err(error).with_context(|| file.display().to_string()),
                }
            }
            place.map_or(Ok(()), |place| Ok(fs::File::open(place)?.sync_all()?))
        })
    }
}
