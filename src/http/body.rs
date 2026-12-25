//! Request bodies: size limit, content encodings, JSON and form decoding.
use super::reply::Reply;
use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::HeaderMap;
use hyper::body::Incoming;
use serde_json::{Map, Value};
use std::io::Read;
use std::time::Duration;

/// Largest accepted JSON or form body.
pub const LIMIT: usize = 100 * 1024;
/// How much of an oversized body is read and discarded, so the client gets to see the answer.
const DRAIN_LIMIT: usize = 16 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(300);

pub struct RawBody {
    /// At most [`LIMIT`] + 1 bytes.
    bytes: Bytes,
    /// Bytes received in total.
    size: usize,
    present: bool,
}

/// `None` when the client vanished or stalled mid-body.
pub async fn read(headers: &HeaderMap, body: Incoming) -> Option<RawBody> {
    let present = headers.contains_key("content-length") || headers.contains_key("transfer-encoding");
    if !present {
        return Some(RawBody { bytes: Bytes::new(), size: 0, present });
    }
    tokio::time::timeout(TIMEOUT, collect(body)).await.ok().flatten()
}

async fn collect(mut body: Incoming) -> Option<RawBody> {
    let mut kept: Vec<u8> = Vec::new();
    let mut size = 0;
    while let Some(frame) = body.frame().await {
        let Ok(data) = frame.ok()?.into_data() else { continue };
        size += data.len();
        let room = (LIMIT + 1).saturating_sub(kept.len());
        kept.extend_from_slice(&data[..data.len().min(room)]);
        if size > DRAIN_LIMIT {
            break;
        }
    }
    Some(RawBody { bytes: kept.into(), size, present: true })
}

/// Media type and charset of the `Content-Type` header.
fn content_type(headers: &HeaderMap) -> Option<(String, Option<String>)> {
    let value = headers.get("content-type")?.to_str().ok()?;
    let mut parts = value.split(';');
    let media = parts.next()?.trim().to_ascii_lowercase();
    let charset = parts.find_map(|p| {
        let (name, value) = p.split_once('=')?;
        name.trim().eq_ignore_ascii_case("charset").then(|| value.trim().trim_matches('"').to_ascii_lowercase())
    });
    Some((media, charset))
}

fn too_large() -> Reply {
    Reply::error_page(413, "Payload Too Large")
}

impl RawBody {
    pub fn bytes(&self) -> &Bytes {
        &self.bytes
    }

    fn decoded(&self, headers: &HeaderMap, limit: usize) -> Result<Vec<u8>, Reply> {
        let encoding = headers.get("content-encoding").map_or("identity", |v| v.to_str().unwrap_or("?"));
        let encoding = encoding.trim().to_ascii_lowercase();
        if self.size > LIMIT || (encoding == "identity" && self.size > limit) {
            return Err(too_large());
        }
        let mut out = Vec::new();
        let cap = limit as u64 + 1;
        let read = match encoding.as_str() {
            "identity" => return Ok(self.bytes.to_vec()),
            "gzip" => flate2::read::GzDecoder::new(&self.bytes[..]).take(cap).read_to_end(&mut out),
            "deflate" => flate2::read::ZlibDecoder::new(&self.bytes[..]).take(cap).read_to_end(&mut out),
            "br" => brotli_decompressor::Decompressor::new(&self.bytes[..], 4096).take(cap).read_to_end(&mut out),
            _ => return Err(Reply::error_page(415, "Unsupported Media Type")),
        };
        if read.is_err() {
            return Err(Reply::error_page(400, "Bad Request"));
        }
        if out.len() > limit { Err(too_large()) } else { Ok(out) }
    }

    /// The parsed body of a JSON request, `None` for other content types.
    pub fn json(&self, headers: &HeaderMap) -> Result<Option<Value>, Reply> {
        let Some((media, charset)) = content_type(headers).filter(|_| self.present) else { return Ok(None) };
        if media != "application/json" {
            return Ok(None);
        }
        if charset.is_some_and(|c| c != "utf-8" && c != "utf8") {
            return Err(Reply::error_page(415, "Unsupported Media Type"));
        }
        let bytes = self.decoded(headers, LIMIT)?;
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        if bytes.is_empty() {
            return Ok(Some(Value::Object(Map::new())));
        }
        let first = bytes.iter().find(|b| !b" \t\r\n".contains(b));
        let text = String::from_utf8_lossy(bytes);
        match first {
            Some(b'{' | b'[') => serde_json::from_str(&text).ok(),
            _ => None,
        }
        .map(Some)
        .ok_or_else(|| Reply::error_page(400, "Bad Request"))
    }

    /// The parsed body of a form request, `None` for other content types.
    pub fn form(&self, headers: &HeaderMap, limit: usize) -> Result<Option<Value>, Reply> {
        let Some((media, charset)) = content_type(headers).filter(|_| self.present) else { return Ok(None) };
        if media != "application/x-www-form-urlencoded" {
            return Ok(None);
        }
        if charset.is_some_and(|c| c != "utf-8" && c != "iso-8859-1") {
            return Err(Reply::error_page(415, "Unsupported Media Type"));
        }
        let bytes = self.decoded(headers, limit)?;
        let text = String::from_utf8_lossy(&bytes);
        if text.split('&').count() > 1000 {
            return Err(too_large());
        }
        Ok(Some(parse_form(&text)))
    }
}

fn percent_decode(text: &str) -> String {
    let spaced = text.replace('+', " ");
    let bytes = spaced.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escape = (bytes[i] == b'%')
            .then(|| spaced.get(i + 1..i + 3))
            .flatten()
            .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        out.push(escape.unwrap_or(bytes[i]));
        i += if escape.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Repeated names become arrays, so a duplicated parameter fails validation.
pub fn parse_form(text: &str) -> Value {
    let mut map = Map::new();
    for pair in text.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = Value::String(percent_decode(value));
        match map.entry(percent_decode(key)) {
            serde_json::map::Entry::Vacant(slot) => drop(slot.insert(value)),
            serde_json::map::Entry::Occupied(mut slot) => match slot.get_mut() {
                Value::Array(all) => all.push(value),
                first => *first = Value::Array(vec![first.take(), value]),
            },
        }
    }
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn forms() {
        assert_eq!(
            parse_form("a=1+2&b=%C3%A9&a=x&a=y&c&&d=%zz"),
            json!({"a": ["1 2", "x", "y"], "b": "é", "c": "", "d": "%zz"})
        );
    }
}
