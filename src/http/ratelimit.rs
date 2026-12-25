//! Fixed-window request limits per client IP for the OAuth endpoints.
use super::reply::Reply;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq)]
pub enum Style {
    /// Separate `RateLimit-*` headers.
    Draft6,
    /// One combined `RateLimit` header.
    Draft7,
}

/// Client address → requests in its window, and when the window ends.
#[derive(Default)]
struct Hits {
    clients: HashMap<String, (u32, Instant)>,
    swept: Option<Instant>,
}

pub struct Limiter {
    limit: u32,
    window: Duration,
    style: Style,
    hits: Mutex<Hits>,
}

pub struct Verdict {
    pub allowed: bool,
    limit: u32,
    remaining: u32,
    reset: u64,
    window: u64,
    style: Style,
}

impl Limiter {
    pub fn new(limit: u32, minutes: u64, style: Style) -> Self {
        Limiter { limit, window: Duration::from_secs(minutes * 60), style, hits: Mutex::default() }
    }

    pub fn hit(&self, key: String) -> Verdict {
        let now = Instant::now();
        let mut hits = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        if hits.clients.len() >= 10_000 && hits.swept.is_none_or(|at| now - at > Duration::from_secs(5)) {
            hits.clients.retain(|_, (_, reset)| *reset > now);
            hits.swept = Some(now);
        }
        let entry = hits.clients.entry(key).or_insert((0, now + self.window));
        if entry.1 <= now {
            *entry = (0, now + self.window);
        }
        entry.0 = entry.0.saturating_add(1);
        Verdict {
            allowed: entry.0 <= self.limit,
            limit: self.limit,
            remaining: self.limit.saturating_sub(entry.0),
            reset: (entry.1 - now).as_millis().div_ceil(1000) as u64,
            window: self.window.as_secs(),
            style: self.style,
        }
    }
}

impl Verdict {
    pub fn apply(&self, reply: Reply) -> Reply {
        let policy = format!("{};w={}", self.limit, self.window);
        let reply = reply.with("ratelimit-policy", &policy);
        let reply = match self.style {
            Style::Draft6 => reply
                .with("ratelimit-limit", &self.limit.to_string())
                .with("ratelimit-remaining", &self.remaining.to_string())
                .with("ratelimit-reset", &self.reset.to_string()),
            Style::Draft7 => {
                let state = format!("limit={}, remaining={}, reset={}", self.limit, self.remaining, self.reset);
                reply.with("ratelimit", &state)
            }
        };
        if self.allowed { reply } else { reply.with("retry-after", &self.reset.to_string()) }
    }
}

/// The client address, trusting `hops` reverse proxies in front of the server.
pub fn client_key(peer: IpAddr, forwarded_for: Option<&str>, hops: usize) -> String {
    let forwarded = forwarded_for.unwrap_or_default().rsplit(',').map(str::trim).filter(|a| !a.is_empty());
    let chain: Vec<String> = std::iter::once(peer.to_string()).chain(forwarded.map(str::to_owned)).collect();
    let address = chain[hops.min(chain.len() - 1)].parse().unwrap_or(peer);
    match address.to_canonical() {
        // One IPv6 customer controls a whole prefix.
        IpAddr::V6(v6) => {
            let s = v6.segments();
            format!("{:x}:{:x}:{:x}:{:x}::/56", s[0], s[1], s[2], s[3] & 0xff00)
        }
        v4 => v4.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_per_key() {
        let l = Limiter::new(2, 15, Style::Draft6);
        assert!(l.hit("a".into()).allowed && l.hit("a".into()).allowed);
        let over = l.hit("a".into());
        assert!(!over.allowed && over.remaining == 0 && over.reset == 900);
        assert!(l.hit("b".into()).allowed);
    }

    #[test]
    fn client_address_follows_trusted_hops() {
        let peer = "10.0.0.1".parse().unwrap();
        assert_eq!(client_key(peer, Some("1.1.1.1, 2.2.2.2"), 0), "10.0.0.1");
        assert_eq!(client_key(peer, Some("1.1.1.1, 2.2.2.2"), 1), "2.2.2.2");
        assert_eq!(client_key(peer, Some("1.1.1.1, 2.2.2.2"), 9), "1.1.1.1");
        assert_eq!(client_key(peer, None, 1), "10.0.0.1");
        assert_eq!(client_key(peer, Some("not an address"), 1), "10.0.0.1");
        let v6 = |a: &str| client_key(peer, Some(a), 1);
        assert_eq!(v6("2001:db8:1:22ff::1"), v6("2001:db8:1:2201::9"));
        assert_eq!(v6("::ffff:1.2.3.4"), "1.2.3.4");
    }
}
