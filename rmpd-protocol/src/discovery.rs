// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

use mdns_sd::{ServiceDaemon, ServiceEvent};
use rmpd_core::discovery::{DiscoveryCache, NetworkNeighbor};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, error, info, warn};

/// Service types to discover on the network
const SERVICE_TYPES: &[&str] = &[
    "_mpd._tcp.local.",    // MPD servers
    "_smb._tcp.local.",    // Samba/SMB shares
    "_nfs._tcp.local.",    // NFS servers
    "_http._tcp.local.",   // HTTP/WebDAV servers
    "_webdav._tcp.local.", // WebDAV specific
];

/// Discovery service for finding network neighbors
pub struct DiscoveryService {
    cache: Arc<RwLock<DiscoveryCache>>,
    mdns: ServiceDaemon,
    /// Serializes scans: concurrent `listneighbors` calls share one scan
    /// instead of each browsing every type (and `stop_browse`-ing the
    /// browses the others are waiting on).
    scan_lock: Mutex<()>,
}

impl DiscoveryService {
    /// Create a new discovery service
    pub fn new() -> rmpd_core::error::Result<Arc<Self>> {
        let cache = Arc::new(RwLock::new(DiscoveryCache::new(Duration::from_secs(300))));
        let mdns = ServiceDaemon::new()?;

        Ok(Arc::new(Self {
            cache,
            mdns,
            scan_lock: Mutex::new(()),
        }))
    }

    /// Scan for network services and return discovered neighbors
    pub async fn scan_services(&self) -> rmpd_core::error::Result<Vec<NetworkNeighbor>> {
        // Check if cache is still valid
        {
            let cache = self.cache.read().await;
            if cache.is_valid() {
                debug!("returning cached discovery results");
                return Ok(cache.get().to_vec());
            }
        }

        // Single-flight: only one scan runs at a time. Callers that waited
        // for it find the cache freshly filled and return its results.
        let _scan = self.scan_lock.lock().await;
        {
            let cache = self.cache.read().await;
            if cache.is_valid() {
                debug!("returning discovery results from a concurrent scan");
                return Ok(cache.get().to_vec());
            }
        }

        info!("scanning for network services");
        let mut neighbors = Vec::new();

        // Browse each service type
        for service_type in SERVICE_TYPES {
            match self.browse_service(service_type).await {
                Ok(mut discovered) => {
                    debug!("found {} {} services", discovered.len(), service_type);
                    neighbors.append(&mut discovered);
                }
                Err(e) => {
                    warn!("failed to browse {}: {}", service_type, e);
                }
            }
        }

        // Update cache with results
        {
            let mut cache = self.cache.write().await;
            cache.update(neighbors.clone());
        }

        info!(
            "discovery scan complete, found {} neighbors",
            neighbors.len()
        );
        Ok(neighbors)
    }

    /// Browse a specific service type
    async fn browse_service(
        &self,
        service_type: &str,
    ) -> rmpd_core::error::Result<Vec<NetworkNeighbor>> {
        let receiver = self.mdns.browse(service_type)?;
        let mut neighbors = Vec::new();

        // Set a timeout for browsing
        let timeout = Duration::from_secs(3);
        let deadline = tokio::time::Instant::now() + timeout;

        while tokio::time::Instant::now() < deadline {
            // `recv_async` is cancel-safe and parks no thread, so a timeout
            // leaves nothing behind (unlike `spawn_blocking(recv)`).
            match tokio::time::timeout_at(deadline, receiver.recv_async()).await {
                Ok(Ok(event)) => match event {
                    ServiceEvent::ServiceResolved(info) => {
                        let protocol = Self::protocol_from_service_type(service_type);

                        let addresses = info.get_addresses().iter().map(|a| a.to_ip_addr());
                        if let Some(address) = preferred_address(addresses) {
                            let addr_str = format_address(address, info.get_port());

                            neighbors.push(NetworkNeighbor {
                                protocol: protocol.to_string(),
                                address: addr_str,
                                name: info.get_fullname().to_string(),
                            });

                            debug!(
                                "resolved {} service: {} at {}",
                                protocol,
                                info.get_fullname(),
                                address
                            );
                        }
                    }
                    ServiceEvent::SearchStarted(_) => {}
                    ServiceEvent::ServiceFound(_, _) => {
                        // Service found but not yet resolved, wait for ServiceResolved
                    }
                    ServiceEvent::ServiceRemoved(_, _) => {
                        // Service removed from network
                    }
                    _ => {}
                },
                Ok(Err(e)) => {
                    error!("error receiving mDNS event: {}", e);
                    break;
                }
                Err(_) => {
                    // Timeout - normal behavior
                    break;
                }
            }
        }

        if let Err(e) = self.mdns.stop_browse(service_type) {
            warn!("failed to stop mDNS browse for {}: {}", service_type, e);
        }

        Ok(neighbors)
    }

