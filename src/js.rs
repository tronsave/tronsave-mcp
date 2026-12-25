//! JavaScript-compatible text output. Clients, TronSave and the stored Redis records all expect the
//! exact bytes `JSON.stringify`, `encodeURIComponent` and `Date.toISOString` produce.
use serde::Serialize;
use serde_json::{
    Map, Number, Value,
    ser::{CompactFormatter, Formatter, PrettyFormatter, Serializer},
};
use std::io;

pub const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// `String(n)` for a finite double.
pub fn f64_text(n: f64) -> String {
    ryu_js::Buffer::new().format(n).to_owned()
}

pub fn number_text(n: &Number) -> String {
    match (n.as_i64(), n.as_u64()) {
        (Some(i), _) if i.unsigned_abs() <= MAX_SAFE_INTEGER as u64 => i.to_string(),
        (_, Some(u)) if u <= MAX_SAFE_INTEGER as u64 => u.to_string(),
        _ => f64_text(n.as_f64().unwrap_or(f64::NAN)),
    }
}

/// Every JSON number is a double in JavaScript, so `62.0` prints as `62` and large integers round.
struct JsNumbers<F>(F);

impl<F: Formatter> Formatter for JsNumbers<F> {
    fn write_i64<W: ?Sized + io::Write>(&mut self, w: &mut W, v: i64) -> io::Result<()> {
        if v.unsigned_abs() > MAX_SAFE_INTEGER as u64 {
            return self.write_f64(w, v as f64);
        }
        self.0.write_i64(w, v)
    }
    fn write_u64<W: ?Sized + io::Write>(&mut self, w: &mut W, v: u64) -> io::Result<()> {
        if v > MAX_SAFE_INTEGER as u64 {
            return self.write_f64(w, v as f64);
        }
        self.0.write_u64(w, v)
    }
    fn write_f64<W: ?Sized + io::Write>(&mut self, w: &mut W, v: f64) -> io::Result<()> {
        w.write_all(ryu_js::Buffer::new().format(v).as_bytes())
    }
    fn begin_array<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_array(w)
    }
    fn end_array<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_array(w)
    }
    fn begin_array_value<W: ?Sized + io::Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        self.0.begin_array_value(w, first)
    }
    fn end_array_value<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_array_value(w)
    }
    fn begin_object<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_object(w)
    }
    fn end_object<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_object(w)
    }
    fn begin_object_key<W: ?Sized + io::Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        self.0.begin_object_key(w, first)
    }
    fn begin_object_value<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_object_value(w)
    }
    fn end_object_value<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_object_value(w)
    }
}

fn write<T: Serialize + ?Sized, F: Formatter>(value: &T, formatter: F) -> String {
    let mut out = Vec::with_capacity(256);
    value.serialize(&mut Serializer::with_formatter(&mut out, formatter)).expect("JSON values always serialize");
    String::from_utf8(out).expect("JSON output is UTF-8")
}

/// `JSON.stringify(value)`
pub fn stringify<T: Serialize + ?Sized>(value: &T) -> String {
    write(value, JsNumbers(CompactFormatter))
}

/// `JSON.stringify(value, null, 2)`
pub fn stringify_pretty<T: Serialize + ?Sized>(value: &T) -> String {
    write(value, JsNumbers(PrettyFormatter::with_indent(b"  ")))
}

fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
    )
}

/// `String.prototype.trim`
pub fn trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}

/// Strips a case-insensitive `prefix` followed by at least one space (`/^prefix\s+/i`).
pub fn strip_scheme<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    let rest = &s[prefix.len()..];
    let stripped = rest.trim_start_matches(is_js_space);
    (head.eq_ignore_ascii_case(prefix) && stripped.len() < rest.len()).then_some(stripped)
}

/// First `max` UTF-16 code units (`String.prototype.slice(0, max)`).
pub fn head(s: &str, max: usize) -> &str {
    let mut units = 0;
    for (at, c) in s.char_indices() {
        units += c.len_utf16();
        if units > max {
            return &s[..at];
        }
    }
    s
}

pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `new Date(ms).toISOString()`; `None` where JavaScript throws a RangeError.
pub fn iso_from_ms(ms: f64) -> Option<String> {
    if !ms.is_finite() || ms.abs() > 8.64e15 {
        return None;
    }
    let ms = ms.trunc() as i64;
    let (days, rest) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let year = match year {
        0..=9999 => format!("{year:04}"),
        y if y < 0 => format!("-{:06}", -y),
        y => format!("+{y:06}"),
    };
    let (h, m, s, milli) = (rest / 3_600_000, rest / 60_000 % 60, rest / 1000 % 60, rest % 1000);
    Some(format!("{year}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}.{milli:03}Z"))
}

pub fn iso_from_unix(seconds: i64) -> String {
    iso_from_ms(seconds as f64 * 1000.0).unwrap_or_default()
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

pub fn now_unix() -> i64 {
    (now_ms() / 1000) as i64
}

/// Builds an object from the entries that are present (`undefined` fields disappear in JSON).
pub fn object<const N: usize>(entries: [(&str, Option<Value>); N]) -> Value {
    Value::Object(entries.into_iter().filter_map(|(k, v)| Some((k.to_owned(), v?))).collect::<Map<_, _>>())
}

/// `value ?? null` lookup that treats a missing key and `null` alike.
pub fn get<'a>(value: &'a Value, path: &[&str]) -> Option<&'a Value> {
    path.iter().try_fold(value, |v, key| v.get(key)).filter(|v| !v.is_null())
}

/// Like [`get`], but moves the value out.
pub fn take(value: &mut Value, path: &[&str]) -> Option<Value> {
    let found = path.iter().try_fold(value, |v, key| v.get_mut(key))?;
    (!found.is_null()).then(|| found.take())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numbers_print_like_javascript() {
        let v: Value = serde_json::from_str("[62.0,1e21,1e-7,9007199254740993,-0.0,0.1,2e20]").unwrap();
        assert_eq!(stringify(&v), "[62,1e+21,1e-7,9007199254740992,0,0.1,200000000000000000000]");
    }

    #[test]
    fn pretty_matches_json_stringify_indent() {
        assert_eq!(stringify_pretty(&json!([{"a": [], "b": 1}])), "[\n  {\n    \"a\": [],\n    \"b\": 1\n  }\n]");
    }

    #[test]
    fn dates() {
        assert_eq!(iso_from_ms(1_717_509_290_123.9).unwrap(), "2024-06-04T13:54:50.123Z");
        assert_eq!(iso_from_ms(-1.0).unwrap(), "1969-12-31T23:59:59.999Z");
        assert_eq!(iso_from_ms(8.64e15).unwrap(), "+275760-09-13T00:00:00.000Z");
        assert!(iso_from_ms(9e15).is_none());
    }

    #[test]
    fn text_helpers() {
        assert_eq!(trim("\u{feff} a \u{a0}"), "a");
        assert_eq!(strip_scheme("bearer  x", "Bearer"), Some("x"));
        assert_eq!(strip_scheme("bearerx", "Bearer"), None);
        assert_eq!(head("a😀b", 2), "a");
        assert_eq!(encode_uri_component("a/b c'é"), "a%2Fb%20c'%C3%A9");
    }
}
