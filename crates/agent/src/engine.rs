//! The engine's file, `/proc/hotfix`: what it says and how it is asked.

use std::fs;
use std::io::ErrorKind;
use std::time::Duration;

use anyhow::{Context, Result, bail};

const FILE: &str = "/proc/hotfix";

/// What the engine says of itself. All of it is read from the kernel's text and lists at the time of asking.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub fixes: Vec<Fix>,
    pub last: Option<Move>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fix {
    pub id: String,
    pub on: bool,
    /// Its functions, each with whether calls to it go where the fix's being on or off says they should.
    pub functions: Vec<(String, bool)>,
}

impl Fix {
    /// Whether the kernel runs all of the fix.
    #[must_use]
    pub fn in_force(&self) -> bool {
        self.on && self.functions.iter().all(|(_, there)| *there)
    }
}

/// The last time the engine was asked to change anything.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Move {
    /// 0, or the kernel's number for why nothing changed.
    pub result: i32,
    /// How long every processor stood still.
    pub stopped: Duration,
    pub tasks: u32,
    /// How many tasks were looked through while the processors stood still.
    pub walked: u32,
    pub tries: u32,
    pub nudged: u32,
    /// Whether it took holding all of user space still.
    pub held: bool,
    pub why: String,
    /// Tasks that were inside a function that was to change: the task, the function, the command.
    pub inside: Vec<String>,
}

fn read(text: &str) -> Result<Option<State>> {
    if text.starts_with("moving") {
        return Ok(None);
    }
    let mut state = State::default();
    for line in text.lines() {
        let (what, rest) = line.split_once(' ').unwrap_or((line, ""));
        match what {
            "engine" => {}
            "last" => state.last = Some(moved(rest)?),
            "why" => state.last.get_or_insert_default().why = rest.to_owned(),
            "inside" => state.last.get_or_insert_default().inside.push(rest.to_owned()),
            "fix" => {
                let (id, on) = rest.split_once(' ').context("a fix with no state")?;
                state.fixes.push(Fix { id: id.to_owned(), on: on == "on", functions: Vec::new() });
            }
            "func" => {
                let (name, how) = rest.split_once(' ').context("a function with no state")?;
                let fix = state.fixes.last_mut().context("a function of no fix")?;
                fix.functions.push((name.to_owned(), how != "lost"));
            }
            _ => bail!("the engine says {line:?}, which is not understood"),
        }
    }
    Ok(Some(state))
}

fn moved(text: &str) -> Result<Move> {
    let mut words = text.split(' ');
    let mut moved = Move { result: words.next().unwrap_or_default().parse()?, ..Move::default() };
    for word in words {
        let (name, value) = word.split_once('=').context("a number with no name")?;
        match name {
            "stopped_ns" => moved.stopped = Duration::from_nanos(value.parse()?),
            "tasks" => moved.tasks = value.parse()?,
            "walked" => moved.walked = value.parse()?,
            "tries" => moved.tries = value.parse()?,
            "nudged" => moved.nudged = value.parse()?,
            "held" => moved.held = value != "0",
            _ => {}
        }
    }
    Ok(moved)
}

/// Whether the engine is in this kernel.
#[must_use]
pub fn there() -> bool {
    fs::exists(FILE).unwrap_or(false)
}

/// What the engine says, once it is not at work: nothing where there is no engine.
///
/// # Errors
///
/// When it does not answer, or has been at work for longer than it can take.
pub fn look() -> Result<Option<State>> {
    let begun = std::time::Instant::now();
    loop {
        match fs::read_to_string(FILE) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            text => {
                if let Some(state) = read(&text.context("the engine does not answer")?)? {
                    return Ok(Some(state));
                }
            }
        }
        if begun.elapsed() > Duration::from_secs(60) {
            bail!("the engine has been at work for a minute");
        }
        std::thread::sleep(Duration::from_micros(500));
    }
}

/// How far the engine may go to find a moment at which no task is inside a function that is to change.
#[derive(Clone, Copy, Debug)]
pub struct Patience {
    pub wait: Duration,
    /// Whether it may, when waiting was not enough, hold all of user space still for a moment.
    pub hold: bool,
}

/// Turns the fixes `on` on and the fixes `off` off, all in one instant, or changes nothing.
///
/// # Errors
///
/// When the engine cannot be asked. That it changed nothing is no error: the state's last move says it.
pub fn switch(on: &[&str], off: &[&str], patience: Patience) -> Result<State> {
    let mut says = format!("wait={}", patience.wait.as_millis());
    if patience.hold {
        says.push_str(" hold");
    }
    for (sign, ids) in [('+', on), ('-', off)] {
        for id in ids {
            says.push(' ');
            says.push(sign);
            says.push_str(id);
        }
    }
    fs::write(FILE, says).context("the engine cannot be asked")?;
    look()?.context("the engine went away")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_the_engine_says() -> Result<()> {
        let text = "engine 1\n\
            last -16 stopped_ns=41250 tasks=93 walked=2 tries=7 nudged=1 held=0\n\
            why tasks are inside the functions to be changed\n\
            inside 311 keyctl_pkey_query+0x41/0x130 some program\n\
            fix hf_1 on\nfunc a on\nfunc b lost\nfix hf_2 off\nfunc c off\n";
        let state = read(text)?.context("it is not at work")?;
        let last = state.last.context("it was asked before")?;
        assert_eq!((last.result, last.stopped, last.held), (-16, Duration::from_nanos(41250), false));
        assert_eq!(last.inside, ["311 keyctl_pkey_query+0x41/0x130 some program"]);
        assert!(!state.fixes[0].in_force(), "one of its functions was lost");
        assert!(!state.fixes[1].in_force(), "it is off");
        assert_eq!(state.fixes[1].functions, [("c".to_owned(), true)]);
        Ok(())
    }

    #[test]
    fn does_not_guess() -> Result<()> {
        assert_eq!(read("moving\n")?, None);
        assert!(read("engine 1\nsomething new\n").is_err());
        assert!(read("func a on\n").is_err());
        Ok(())
    }
}
