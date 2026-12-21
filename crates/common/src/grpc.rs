//! gRPC client channels that spread calls over every copy of a service.
//!
//! A service URL setting such as `QUERY_GRPC_URL` may name one address, a
//! comma-separated list (`http://10.0.0.5:50051,http://10.0.0.6:50051`), or
//! a host name that resolves to several addresses, as a Kubernetes headless
//! service or `docker compose --scale` does. Calls are spread over every
//! address with power-of-two-choices balancing.
//!
//! One long-lived HTTP/2 connection would otherwise pin every call from a
//! gateway to a single copy of the query service, so adding copies would add
//! nothing. Host names are looked up again every `GRPC_DNS_REFRESH_SECS`
//! (default 15), so copies the autoscaler adds or removes are picked up.

use std::collections::{BTreeSet, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use tonic::transport::channel::Change;
use tonic::transport::{Channel, Endpoint, Uri};

/// How often host names are looked up again, unless `GRPC_DNS_REFRESH_SECS`
/// says otherwise.
const DEFAULT_REFRESH_SECS: u64 = 15;

/// One target from a URL setting: its scheme, host and port.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    scheme: String,
    host: String,
    port: u16,
}

impl Target {
    fn parse(url: &str) -> anyhow::Result<Self> {
        let uri: Uri = url
            .parse()
            .map_err(|e| anyhow::anyhow!("invalid service URL {url:?}: {e}"))?;
        let scheme = uri.scheme_str().unwrap_or("http").to_string();
        anyhow::ensure!(
            scheme == "http" || scheme == "https",
            "service URL {url:?} must start with http:// or https://"
        );
        let host = uri
            .host()
            .ok_or_else(|| anyhow::anyhow!("service URL {url:?} has no host"))?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        let port = uri
            .port_u16()
            .unwrap_or(if scheme == "https" { 443 } else { 80 });
        Ok(Self { scheme, host, port })
    }

    fn ip(&self) -> Option<IpAddr> {
        self.host.parse().ok()
    }

    fn endpoint_for(&self, addr: SocketAddr) -> String {
        format!("{}://{addr}", self.scheme)
    }
}

/// Splits a URL setting into its targets.
fn targets(urls: &str) -> anyhow::Result<Vec<Target>> {
    let list: Vec<Target> = urls
        .split(',')
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(Target::parse)
        .collect::<Result<_, _>>()?;
    anyhow::ensure!(!list.is_empty(), "no service URL given");
    Ok(list)
}

fn endpoint(url: String, timeout_ms: u64) -> anyhow::Result<Endpoint> {
    Ok(Endpoint::from_shared(url)?
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_millis(timeout_ms))
        .tcp_nodelay(true)
        .http2_keep_alive_interval(Duration::from_secs(30))
        .keep_alive_while_idle(true))
}

/// A channel to one service, spread over every copy of it. Must be called
/// inside a Tokio runtime when any URL names a host rather than an address.
pub fn client_channel(urls: &str, timeout_ms: u64) -> anyhow::Result<Channel> {
    let targets = targets(urls)?;

    // A single address, or a list of addresses, needs no lookups.
    if targets.iter().all(|t| t.ip().is_some()) {
        let mut endpoints = Vec::with_capacity(targets.len());
        for t in &targets {
            let addr = SocketAddr::new(t.ip().expect("checked above"), t.port);
            endpoints.push(endpoint(t.endpoint_for(addr), timeout_ms)?);
        }
        if endpoints.len() == 1 {
            return Ok(endpoints.remove(0).connect_lazy());
        }
        return Ok(Channel::balance_list(endpoints.into_iter()));
    }

    let refresh = Duration::from_secs(
        crate::config::env_parse("GRPC_DNS_REFRESH_SECS", DEFAULT_REFRESH_SECS)?.max(1),
    );
    let (channel, changes) = Channel::balance_channel::<SocketAddr>(64);
    tokio::spawn(async move {
        let mut live: HashSet<SocketAddr> = HashSet::new();
        loop {
            let found = resolve_all(&targets).await;
            // A failed lookup keeps the copies already known: a short DNS
            // outage should not take every copy out of rotation.
            if !found.is_empty() {
                for (addr, target) in &found {
                    if live.contains(addr) {
                        continue;
                    }
                    match endpoint(target.endpoint_for(*addr), timeout_ms) {
                        Ok(ep) => {
                            if changes.send(Change::Insert(*addr, ep)).await.is_err() {
                                return; // The channel was dropped.
                            }
                            tracing::debug!(%addr, "service copy added");
                            live.insert(*addr);
                        }
                        Err(err) => tracing::warn!(%addr, error = %err, "bad endpoint"),
                    }
                }
                let gone: Vec<SocketAddr> = live
                    .iter()
                    .filter(|a| !found.iter().any(|(f, _)| f == *a))
                    .copied()
                    .collect();
                for addr in gone {
                    if changes.send(Change::Remove(addr)).await.is_err() {
                        return;
                    }
                    tracing::debug!(%addr, "service copy removed");
                    live.remove(&addr);
                }
            }
            // Look again soon until the first copy is found.
            let wait = if live.is_empty() {
                Duration::from_secs(1)
            } else {
                refresh
            };
            tokio::time::sleep(wait).await;
            if changes.is_closed() {
                return;
            }
        }
    });
    Ok(channel)
}

/// Every address the targets name right now, each once, in a stable order.
async fn resolve_all(targets: &[Target]) -> Vec<(SocketAddr, Target)> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for t in targets {
        let addrs: Vec<SocketAddr> = match t.ip() {
            Some(ip) => vec![SocketAddr::new(ip, t.port)],
            None => match tokio::net::lookup_host((t.host.as_str(), t.port)).await {
                Ok(it) => it.collect(),
                Err(err) => {
                    tracing::debug!(host = %t.host, error = %err, "lookup failed");
                    Vec::new()
                }
            },
        };
        for a in addrs {
            if seen.insert(a) {
                out.push((a, t.clone()));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lists_and_defaults() {
        let t = targets(" http://a:1 , https://b ,").unwrap();
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].host, "a");
        assert_eq!(t[0].port, 1);
        assert_eq!(t[1].scheme, "https");
        assert_eq!(t[1].port, 443);
        assert!(targets("").is_err());
        assert!(targets("ftp://a:1").is_err());
    }

    #[test]
    fn ipv6_hosts_are_addresses() {
        let t = Target::parse("http://[::1]:50051").unwrap();
        assert_eq!(t.ip(), Some("::1".parse().unwrap()));
        let addr = SocketAddr::new(t.ip().unwrap(), t.port);
        assert_eq!(t.endpoint_for(addr), "http://[::1]:50051");
    }

    #[tokio::test]
    async fn localhost_resolves() {
        let found = resolve_all(&targets("http://localhost:50051").unwrap()).await;
        assert!(!found.is_empty());
        assert!(found.iter().all(|(a, _)| a.port() == 50051));
    }

    #[tokio::test]
    async fn address_lists_build_without_lookups() {
        client_channel("http://127.0.0.1:1,http://127.0.0.1:2", 1000).unwrap();
        client_channel("http://127.0.0.1:1", 1000).unwrap();
        client_channel("http://localhost:1", 1000).unwrap();
    }
}