    /// Extract protocol name from mDNS service type
    fn protocol_from_service_type(service_type: &str) -> &str {
        if service_type.starts_with("_mpd.") {
            "mpd"
        } else if service_type.starts_with("_smb.") {
            "smb"
        } else if service_type.starts_with("_nfs.") {
            "nfs"
        } else if service_type.starts_with("_webdav.") {
            "webdav"
        } else if service_type.starts_with("_http.") {
            "http"
        } else {
            "unknown"
        }
    }

    /// Manually refresh the cache
    pub async fn refresh(&self) -> rmpd_core::error::Result<()> {
        let mut cache = self.cache.write().await;
        cache.clear();
        Ok(())
    }
}

/// Pick the address to report for a resolved service: IPv4 first (it is
/// unambiguous and universally routable), then IPv6; ties are broken by
/// address value so the choice does not depend on hash-set order.
fn preferred_address(addresses: impl IntoIterator<Item = IpAddr>) -> Option<IpAddr> {
    addresses.into_iter().min_by_key(|a| (a.is_ipv6(), *a))
}

/// Render `address[:port]`; an IPv6 address is bracketed when a port follows
/// so `fe80::1:6600` can't be misread as a different address.
fn format_address(address: IpAddr, port: u16) -> String {
    match (address, port) {
        (a, 0) => a.to_string(),
        (IpAddr::V4(a), p) => format!("{a}:{p}"),
        (IpAddr::V6(a), p) => format!("[{a}]:{p}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferred_address_picks_ipv4_over_ipv6_deterministically() {
        let v6: IpAddr = "fe80::1".parse().unwrap();
        let a: IpAddr = "192.168.1.20".parse().unwrap();
        let b: IpAddr = "10.0.0.5".parse().unwrap();
        assert_eq!(preferred_address([v6, a, b]), Some(b));
        assert_eq!(preferred_address([b, a, v6]), Some(b));
        assert_eq!(preferred_address([v6]), Some(v6));
        assert_eq!(preferred_address([]), None);
    }

    #[test]
    fn format_address_brackets_ipv6_only_with_a_port() {
        let v6: IpAddr = "fe80::1".parse().unwrap();
        let v4: IpAddr = "192.168.1.20".parse().unwrap();
        assert_eq!(format_address(v6, 6600), "[fe80::1]:6600");
        assert_eq!(format_address(v6, 0), "fe80::1");
        assert_eq!(format_address(v4, 6600), "192.168.1.20:6600");
        assert_eq!(format_address(v4, 0), "192.168.1.20");
    }

    #[test]
    fn test_protocol_from_service_type() {
        assert_eq!(
            DiscoveryService::protocol_from_service_type("_mpd._tcp.local."),
            "mpd"
        );
        assert_eq!(
            DiscoveryService::protocol_from_service_type("_smb._tcp.local."),
            "smb"
        );
        assert_eq!(
            DiscoveryService::protocol_from_service_type("_nfs._tcp.local."),
            "nfs"
        );
    }

    #[tokio::test]
    async fn test_discovery_service_creation() {
        let service = DiscoveryService::new();
        assert!(service.is_ok());
    }
}
