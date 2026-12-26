use std::borrow::Cow;
use std::fmt::Write;

use super::chart::{self, Timeline};
use super::content::{
    CAUSE_COLUMNS, CAUSES_TITLE, WARNINGS_TITLE, cause_row, has_causes, longest_rows,
    longest_title, severity_label, summary, verdict,
};
use crate::findings::Finding;
use crate::model::Log;
use crate::stats::Summary;

const STYLE: &str = include_str!("html.css");
/// How many causes the table shows. A real log has a few.
const MAX_CAUSES: usize = 100;
/// How many bytes a table cell can quote from the log.
const MAX_CELL: usize = 500;
/// The same for paragraphs, which quote file names and causes.
const MAX_TEXT: usize = 5000;

/// The report as one page with charts, which loads nothing and runs no script.
pub fn html(log: &Log, s: &Summary, f: &[Finding]) -> String {
    let mut out = format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta http-equiv=\"Content-Security-Policy\" \
         content=\"default-src 'none'; style-src 'unsafe-inline'\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>GC report</title>\n<style>\n{STYLE}</style>\n</head>\n<body>\n<main>\n\
         <h1>GC report</h1>\n<p class=\"verdict\">{}</p>\n",
        prose(&verdict(s, f))
    );
    if !s.warnings.is_empty() {
        let _ = write!(out, "<section>\n<h2>{WARNINGS_TITLE}</h2>\n<ul>\n");
        for warning in &s.warnings {
            let _ = writeln!(out, "<li>{}</li>", prose(warning));
        }
        out.push_str("</ul>\n</section>\n");
    }
    if !f.is_empty() {
        out.push_str("<section>\n<h2>Findings</h2>\n");
        for finding in f {
            let label = severity_label(finding.severity);
            let _ = write!(
                out,
                "<article>\n<h3><span class=\"severity {}\">{label}</span> {}</h3>\n<p>{}</p>\n\
                 <p>Advice: {}</p>\n</article>\n",
                label.to_lowercase(),
                prose(&finding.title),
                prose(&finding.evidence),
                prose(&finding.advice)
            );
        }
        out.push_str("</section>\n");
    }

    let timeline = Timeline::new(log, s);
    out.push_str(&chart::pauses(log, s, &timeline));
    out.push_str(&chart::heap(log, s, &timeline));
    out.push_str(&chart::lengths(log, s));

    out.push_str("<section>\n<h2>Summary</h2>\n<table>\n<tbody>\n");
    for (label, value) in summary(s) {
        let value = prose(&value);
        let _ = writeln!(
            out,
            "<tr><th scope=\"row\">{label}</th><td>{value}</td></tr>"
        );
    }
    out.push_str("</tbody>\n</table>\n</section>\n");
    if has_causes(s) {
        let mut rows = vec![CAUSE_COLUMNS.map(String::from)];
        rows.extend(s.by_cause.iter().take(MAX_CAUSES).map(cause_row));
        table(&mut out, CAUSES_TITLE, &rows, 0);
        if s.by_cause.len() > MAX_CAUSES {
            let more = s.by_cause.len() - MAX_CAUSES;
            let more = chart::grouped(more as u64);
            let _ = writeln!(
                out,
                "<p class=\"notes\">{more} more causes with less total time are left out.</p>"
            );
        }
    }
    if !s.longest.is_empty() {
        let rows = longest_rows(s);
        table(&mut out, longest_title(s), &rows, rows[0].len() - 1);
    }
    let version = env!("CARGO_PKG_VERSION");
    let _ = write!(
        out,
        "</main>\n<footer>gcsift {version}</footer>\n</body>\n</html>\n"
    );
    out
}

/// A section with a table, whose first row has the names of the columns. The table scrolls by
/// itself on narrow screens, also with the keyboard.
fn table<R: AsRef<[String]>>(out: &mut String, title: &str, rows: &[R], text_column: usize) {
    let _ = write!(
        out,
        "<section>\n<h2>{title}</h2>\n\
         <div class=\"scroll\" role=\"region\" aria-label=\"{title}\" tabindex=\"0\">\n<table>\n"
    );
    for (n, row) in rows.iter().enumerate() {
        out.push_str(["<thead>\n<tr>", "<tbody>\n<tr>", "<tr>"][n.min(2)]);
        for (column, cell) in row.as_ref().iter().enumerate() {
            let class = if column == text_column {
                "text"
            } else {
                "number"
            };
            let cell = escape_short(cell, MAX_CELL);
            let _ = if n == 0 {
                write!(out, "<th scope=\"col\" class=\"{class}\">{cell}</th>")
            } else {
                write!(out, "<td class=\"{class}\">{cell}</td>")
            };
        }
        out.push_str("</tr>\n");
        if n == 0 {
            out.push_str("</thead>\n");
        }
    }
    out.push_str("</tbody>\n</table>\n</div>\n</section>\n");
}

/// Text from anywhere as the content of an element. Keeps a JVM option on one line if it fits,
/// where a browser would break it behind its hyphen.
pub(super) fn prose(text: &str) -> String {
    let text = escape_short(text, MAX_TEXT);
    let words = text.split(' ').map(|word| {
        if word.starts_with("-X") {
            format!("<span class=\"option\">{word}</span>").into()
        } else {
            Cow::Borrowed(word)
        }
    });
    words.collect::<Vec<_>>().join(" ")
}

/// Text from anywhere, safe between tags and in quoted attributes. Cuts off what does not fit in
/// about `max` bytes. Replaces control characters, and those that change the direction of the
/// text around them.
pub(super) fn escape_short(text: &str, max: usize) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if out.len() >= max {
            out.push_str("...");
            break;
        }
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c if c.is_whitespace() => out.push(' '),
            '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {
                out.push('\u{fffd}');
            }
            c if c.is_control() => out.push('\u{fffd}'),
            c => out.push(c),
        }
    }
    out
}
