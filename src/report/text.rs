use super::content::{
    CAUSE_COLUMNS, CAUSES_TITLE, WARNINGS_TITLE, cause_row, has_causes, longest_rows,
    longest_title, printable, severity_label, summary, verdict,
};
use crate::findings::Finding;
use crate::stats::Summary;

const WIDTH: usize = 100;
/// Where the values of the summary begin.
const VALUE_COLUMN: usize = 29;
const MAX_CAUSE: usize = 44;

/// The report for a terminal.
pub fn text(s: &Summary, f: &[Finding]) -> String {
    let mut out = String::new();
    wrap(&mut out, "", "", &verdict(s, f));
    if !s.warnings.is_empty() {
        out.push_str(&format!("\n{WARNINGS_TITLE}\n"));
        for warning in &s.warnings {
            wrap(&mut out, "  - ", "    ", warning);
        }
    }
    if !f.is_empty() {
        out.push_str("\nFindings\n");
        for finding in f {
            let label = format!("  {:<10}", severity_label(finding.severity));
            let indent = " ".repeat(label.len());
            wrap(&mut out, &label, &indent, &finding.title);
            wrap(&mut out, &indent, &indent, &finding.evidence);
            let advice = format!("Advice: {}", finding.advice);
            wrap(&mut out, &indent, &indent, &advice);
        }
    }
    out.push_str("\nSummary\n");
    for (label, value) in summary(s) {
        let label = format!("  {label:<width$}", width = VALUE_COLUMN - 2);
        wrap(&mut out, &label, &" ".repeat(VALUE_COLUMN), &value);
    }
    if has_causes(s) {
        out.push_str(&format!("\n{CAUSES_TITLE}\n"));
        out.push_str(&causes(s));
    }
    if !s.longest.is_empty() {
        out.push_str(&format!("\n{}\n", longest_title(s)));
        out.push_str(&longest(s));
    }
    out
}

fn causes(s: &Summary) -> String {
    let mut rows = vec![CAUSE_COLUMNS.map(String::from)];
    for by_cause in &s.by_cause {
        let mut row = cause_row(by_cause);
        row[0] = cut(&row[0], MAX_CAUSE);
        rows.push(row);
    }
    table(&rows, 0)
}

fn longest(s: &Summary) -> String {
    let rows = longest_rows(s);
    table(&rows, rows[0].len() - 1)
}

/// Aligns columns: `text_column` to the left, numbers to the right. Cuts lines at the full width.
fn table<R: AsRef<[String]>>(rows: &[R], text_column: usize) -> String {
    let mut widths: Vec<usize> = Vec::new();
    for row in rows {
        let row = row.as_ref();
        widths.resize(row.len(), 0);
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    for row in rows {
        let mut line = String::new();
        for (column, (cell, &width)) in row.as_ref().iter().zip(&widths).enumerate() {
            line.push_str("  ");
            line.push_str(&if column == text_column {
                format!("{cell:<width$}")
            } else {
                format!("{cell:>width$}")
            });
        }
        out.push_str(&cut(line.trim_end(), WIDTH));
        out.push('\n');
    }
    out
}

fn cut(text: &str, width: usize) -> String {
    let text = printable(text);
    if text.chars().count() <= width {
        return text.into_owned();
    }
    let start: String = text.chars().take(width - 3).collect();
    format!("{}...", start.trim_end())
}

/// Adds a paragraph, breaking lines between words. The first line begins with `first`, the
/// others with `indent`.
fn wrap(out: &mut String, first: &str, indent: &str, text: &str) {
    let mut line = first.to_string();
    let mut width = first.chars().count();
    let mut is_empty = true;
    for word in text.split_whitespace() {
        let word = printable(word);
        let word_width = word.chars().count();
        if !is_empty && width + 1 + word_width > WIDTH {
            out.push_str(&line);
            out.push('\n');
            line = indent.to_string();
            width = indent.chars().count();
            is_empty = true;
        }
        if !is_empty {
            line.push(' ');
            width += 1;
        }
        line.push_str(&word);
        width += word_width;
        is_empty = false;
    }
    out.push_str(line.trim_end());
    out.push('\n');
}
