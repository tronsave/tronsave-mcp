//! In-process Prometheus counters. They reset on restart; scrape `/metrics` per replica.
use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Default)]
struct Series {
    index: HashMap<String, usize>,
    values: Vec<(String, u64)>,
}

pub struct Counter {
    name: &'static str,
    help: &'static str,
    /// Sorted alphabetically.
    labels: &'static [&'static str],
    series: Mutex<Series>,
}

impl Counter {
    fn new(name: &'static str, help: &'static str, labels: &'static [&'static str]) -> Self {
        Counter { name, help, labels, series: Mutex::default() }
    }

    /// `values` follow the order of the counter's labels.
    pub fn add(&self, values: &[&str], by: u64) {
        let mut key = String::with_capacity(64);
        for (label, value) in self.labels.iter().zip(values) {
            if !key.is_empty() {
                key.push(',');
            }
            key.push_str(label);
            key.push_str("=\"");
            key.extend(value.chars().map(|c| if matches!(c, '"' | '\\' | '\n') { '_' } else { c }));
            key.push('"');
        }
        let mut series = self.series.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&at) = series.index.get(&key) {
            series.values[at].1 += by;
        } else {
            let at = series.values.len();
            series.index.insert(key.clone(), at);
            series.values.push((key, by));
        }
    }

    /// Sum of the series whose labels match.
    pub fn total(&self, matches: impl Fn(&str) -> bool) -> u64 {
        let series = self.series.lock().unwrap_or_else(|e| e.into_inner());
        series.values.iter().filter(|(labels, _)| matches(labels)).map(|(_, value)| value).sum()
    }
}

pub struct Metrics {
    pub tool_calls: Counter,
    pub tool_errors: Counter,
    pub tool_duration_ms: Counter,
    pub http_requests: Counter,
}

impl Default for Metrics {
    fn default() -> Self {
        Metrics {
            tool_calls: Counter::new(
                "tronsave_mcp_tool_calls_total",
                "Tool calls by tool and outcome (ok|error).",
                &["outcome", "tool"],
            ),
            tool_errors: Counter::new(
                "tronsave_mcp_tool_errors_total",
                "Tool errors by tool and error code.",
                &["code", "tool"],
            ),
            tool_duration_ms: Counter::new(
                "tronsave_mcp_tool_duration_ms_total",
                "Cumulative tool latency in milliseconds.",
                &["tool"],
            ),
            http_requests: Counter::new(
                "tronsave_mcp_http_requests_total",
                "MCP HTTP requests by route and status.",
                &["route", "status"],
            ),
        }
    }
}

impl Metrics {
    pub fn render(&self) -> String {
        let mut out = String::new();
        for c in [&self.tool_calls, &self.tool_errors, &self.tool_duration_ms, &self.http_requests] {
            out.push_str(&format!("# HELP {0} {1}\n# TYPE {0} counter\n", c.name, c.help));
            for (labels, value) in &c.series.lock().unwrap_or_else(|e| e.into_inner()).values {
                out.push_str(&format!("{}{{{labels}}} {value}\n", c.name));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn renders_prometheus_text() {
        let m = super::Metrics::default();
        m.tool_calls.add(&["ok", "a\"b"], 1);
        m.tool_calls.add(&["ok", "a\"b"], 2);
        assert!(m.render().contains("\ntronsave_mcp_tool_calls_total{outcome=\"ok\",tool=\"a_b\"} 3\n"));
    }
}
