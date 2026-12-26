//! What the agent says for whoever looks into the machine.
//!
//! It goes to the kernel's log, beside what the kernel and virtax's init say there, and not to the output that virtax gives
//! a service. That is the machine's serial port, where each character is a trip to the host of some 20 us in which the
//! processor does nothing else. And after a hibernation the port may take nothing any more. Then whoever writes to it waits
//! for ever once 4 KB are waiting to go out, and virtax's init writes to it too.

use std::fmt::Display;
use std::fs;
use std::io::Write;

const LOG: &str = "/dev/kmsg";
/// The most characters of one line. The kernel takes no more than 1 KB at a time.
const LINE: usize = 240;
/// How many of many are named.
const NAMED: usize = 3;

pub fn say(line: impl Display) {
    /* Nothing depends on this, and least of all what the agent is there for. */
    let log = fs::OpenOptions::new().write(true).open(LOG);
    let _ = log.and_then(|mut log| log.write_all(format!("<6>hotfix-agent: {}\n", short(&line.to_string())).as_bytes()));
}

fn short(line: &str) -> String {
    let line = line.replace('\n', "; ");
    match line.char_indices().nth(LINE) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line,
    }
}

/// The first few of them, and how many more there are.
#[must_use]
pub fn few<T: AsRef<str>>(all: &[T]) -> String {
    let named = all.iter().take(NAMED).map(AsRef::as_ref).collect::<Vec<_>>().join(", ");
    match all.len().saturating_sub(NAMED) {
        0 if all.is_empty() => "none".into(),
        0 => named,
        more => format!("{named} and {more} more"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_line_gets_long() {
        assert_eq!(short("two\nlines"), "two; lines");
        assert_eq!(short(&"ä".repeat(5000)).chars().count(), LINE + 1);
        assert_eq!(few::<&str>(&[]), "none");
        assert_eq!(few(&["a", "b", "c"]), "a, b, c");
        assert_eq!(few(&["a", "b", "c", "d", "e"]), "a, b, c and 2 more");
    }
}
