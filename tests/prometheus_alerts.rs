//! The example Prometheus alert rules (`examples/prometheus/okf-mcp-alerts.yml`)
//! name only metrics the server exports, and only label values it can emit, so
//! renaming an instrument or a label value breaks this test rather than an
//! alert nobody notices is silent until an incident.
//!
//! The list of exported families is `Metrics::ALL_FAMILIES`, which a unit
//! test in `src/telemetry/metrics.rs` keeps equal to what the instruments
//! render. The label values come from the closed sets (`Enum::ALL`) that the
//! server pre-registers its counters' series from.

use okf_mcp::housekeeping::Task;
use okf_mcp::telemetry::metrics::Limiter;
use okf_mcp::telemetry::metrics::{Metrics, Outcome, RedisOp, RefreshResult};
use regex::Regex;
use serde::Deserialize;

use crate::support::promql::{family_of, metric_names};

/// The rule file, read at compile time so the test needs no working
/// directory.
const RULES: &str = include_str!("../examples/prometheus/okf-mcp-alerts.yml");

/// A Prometheus rule file: groups of rules.
#[derive(Debug, Deserialize)]
struct RuleFile {
    groups: Vec<Group>,
}

/// One rule group.
#[derive(Debug, Deserialize)]
struct Group {
    rules: Vec<Rule>,
}

/// One alerting rule. Fields the test does not read are left out; serde
/// ignores them.
#[derive(Debug, Deserialize)]
struct Rule {
    alert: String,
    expr: String,
    labels: std::collections::BTreeMap<String, String>,
    annotations: std::collections::BTreeMap<String, String>,
}

/// Every rule in `text`.
fn rules(text: &str) -> Vec<Rule> {
    let file: RuleFile = serde_yaml_ng::from_str(text).expect("the rule file is YAML");
    file.groups
        .into_iter()
        .flat_map(|group| group.rules)
        .collect()
}

/// The values the server emits for `label` on `family`, or `None` for a pair
/// this test does not know. A family keeps no registry of its labels' values,
/// so each pair names the closed set its series are pre-registered from. A new
/// alert on another label adds its pair here.
fn emitted_values(family: &str, label: &str) -> Option<Vec<&'static str>> {
    let outcome = || Outcome::ALL.map(Outcome::as_str).to_vec();
    match (family, label) {
        (
            "okf_keycache_reloads_total" | "okf_housekeeping_runs_total" | "okf_clock_checks_total",
            "outcome",
        ) => Some(outcome()),
        ("okf_housekeeping_runs_total", "task") => Some(Task::ALL.map(Task::as_str).to_vec()),
        ("okf_oauth_refreshes_total", "result") => {
            Some(RefreshResult::ALL.map(RefreshResult::as_str).to_vec())
        }
        ("okf_redis_errors_total", "operation") => Some(RedisOp::ALL.map(RedisOp::as_str).to_vec()),
        ("okf_ratelimit_fallbacks_total", "limiter") => {
            Some(Limiter::ALL.map(Limiter::as_str).to_vec())
        }
        _ => None,
    }
}

/// What is wrong with the alerts in `text`: a metric the server does not
/// export, a label it does not carry or a value it never emits. Empty when
/// the rules are sound.
fn problems(text: &str) -> Vec<String> {
    let selector = Regex::new(r"([A-Za-z_:][A-Za-z0-9_:]*)\{([^}]*)\}").expect("pattern");
    let matcher =
        Regex::new(r#"([A-Za-z_][A-Za-z0-9_]*)\s*(=~|!~|!=|=)\s*"([^"]*)""#).expect("pattern");
    let mut found = Vec::new();
    for rule in rules(text) {
        let names = metric_names(&rule.expr);
        if names.is_empty() {
            found.push(format!("{}: no metric in `{}`", rule.alert, rule.expr));
        }
        for name in &names {
            if !Metrics::ALL_FAMILIES.contains(&family_of(name)) {
                found.push(format!("{}: {name} is not an exported metric", rule.alert));
            }
        }
        for selected in selector.captures_iter(&rule.expr) {
            let family = family_of(&selected[1]);
            for pair in matcher.captures_iter(&selected[2]) {
                let (label, operator, value) = (&pair[1], &pair[2], &pair[3]);
                let Some(emitted) = emitted_values(family, label) else {
                    found.push(format!(
                        "{}: no known values of label {label} on {family}",
                        rule.alert
                    ));
                    continue;
                };
                // `=` and `!=` name one value; the regex operators name
                // alternatives (Prometheus anchors them), each of which must
                // be real.
                let named: Vec<&str> = match operator {
                    "=" | "!=" => vec![value],
                    _ => value.split('|').collect(),
                };
                for value in named {
                    if !emitted.contains(&value) {
                        found.push(format!(
                            "{}: {family} never emits {label}=\"{value}\"",
                            rule.alert
                        ));
                    }
                }
            }
        }
    }
    found
}

#[test]
fn every_alert_names_only_metrics_and_label_values_the_server_emits() {
    assert_eq!(problems(RULES), Vec::<String>::new());
}

#[test]
fn every_alert_is_complete() {
    let all = rules(RULES);
    assert!(all.len() >= 6, "found {all:?}");
    let mut names: Vec<&str> = all.iter().map(|rule| rule.alert.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), all.len(), "alert names repeat");
    for rule in &all {
        assert!(rule.labels.contains_key("severity"), "{}", rule.alert);
        for key in ["summary", "description"] {
            assert!(rule.annotations.contains_key(key), "{} {key}", rule.alert);
        }
    }
}

#[test]
fn every_alert_the_docs_recommend_on_a_metric_is_in_the_file() {
    let exprs: Vec<String> = rules(RULES).into_iter().map(|rule| rule.expr).collect();
    for family in [
        "okf_oauth_refreshes_total",
        "okf_ratelimit_fallbacks_total",
        "okf_redis_errors_total",
        "okf_keycache_reloads_total",
        "okf_housekeeping_runs_total",
        "okf_clock_checks_total",
    ] {
        assert!(
            exprs.iter().any(|expr| expr.contains(family)),
            "no alert on {family}"
        );
    }
}

#[test]
fn a_renamed_metric_would_fail_the_check() {
    let renamed = RULES.replace("okf_redis_errors_total", "okf_redis_failures_total");
    let found = problems(&renamed);
    assert_eq!(
        found,
        ["OkfRedisErrors: okf_redis_failures_total is not an exported metric"]
    );
}

#[test]
fn a_renamed_label_value_would_fail_the_check() {
    let renamed = RULES.replace(r#"result="reused""#, r#"result="replayed""#);
    assert_eq!(
        problems(&renamed),
        [r#"OkfOauthRefreshTokenReused: okf_oauth_refreshes_total never emits result="replayed""#]
    );
    let relabelled = RULES.replace(r#"{result="reused"}"#, r#"{status="reused"}"#);
    assert_eq!(
        problems(&relabelled),
        ["OkfOauthRefreshTokenReused: no known values of label status on okf_oauth_refreshes_total"]
    );
}
