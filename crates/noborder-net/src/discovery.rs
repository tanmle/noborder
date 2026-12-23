use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use noborder_core::{OsKind, PeerId};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tracing::{debug, warn};
use uuid::Uuid;

pub const MDNS_SERVICE_TYPE: &str = "_noborder._udp.local.";
pub const BEACON_PORT: u16 = 29484;
/// How often we announce ourselves while someone is looking at the device list...
const BEACON_INTERVAL_ACTIVE: Duration = Duration::from_millis(1500);
/// ...and while the app sits in the tray.
const BEACON_INTERVAL_IDLE: Duration = Duration::from_secs(5);
/// A peer is gone once it has missed three idle beacons.
const PEER_STALE_AFTER: Duration = Duration::from_secs(16);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredPeer {
    pub peer_id: PeerId,
    pub name: String,
    pub os: OsKind,
    pub addr: IpAddr,
    pub port: u16,
}

#[derive(Debug, Serialize, Deserialize)]
struct LanBeacon {
    peer_id: Uuid,
    name: String,
    os: OsKind,
    port: u16,
}

fn is_virtual_or_vpn_iface(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("utun")
        || lower.starts_with("tun")
        || lower.starts_with("tap")
        || lower.starts_with("ppp")
        || lower.starts_with("wg")
        || lower.contains("tailscale")
        || lower.contains("wireguard")
        || lower.contains("vethernet")
        || lower.contains("docker")
        || lower.contains("vmware")
        || lower.contains("virtualbox")
}

pub fn get_primary_lan_ip() -> Option<String> {
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        // Prefer 192.168.x.x or 172.16-31.x.x on physical interfaces (avoid VPN utun/wg tunnels)
        let mut fallback = None;
        for iface in ifaces {
            if iface.is_loopback() || is_virtual_or_vpn_iface(&iface.name) {
                continue;
            }
            if let if_addrs::IfAddr::V4(v4) = iface.addr {
                let octets = v4.ip.octets();
                if octets[0] == 192 && octets[1] == 168 {
                    return Some(v4.ip.to_string());
                }
                if octets[0] == 10 || (octets[0] == 172 && (16..=31).contains(&octets[1])) {
                    fallback.get_or_insert_with(|| v4.ip.to_string());
                }
            }
        }
        if fallback.is_some() {
            return fallback;
        }
    }
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    let addr = sock.local_addr().ok()?;
    Some(addr.ip().to_string())
}

pub struct MdnsDiscovery {
    daemon: Option<ServiceDaemon>,
    fullname: Option<String>,
    peers: Arc<RwLock<HashMap<PeerId, (DiscoveredPeer, Instant)>>>,
    stop: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
    beacon_thread: Option<std::thread::Thread>,
}

impl MdnsDiscovery {
    pub fn start(
        self_id: PeerId,
        self_name: &str,
        self_os: OsKind,
        port: u16,
        on_update: mpsc::UnboundedSender<Vec<DiscoveredPeer>>,
    ) -> Result<Self> {
        let peers: Arc<RwLock<HashMap<PeerId, (DiscoveredPeer, Instant)>>> =
            Arc::new(RwLock::new(HashMap::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let active = Arc::new(AtomicBool::new(false));

        // 1. Start UDP LAN Broadcast Beacon (reliable across Windows/macOS even when mDNS is blocked)
        let beacon_thread = Self::start_udp_beacon(
            self_id,
            self_name.to_string(),
            self_os,
            port,
            Arc::clone(&peers),
            Arc::clone(&stop),
            Arc::clone(&active),
            on_update.clone(),
        );

        // 2. Also start mDNS as secondary discovery
        let (daemon, fullname) = match Self::start_mdns(
            self_id,
            self_name,
            self_os,
            port,
            Arc::clone(&peers),
            on_update,
        ) {
            Ok((d, f)) => (Some(d), Some(f)),
            Err(e) => {
                warn!("mDNS secondary discovery unavailable: {}", e);
                (None, None)
            }
        };

        Ok(Self {
            daemon,
            fullname,
            peers,
            stop,
            active,
            beacon_thread,
        })
    }

    fn start_udp_beacon(
        self_id: PeerId,
        self_name: String,
        self_os: OsKind,
        quic_port: u16,
        peers: Arc<RwLock<HashMap<PeerId, (DiscoveredPeer, Instant)>>>,
        stop: Arc<AtomicBool>,
        active: Arc<AtomicBool>,
        on_update: mpsc::UnboundedSender<Vec<DiscoveredPeer>>,
    ) -> Option<std::thread::Thread> {
        let beacon = LanBeacon {
            peer_id: self_id.0,
            name: self_name,
            os: self_os,
            port: quic_port,
        };
        let payload = serde_json::to_vec(&beacon).unwrap_or_default();

        // Sender thread
        let stop_tx = Arc::clone(&stop);
        let sender = std::thread::Builder::new()
            .name("noborder-beacon-tx".into())
            .spawn(move || {
                let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
                    return;
                };
                let _ = sock.set_broadcast(true);
                let bcast = SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), BEACON_PORT);
                while !stop_tx.load(Ordering::Relaxed) {
                    let _ = sock.send_to(&payload, bcast);
                    if let Ok(ifaces) = if_addrs::get_if_addrs() {
                        for iface in ifaces {
                            if iface.is_loopback() || is_virtual_or_vpn_iface(&iface.name) {
                                continue;
                            }
                            if let if_addrs::IfAddr::V4(v4) = iface.addr {
                                if let Some(sub_bcast) = v4.broadcast {
                                    // Bind to the physical interface's IP so VPN default routes don't swallow LAN broadcasts
                                    if let Ok(iface_sock) = UdpSocket::bind(SocketAddr::new(IpAddr::V4(v4.ip), 0)) {
                                        let _ = iface_sock.set_broadcast(true);
                                        let target = SocketAddr::new(IpAddr::V4(sub_bcast), BEACON_PORT);
                                        let _ = iface_sock.send_to(&payload, target);
                                    }
                                }
                            }
                        }
                    }
                    std::thread::park_timeout(if active.load(Ordering::Relaxed) {
                        BEACON_INTERVAL_ACTIVE
                    } else {
                        BEACON_INTERVAL_IDLE
                    });
                }
            })
            .ok()
            .map(|handle| handle.thread().clone());

