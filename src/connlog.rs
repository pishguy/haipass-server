//! Lightweight metadata-only connection log.
//!
//! Records one entry per proxied connection (destination URL/host, route,
//! start/end time, bytes sent/received). Payload bytes and headers are never
//! stored. Bounded ring buffer so memory stays small and old entries drop off.

use serde::Serialize;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_ENTRIES: usize = 500;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionEntry {
    pub id: u64,
    pub kind: String,
    pub host: String,
    pub port: u16,
    pub url: String,
    pub route: String,
    pub started_at: u64,
    pub ended_at: Option<u64>,
    pub duration_ms: u64,
    pub bytes_sent: u64,
    pub bytes_recv: u64,
    pub active: bool,
    pub error: Option<String>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn entries() -> &'static Mutex<VecDeque<ConnectionEntry>> {
    static ENTRIES: OnceLock<Mutex<VecDeque<ConnectionEntry>>> = OnceLock::new();
    ENTRIES.get_or_init(|| Mutex::new(VecDeque::with_capacity(MAX_ENTRIES)))
}

fn lock() -> MutexGuard<'static, VecDeque<ConnectionEntry>> {
    entries().lock().unwrap_or_else(|p| p.into_inner())
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Human-readable destination URL. Default ports are omitted.
pub fn endpoint_url(scheme: &str, host: &str, port: u16) -> String {
    let host = host.trim();
    let default_port = (scheme.eq_ignore_ascii_case("http") && port == 80)
        || (scheme.eq_ignore_ascii_case("https") && port == 443);
    if default_port {
        format!("{}://{}", scheme, host)
    } else {
        format!("{}://{}:{}", scheme, host, port)
    }
}

/// Register the start of a connection and return its id.
pub fn start(kind: &str, host: &str, port: u16, url: String, route: &str) -> u64 {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let entry = ConnectionEntry {
        id,
        kind: kind.to_string(),
        host: host.to_string(),
        port,
        url,
        route: route.to_string(),
        started_at: now_ms(),
        ended_at: None,
        duration_ms: 0,
        bytes_sent: 0,
        bytes_recv: 0,
        active: true,
        error: None,
    };
    let mut list = lock();
    if list.len() >= MAX_ENTRIES {
        list.pop_front();
    }
    list.push_back(entry);
    id
}

pub fn add_sent(id: u64, bytes: u64) {
    if id == 0 || bytes == 0 {
        return;
    }
    let mut list = lock();
    if let Some(entry) = list.iter_mut().find(|e| e.id == id) {
        entry.bytes_sent = entry.bytes_sent.saturating_add(bytes);
    }
}

pub fn add_recv(id: u64, bytes: u64) {
    if id == 0 || bytes == 0 {
        return;
    }
    let mut list = lock();
    if let Some(entry) = list.iter_mut().find(|e| e.id == id) {
        entry.bytes_recv = entry.bytes_recv.saturating_add(bytes);
    }
}

pub fn finish(id: u64, error: Option<String>) {
    if id == 0 {
        return;
    }
    let now = now_ms();
    let mut list = lock();
    if let Some(entry) = list.iter_mut().find(|e| e.id == id) {
        if entry.ended_at.is_none() {
            entry.ended_at = Some(now);
            entry.duration_ms = now.saturating_sub(entry.started_at);
        }
        entry.active = false;
        if error.is_some() {
            entry.error = error;
        }
    }
}

/// Snapshot newest-first; active entries report their live duration.
pub fn snapshot() -> Vec<ConnectionEntry> {
    let now = now_ms();
    let list = lock();
    list.iter()
        .rev()
        .map(|entry| {
            let mut copy = entry.clone();
            copy.duration_ms = match copy.ended_at {
                Some(end) => end.saturating_sub(copy.started_at),
                None if copy.active => now.saturating_sub(copy.started_at),
                None => 0,
            };
            copy
        })
        .collect()
}

pub fn clear() {
    lock().clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn records_metadata_and_bytes_without_payload() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        clear();
        let id = start(
            "https",
            "example.com",
            443,
            endpoint_url("https", "example.com", 443),
            "tunnel",
        );
        add_sent(id, 120);
        add_recv(id, 4096);
        finish(id, None);

        let entries = snapshot();
        let entry = entries.iter().find(|e| e.id == id).unwrap();
        assert_eq!(entry.url, "https://example.com");
        assert_eq!(entry.route, "tunnel");
        assert_eq!(entry.bytes_sent, 120);
        assert_eq!(entry.bytes_recv, 4096);
        assert!(!entry.active);
        assert!(entry.ended_at.is_some());
        clear();
    }

    #[test]
    fn endpoint_url_keeps_non_default_ports() {
        assert_eq!(
            endpoint_url("http", "example.com", 80),
            "http://example.com"
        );
        assert_eq!(
            endpoint_url("https", "example.com", 8443),
            "https://example.com:8443"
        );
        assert_eq!(
            endpoint_url("http", "example.com", 8080),
            "http://example.com:8080"
        );
    }

    #[test]
    fn buffer_is_bounded_and_newest_first() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        clear();
        for i in 0..(MAX_ENTRIES + 5) {
            let id = start(
                "http",
                "example.com",
                80,
                format!("http://example.com/{}", i),
                "direct",
            );
            finish(id, None);
        }
        let entries = snapshot();
        assert_eq!(entries.len(), MAX_ENTRIES);
        assert!(entries[0].url.ends_with(&format!("/{}", MAX_ENTRIES + 4)));
        clear();
    }
}
