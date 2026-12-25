//! HTTP responses with the headers, validators and error pages clients have always received.
use crate::js;
use base64::Engine;
use bytes::Bytes;
use hyper::body::{Body as HttpBody, Frame, SizeHint};
use hyper::header::{HeaderMap, HeaderName, HeaderValue};
use hyper::{Method, Response, StatusCode};
use serde::Serialize;
use sha1::{Digest, Sha1};
use std::convert::Infallible;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::sync::mpsc;

/// A complete body, or a stream of server-sent events that ends when its sender is dropped.
pub enum Body {
    Full(Bytes),
    /// The second field runs its destructor when the client disconnects.
    Events(mpsc::Receiver<Bytes>, Box<dyn Send>),
}

impl HttpBody for Body {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        match self.get_mut() {
            Body::Full(bytes) if bytes.is_empty() => Poll::Ready(None),
            Body::Full(bytes) => Poll::Ready(Some(Ok(Frame::data(std::mem::take(bytes))))),
            Body::Events(events, _) => events.poll_recv(cx).map(|event| event.map(|e| Ok(Frame::data(e)))),
        }
    }

    fn is_end_stream(&self) -> bool {
        matches!(self, Body::Full(bytes) if bytes.is_empty())
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Body::Full(bytes) => SizeHint::with_exact(bytes.len() as u64),
            Body::Events(..) => SizeHint::default(),
        }
    }
}

pub struct Reply {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Body,
    /// Whether the response carries an `ETag` and answers `If-None-Match`.
    validated: bool,
    redirect: Option<String>,
}

/// `W/"<length in hex>-<27 characters of base64 SHA-1>"`
fn etag(body: &[u8]) -> String {
    let hash = base64::engine::general_purpose::STANDARD.encode(Sha1::digest(body));
    format!("W/\"{:x}-{}\"", body.len(), &hash[..27])
}

fn fresh(request: &HeaderMap, etag: &str) -> bool {
    let text = |name: &str| request.get(name).and_then(|v| v.to_str().ok());
    let Some(wanted) = text("if-none-match") else { return false };
    if text("cache-control").is_some_and(|c| c.split(',').any(|d| d.trim() == "no-cache")) {
        return false;
    }
    let bare = |tag: &str| tag.trim().trim_start_matches("W/").to_owned();
    wanted.trim() == "*" || wanted.split(',').any(|tag| bare(tag) == bare(etag))
}

/// Whether the client prefers HTML over plain text; `None` when it accepts neither.
fn prefers_html(accept: Option<&str>) -> Option<bool> {
    let Some(accept) = accept else { return Some(false) };
    let rank = |subtype: &str| {
        accept
            .split(',')
            .enumerate()
            .filter_map(|(order, item)| {
                let mut parts = item.split(';').map(str::trim);
                let specificity = match parts.next()?.to_ascii_lowercase().split_once('/')? {
                    ("*", "*") => 0,
                    ("text", "*") => 2,
                    ("text", s) if s == subtype => 6,
                    _ => return None,
                };
                let quality = parts.find_map(|p| p.strip_prefix("q=")).and_then(|q| q.parse().ok()).unwrap_or(1.0);
                Some((specificity, quality, order))
            })
            // The most specific range decides the quality of a type.
            .max_by_key(|(specificity, _, order)| (*specificity, std::cmp::Reverse(*order)))
            .filter(|(_, quality, _): &(i32, f64, usize)| *quality > 0.0)
    };
    match (rank("plain"), rank("html")) {
        (None, None) => None,
        (Some(_), None) => Some(false),
        (None, Some(_)) => Some(true),
        (Some(text), Some(html)) => {
            let ahead = html.1.total_cmp(&text.1).then(html.0.cmp(&text.0)).then(text.2.cmp(&html.2));
            Some(ahead.is_gt())
        }
    }
}

impl Reply {
    fn new(status: u16, content_type: &str, body: impl Into<Bytes>, validated: bool) -> Self {
        let reply = Reply {
            status,
            headers: HeaderMap::with_capacity(8),
            body: Body::Full(body.into()),
            validated,
            redirect: None,
        };
        if content_type.is_empty() { reply } else { reply.with("content-type", content_type) }
    }

    pub fn json<T: Serialize + ?Sized>(status: u16, value: &T) -> Self {
        Self::new(status, "application/json; charset=utf-8", js::stringify(value), true)
    }

