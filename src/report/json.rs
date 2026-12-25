use serde::Serialize;

use crate::findings::Finding;
use crate::stats::Summary;

/// Raised when a field changes its meaning or goes away.
const SCHEMA: u32 = 1;

/// The report as JSON, with `null` for what the log does not give. Numbers keep full precision.
pub fn json(s: &Summary, f: &[Finding]) -> String {
    #[derive(Serialize)]
    struct Report<'a> {
        schema: u32,
        summary: &'a Summary,
        findings: &'a [Finding],
    }
    let report = Report {
        schema: SCHEMA,
        summary: s,
        findings: f,
    };
    let mut json = serde_json::to_string_pretty(&report)
        .expect("only a map with keys other than strings can fail");
    json.push('\n');
    json
}
