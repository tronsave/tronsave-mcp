//! Everything the server shares between requests.
use crate::catalog::Catalog;
use crate::config::{Config, Transport};
use crate::error::Result;
use crate::http::Limits;
use crate::http::sse::Streams;
use crate::log;
use crate::mcp::Server;
use crate::metrics::Metrics;
use crate::oauth::document::Fetches;
use crate::store::{Store, is_memory_url};
use crate::upstream::Upstream;
use serde_json::json;
use std::sync::Arc;
use std::time::Instant;
use tokio_util::task::TaskTracker;

pub struct App {
    pub config: Config,
    pub store: Store,
    pub upstream: Upstream,
    pub catalog: Catalog,
    pub server: Server,
    pub metrics: Metrics,
    pub limits: Limits,
    pub streams: Streams,
    pub fetches: Fetches,
    /// Requests being answered, which may outlive the connection they came from.
    pub running: TaskTracker,
    pub started: Instant,
}

impl App {
    pub fn new(config: Config) -> Result<Arc<Self>> {
        // stdio serves one client, so the in-process store is expected there.
        if is_memory_url(&config.redis_url) && config.transport == Transport::Http {
            log::warn(
                "REDIS_URL=memory: sessions and OAuth tokens live in this process only (single instance, lost on restart)",
                || json!({}),
            );
        }
        let catalog = Catalog::load();
        Ok(Arc::new(App {
            store: Store::open(&config.redis_url)?,
            upstream: Upstream::new(&config),
            server: Server::new(&config, &catalog.entries),
            catalog,
            metrics: Metrics::default(),
            limits: Limits::default(),
            streams: Streams::default(),
            fetches: Fetches::default(),
            running: TaskTracker::new(),
            started: Instant::now(),
            config,
        }))
    }
}
