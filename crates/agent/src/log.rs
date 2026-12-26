//! What the agent says for whoever looks into the machine's log.
//!
//! All of it is written to the machine's serial port, where each character is a trip to the host of some 20 us, and the
//! kernel does not let go of the processor before the last one is out. A line that named 243 fixes held up a database for
//! a tenth of a second, a hundred times as long as putting them in. So no line gets long.

use std::fmt::Display;

/// The most characters of one line, some 5 ms.
const LINE: usize = 240;
/// How many of many are named.
const NAMED: usize = 3;

pub fn say(line: impl Display) {
    println!("{}", short(&line.to_string()));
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
