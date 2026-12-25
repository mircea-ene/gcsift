//! One parser per collector, and how to tell collectors apart.

mod g1;

use crate::line::{Line, parse_decimal};
use crate::model::{Collector, Error, Heap, Log};

/// Turns the lines of one JVM run into events. A new run gets a new parser.
pub(crate) trait CollectorParser {
    /// `out.runs` is the number of the current run.
    fn line(&mut self, l: &Line, out: &mut Log);
}

pub(crate) fn parser_for(collector: Collector) -> Result<Box<dyn CollectorParser>, Error> {
    match collector {
        Collector::G1 => Ok(Box::new(g1::G1Parser::default())),
        other => Err(Error::UnsupportedCollector(other.to_string())),
    }
}

/// Reads the `Using G1` line that every JVM logs once, at startup.
pub(crate) fn from_banner(msg: &str) -> Option<Result<Collector, Error>> {
    Some(Ok(match msg.strip_prefix("Using ")? {
        "G1" => Collector::G1,
        "Parallel" => Collector::Parallel,
        "Serial" => Collector::Serial,
        "The Z Garbage Collector" => Collector::Zgc,
        "Shenandoah" => Collector::Shenandoah,
        name @ ("Epsilon" | "Concurrent Mark Sweep") => {
            return Some(Err(Error::UnsupportedCollector(name.to_string())));
        }
        _ => return None,
    }))
}

/// Recognizes a collector by text no other collector logs, for files that lost their first lines.
pub(crate) fn from_event(l: &Line) -> Option<Collector> {
    l.gc_id?;
    g1::is_g1_only(l.msg).then_some(Collector::G1)
}

/// Splits a completed `Pause ... 0.5ms` or `Concurrent ... 5.1ms` message into text and duration.
pub(crate) fn split_timed(msg: &str) -> Option<(&str, f64)> {
    if !(msg.starts_with("Pause") || msg.starts_with("Concurrent")) {
        return None;
    }
    let (text, duration) = msg.strip_suffix("ms")?.trim_end().rsplit_once(' ')?;
    Some((text.trim_end(), parse_decimal(duration)?))
}

/// Splits a trailing `23M->3M(128M)` off `text`.
fn split_heap(text: &str) -> (&str, Option<Heap>) {
    let (rest, last) = text.rsplit_once(' ').unwrap_or(("", text));
    match parse_heap(last) {
        Some(heap) => (rest.trim_end(), Some(heap)),
        None => (text, None),
    }
}

fn parse_heap(text: &str) -> Option<Heap> {
    let (before, rest) = text.split_once("->")?;
    let (after, total) = rest.strip_suffix(')')?.split_once('(')?;
    Some(Heap {
        before_kb: parse_kb(before)?,
        after_kb: parse_kb(after)?,
        total_kb: Some(parse_kb(total)?),
    })
}

fn parse_kb(size: &str) -> Option<u64> {
    let (number, kb) = if let Some(n) = size.strip_suffix('K') {
        (n, 1)
    } else if let Some(n) = size.strip_suffix('M') {
        (n, 1 << 10)
    } else {
        (size.strip_suffix('G')?, 1 << 20)
    };
    if !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    number.parse::<u64>().ok()?.checked_mul(kb)
}

/// Takes one leading `(...)` group off `text`; causes such as `System.gc()` nest parentheses.
fn split_group(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    if !text.starts_with('(') {
        return None;
    }
    let mut depth = 0;
    for (i, b) in text.bytes().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return Some((&text[1..i], &text[i + 1..]));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_units() {
        let (rest, heap) = split_heap("Pause Full (X) 1G->512K(2048M)");
        let heap = heap.unwrap();
        assert_eq!(rest, "Pause Full (X)");
        assert_eq!(
            (heap.before_kb, heap.after_kb, heap.total_kb),
            (1_048_576, 512, Some(2_097_152))
        );
        for bad in ["1M->2M", "1M->2M(3M", "1->2(3)", "M->M(M)", "1M->+2M(3M)"] {
            assert_eq!(split_heap(bad), (bad, None));
        }
    }

    #[test]
    fn timed_messages() {
        assert_eq!(
            split_timed("Pause Remark 1.5ms"),
            Some(("Pause Remark", 1.5))
        );
        for bad in [
            "Pause Remark",
            "Pause 1.5",
            "Pause xms",
            "Pause NaNms",
            "Mark 1ms",
        ] {
            assert_eq!(split_timed(bad), None, "{bad}");
        }
    }

    #[test]
    fn nested_groups() {
        assert_eq!(
            split_group(" (System.gc()) (B)"),
            Some(("System.gc()", " (B)"))
        );
        assert_eq!(split_group("(open (x)"), None);
        assert_eq!(split_group("x (y)"), None);
    }
}
