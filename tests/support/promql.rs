//! PromQL helpers shared by the tests that check an example file names only
//! metrics the server exports (`grafana_dashboard.rs`,
//! `prometheus_alerts.rs`). Both tests are modules of the `it` binary.
//! The other test binaries compile `support` too and use none of this.
#![allow(dead_code)]

use okf_mcp::telemetry::metrics::Metrics;
use regex::Regex;

/// PromQL words that can stand where a metric name could: grouping and
/// matching keywords and the set operators. (Function names are skipped by
/// being followed by `(`.)
const KEYWORDS: [&str; 11] = [
    "by",
    "without",
    "on",
    "ignoring",
    "group_left",
    "group_right",
    "bool",
    "offset",
    "and",
    "or",
    "unless",
];

/// The metric names a PromQL expression selects: its identifiers once label
/// matchers, grouping clauses, strings and durations are removed, minus
/// function names and keywords.
pub fn metric_names(expression: &str) -> Vec<String> {
    let strings = Regex::new(r#""[^"]*""#).expect("pattern");
    let braces = Regex::new(r"\{[^}]*\}").expect("pattern");
    let grouping = Regex::new(r"\b(?:by|without|on|ignoring|group_left|group_right)\s*\([^)]*\)")
        .expect("pattern");
    let ranges = Regex::new(r"\[[^\]]*\]").expect("pattern");
    let identifier = Regex::new(r"[A-Za-z_:][A-Za-z0-9_:]*(\s*\()?").expect("pattern");

    let cleaned = strings.replace_all(expression, "");
    let cleaned = braces.replace_all(&cleaned, "");
    let cleaned = grouping.replace_all(&cleaned, "");
    let cleaned = ranges.replace_all(&cleaned, "");
    identifier
        .captures_iter(&cleaned)
        .filter(|capture| capture.get(1).is_none())
        .map(|capture| capture[0].to_string())
        .filter(|name| !KEYWORDS.contains(&name.as_str()))
        .collect()
}

/// The family a series belongs to: a histogram's `_bucket`, `_sum` and
/// `_count` series belong to the histogram's family.
pub fn family_of(series: &str) -> &str {
    if Metrics::ALL_FAMILIES.contains(&series) {
        return series;
    }
    ["_bucket", "_sum", "_count"]
        .iter()
        .find_map(|suffix| series.strip_suffix(suffix))
        .filter(|base| Metrics::ALL_FAMILIES.contains(base))
        .unwrap_or(series)
}
