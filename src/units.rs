//! Numbers as people read them.

pub(crate) fn millis(ms: f64) -> String {
    if ms < 1000.0 {
        format!("{ms:.3} ms")
    } else {
        format!("{:.3} s", ms / 1000.0)
    }
}

/// A run time. Exact seconds do not matter in hours.
pub(crate) fn span(secs: f64) -> String {
    if secs < 60.0 {
        return format!("{secs:.3} s");
    }
    let secs = secs.round() as u64;
    let (days, hours, minutes) = (secs / 86_400, secs / 3600 % 24, secs / 60 % 60);
    if days > 0 {
        format!("{days} d {hours} h {minutes} min")
    } else if hours > 0 {
        format!("{hours} h {minutes} min")
    } else {
        format!("{minutes} min {} s", secs % 60)
    }
}

/// A size in the JVM's units, where 1 GB is 1024 MB.
pub(crate) fn size(kb: u64) -> String {
    let (number, unit) = match kb {
        0..1024 => (kb as f64, "KB"),
        1024..1_048_576 => (kb as f64 / 1024.0, "MB"),
        _ => (kb as f64 / 1_048_576.0, "GB"),
    };
    let number = format!("{number:.1}");
    format!("{} {unit}", number.strip_suffix(".0").unwrap_or(&number))
}

/// Rounded down, so that a value just below a limit or below 100% does not seem to reach it.
pub(crate) fn percent_down(percent: f64) -> String {
    format!("{:.2}%", (percent * 100.0 + 1e-6).floor() / 100.0)
}

/// A time that adds up several threads can be longer than the run time.
pub(crate) fn share_of_run_time(percent: f64) -> String {
    if percent < 0.1 {
        "less than 0.1% of run time".to_string()
    } else if percent < 100.0 {
        format!("{percent:.1}% of run time")
    } else {
        format!("{:.1} times the run time", percent / 100.0)
    }
}

/// Of the run time of one JVM, if `run` says which of several.
pub(crate) fn share_of_its_run_time(percent: f64, run: Option<u32>) -> String {
    let place = run.map_or_else(String::new, |run| format!(" in run {run}"));
    share_of_run_time(percent) + &place
}

/// `1 warning`, `2 warnings`
pub(crate) fn count(n: impl TryInto<u64>, noun: &str) -> String {
    let n = n.try_into().unwrap_or(u64::MAX);
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_as_people_read_them() {
        assert_eq!(millis(0.7144), "0.714 ms");
        assert_eq!(millis(1234.5), "1.234 s");
        assert_eq!(span(8.9), "8.900 s");
        assert_eq!(span(119.7), "2 min 0 s");
        assert_eq!(span(3700.0), "1 h 1 min");
        assert_eq!(span(90_061.0), "1 d 1 h 1 min");
        assert_eq!(size(512), "512 KB");
        assert_eq!(size(262_144), "256 MB");
        assert_eq!(size(1_572_864), "1.5 GB");
        assert_eq!(percent_down(94.999), "94.99%");
        assert_eq!(percent_down(99.87), "99.87%");
        assert_eq!(percent_down(100.0), "100.00%");
        assert_eq!(share_of_run_time(0.04), "less than 0.1% of run time");
        assert_eq!(share_of_run_time(12.34), "12.3% of run time");
        assert_eq!(share_of_run_time(745.0), "7.5 times the run time");
        assert_eq!(count(1_u64, "note"), "1 note");
        assert_eq!(count(0_usize, "note"), "0 notes");
    }
}
