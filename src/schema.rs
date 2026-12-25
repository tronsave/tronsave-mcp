//! JSON Schema driven validation with the issue format MCP clients of this server already parse.
//!
//! `resources/tools.json` is the single source for a tool's schema: it is what `tools/list`
//! advertises and what this module enforces. Hints that JSON Schema cannot carry use `x-` keys,
//! which are removed before the schema is advertised:
//!
//! - `x-trim`: strip surrounding whitespace before the other checks;
//! - `x-patternMessage`, `x-patternFlags`: message and displayed flags of `pattern`;
//! - `x-exclusiveMinimum`: an extra lower bound reported next to `minimum`;
//! - `x-refine`: a named cross-field rule, see [`Refine`].
use crate::js;
use regex::Regex;
use serde_json::{Map, Value, json};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Extra {
    /// Unknown keys are dropped.
    Strip,
    /// Unknown keys are an error.
    Reject,
    /// Unknown keys pass through.
    Keep,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Refine {
    ExactlyOneCredential,
    SignedTxMatchesPaymentMethod,
    AtLeastOneUpdateField,
    EpochSeconds,
    /// `redirect_uri must be a valid URL`
    ParseableUrl,
}

#[derive(Debug, Clone)]
struct Pattern {
    regex: Regex,
    /// As a JavaScript regular expression literal.
    shown: String,
    format: &'static str,
    message: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct Bounds {
    min: Option<u64>,
    max: Option<u64>,
}

#[derive(Debug, Clone)]
enum Kind {
    Any,
    Str {
        trim: bool,
        pattern: Option<Box<Pattern>>,
        bounds: Bounds,
        url: bool,
    },
    /// An `http(s)`-like URL that is safe to redirect to (no `javascript:` and friends).
    SafeUrl,
    /// [`Kind::SafeUrl`], or an empty string that counts as absent.
    OptionalSafeUrl,
    Num {
        int: bool,
        over: Option<f64>,
        min: Option<f64>,
        max: Option<f64>,
    },
    Bool,
    Enum(Vec<Value>),
    Arr {
        item: Box<Schema>,
        bounds: Bounds,
    },
    Obj {
        fields: Vec<(String, Schema)>,
        extra: Extra,
    },
    /// Any non-null object or array.
    AnyObject,
    Record(Box<Schema>),
    Union(Vec<Schema>),
}

#[derive(Debug, Clone)]
pub struct Schema {
    kind: Kind,
    optional: bool,
    nullable: bool,
    default: Option<Value>,
    refine: Option<Refine>,
}

#[derive(Debug, Clone)]
enum Seg {
    Key(String),
    Index(usize),
}

#[derive(Debug, Clone)]
pub struct Issue {
    body: Map<String, Value>,
    /// Innermost segment first.
    path: Vec<Seg>,
    message: String,
    /// Later checks on the same value still run after a recoverable issue.
    recoverable: bool,
}

fn body(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

fn type_name(v: Option<&Value>) -> &'static str {
    match v {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

impl Issue {
    fn new(v: Value, message: impl Into<String>, recoverable: bool) -> Self {
        Issue { body: body(v), path: vec![], message: message.into(), recoverable }
    }
    fn wrong_type(expected: &str, received: Option<&Value>) -> Self {
        let message = format!("Invalid input: expected {expected}, received {}", type_name(received));
        Self::new(json!({ "expected": expected, "code": "invalid_type" }), message, false)
    }
    fn custom(message: impl Into<String>) -> Self {
        Self::new(json!({ "code": "custom" }), message, true)
    }
    fn at(mut self, key: &str) -> Self {
        self.path.push(Seg::Key(key.to_owned()));
        self
    }
    fn into_value(self) -> Value {
        let mut out = self.body;
        let path = self.path.into_iter().rev().map(|s| match s {
            Seg::Key(k) => json!(k),
            Seg::Index(i) => json!(i),
        });
        out.insert("path".into(), path.collect());
        // Issues raised with an explicit message keep it where it was written.
        out.entry("message").or_insert(Value::String(self.message));
        Value::Object(out)
    }
}

/// Pretty-printed issue list, as shown to agents after "Input validation error".
pub fn describe(issues: Vec<Issue>) -> String {
    js::stringify_pretty(&issues.into_iter().map(Issue::into_value).collect::<Vec<_>>())
}

const DATETIME: &str = r"^(?:(?:\d\d[2468][048]|\d\d[13579][26]|\d\d0[48]|[02468][048]00|[13579][26]00)-02-29|\d{4}-(?:(?:0[13578]|1[02])-(?:0[1-9]|[12]\d|3[01])|(?:0[469]|11)-(?:0[1-9]|[12]\d|30)|(?:02)-(?:0[1-9]|1\d|2[0-8])))T(?:(?:[01]\d|2[0-3]):[0-5]\d(?::[0-5]\d(?:\.\d+)?)?(?:Z))$";

fn compile(pattern: &str) -> Regex {
    // JavaScript's `\d` is ASCII only.
    Regex::new(&pattern.replace(r"\d", "[0-9]")).unwrap_or_else(|e| panic!("bad pattern {pattern}: {e}"))
}

fn is_safe_int(n: f64) -> bool {
    n.abs() <= js::MAX_SAFE_INTEGER
}

fn length_issues(v: &Value, trimmed: Option<&str>, bounds: &Bounds, issues: &mut Vec<Issue>) {
    let (origin, unit, len) = match v {
        Value::String(s) => ("string", "characters", trimmed.unwrap_or(s).encode_utf16().count() as u64),
        Value::Array(a) => ("array", "items", a.len() as u64),
        _ => return,
    };
    if let (Some(min), Some(max)) = (bounds.min, bounds.max)
        && min == max
    {
        let (code, bound, word, sign) = match len {
            l if l > max => ("too_big", "maximum", "big", "<="),
            l if l < min => ("too_small", "minimum", "small", ">="),
            _ => return,
        };
        let mut b = Map::new();
        b.insert("origin".into(), json!(origin));
        b.insert("code".into(), json!(code));
        b.insert(bound.into(), json!(max));
        b.insert("inclusive".into(), json!(true));
        b.insert("exact".into(), json!(true));
        let message = format!("Too {word}: expected {origin} to have {sign}{max} {unit}");
        issues.push(Issue::new(Value::Object(b), message, true));
        return;
    }
    if let Some(min) = bounds.min.filter(|m| len < *m) {
        issues.push(Issue::new(
            json!({ "origin": origin, "code": "too_small", "minimum": min, "inclusive": true }),
            format!("Too small: expected {origin} to have >={min} {unit}"),
            true,
        ));
    }
    if let Some(max) = bounds.max.filter(|m| len > *m) {
        issues.push(Issue::new(
            json!({ "origin": origin, "code": "too_big", "maximum": max, "inclusive": true }),
            format!("Too big: expected {origin} to have <={max} {unit}"),
            true,
        ));
    }
}

fn enum_text(v: &Value) -> String {
    match v {
        Value::String(s) => format!("\"{s}\""),
        other => js::stringify(other),
    }
}

fn safe_url_issues(s: &str, issues: &mut Vec<Issue>) {
    match url::Url::parse(js::trim(s)) {
        Err(_) => {
            issues.push(Issue::new(json!({ "code": "invalid_format", "format": "url" }), "Invalid URL", true));
            let unparseable = "URL must be parseable";
            issues.push(Issue::new(
                json!({ "code": "custom", "message": unparseable, "fatal": true }),
                unparseable,
                false,
            ));
        }
        Ok(url) if matches!(url.scheme(), "javascript" | "data" | "vbscript") => {
            issues.push(Issue::custom("URL cannot use javascript:, data:, or vbscript: scheme"));
        }
        Ok(_) => {}
    }
}

fn unrecoverable(issues: &[Issue]) -> bool {
    issues.iter().any(|i| !i.recoverable)
}

impl Schema {
    fn of(kind: Kind) -> Self {
        Schema { kind, optional: false, nullable: false, default: None, refine: None }
    }
    pub fn any() -> Self {
        Self::of(Kind::Any).optional()
    }
    pub fn string() -> Self {
        Self::of(Kind::Str { trim: false, pattern: None, bounds: Bounds::default(), url: false })
    }
    pub fn url() -> Self {
        Self::of(Kind::Str { trim: false, pattern: None, bounds: Bounds::default(), url: true })
    }
    pub fn safe_url() -> Self {
        Self::of(Kind::SafeUrl)
    }
    pub fn optional_safe_url() -> Self {
        Self::of(Kind::OptionalSafeUrl).optional()
    }
    pub fn number() -> Self {
        Self::of(Kind::Num { int: false, over: None, min: None, max: None })
    }
    pub fn int() -> Self {
        Self::of(Kind::Num { int: true, over: None, min: None, max: None })
    }
    pub fn boolean() -> Self {
        Self::of(Kind::Bool)
    }
    pub fn literal(s: &str) -> Self {
        Self::of(Kind::Enum(vec![json!(s)]))
    }
    pub fn array(item: Schema) -> Self {
        Self::of(Kind::Arr { item: Box::new(item), bounds: Bounds::default() })
    }
    pub fn record(value: Schema) -> Self {
        Self::of(Kind::Record(Box::new(value)))
    }
    pub fn any_object() -> Self {
        Self::of(Kind::AnyObject)
    }
    pub fn union(options: Vec<Schema>) -> Self {
        Self::of(Kind::Union(options))
    }
    pub fn object<const N: usize>(extra: Extra, fields: [(&str, Schema); N]) -> Self {
        Self::of(Kind::Obj { fields: fields.into_iter().map(|(k, s)| (k.to_owned(), s)).collect(), extra })
    }
    pub fn optional(mut self) -> Self {
        self.optional = true;
        self
    }
    pub fn refine(mut self, rule: Refine) -> Self {
        self.refine = Some(rule);
        self
    }

    /// Compiles a JSON Schema from `resources/tools.json`. Panics on constructs this server does
    /// not use, so a bad catalog fails at startup (and in tests), never at request time.
    pub fn from_json(s: &Value) -> Self {
        let float = |key: &str| s.get(key).and_then(Value::as_f64);
        let count = |key: &str| s.get(key).and_then(Value::as_u64);
        let mut schema = if let Some(options) = s.get("anyOf").and_then(Value::as_array) {
            match &options[..] {
                [inner, null] if null.get("type") == Some(&json!("null")) => {
                    let mut inner = Self::from_json(inner);
                    inner.nullable = true;
                    inner
                }
                _ => Self::union(options.iter().map(Self::from_json).collect()),
            }
        } else if let Some(values) = s.get("enum").and_then(Value::as_array) {
            Self::of(Kind::Enum(values.clone()))
        } else {
            Self::of(match s.get("type").and_then(Value::as_str) {
                None => Kind::Any,
                Some("string") => {
                    let pattern = if s.get("format") == Some(&json!("date-time")) {
                        let shown = format!("/{DATETIME}/");
                        Some(Pattern { regex: compile(DATETIME), shown, format: "datetime", message: None })
                    } else {
                        s.get("pattern").and_then(Value::as_str).map(|p| {
                            let flags = s.get("x-patternFlags").and_then(Value::as_str).unwrap_or("");
                            let inline = if flags.contains('i') { format!("(?i){p}") } else { p.to_owned() };
                            let message = s.get("x-patternMessage").and_then(Value::as_str).map(str::to_owned);
                            Pattern {
                                regex: compile(&inline),
                                shown: format!("/{p}/{flags}"),
                                format: "regex",
                                message,
                            }
                        })
                    };
                    Kind::Str {
                        trim: s.get("x-trim").is_some(),
                        pattern: pattern.map(Box::new),
                        bounds: Bounds { min: count("minLength"), max: count("maxLength") },
                        url: false,
                    }
                }
                Some(t @ ("number" | "integer")) => {
                    let int = t == "integer";
                    // The advertised ±(2^53-1) limits of integers are part of the integer check itself.
                    let bound = |key: &str| float(key).filter(|n| !(int && n.abs() == js::MAX_SAFE_INTEGER));
                    Kind::Num {
                        int,
                        over: bound("exclusiveMinimum").or(bound("x-exclusiveMinimum")),
                        min: bound("minimum"),
                        max: bound("maximum"),
                    }
                }
                Some("boolean") => Kind::Bool,
                Some("array") => Kind::Arr {
                    item: Box::new(Self::from_json(&s["items"])),
                    bounds: Bounds { min: count("minItems"), max: count("maxItems") },
                },
                Some("object") => {
                    let required: Vec<_> =
                        s["required"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                    let fields = s["properties"].as_object().into_iter().flatten().map(|(key, field)| {
                        let mut field = Self::from_json(field);
                        field.optional |= !required.contains(&&**key);
                        (key.clone(), field)
                    });
                    let extra = match s.get("additionalProperties") {
                        None => Extra::Strip,
                        Some(Value::Bool(false)) => Extra::Reject,
                        Some(_) => Extra::Keep,
                    };
                    Kind::Obj { fields: fields.collect(), extra }
                }
                Some(other) => panic!("unsupported schema type {other}"),
            })
        };
        schema.default = s.get("default").cloned();
        schema.refine = s.get("x-refine").and_then(Value::as_str).map(|name| match name {
            "exactlyOneCredential" => Refine::ExactlyOneCredential,
            "signedTxMatchesPaymentMethod" => Refine::SignedTxMatchesPaymentMethod,
            "atLeastOneUpdateField" => Refine::AtLeastOneUpdateField,
            "epochSeconds" => Refine::EpochSeconds,
            other => panic!("unknown x-refine {other}"),
        });
        schema
    }

    pub fn is_valid(&self, v: Option<&Value>) -> bool {
        let mut issues = vec![];
        self.check(v, &mut issues);
        issues.is_empty()
    }

    /// Validates and returns the parsed value: trimmed, defaulted, in schema key order.
    pub fn parse(&self, v: Option<Value>) -> Result<Value, Vec<Issue>> {
        self.validate(v.as_ref())?;
        Ok(self.apply(v).unwrap_or(Value::Null))
    }

    pub fn validate(&self, v: Option<&Value>) -> Result<(), Vec<Issue>> {
        let mut issues = vec![];
        self.check(v, &mut issues);
        if issues.is_empty() { Ok(()) } else { Err(issues) }
    }

    fn check(&self, v: Option<&Value>, out: &mut Vec<Issue>) {
        match v {
            None if self.optional || self.default.is_some() => return,
            Some(Value::Null) if self.nullable => return,
            _ => {}
        }
        let start = out.len();
        self.check_kind(v, out);
        if let (Some(rule), Some(v)) = (self.refine, v)
            && !unrecoverable(&out[start..])
        {
            out.extend(rule.check(v));
        }
    }

    fn check_kind(&self, v: Option<&Value>, out: &mut Vec<Issue>) {
        match &self.kind {
            Kind::Any => {}
            Kind::Str { trim, pattern, bounds, url } => {
                let Some(Value::String(s)) = v else {
                    out.push(Issue::wrong_type("string", v));
                    if let Some(v) = v {
                        length_issues(v, None, bounds, out);
                    }
                    return;
                };
                let text = if *trim { js::trim(s) } else { s };
                if *url && url::Url::parse(js::trim(s)).is_err() {
                    out.push(Issue::new(json!({ "code": "invalid_format", "format": "url" }), "Invalid URL", true));
                }
                if let Some(p) = pattern.as_ref().filter(|p| !p.regex.is_match(text)) {
                    let message = p.message.clone().unwrap_or_else(|| match p.format {
                        "datetime" => "Invalid ISO datetime".into(),
                        _ => format!("Invalid string: must match pattern {}", p.shown),
                    });
                    out.push(Issue::new(
                        json!({ "origin": "string", "code": "invalid_format", "format": p.format, "pattern": p.shown }),
                        message,
                        true,
                    ));
                }
                if bounds.min.is_some() || bounds.max.is_some() {
                    length_issues(v.unwrap_or(&Value::Null), Some(text), bounds, out);
                }
            }
            Kind::SafeUrl => match v {
                Some(Value::String(s)) => safe_url_issues(s, out),
                _ => out.push(Issue::wrong_type("string", v)),
            },
            Kind::OptionalSafeUrl => {
                let mut first = vec![];
                match v {
                    Some(Value::String(s)) if s.is_empty() => return,
                    Some(Value::String(s)) => safe_url_issues(s, &mut first),
                    _ => first.push(Issue::wrong_type("string", v)),
                }
                if unrecoverable(&first) {
                    let empty = json!([{ "code": "invalid_value", "values": [""], "path": [], "message": "Invalid input: expected \"\"" }]);
                    let first: Value = first.into_iter().map(Issue::into_value).collect();
                    out.push(Issue::new(
                        json!({ "code": "invalid_union", "errors": [first, empty] }),
                        "Invalid input",
                        false,
                    ));
                } else {
                    out.extend(first);
                }
            }
            Kind::Num { int, over, min, max } => {
                let Some(n) = v.and_then(Value::as_f64) else {
                    return out.push(Issue::wrong_type("number", v));
                };
                if *int && n.fract() != 0.0 {
                    return out.push(Issue::new(
                        json!({ "expected": "int", "format": "safeint", "code": "invalid_type" }),
                        "Invalid input: expected int, received number",
                        false,
                    ));
                }
                if *int && !is_safe_int(n) {
                    let note = "Integers must be within the safe integer range.";
                    let limit = js::MAX_SAFE_INTEGER as i64;
                    out.push(if n > 0.0 {
                        Issue::new(
                            json!({ "code": "too_big", "maximum": limit, "note": note, "origin": "int", "inclusive": true }),
                            format!("Too big: expected int to be <={limit}"),
                            true,
                        )
                    } else {
                        Issue::new(
                            json!({ "code": "too_small", "minimum": -limit, "note": note, "origin": "int", "inclusive": true }),
                            format!("Too small: expected int to be >=-{limit}"),
                            true,
                        )
                    });
                }
                for (bound, inclusive) in [(over, false), (min, true)] {
                    let Some(b) = bound.filter(|b| if inclusive { n < *b } else { n <= *b }) else { continue };
                    out.push(Issue::new(
                        json!({ "origin": "number", "code": "too_small", "minimum": b, "inclusive": inclusive }),
                        format!(
                            "Too small: expected number to be >{}{}",
                            if inclusive { "=" } else { "" },
                            js::f64_text(b)
                        ),
                        true,
                    ));
                }
                if let Some(b) = max.filter(|b| n > *b) {
                    out.push(Issue::new(
                        json!({ "origin": "number", "code": "too_big", "maximum": b, "inclusive": true }),
                        format!("Too big: expected number to be <={}", js::f64_text(b)),
                        true,
                    ));
                }
            }
            Kind::Bool => {
                if !matches!(v, Some(Value::Bool(_))) {
                    out.push(Issue::wrong_type("boolean", v));
                }
            }
            Kind::Enum(values) => {
                if v.is_some_and(|v| values.contains(v)) {
                    return;
                }
                let names: Vec<_> = values.iter().map(enum_text).collect();
                let message = match &names[..] {
                    [one] => format!("Invalid input: expected {one}"),
                    _ => format!("Invalid option: expected one of {}", names.join("|")),
                };
                out.push(Issue::new(json!({ "code": "invalid_value", "values": values }), message, false));
            }
            Kind::Arr { item, bounds } => {
                let Some(Value::Array(items)) = v else {
                    out.push(Issue::wrong_type("array", v));
                    if let Some(v) = v {
                        length_issues(v, None, bounds, out);
                    }
                    return;
                };
                for (i, element) in items.iter().enumerate() {
                    let start = out.len();
                    item.check(Some(element), out);
                    out[start..].iter_mut().for_each(|issue| issue.path.push(Seg::Index(i)));
                }
                if bounds.min.is_some() || bounds.max.is_some() {
                    length_issues(v.unwrap_or(&Value::Null), None, bounds, out);
                }
            }
            Kind::Obj { fields, extra } => {
                let Some(Value::Object(map)) = v else {
                    return out.push(Issue::wrong_type("object", v));
                };
                for (key, field) in fields {
                    let start = out.len();
                    field.check(map.get(key), out);
                    out[start..].iter_mut().for_each(|issue| issue.path.push(Seg::Key(key.clone())));
                }
                if *extra == Extra::Reject {
                    let unknown: Vec<_> = map.keys().filter(|k| !fields.iter().any(|(f, _)| f == *k)).collect();
                    if !unknown.is_empty() {
                        let names: Vec<_> = unknown.iter().map(|k| format!("\"{k}\"")).collect();
                        let message = format!(
                            "Unrecognized key{}: {}",
                            if unknown.len() > 1 { "s" } else { "" },
                            names.join(", ")
                        );
                        out.push(Issue::new(json!({ "code": "unrecognized_keys", "keys": unknown }), message, false));
                    }
                }
            }
            Kind::AnyObject => {
                if !matches!(v, Some(Value::Object(_) | Value::Array(_))) {
                    out.push(Issue::custom("Invalid input"));
                }
            }
            Kind::Record(value) => {
                let Some(Value::Object(map)) = v else {
                    return out.push(Issue::wrong_type("record", v));
                };
                for (key, entry) in map {
                    let start = out.len();
                    value.check(Some(entry), out);
                    out[start..].iter_mut().for_each(|issue| issue.path.push(Seg::Key(key.clone())));
                }
            }
            Kind::Union(options) => {
                let mut failures = Vec::with_capacity(options.len());
                for option in options {
                    let mut issues = vec![];
                    option.check(v, &mut issues);
                    if issues.is_empty() {
                        return;
                    }
                    failures.push(issues);
                }
                let mut soft = failures.iter().enumerate().filter(|(_, f)| !unrecoverable(f)).map(|(i, _)| i);
                if let (Some(only), None) = (soft.next(), soft.next()) {
                    return out.append(&mut failures[only]);
                }
                let errors: Vec<Value> =
                    failures.into_iter().map(|f| f.into_iter().map(Issue::into_value).collect()).collect();
                out.push(Issue::new(json!({ "code": "invalid_union", "errors": errors }), "Invalid input", false));
            }
        }
    }

    /// Output of a successful parse. Only called on valid input.
    fn apply(&self, v: Option<Value>) -> Option<Value> {
        let Some(v) = v else { return self.default.clone() };
        Some(match (&self.kind, v) {
            (Kind::Str { trim, url, .. }, Value::String(s)) if *trim || *url => Value::String(js::trim(&s).to_owned()),
            (Kind::SafeUrl, Value::String(s)) => Value::String(js::trim(&s).to_owned()),
            (Kind::OptionalSafeUrl, Value::String(s)) => {
                return (!s.is_empty()).then(|| Value::String(js::trim(&s).to_owned()));
            }
            (Kind::Arr { item, .. }, Value::Array(items)) => {
                items.into_iter().map(|i| item.apply(Some(i)).unwrap_or(Value::Null)).collect()
            }
            (Kind::Obj { fields, extra }, Value::Object(mut map)) => {
                let mut out = Map::with_capacity(map.len());
                for (key, field) in fields {
                    if let Some(value) = field.apply(map.get_mut(key).map(Value::take)) {
                        out.insert(key.clone(), value);
                    }
                }
                if *extra == Extra::Keep {
                    for (key, value) in map {
                        if !fields.iter().any(|(f, _)| *f == key) {
                            out.insert(key, value);
                        }
                    }
                }
                Value::Object(out)
            }
            (_, v) => v,
        })
    }
}

impl Refine {
    fn check(self, v: &Value) -> Option<Issue> {
        let filled = |key: &str| v[key].as_str().is_some_and(|s| !js::trim(s).is_empty());
        match self {
            Refine::ExactlyOneCredential => (filled("apiKey") == filled("signature")).then(|| {
                Issue::custom(
                    "Login requires exactly one of `apiKey` or `signature` (cannot be both, cannot be neither).",
                )
            }),
            Refine::SignedTxMatchesPaymentMethod => {
                let message = match (v["paymentMethod"] == "onchain", v.get("paymentSignedTx").is_some()) {
                    (true, false) => "`paymentSignedTx` is required when `paymentMethod` is `onchain`.",
                    (false, true) => "`paymentSignedTx` is only applicable when `paymentMethod` is `onchain`.",
                    _ => return None,
                };
                Some(Issue::custom(message).at("paymentSignedTx"))
            }
            Refine::AtLeastOneUpdateField => (v.get("receiver").is_none() && v.get("newPrice").is_none())
                .then(|| Issue::custom("Provide at least one update field: `receiver` or `newPrice`.").at("receiver")),
            Refine::EpochSeconds => (v.as_f64()? > 1e11).then(|| {
                Issue::custom("Milliseconds are not accepted; use Unix epoch seconds (UTC), e.g. now + 86400.")
            }),
            Refine::ParseableUrl => {
                url::Url::parse(v.as_str()?).is_err().then(|| Issue::custom("redirect_uri must be a valid URL"))
            }
        }
    }
}
