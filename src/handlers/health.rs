//! Readiness probe. Unauthenticated, so it reveals nothing beyond ready / not ready:
//! no bucket names, paths, or error text.
//!
//! The probe stats every bucket's storage, and on a hung mount each stat pins a
//! blocking thread until the mount answers. Left open, a flood of probes would drain
//! the blocking pool that real S3 requests share. So the storage is checked by at most
//! one probe at a time, and its result is shared:
//!
//! * Callers in `health.allowlist` get a live result: one finished after they arrived.
//! * Everyone else gets the last result while it is younger than
//!   `health.cache_ttl_secs` (default 10 minutes), and triggers a check only when there
//!   is none.
//!
//! Either way a fresh result refreshes the cache everyone else reads.

use axum::{
    extract::{ConnectInfo, Request, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::future::join_all;
use std::{
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

use crate::config::HealthConfig;
use crate::state::AppState;

/// How long one bucket's storage may take to answer a `stat`. Short on purpose: a probe
/// that waits as long as a real request would make the orchestrator slow to notice a
/// hung mount.
const STORAGE_CHECK_TIMEOUT: Duration = Duration::from_secs(2);

/// An IPv4 or IPv6 network, written as `10.0.0.0/8` or a bare address (`127.0.0.1`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IpNet {
    addr: IpAddr,
    prefix: u8,
}

impl IpNet {
    pub fn contains(&self, ip: IpAddr) -> bool {
        // An IPv4 client on a dual-stack socket arrives as `::ffff:a.b.c.d`.
        let ip = match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
            v4 => v4,
        };
        match (self.addr, ip) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = u32::MAX.checked_shl(32 - u32::from(self.prefix)).unwrap_or(0);
                u32::from(net) & mask == u32::from(ip) & mask
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = u128::MAX.checked_shl(128 - u32::from(self.prefix)).unwrap_or(0);
                u128::from(net) & mask == u128::from(ip) & mask
            }
            _ => false,
        }
    }
}

impl FromStr for IpNet {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let (addr, prefix) = match s.split_once('/') {
            Some((addr, prefix)) => (addr, Some(prefix)),
            None => (s, None),
        };
        let addr: IpAddr = addr.trim().parse().map_err(|_| format!("invalid IP address in {s:?}"))?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(p) => p
                .trim()
                .parse::<u8>()
                .ok()
                .filter(|p| *p <= max)
                .ok_or_else(|| format!("invalid prefix length in {s:?}"))?,
            None => max,
        };
        Ok(IpNet { addr, prefix })
    }
}

/// Parsed `health` config plus the shared probe result.
pub struct HealthState {
    allowlist: Vec<IpNet>,
    trusted_proxies: Vec<IpNet>,
    cache_ttl: Duration,
    /// When the last check finished and whether storage was ready. The lock is held for
    /// the whole check, so concurrent probes wait for one check instead of each starting
    /// their own.
    last: Mutex<Option<(Instant, bool)>>,
}

impl HealthState {
    pub fn from_config(config: &HealthConfig) -> Result<Self, String> {
        let parse = |nets: &[String]| nets.iter().map(|n| n.parse()).collect::<Result<Vec<IpNet>, _>>();
        Ok(HealthState {
            allowlist: parse(&config.allowlist)?,
            trusted_proxies: parse(&config.trusted_proxies)?,
            cache_ttl: Duration::from_secs(config.cache_ttl_secs),
            last: Mutex::new(None),
        })
    }

    fn is_trusted_proxy(&self, ip: IpAddr) -> bool {
        self.trusted_proxies.iter().any(|net| net.contains(ip))
    }

    fn is_allowlisted(&self, ip: IpAddr) -> bool {
        self.allowlist.iter().any(|net| net.contains(ip))
    }

    /// The client's address. `X-Forwarded-For` is only believed when the connection
    /// comes from a trusted proxy, since anyone else can write any address into it.
    /// Walking the header from the right, the first hop that isn't a trusted proxy is
    /// the client; entries to its left were supplied by the client and are ignored.
    fn client_ip(&self, peer: Option<IpAddr>, headers: &HeaderMap) -> Option<IpAddr> {
        let peer = peer?;
        if !self.is_trusted_proxy(peer) {
            return Some(peer);
        }
        let hops: Vec<IpAddr> = headers
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .map(|hop| hop.trim().parse::<IpAddr>())
            .collect::<Result<_, _>>()
            // A malformed header can't be trusted to name anyone: fall back to the proxy.
            .unwrap_or_default();
        Some(hops.into_iter().rev().find(|ip| !self.is_trusted_proxy(*ip)).unwrap_or(peer))
    }
}