    pub fn text(status: u16, content_type: &str, body: impl Into<Bytes>) -> Self {
        Self::new(status, content_type, body, true)
    }

    pub fn plain(status: u16, body: &'static str) -> Self {
        Self::text(status, "text/plain; charset=utf-8", body)
    }

    pub fn html(status: u16, body: &'static str) -> Self {
        Self::text(status, "text/html; charset=utf-8", body)
    }

    /// Without validators; an empty content type sends none.
    pub fn raw(status: u16, content_type: &str, body: impl Into<Bytes>) -> Self {
        Self::new(status, content_type, body, false)
    }

    /// A browser-readable error page.
    pub fn error_page(status: u16, message: &str) -> Self {
        let message = crate::oauth::page::escape_html(message);
        let html = format!(
            "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>Error</title>\n</head>\n<body>\n<pre>{message}</pre>\n</body>\n</html>\n"
        );
        Self::raw(status, "text/html; charset=utf-8", html)
            .with("content-security-policy", "default-src 'none'")
            .with("x-content-type-options", "nosniff")
    }

    pub fn redirect(url: &str) -> Self {
        let mut reply = Self::new(302, "", "", false).with("location", url).with("vary", "Accept");
        reply.redirect = Some(url.to_owned());
        reply
    }

    pub fn events(events: mpsc::Receiver<Bytes>, on_close: Box<dyn Send>) -> Self {
        let mut reply = Self::raw(200, "text/event-stream", "").with("cache-control", "no-cache, no-transform");
        reply.body = Body::Events(events, on_close);
        reply
    }

    pub fn with(mut self, name: &'static str, value: &str) -> Self {
        // Values built from user input were already encoded; drop one that still is not valid.
        if let Ok(value) = HeaderValue::from_bytes(value.as_bytes()) {
            self.headers.insert(HeaderName::from_static(name), value);
        }
        self
    }

    pub fn finish(mut self, method: &Method, request: &HeaderMap) -> Response<Body> {
        if let Some(url) = self.redirect.take() {
            let accept = request.get("accept").and_then(|v| v.to_str().ok());
            let (content_type, body) = match prefers_html(accept) {
                Some(true) => {
                    let url = crate::oauth::page::escape_html(&url);
                    let body = format!(
                        "<!DOCTYPE html><head><title>Found</title></head><body><p>Found. Redirecting to {url}</p></body>"
                    );
                    ("text/html; charset=utf-8", body)
                }
                Some(false) => ("text/plain; charset=utf-8", format!("Found. Redirecting to {url}")),
                None => ("", String::new()),
            };
            self.body = Body::Full(body.into());
            if !content_type.is_empty() {
                self = self.with("content-type", content_type);
            }
        }
        if let (true, Body::Full(body)) = (self.validated, &self.body) {
            let tag = etag(body);
            let cacheable = matches!(*method, Method::GET | Method::HEAD) && (200..300).contains(&self.status);
            if cacheable && fresh(request, &tag) {
                self.status = 304;
                self.headers.remove("content-type");
                self.body = Body::Full(Bytes::new());
            }
            self = self.with("etag", &tag);
        }
        self = self.with("x-powered-by", "Express");
        let mut response = Response::new(self.body);
        *response.status_mut() = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        *response.headers_mut() = self.headers;
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiation() {
        assert_eq!(prefers_html(None), Some(false));
        assert_eq!(prefers_html(Some("*/*")), Some(false));
        assert_eq!(prefers_html(Some("text/html,application/xhtml+xml,*/*;q=0.8")), Some(true));
        assert_eq!(prefers_html(Some("application/json")), None);
        assert_eq!(prefers_html(Some("text/html;q=0, text/*")), Some(false));
    }

    #[test]
    fn validators() {
        assert_eq!(etag(b"{\"status\":\"ok\"}").len(), "W/\"f-".len() + 27 + 1);
        let mut h = HeaderMap::new();
        h.insert("if-none-match", HeaderValue::from_static("\"x\", \"f-1\""));
        assert!(fresh(&h, "W/\"f-1\"") && !fresh(&h, "W/\"f-2\""));
        h.insert("cache-control", HeaderValue::from_static("no-cache"));
        assert!(!fresh(&h, "W/\"f-1\""));
    }
}
