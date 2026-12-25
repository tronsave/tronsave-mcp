//! Key-value storage for sessions, verified credentials and OAuth records.
//!
//! `REDIS_URL=memory` selects a process-local store for stdio and single-instance trials.
use crate::error::{Error, Result};
use crate::js;
use redis::IntoConnectionInfo;
use redis::aio::{ConnectionManager, ConnectionManagerConfig};
use redis::{Cmd, FromRedisValue, Pipeline, RedisError};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub enum Store {
    Redis(ConnectionManager),
    Memory(Mutex<Memory>),
}

#[derive(Default)]
pub struct Memory {
    entries: HashMap<String, (String, Instant)>,
    writes: u32,
}

impl Memory {
    fn read(&mut self, key: &str) -> Option<&str> {
        if self.entries.get(key).is_some_and(|(_, expires)| *expires <= Instant::now()) {
            self.entries.remove(key);
        }
        self.entries.get(key).map(|(value, _)| value.as_str())
    }

    fn write(&mut self, key: &str, value: String, ttl: u64) {
        self.writes = self.writes.wrapping_add(1);
        if self.writes.is_multiple_of(1024) {
            let now = Instant::now();
            self.entries.retain(|_, (_, expires)| *expires > now);
        }
        self.entries.insert(key.to_owned(), (value, Instant::now() + Duration::from_secs(ttl)));
    }

    fn extend(&mut self, key: &str, ttl: u64) {
        if let Some((_, expires)) = self.entries.get_mut(key) {
            *expires = Instant::now() + Duration::from_secs(ttl);
        }
    }
}

fn failed(e: RedisError) -> Error {
    Error::Store(format!("Redis: {e}"))
}

/// The connection broke, as opposed to Redis answering with an error.
fn lost_connection(e: &RedisError) -> bool {
    !e.is_timeout() && (e.is_io_error() || e.is_connection_dropped() || e.is_unrecoverable_error())
}

/// Runs a command, once more if the connection turned out to be dead (e.g. Redis restarted).
async fn run<T: FromRedisValue>(redis: &ConnectionManager, cmd: &Cmd) -> Result<T> {
    let mut connection = redis.clone();
    match cmd.query_async(&mut connection).await {
        Err(e) if lost_connection(&e) => cmd.query_async(&mut connection).await.map_err(failed),
        other => other.map_err(failed),
    }
}

async fn run_all<T: FromRedisValue>(redis: &ConnectionManager, pipe: &Pipeline) -> Result<T> {
    let mut connection = redis.clone();
    match pipe.query_async(&mut connection).await {
        Err(e) if lost_connection(&e) => pipe.query_async(&mut connection).await.map_err(failed),
        other => other.map_err(failed),
    }
}

fn decode<T: DeserializeOwned>(raw: Option<String>) -> Result<Option<T>> {
    raw.filter(|r| !r.is_empty())
        .map(|r| serde_json::from_str(&r).map_err(|e| Error::Internal(format!("Corrupt stored record: {e}"))))
        .transpose()
}

pub fn is_memory_url(url: &str) -> bool {
    let url = url.trim().to_ascii_lowercase();
    url == "memory" || url.starts_with("memory:")
}

impl Store {
    pub fn memory() -> Self {
        Store::Memory(Mutex::default())
    }

    /// Connects lazily: the server starts and serves public tools while Redis is down.
    pub fn open(url: &str) -> Result<Self> {
        if is_memory_url(url) {
            return Ok(Self::memory());
        }
        let url = if url.contains("://") { url.to_owned() } else { format!("redis://{url}") };
        let info = url.into_connection_info().map_err(failed)?;
        // Requests share one connection: without this, Nagle's algorithm holds small commands back.
        let tcp = info.tcp_settings().clone().set_nodelay(true);
        let client = redis::Client::open(info.set_tcp_settings(tcp)).map_err(failed)?;
        let config = ConnectionManagerConfig::new()
            .set_connection_timeout(Some(Duration::from_secs(5)))
            .set_response_timeout(Some(Duration::from_secs(5)))
            .set_number_of_retries(1)
            .set_min_delay(Duration::from_millis(50))
            .set_max_delay(Duration::from_millis(500));
        ConnectionManager::new_lazy_with_config(client, config).map(Store::Redis).map_err(failed)
    }

