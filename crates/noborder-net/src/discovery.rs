use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;

use anyhow::Result;
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use noborder_core::{OsKind, PeerId};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tracing::{debug, warn};
use uuid::Uuid;

pub const MDNS_SERVICE_TYPE: &str = "_noborder._udp.local.";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredPeer {
    pub peer_id: PeerId,
    pub name: String,
    pub os: OsKind,
    pub addr: IpAddr,
    pub port: u16,
}

pub struct MdnsDiscovery {
    daemon: ServiceDaemon,
    fullname: String,
    peers: Arc<RwLock<HashMap<PeerId, DiscoveredPeer>>>,
}

impl MdnsDiscovery {
    pub fn start(
        self_id: PeerId,
        self_name: &str,
        self_os: OsKind,
        port: u16,
        on_update: mpsc::UnboundedSender<Vec<DiscoveredPeer>>,
    ) -> Result<Self> {
        let daemon = ServiceDaemon::new()?;
        let instance_name = format!("noborder-{}", &self_id.0.to_string()[..8]);
        let host_label = format!("{}.local.", instance_name);

        let os_str = match self_os {
            OsKind::Windows => "windows",
            OsKind::MacOS => "macos",
            OsKind::Linux => "linux",
        };

        let properties = [
            ("peer_id", self_id.0.to_string()),
            ("name", self_name.to_string()),
            ("os", os_str.to_string()),
        ];

        let service_info = ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            &instance_name,
            &host_label,
            "",
            port,
            &properties[..],
        )?
        .enable_addr_auto();

        let fullname = service_info.get_fullname().to_string();
        daemon.register(service_info)?;

        let receiver = daemon.browse(MDNS_SERVICE_TYPE)?;
        let peers = Arc::new(RwLock::new(HashMap::new()));
        let peers_bg = Arc::clone(&peers);

        std::thread::Builder::new()
            .name("noborder-mdns".into())
            .spawn(move || {
                while let Ok(event) = receiver.recv() {
                    match event {
                        ServiceEvent::ServiceResolved(info) => {
                            let Some(pid_str) = info.get_property_val_str("peer_id") else {
                                continue;
                            };
                            let Ok(uuid) = Uuid::parse_str(pid_str) else {
                                continue;
                            };
                            let peer_id = PeerId(uuid);
                            if peer_id == self_id {
                                continue;
                            }

                            let name = info
                                .get_property_val_str("name")
                                .unwrap_or("Unknown")
                                .to_string();
                            let os = match info.get_property_val_str("os") {
                                Some("macos") => OsKind::MacOS,
                                Some("windows") => OsKind::Windows,
                                _ => OsKind::Linux,
                            };

                            // Prefer IPv4 LAN address for predictable QUIC routing
                            let addr = info
                                .get_addresses()
                                .iter()
                                .find(|a| a.is_ipv4())
                                .or_else(|| info.get_addresses().iter().next())
                                .copied();

                            if let Some(addr) = addr {
                                let entry = DiscoveredPeer {
                                    peer_id,
                                    name,
                                    os,
                                    addr,
                                    port: info.get_port(),
                                };
                                debug!("mDNS resolved peer: {:?}", entry);
                                peers_bg.write().insert(peer_id, entry);
                                let list: Vec<_> = peers_bg.read().values().cloned().collect();
                                let _ = on_update.send(list);
                            }
                        }
                        ServiceEvent::ServiceRemoved(_, removed_fullname) => {
                            debug!("mDNS removed: {}", removed_fullname);
                        }
                        _ => {}
                    }
                }
            })?;

        Ok(Self {
            daemon,
            fullname,
            peers,
        })
    }

    pub fn list(&self) -> Vec<DiscoveredPeer> {
        self.peers.read().values().cloned().collect()
    }
}

impl Drop for MdnsDiscovery {
    fn drop(&mut self) {
        if let Err(e) = self.daemon.unregister(&self.fullname) {
            warn!("Failed to unregister mDNS service: {}", e);
        }
        let _ = self.daemon.shutdown();
    }
}
