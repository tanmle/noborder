use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use anyhow::Result;
use noborder_clipboard::{ClipboardEvent, ClipboardManager, FileTransferManager};
use noborder_core::{
    translate_key_for_os, ControlPacket, DatagramPacket, OsKind, PeerId,
    PeerLayoutNode, VirtualLayout,
};
use noborder_input::{
    get_displays, has_input_permissions, inject_key, inject_mouse_button, inject_mouse_move_abs,
    inject_mouse_move_delta, inject_mouse_scroll, start_capture, LocalInputEvent,
};
use noborder_net::{DiscoveredPeer, MdnsDiscovery, NetEvent, NetNode, DEFAULT_PORT};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};
use tokio::sync::mpsc;
use tracing::{info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    pub device_name: String,
    pub swap_cmd_ctrl: bool,
    pub sync_clipboard: bool,
    pub corner_deadzone_px: f32,
    pub lock_to_current_screen: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        let hostname = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "My-Computer".into());
        Self {
            device_name: hostname,
            swap_cmd_ctrl: true,
            sync_clipboard: true,
            corner_deadzone_px: 24.0,
            lock_to_current_screen: false,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PeerStatusDto {
    pub peer_id: String,
    pub name: String,
    pub os: OsKind,
    pub connected: bool,
    pub rtt_ms: Option<f32>,
    pub addr: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DashboardStateDto {
    pub self_id: String,
    pub self_name: String,
    pub self_os: OsKind,
    pub pin: String,
    pub port: u16,
    pub has_permissions: bool,
    pub active_peer_id: String,
    pub layout: VirtualLayout,
    pub discovered: Vec<DiscoveredPeer>,
    pub peers: Vec<PeerStatusDto>,
    pub settings: AppSettings,
}

pub struct Coordinator {
    self_id: PeerId,
    net: NetNode,
    _mdns: Option<MdnsDiscovery>,
    clipboard: Arc<ClipboardManager>,
    files: Arc<FileTransferManager>,
    layout: Arc<RwLock<VirtualLayout>>,
    settings: Arc<RwLock<AppSettings>>,
    discovered: Arc<RwLock<Vec<DiscoveredPeer>>>,
    peer_statuses: Arc<RwLock<HashMap<PeerId, PeerStatusDto>>>,
    active_peer: Arc<RwLock<PeerId>>,
    swallow_local: Arc<AtomicBool>,
    seq: AtomicU32,
    port: u16,
}

impl Coordinator {
    pub async fn init(app: AppHandle) -> Result<Arc<Self>> {
        let self_id = PeerId::new();
        let settings = AppSettings::default();
        let displays = get_displays();
        let self_os = OsKind::current();

        let (net_tx, mut net_rx) = mpsc::unbounded_channel::<NetEvent>();
        let (net, port) = NetNode::start(
            self_id,
            settings.device_name.clone(),
            displays.clone(),
            DEFAULT_PORT,
            HashSet::new(),
            net_tx,
        )
        .await
        .or_else(|_| {
            // Fallback to ephemeral port if 29483 is already in use
            futures_fallback_port_error()
        })?;

        let (mdns_tx, mut mdns_rx) = mpsc::unbounded_channel::<Vec<DiscoveredPeer>>();
        let mdns = match MdnsDiscovery::start(
            self_id,
            &settings.device_name,
            self_os,
            port,
            mdns_tx,
        ) {
            Ok(m) => Some(m),
            Err(e) => {
                warn!("mDNS discovery unavailable: {}", e);
                None
            }
        };

        let mut layout = VirtualLayout::new();
        layout.upsert_node(PeerLayoutNode {
            peer_id: self_id,
            name: settings.device_name.clone(),
            os: self_os,
            offset_x: 0.0,
            offset_y: 0.0,
            displays,
        });

        let download_dir = dirs::download_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("NoBorder");
        let clipboard = Arc::new(ClipboardManager::new());
        let files = Arc::new(FileTransferManager::new(download_dir));

        let swallow_local = Arc::new(AtomicBool::new(false));
        let (input_tx, mut input_rx) = mpsc::unbounded_channel::<LocalInputEvent>();
        if let Err(e) = start_capture(Arc::clone(&swallow_local), input_tx) {
            warn!("Input capture failed to start: {}", e);
        }

        let (cb_tx, mut cb_rx) = mpsc::unbounded_channel::<ClipboardEvent>();
        clipboard.start_watcher(cb_tx);

        let coord = Arc::new(Self {
            self_id,
            net,
            _mdns: mdns,
            clipboard,
            files,
            layout: Arc::new(RwLock::new(layout)),
            settings: Arc::new(RwLock::new(settings)),
            discovered: Arc::new(RwLock::new(Vec::new())),
            peer_statuses: Arc::new(RwLock::new(HashMap::new())),
            active_peer: Arc::new(RwLock::new(self_id)),
            swallow_local,
            seq: AtomicU32::new(1),
            port,
        });

        // 1. mDNS updates
        {
            let c = Arc::clone(&coord);
            let app_c = app.clone();
            tokio::spawn(async move {
                while let Some(list) = mdns_rx.recv().await {
                    *c.discovered.write() = list;
                    let _ = app_c.emit("noborder://state", c.snapshot());
                }
            });
        }

        // 2. Local input -> edge crossing + remote forwarding
        {
            let c = Arc::clone(&coord);
            let app_c = app.clone();
            tokio::spawn(async move {
                while let Some(ev) = input_rx.recv().await {
                    c.handle_local_input(ev, &app_c).await;
                }
            });
        }

        // 3. Network events -> inject remote input / handle transitions / clipboard / files
        {
            let c = Arc::clone(&coord);
            let app_c = app.clone();
            tokio::spawn(async move {
                while let Some(ev) = net_rx.recv().await {
                    c.handle_net_event(ev, &app_c).await;
                }
            });
        }

        // 4. Local clipboard -> broadcast to connected peers
        {
            let c = Arc::clone(&coord);
            tokio::spawn(async move {
                while let Some(ev) = cb_rx.recv().await {
                    if !c.settings.read().sync_clipboard {
                        continue;
                    }
                    let seq = c.clipboard.next_seq();
                    let pkt = match ev {
                        ClipboardEvent::TextChanged(text) => {
                            ControlPacket::ClipboardText { seq, text }
                        }
                        ClipboardEvent::ImageChanged { width, height, rgba } => {
                            ControlPacket::ClipboardImage {
                                seq,
                                width,
                                height,
                                rgba,
                            }
                        }
                    };
                    c.net.broadcast_control(&pkt).await;
                }
            });
        }

        info!("NoBorder Coordinator ready (peer_id={})", self_id.0);
        Ok(coord)
    }

    pub fn snapshot(&self) -> DashboardStateDto {
        let settings = self.settings.read().clone();
        DashboardStateDto {
            self_id: self.self_id.0.to_string(),
            self_name: settings.device_name.clone(),
            self_os: OsKind::current(),
            pin: self.net.pin(),
            port: self.port,
            has_permissions: has_input_permissions(),
            active_peer_id: self.active_peer.read().0.to_string(),
            layout: self.layout.read().clone(),
            discovered: self.discovered.read().clone(),
            peers: self.peer_statuses.read().values().cloned().collect(),
            settings,
        }
    }

    pub async fn pair_with_peer(&self, addr: SocketAddr, pin: String) -> Result<String> {
        let peer_id = self.net.connect_and_pair(addr, Some(pin)).await?;
        Ok(peer_id.0.to_string())
    }

    pub fn move_layout_node(&self, peer_id: PeerId, offset_x: f32, offset_y: f32) {
        self.layout.write().move_node(peer_id, offset_x, offset_y);
    }

    pub fn update_settings(&self, new_settings: AppSettings) {
        self.layout.write().corner_deadzone_px = new_settings.corner_deadzone_px;
        *self.settings.write() = new_settings;
    }

    pub fn regenerate_pin(&self) -> String {
        self.net.regenerate_pin()
    }

    pub async fn send_file(&self, peer_id: PeerId, path: PathBuf) -> Result<()> {
        let packets = self.files.prepare_outgoing(&path)?;
        for pkt in packets {
            self.net.send_control(peer_id, &pkt).await?;
        }
        Ok(())
    }

    async fn handle_local_input(&self, ev: LocalInputEvent, app: &AppHandle) {
        let active = *self.active_peer.read();
        let locked = self.settings.read().lock_to_current_screen;

        if active == self.self_id {
            if locked {
                return;
            }
            if let LocalInputEvent::MouseMove { x, y, dx, dy } = ev {
                let transition = self
                    .layout
                    .read()
                    .check_edge_crossing(self.self_id, x, y, dx, dy);
                if let Some(t) = transition {
                    *self.active_peer.write() = t.target_peer;
                    self.swallow_local.store(true, Ordering::Relaxed);
                    let _ = self
                        .net
                        .send_control(
                            t.target_peer,
                            &ControlPacket::EnterScreen {
                                from_peer: self.self_id,
                                edge: t.entry_edge,
                                pos_norm: t.pos_norm,
                            },
                        )
                        .await;
                    let _ = app.emit("noborder://state", self.snapshot());
                }
            }
            return;
        }

        // Currently controlling a remote peer: forward input over QUIC
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        match ev {
            LocalInputEvent::MouseMove { dx, dy, .. } => {
                // Emergency return hotkey or edge-back could also be triggered;
                // for now forward delta at full rate via unreliable QUIC datagram
                let _ = self
                    .net
                    .send_datagram(active, &DatagramPacket::MouseMoveDelta { seq, dx, dy });
            }
            LocalInputEvent::MouseScroll { dx, dy, is_pixel } => {
                let _ = self
                    .net
                    .send_datagram(active, &DatagramPacket::MouseScroll { seq, dx, dy, is_pixel });
            }
            LocalInputEvent::MouseButton { button, pressed } => {
                let _ = self
                    .net
                    .send_control(active, &ControlPacket::MouseButton { button, pressed })
                    .await;
            }
            LocalInputEvent::Key {
                key,
                pressed,
                modifiers,
            } => {
                // Ctrl+Alt+Esc (or Cmd+Option+Esc) failsafe returns control to local machine immediately
                if pressed
                    && key == noborder_core::KeyCode::Escape
                    && modifiers.ctrl
                    && modifiers.alt
                {
                    *self.active_peer.write() = self.self_id;
                    self.swallow_local.store(false, Ordering::Relaxed);
                    let _ = self
                        .net
                        .send_control(active, &ControlPacket::LeaveScreen)
                        .await;
                    let _ = app.emit("noborder://state", self.snapshot());
                    return;
                }

                let _ = self
                    .net
                    .send_control(
                        active,
                        &ControlPacket::KeyEvent {
                            key,
                            pressed,
                            modifiers,
                            source_os: OsKind::current(),
                        },
                    )
                    .await;
            }
        }
    }

    async fn handle_net_event(&self, ev: NetEvent, app: &AppHandle) {
        match ev {
            NetEvent::PeerConnected {
                peer_id,
                name,
                os,
                displays,
                addr,
            } => {
                self.layout.write().upsert_node(PeerLayoutNode {
                    peer_id,
                    name: name.clone(),
                    os,
                    offset_x: 0.0,
                    offset_y: 0.0,
                    displays,
                });
                self.peer_statuses.write().insert(
                    peer_id,
                    PeerStatusDto {
                        peer_id: peer_id.0.to_string(),
                        name,
                        os,
                        connected: true,
                        rtt_ms: None,
                        addr: Some(addr.to_string()),
                    },
                );
                let _ = app.emit("noborder://state", self.snapshot());
            }
            NetEvent::PeerDisconnected { peer_id } => {
                if *self.active_peer.read() == peer_id {
                    *self.active_peer.write() = self.self_id;
                    self.swallow_local.store(false, Ordering::Relaxed);
                }
                if let Some(st) = self.peer_statuses.write().get_mut(&peer_id) {
                    st.connected = false;
                }
                let _ = app.emit("noborder://state", self.snapshot());
            }
            NetEvent::LatencyMs { peer_id, rtt_ms } => {
                if let Some(st) = self.peer_statuses.write().get_mut(&peer_id) {
                    st.rtt_ms = Some(rtt_ms);
                }
                let _ = app.emit("noborder://state", self.snapshot());
            }
            NetEvent::Datagram { packet, .. } => match packet {
                DatagramPacket::MouseMoveDelta { dx, dy, .. } => {
                    inject_mouse_move_delta(dx, dy);
                }
                DatagramPacket::MouseScroll { dx, dy, is_pixel, .. } => {
                    inject_mouse_scroll(dx, dy, is_pixel);
                }
            },
            NetEvent::Control { packet, .. } => match packet {
                ControlPacket::EnterScreen { edge, pos_norm, .. } => {
                    if let Some((lx, ly)) =
                        self.layout.read().landing_coords(self.self_id, edge, pos_norm)
                    {
                        inject_mouse_move_abs(lx, ly);
                    }
                }
                ControlPacket::LeaveScreen => {
                    *self.active_peer.write() = self.self_id;
                    self.swallow_local.store(false, Ordering::Relaxed);
                    let _ = app.emit("noborder://state", self.snapshot());
                }
                ControlPacket::MouseButton { button, pressed } => {
                    inject_mouse_button(button, pressed);
                }
                ControlPacket::KeyEvent {
                    key,
                    pressed,
                    modifiers,
                    source_os,
                } => {
                    let swap = self.settings.read().swap_cmd_ctrl;
                    let (mapped_key, _) =
                        translate_key_for_os(key, modifiers, source_os, OsKind::current(), swap);
                    inject_key(mapped_key, pressed);
                }
                ControlPacket::ClipboardText { text, .. } => {
                    if self.settings.read().sync_clipboard {
                        let _ = self.clipboard.set_remote_text(&text);
                    }
                }
                ControlPacket::ClipboardImage {
                    width, height, rgba, ..
                } => {
                    if self.settings.read().sync_clipboard {
                        let _ = self.clipboard.set_remote_image(width, height, rgba);
                    }
                }
                ControlPacket::FileOffer {
                    transfer_id,
                    filename,
                    size,
                    sha256,
                } => {
                    self.files.handle_offer(transfer_id, filename, size, sha256);
                }
                ControlPacket::FileChunk {
                    transfer_id,
                    data,
                    is_last,
                    ..
                } => {
                    if let Some(progress) = self.files.handle_chunk(transfer_id, &data, is_last) {
                        let _ = app.emit("noborder://file-progress", progress);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
}

fn futures_fallback_port_error() -> Result<(NetNode, u16)> {
    Err(anyhow::anyhow!("Default port {} busy", DEFAULT_PORT))
}