        // Receiver thread
        let stop_rx = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("noborder-beacon-rx".into())
            .spawn(move || {
                let Ok(sock) = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), BEACON_PORT)) else {
                    warn!("Could not bind UDP beacon listener on :{}", BEACON_PORT);
                    return;
                };
                let _ = sock.set_read_timeout(Some(Duration::from_secs(4)));
                let mut buf = [0u8; 1024];
                while !stop_rx.load(Ordering::Relaxed) {
                    match sock.recv_from(&mut buf) {
                        Ok((len, src)) => {
                            let Ok(b) = serde_json::from_slice::<LanBeacon>(&buf[..len]) else {
                                continue;
                            };
                            let peer_id = PeerId(b.peer_id);
                            if peer_id == self_id {
                                continue;
                            }
                            let entry = DiscoveredPeer {
                                peer_id,
                                name: b.name,
                                os: b.os,
                                addr: src.ip(),
                                port: b.port,
                            };
                            let mut map = peers.write();
                            let changed = map
                                .get(&peer_id)
                                .map_or(true, |(old, _)| old.addr != entry.addr || old.port != entry.port || old.name != entry.name);
                            map.insert(peer_id, (entry, Instant::now()));
                            map.retain(|_, (_, ts)| ts.elapsed() < PEER_STALE_AFTER);
                            if changed {
                                let list: Vec<_> = map.values().map(|(p, _)| p.clone()).collect();
                                let _ = on_update.send(list);
                            }
                        }
                        Err(_) => {
                            let mut map = peers.write();
                            let before = map.len();
                            map.retain(|_, (_, ts)| ts.elapsed() < PEER_STALE_AFTER);
                            if map.len() != before {
                                let list: Vec<_> = map.values().map(|(p, _)| p.clone()).collect();
                                let _ = on_update.send(list);
                            }
                        }
                    }
                }
            })
            .ok();

        sender
    }

    /// Announce often while the device list is on screen, rarely otherwise.
    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Relaxed);
        if let Some(thread) = &self.beacon_thread {
            thread.unpark();
        }
    }

    fn start_mdns(
        self_id: PeerId,
        self_name: &str,
        self_os: OsKind,
        port: u16,
        peers: Arc<RwLock<HashMap<PeerId, (DiscoveredPeer, Instant)>>>,
        on_update: mpsc::UnboundedSender<Vec<DiscoveredPeer>>,
    ) -> Result<(ServiceDaemon, String)> {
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
        std::thread::Builder::new()
            .name("noborder-mdns".into())
            .spawn(move || {
                while let Ok(event) = receiver.recv() {
                    if let ServiceEvent::ServiceResolved(info) = event {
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
                            let mut map = peers.write();
                            // Do not overwrite an active UDP-beacon entry (which carries the real LAN IPv4).
                            if !map.contains_key(&peer_id) {
                                map.insert(peer_id, (entry, Instant::now()));
                                let list: Vec<_> = map.values().map(|(p, _)| p.clone()).collect();
                                let _ = on_update.send(list);
                            }
                        }
                    }
                }
            })?;

        Ok((daemon, fullname))
    }

    pub fn list(&self) -> Vec<DiscoveredPeer> {
        self.peers.read().values().map(|(p, _)| p.clone()).collect()
    }
}

impl Drop for MdnsDiscovery {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = &self.beacon_thread {
            thread.unpark();
        }
        if let (Some(daemon), Some(fullname)) = (&self.daemon, &self.fullname) {
            if let Err(e) = daemon.unregister(fullname) {
                warn!("Failed to unregister mDNS service: {}", e);
            }
            let _ = daemon.shutdown();
        }
    }
}