/// `GET /health/ready` — 200 when every bucket's storage directory answers a `stat`
/// within [`STORAGE_CHECK_TIMEOUT`], 503 otherwise. See the module docs for which
/// callers get a live result and which get the cached one.
pub async fn ready(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let arrived = Instant::now();
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip());
    let live = state
        .health
        .client_ip(peer, req.headers())
        .is_some_and(|ip| state.health.is_allowlisted(ip));

    let mut last = state.health.last.lock().await;
    let usable = match *last {
        // A check that finished after this request arrived is as live as one it runs itself.
        Some((at, ready)) if live && at >= arrived => Some(ready),
        Some((at, ready)) if !live && at.elapsed() < state.health.cache_ttl => Some(ready),
        _ => None,
    };
    let ready = match usable {
        Some(ready) => ready,
        None => {
            let ready = check_storage(state.storage_map.values()).await;
            *last = Some((Instant::now(), ready));
            ready
        }
    };
    drop(last);

    let (status, body) = if ready {
        (StatusCode::OK, r#"{"status":"ready"}"#)
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, r#"{"status":"not_ready"}"#)
    };
    (
        status,
        [(header::CONTENT_TYPE, "application/json"), (header::CACHE_CONTROL, "no-store")],
        body,
    )
        .into_response()
}

/// Buckets are checked concurrently, so one hung mount bounds the check at the timeout
/// instead of the sum of them.
async fn check_storage<'a>(paths: impl Iterator<Item = &'a PathBuf>) -> bool {
    join_all(paths.map(|path| storage_is_ready(path))).await.into_iter().all(|ok| ok)
}

async fn storage_is_ready(path: &Path) -> bool {
    // A stat stuck on a dead NFS mount is abandoned, not cancelled, same as in the
    // request timeout middleware. It keeps its blocking thread until the mount answers.
    matches!(
        tokio::time::timeout(STORAGE_CHECK_TIMEOUT, tokio::fs::metadata(path)).await,
        Ok(Ok(meta)) if meta.is_dir()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(allowlist: &[&str], trusted_proxies: &[&str]) -> HealthState {
        HealthState::from_config(&HealthConfig {
            allowlist: allowlist.iter().map(|s| s.to_string()).collect(),
            trusted_proxies: trusted_proxies.iter().map(|s| s.to_string()).collect(),
            cache_ttl_secs: 600,
        })
        .unwrap()
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn xff(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", value.parse().unwrap());
        headers
    }

    #[test]
    fn ipnet_matches_cidr_ranges_and_bare_addresses() {
        let net: IpNet = "10.1.0.0/16".parse().unwrap();
        assert!(net.contains(ip("10.1.255.7")));
        assert!(!net.contains(ip("10.2.0.1")));
        assert!(net.contains(ip("::ffff:10.1.0.9")), "IPv4-mapped IPv6 must match");
        let host: IpNet = "192.168.1.5".parse().unwrap();
        assert!(host.contains(ip("192.168.1.5")));
        assert!(!host.contains(ip("192.168.1.6")));
        let any: IpNet = "0.0.0.0/0".parse().unwrap();
        assert!(any.contains(ip("8.8.8.8")));
        let v6: IpNet = "fd00::/8".parse().unwrap();
        assert!(v6.contains(ip("fd12::1")));
        assert!(!v6.contains(ip("10.0.0.1")));
    }

    #[test]
    fn ipnet_rejects_bad_input() {
        for bad in ["10.0.0.0/33", "fd00::/129", "nope", "10.0.0.0/x", ""] {
            assert!(bad.parse::<IpNet>().is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn forwarded_for_is_ignored_from_untrusted_peers() {
        let health = state(&["10.0.0.0/8"], &["172.16.0.1"]);
        // A direct client claiming to be allowlisted is still itself.
        assert_eq!(health.client_ip(Some(ip("8.8.8.8")), &xff("10.0.0.1")), Some(ip("8.8.8.8")));
    }

    #[test]
    fn forwarded_for_from_trusted_proxy_picks_rightmost_untrusted_hop() {
        let health = state(&[], &["172.16.0.0/24"]);
        // The client spoofed "10.0.0.1"; the proxy appended the real address after it.
        let headers = xff("10.0.0.1, 8.8.8.8, 172.16.0.2");
        assert_eq!(health.client_ip(Some(ip("172.16.0.1")), &headers), Some(ip("8.8.8.8")));
        // No header: the proxy itself is the client.
        assert_eq!(health.client_ip(Some(ip("172.16.0.1")), &HeaderMap::new()), Some(ip("172.16.0.1")));
        // Garbage header: fall back to the proxy rather than guessing.
        assert_eq!(health.client_ip(Some(ip("172.16.0.1")), &xff("evil")), Some(ip("172.16.0.1")));
    }
}