    fn lock(memory: &Mutex<Memory>) -> std::sync::MutexGuard<'_, Memory> {
        memory.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub async fn set<T: Serialize>(&self, key: &str, value: &T, ttl: u64) -> Result<()> {
        let value = js::stringify(value);
        match self {
            Store::Redis(r) => run(r, redis::cmd("SET").arg(key).arg(value).arg("EX").arg(ttl)).await,
            Store::Memory(m) => {
                Self::lock(m).write(key, value, ttl);
                Ok(())
            }
        }
    }

    pub async fn get<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        decode(match self {
            Store::Redis(r) => run(r, redis::cmd("GET").arg(key)).await?,
            Store::Memory(m) => Self::lock(m).read(key).map(str::to_owned),
        })
    }

    /// Atomic read and delete, for single-use records.
    pub async fn take<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        decode(match self {
            Store::Redis(r) => run(r, redis::cmd("GETDEL").arg(key)).await?,
            Store::Memory(m) => {
                let mut m = Self::lock(m);
                let value = m.read(key).map(str::to_owned);
                m.entries.remove(key);
                value
            }
        })
    }

    pub async fn delete(&self, keys: &[&str]) -> Result<()> {
        match self {
            Store::Redis(r) => run(r, redis::cmd("DEL").arg(keys)).await,
            Store::Memory(m) => {
                let mut m = Self::lock(m);
                keys.iter().for_each(|k| drop(m.entries.remove(*k)));
                Ok(())
            }
        }
    }

    /// True when any key exists. Also extends the first key's expiry, in the same round trip.
    pub async fn touch_any(&self, keys: [&str; 2], ttl: u64) -> Result<bool> {
        match self {
            Store::Redis(r) => {
                let mut pipe = redis::pipe();
                pipe.cmd("EXISTS").arg(&keys[..]).cmd("EXPIRE").arg(keys[0]).arg(ttl).ignore();
                run_all::<(i64,)>(r, &pipe).await.map(|(n,)| n > 0)
            }
            Store::Memory(m) => {
                let mut m = Self::lock(m);
                let found = keys.iter().any(|k| m.read(k).is_some());
                m.extend(keys[0], ttl);
                Ok(found)
            }
        }
    }

    pub async fn exists_any(&self, keys: [&str; 2]) -> Result<bool> {
        match self {
            Store::Redis(r) => run::<i64>(r, redis::cmd("EXISTS").arg(&keys[..])).await.map(|n| n > 0),
            Store::Memory(m) => {
                let mut m = Self::lock(m);
                Ok(keys.iter().any(|k| m.read(k).is_some()))
            }
        }
    }

    /// Checks that records can be written: a full or read-only Redis still answers `PING`.
    pub async fn probe(&self) -> Result<&'static str> {
        self.set("mcp:probe", &1, 60).await.map(|()| "PONG")
    }

    pub fn kind(&self) -> &'static str {
        if matches!(self, Store::Redis(_)) { "redis" } else { "memory" }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn memory_store_expires_and_consumes() {
        let s = Store::memory();
        s.set("a", &1, 60).await.unwrap();
        s.set("gone", &1, 0).await.unwrap();
        assert_eq!(s.get::<i32>("a").await.unwrap(), Some(1));
        assert_eq!(s.get::<i32>("gone").await.unwrap(), None);
        assert!(s.touch_any(["x", "a"], 9).await.unwrap() && !s.exists_any(["x", "gone"]).await.unwrap());
        assert_eq!(s.take::<i32>("a").await.unwrap(), Some(1));
        assert_eq!(s.take::<i32>("a").await.unwrap(), None);
    }

    #[test]
    fn memory_urls() {
        assert!(is_memory_url(" Memory ") && is_memory_url("memory://x") && !is_memory_url("redis://memory"));
    }
}
