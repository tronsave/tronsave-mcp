//! Legacy HTTP+SSE transport (`GET /sse`, `POST /messages`) for clients older than Streamable HTTP.
//! Streams live in this process and always use mainnet.
use super::reply::Reply;
use super::{Request, network_of};
use crate::app::App;
use crate::auth::AuthHeaders;
use crate::config::Network;
use crate::error::{Error, Result};
use crate::mcp::{Message, classify, respond};
use crate::tools::Ctx;
use crate::{crypto, log};
use bytes::Bytes;
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Streams of one kind open at once, so they cannot use up the connections of everybody else.
const MAX_STREAMS: usize = 4_096;
/// The same for one client address. Hosted clients open many from few addresses.
const MAX_STREAMS_PER_CLIENT: usize = 1_024;

struct Stream {
    client: String,
    events: mpsc::Sender<Bytes>,
    opened: Instant,
    /// Sent when the server ends the stream.
    farewell: Option<Bytes>,
}

impl Stream {
    fn close(&mut self) {
        self.farewell.take().map(|event| self.events.try_send(event));
    }
}

/// Open streams by session id. Removing an entry ends its stream.
#[derive(Default)]
pub struct Streams {
    open: Mutex<HashMap<String, Stream>>,
    /// Set at shutdown: a stream opened after that would hold it up.
    closing: AtomicBool,
}

impl Streams {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Stream>> {
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn close_all(&self) {
        self.closing.store(true, Ordering::SeqCst);
        self.lock().drain().for_each(|(_, mut stream)| stream.close());
    }

    /// Comment lines keep proxies from closing idle streams and reveal clients that are gone.
    pub fn ping(&self) {
        self.lock().retain(|_, stream| {
            // The last place stays free for the farewell.
            if stream.events.capacity() > 1 {
                return stream.events.try_send(Bytes::from_static(b": ping\n\n")).is_ok();
            }
            // A subscription carries nothing but pings, so its client stopped reading long ago.
            stream.farewell.is_none()
        });
    }

    /// Ends the streams of sessions that expired. Subscriptions have no session and stay open.
    pub fn close_older_than(&self, age: Duration) {
        self.lock().retain(|_, stream| stream.farewell.is_some() || stream.opened.elapsed() <= age);
    }
}

/// Forgets the stream when the client disconnects.
struct Closer {
    app: Arc<App>,
    id: String,
}

impl Drop for Closer {
    fn drop(&mut self) {
        self.app.streams.lock().remove(&self.id);
    }
}

fn event(name: &str, data: &str) -> Bytes {
    format!("event: {name}\ndata: {data}\n\n").into()
}

pub fn open(app: &Arc<App>, client: &str) -> Reply {
    let id = crypto::uuid_v4();
    let first = event("endpoint", &format!("/messages?sessionId={id}"));
    log::info("MCP legacy SSE stream opened", || json!({ "path": "/sse" }));
    start(app, client, id, first, None)
}

/// A stream of notifications that begins with one message and ends with another.
pub fn listen(app: &Arc<App>, client: &str, opened: &str, closed: &str) -> Reply {
    // The id only names the stream inside this process: nothing can be posted to it.
    let id = format!("listen:{}", crypto::uuid_v4());
    let reply = start(app, client, id, event("message", opened), Some(event("message", closed)));
    // nginx would otherwise hold events back.
    reply.with("x-accel-buffering", "no")
}

fn start(app: &Arc<App>, client: &str, id: String, first: Bytes, farewell: Option<Bytes>) -> Reply {
    let (events, receiver) = mpsc::channel(64);
    let _ = events.try_send(first);
    let mut streams = app.streams.lock();
    let same_kind = || streams.values().filter(|s| s.farewell.is_some() == farewell.is_some());
    let own = same_kind().filter(|s| s.client == client).count();
    if same_kind().count() >= MAX_STREAMS || own >= MAX_STREAMS_PER_CLIENT || app.streams.closing.load(Ordering::SeqCst)
    {
        return Reply::html(503, "Too many open streams").with("retry-after", "30");
    }
    streams.insert(id.clone(), Stream { client: client.to_owned(), events, opened: Instant::now(), farewell });
    drop(streams);
    Reply::events(receiver, Box::new(Closer { app: app.clone(), id }))
}

pub async fn message(app: &Arc<App>, request: &Request) -> Reply {
    match accept(app, request).await {
        Ok(reply) => reply,
        Err(e) => {
            log::error("MCP legacy SSE POST failed", || json!({ "error": e.to_string() }));
            Reply::html(500, "Internal server error")
        }
    }
}

async fn accept(app: &Arc<App>, request: &Request) -> Result<Reply> {
    let query = super::body::parse_form(request.query.as_deref().unwrap_or_default());
    let id = query["sessionId"].as_str().or(query["sessionId"][0].as_str()).unwrap_or_default();
    if id.is_empty() {
        return Ok(Reply::html(400, "Missing sessionId query parameter"));
    }
    let events = app.streams.lock().get(id).filter(|s| s.farewell.is_none()).map(|s| s.events.clone());
    let Some(events) = events else {
        return Ok(Reply::html(404, "No SSE session for this sessionId"));
    };
    // The stream id doubles as the login key, so `tronsave_login` works here too.
    let headers = AuthHeaders { session_id: Some(id.to_owned()), ..AuthHeaders::from_http(&request.headers) };
    let auth = app.detect(&headers, Network::Mainnet).await?;
    let Some(body) = &request.json else {
        let media = request.headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or_default();
        let media = media.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
        let problem = if media.is_empty() {
            "TypeError: argument string is required".to_owned()
        } else {
            format!("Error: Unsupported content-type: {media}")
        };
        return Ok(Reply::raw(400, "", problem));
    };
    let Some(kind) = classify(body) else {
        return Ok(Reply::raw(400, "", "Invalid message: [object Object]"));
    };
    if kind == Message::Request {
        let network = network_of(false);
        let ctx = Ctx {
            app: app.clone(),
            auth,
            network,
            session_id: headers.session_id,
            challenge: None,
            trace_parent: None,
        };
        // The place in the stream is taken before the work starts, so a client that does not read
        // its stream cannot pile up answers.
        let Ok(place) = events.try_reserve_owned() else {
            return Ok(Reply::html(429, "Too many unread answers on this stream"));
        };
        let body = body.clone();
        app.running.spawn(async move {
            let answer = respond(&ctx, body).await;
            place.send(event("message", &answer));
        });
    }
    Ok(Reply::raw(202, "", "Accepted"))
}

impl From<Error> for Reply {
    fn from(e: Error) -> Self {
        log::error("Request failed", || json!({ "error": e.to_string() }));
        Reply::error_page(500, "Internal Server Error")
    }
}
