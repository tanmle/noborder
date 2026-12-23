use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use noborder_clipboard::{ClipboardEvent, ClipboardManager, FileTransferManager};
use noborder_core::{
    translate_key_for_os, ControlPacket, DatagramPacket, InputRouter, MouseBtn, OsKind, PeerId,
    PeerLayoutNode, RouteAction, VirtualLayout,
};
use noborder_input::{
    get_displays, has_input_permissions, inject_key, inject_mouse_button, inject_mouse_move_abs,
    inject_mouse_scroll, is_screen_locked, park_cursor_center, release_all_modifiers,
    release_injected_buttons, set_cursor_hidden, start_capture, stop_capture, LocalInputEvent,
};
use noborder_net::{
    get_primary_lan_ip, DiscoveredPeer, MdnsDiscovery, NetEvent, NetNode, DEFAULT_PORT,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};
use tokio::sync::mpsc;
use tracing::{info, warn};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub device_name: String,
    pub swap_cmd_ctrl: bool,
    pub sync_clipboard: bool,
    pub corner_deadzone_px: f32,
    pub lock_to_current_screen: bool,
    pub receive_only: bool,
    pub auto_connect: bool,
    pub launch_at_startup: bool,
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
            receive_only: cfg!(target_os = "macos"),
            auto_connect: false,
            launch_at_startup: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedState {
    self_id: Uuid,
    trusted_peers: Vec<Uuid>,
    #[serde(flatten)]
    settings: AppSettings,
    #[serde(default)]
    aliases: HashMap<Uuid, String>,
    #[serde(default)]
    layout_offsets: HashMap<Uuid, (f32, f32)>,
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
pub struct PendingPairDto {
    pub peer_id: String,
    pub name: String,
    pub os: OsKind,
    pub addr: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DashboardStateDto {
    pub self_id: String,
    pub self_name: String,
    pub self_os: OsKind,
    pub local_ip: Option<String>,
    pub pin: String,
    pub port: u16,
    pub has_permissions: bool,
    pub active_peer_id: String,
    pub layout: VirtualLayout,
    pub discovered: Vec<DiscoveredPeer>,
    pub peers: Vec<PeerStatusDto>,
    pub pending_pairs: Vec<PendingPairDto>,
    pub settings: AppSettings,
}

pub struct Coordinator {
    self_id: PeerId,
    net: NetNode,
    _mdns: Option<MdnsDiscovery>,
    clipboard: Arc<ClipboardManager>,
    files: Arc<FileTransferManager>,
    layout: Arc<RwLock<VirtualLayout>>,
    router: Arc<RwLock<InputRouter>>,
    settings: Arc<RwLock<AppSettings>>,
    discovered: Arc<RwLock<Vec<DiscoveredPeer>>>,
    peer_statuses: Arc<RwLock<HashMap<PeerId, PeerStatusDto>>>,
    pending_pairs: Arc<RwLock<Vec<PendingPairDto>>>,
    aliases: Arc<RwLock<HashMap<Uuid, String>>>,
    layout_offsets: Arc<RwLock<HashMap<Uuid, (f32, f32)>>>,
    manually_disconnected: Arc<RwLock<HashSet<PeerId>>>,
    swallow_local: Arc<AtomicBool>,
    remote_controlled: Arc<AtomicBool>,
    screen_locked: Arc<AtomicBool>,
    input_tx: mpsc::UnboundedSender<LocalInputEvent>,
    capture_running: AtomicBool,
    buttons_mask: AtomicU32,
    seq: AtomicU32,
    epoch: Instant,
    port: u16,
    state_path: PathBuf,
}

impl Coordinator {
    pub async fn init(app: AppHandle) -> Result<Arc<Self>> {
        let state_dir = dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("NoBorder");
        let _ = std::fs::create_dir_all(&state_dir);
        let state_path = state_dir.join("state.json");

        let PersistedState {
            self_id,
            trusted_peers,
            settings,
            aliases,
            layout_offsets,
        } = load_persisted_state(&state_path);
        let self_id = PeerId(self_id);
        let trusted_set: HashSet<PeerId> = trusted_peers.into_iter().map(PeerId).collect();
        let displays = get_displays();
        let self_os = OsKind::current();

        let (net_tx, mut net_rx) = mpsc::unbounded_channel::<NetEvent>();
        let (net, port) = match NetNode::start(
            self_id,
            settings.device_name.clone(),
            displays.clone(),
            DEFAULT_PORT,
            trusted_set.clone(),
            net_tx.clone(),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => {
                NetNode::start(
                    self_id,
                    settings.device_name.clone(),
                    displays.clone(),
                    0,
                    trusted_set,
                    net_tx,
                )
                .await?
            }
        };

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
                warn!("Discovery unavailable: {}", e);
                None
            }
        };

        let mut layout = VirtualLayout::new();
        layout.corner_deadzone_px = settings.corner_deadzone_px;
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
        let mut capture_running = false;
        if !settings.receive_only {
            if let Err(e) = start_capture(Arc::clone(&swallow_local), input_tx.clone()) {
                warn!("Input capture failed to start: {}", e);
            } else {
                capture_running = true;
            }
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
            router: Arc::new(RwLock::new(InputRouter::new(self_id))),
            settings: Arc::new(RwLock::new(settings)),
            discovered: Arc::new(RwLock::new(Vec::new())),
            peer_statuses: Arc::new(RwLock::new(HashMap::new())),
            pending_pairs: Arc::new(RwLock::new(Vec::new())),
            aliases: Arc::new(RwLock::new(aliases)),
            layout_offsets: Arc::new(RwLock::new(layout_offsets)),
            manually_disconnected: Arc::new(RwLock::new(HashSet::new())),
            swallow_local,
            remote_controlled: Arc::new(AtomicBool::new(false)),
            screen_locked: Arc::new(AtomicBool::new(false)),
            input_tx,
            capture_running: AtomicBool::new(capture_running),
            buttons_mask: AtomicU32::new(0),
            seq: AtomicU32::new(1),
            epoch: Instant::now(),
            port,
            state_path,
        });

        // 1. Discovery updates + auto-connect to trusted peers
        {
            let c = Arc::clone(&coord);
            let app_c = app.clone();
            tokio::spawn(async move {
                while let Some(list) = mdns_rx.recv().await {
                    *c.discovered.write() = list.clone();
                    if c.settings.read().auto_connect {
                        let trusted = c.net.trusted_peers();
                        for d in &list {
                            if trusted.contains(&d.peer_id)
                                && !c.net.is_connected(d.peer_id)
                                && !c.manually_disconnected.read().contains(&d.peer_id)
                            {
                                let net_c = c.net.clone();
                                let addr = SocketAddr::new(d.addr, d.port);
                                tokio::spawn(async move {
                                    let _ = net_c.connect_and_pair(addr, None).await;
                                });
                            }
                        }
                    }
                    let _ = app_c.emit("noborder://state", c.snapshot());
                }
            });
        }

        // 2. Local input -> InputRouter + ordered/datagram forwarding
        {
            let c = Arc::clone(&coord);
            let app_c = app.clone();
            tokio::spawn(async move {
                while let Some(ev) = input_rx.recv().await {
                    c.handle_local_input(ev, &app_c);
                }
            });
        }

        // 2b. Lock-screen watchdog: return cursor home & stop forwarding if workstation locks
        {
            let c = Arc::clone(&coord);
            let app_c = app.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_millis(250));
                let mut was_locked = false;
                loop {
                    interval.tick().await;
                    let locked = is_screen_locked();
                    c.screen_locked.store(locked, Ordering::Relaxed);
                    if locked && !was_locked {
                        if c.router.read().is_remote() {
                            c.return_home(None);
                            let _ = app_c.emit("noborder://state", c.snapshot());
                        }
                    }
                    was_locked = locked;
                }
            });
        }

        // 3. Network events
        {
            let c = Arc::clone(&coord);
            let app_c = app.clone();
            tokio::spawn(async move {
                while let Some(ev) = net_rx.recv().await {
                    c.handle_net_event(ev, &app_c);
                }
            });
        }

        // 4. Local clipboard -> broadcast over bulk lane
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
                    c.net.broadcast_bulk(&pkt).await;
                }
            });
        }

        info!("NoBorder Coordinator ready (peer_id={})", self_id.0);
        Ok(coord)
    }

    pub fn snapshot(&self) -> DashboardStateDto {
        let settings = self.settings.read().clone();
        let aliases = self.aliases.read();
        let discovered = self
            .discovered
            .read()
            .iter()
            .cloned()
            .map(|mut d| {
                if let Some(a) = aliases.get(&d.peer_id.0) {
                    d.name = a.clone();
                }
                d
            })
            .collect();
        let peers = self
            .peer_statuses
            .read()
            .values()
            .cloned()
            .map(|mut p| {
                if let Ok(u) = Uuid::parse_str(&p.peer_id) {
                    if let Some(a) = aliases.get(&u) {
                        p.name = a.clone();
                    }
                }
                p
            })
            .collect();
        let mut layout = self.layout.read().clone();
        for node in &mut layout.nodes {
            if let Some(a) = aliases.get(&node.peer_id.0) {
                node.name = a.clone();
            }
        }
        DashboardStateDto {
            self_id: self.self_id.0.to_string(),
            self_name: aliases
                .get(&self.self_id.0)
                .cloned()
                .unwrap_or_else(|| settings.device_name.clone()),
            self_os: OsKind::current(),
            local_ip: get_primary_lan_ip(),
            pin: self.net.pin(),
            port: self.port,
            has_permissions: has_input_permissions(),
            active_peer_id: self.router.read().active().0.to_string(),
            layout,
            discovered,
            peers,
            pending_pairs: self.pending_pairs.read().clone(),
            settings,
        }
    }

    pub fn set_device_alias(&self, peer_id: PeerId, alias: String) {
        let trimmed = alias.trim().to_string();
        if trimmed.is_empty() {
            self.aliases.write().remove(&peer_id.0);
        } else {
            self.aliases.write().insert(peer_id.0, trimmed.clone());
            if peer_id == self.self_id {
                self.settings.write().device_name = trimmed.clone();
            }
        }
        self.save_trusted();
    }

    pub async fn pair_with_peer(&self, addr: SocketAddr, pin: Option<String>) -> Result<String> {
        let peer_id = self.net.connect_and_pair(addr, pin).await?;
        self.manually_disconnected.write().remove(&peer_id);
        Ok(peer_id.0.to_string())
    }

    pub fn respond_to_pair(&self, peer_id: PeerId, accept: bool) {
        self.pending_pairs
            .write()
            .retain(|p| p.peer_id != peer_id.0.to_string());
        self.net.respond_to_pair(peer_id, accept);
    }

    pub fn disconnect_peer(&self, peer_id: PeerId) {
        self.manually_disconnected.write().insert(peer_id);
        if self.router.read().active() == peer_id {
            self.return_home(None);
        }
        self.net.disconnect_peer(peer_id);
    }

    pub fn move_layout_node(&self, peer_id: PeerId, offset_x: f32, offset_y: f32) {
        {
            let mut layout = self.layout.write();
            layout.move_node(peer_id, offset_x, offset_y);
            layout.snap_node(peer_id);
        }
        self.record_layout_offsets();
        self.broadcast_layout_sync();
    }

    pub fn arrange_layout(&self) {
        self.layout.write().auto_arrange(self.self_id);
        self.record_layout_offsets();
        self.broadcast_layout_sync();
    }

    fn record_layout_offsets(&self) {
        {
            let layout = self.layout.read();
            let mut offsets = self.layout_offsets.write();
            for node in &layout.nodes {
                if node.peer_id == self.self_id {
                    continue;
                }
                if let Some((dx, dy)) = layout.peer_delta(self.self_id, node.peer_id) {
                    offsets.insert(node.peer_id.0, (dx, dy));
                }
            }
        }
        self.save_trusted();
    }

    fn broadcast_layout_sync(&self) {
        let syncs: Vec<(PeerId, f32, f32)> = {
            let layout = self.layout.read();
            self.net
                .connected_peers()
                .into_iter()
                .filter_map(|pid| {
                    layout
                        .peer_delta(self.self_id, pid)
                        .map(|(dx, dy)| (pid, dx, dy))
                })
                .collect()
        };
        for (pid, dx, dy) in syncs {
            let _ = self.net.send_control(pid, ControlPacket::LayoutSync { dx, dy });
        }
    }

    pub fn update_settings(&self, new_settings: AppSettings) {
        self.layout.write().corner_deadzone_px = new_settings.corner_deadzone_px;
        let receive_only = new_settings.receive_only;
        let launch_at_startup = new_settings.launch_at_startup;
        *self.settings.write() = new_settings;
        if let Err(e) = crate::autostart::set_autostart(launch_at_startup) {
            warn!("Failed to update launch_at_startup: {}", e);
        }
        self.save_trusted();

        if receive_only {
            if self.capture_running.swap(false, Ordering::SeqCst) {
                stop_capture();
                if self.router.read().is_remote() {
                    self.return_home(None);
                }
                self.buttons_mask.store(0, Ordering::Relaxed);
            }
        } else if !self.capture_running.swap(true, Ordering::SeqCst) {
            if let Err(e) = start_capture(Arc::clone(&self.swallow_local), self.input_tx.clone()) {
                warn!("Failed to start input capture: {}", e);
                self.capture_running.store(false, Ordering::SeqCst);
            }
        }
    }

    pub fn regenerate_pin(&self) -> String {
        self.net.regenerate_pin()
    }

    pub async fn send_file(&self, peer_id: PeerId, path: PathBuf) -> Result<()> {
        let packets = self.files.prepare_outgoing(&path)?;
        self.net.send_bulk(peer_id, &packets).await
    }

    fn save_trusted(&self) {
        let state = PersistedState {
            self_id: self.self_id.0,
            trusted_peers: self.net.trusted_peers().into_iter().map(|p| p.0).collect(),
            settings: self.settings.read().clone(),
            aliases: self.aliases.read().clone(),
            layout_offsets: self.layout_offsets.read().clone(),
        };
        if let Ok(json) = serde_json::to_string_pretty(&state) {
            let _ = std::fs::write(&self.state_path, json);
        }
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    fn return_home(&self, landing: Option<(f32, f32)>) {
        let prev = self.router.write().reset_to_local(self.now_ms());
        self.swallow_local.store(false, Ordering::Relaxed);
        self.buttons_mask.store(0, Ordering::Relaxed);
        set_cursor_hidden(false);
        release_all_modifiers();
        if let Some((lx, ly)) = landing {
            inject_mouse_move_abs(lx, ly);
        }
        if let Some(peer) = prev {
            let _ = self.net.send_control(peer, ControlPacket::LeaveScreen);
        }
    }

    fn handle_local_input(&self, ev: LocalInputEvent, app: &AppHandle) {
        // Events captured just before Safe Mode was switched on may still be queued.
        if self.settings.read().receive_only {
            return;
        }
        if self.screen_locked.load(Ordering::Relaxed) || is_screen_locked() {
            self.screen_locked.store(true, Ordering::Relaxed);
            if self.router.read().is_remote() {
                self.return_home(None);
                let _ = app.emit("noborder://state", self.snapshot());
            }
            return;
        }
        let locked = self.settings.read().lock_to_current_screen;
        let now_ms = self.now_ms();

        match ev {
            LocalInputEvent::MouseMove { x, y, dx, dy } => {
                if locked && !self.router.read().is_remote() {
                    return;
                }
                if self.remote_controlled.load(Ordering::Relaxed) && !self.router.read().is_remote() {
                    return;
                }

                let buttons_down = self.buttons_mask.load(Ordering::Relaxed) != 0;
                let action = {
                    let layout = self.layout.read();
                    self.router
                        .write()
                        .on_move(&layout, x, y, dx, dy, buttons_down, now_ms)
                };

                match action {
                    RouteAction::None => {}
                    RouteAction::Enter { peer, x, y } => {
                        self.swallow_local.store(true, Ordering::Relaxed);
                        set_cursor_hidden(true);
                        release_all_modifiers();
                        park_cursor_center();
                        let _ = self.net.send_control(
                            peer,
                            ControlPacket::EnterScreen {
                                from_peer: self.self_id,
                                x,
                                y,
                            },
                        );
                        let _ = app.emit("noborder://state", self.snapshot());
                    }
                    RouteAction::Move { peer, x, y } => {
                        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
                        let _ = self
                            .net
                            .send_datagram(peer, &DatagramPacket::MouseMoveAbs { seq, x, y });
                    }
                    RouteAction::Return { from, x, y } => {
                        self.swallow_local.store(false, Ordering::Relaxed);
                        self.buttons_mask.store(0, Ordering::Relaxed);
                        set_cursor_hidden(false);
                        release_all_modifiers();
                        inject_mouse_move_abs(x, y);
                        let _ = self.net.send_control(from, ControlPacket::LeaveScreen);
                        let _ = app.emit("noborder://state", self.snapshot());
                    }
                    RouteAction::Hop { from, to, x, y } => {
                        let _ = self.net.send_control(from, ControlPacket::LeaveScreen);
                        let _ = self.net.send_control(
                            to,
                            ControlPacket::EnterScreen {
                                from_peer: self.self_id,
                                x,
                                y,
                            },
                        );
                        let _ = app.emit("noborder://state", self.snapshot());
                    }
                }
            }
            LocalInputEvent::MouseButton { button, pressed } => {
                let bit = match button {
                    MouseBtn::Left => 1,
                    MouseBtn::Right => 2,
                    MouseBtn::Middle => 4,
                    MouseBtn::Back => 8,
                    MouseBtn::Forward => 16,
                };
                if pressed {
                    self.buttons_mask.fetch_or(bit, Ordering::Relaxed);
                } else {
                    self.buttons_mask.fetch_and(!bit, Ordering::Relaxed);
                }
                let active = self.router.read().active();
                if active != self.self_id {
                    let _ = self
                        .net
                        .send_control(active, ControlPacket::MouseButton { button, pressed });
                }
            }
            LocalInputEvent::MouseScroll { dx, dy, is_pixel } => {
                let active = self.router.read().active();
                if active != self.self_id {
                    let seq = self.seq.fetch_add(1, Ordering::Relaxed);
                    let _ = self
                        .net
                        .send_datagram(active, &DatagramPacket::MouseScroll { seq, dx, dy, is_pixel });
                }
            }
            LocalInputEvent::Key {
                key,
                pressed,
                modifiers,
            } => {
                let active = self.router.read().active();
                if active == self.self_id {
                    return;
                }
                // Ctrl+Alt+Esc emergency return home
                if pressed
                    && key == noborder_core::KeyCode::Escape
                    && modifiers.ctrl
                    && modifiers.alt
                {
                    self.return_home(None);
                    let _ = app.emit("noborder://state", self.snapshot());
                    return;
                }
                let _ = self.net.send_control(
                    active,
                    ControlPacket::KeyEvent {
                        key,
                        pressed,
                        modifiers,
                        source_os: OsKind::current(),
                    },
                );
            }
        }
    }

    fn handle_net_event(&self, ev: NetEvent, app: &AppHandle) {
        match ev {
            NetEvent::IncomingPairRequest {
                peer_id,
                name,
                os,
                addr,
            } => {
                let mut list = self.pending_pairs.write();
                let pid_str = peer_id.0.to_string();
                if !list.iter().any(|p| p.peer_id == pid_str) {
                    list.push(PendingPairDto {
                        peer_id: pid_str,
                        name,
                        os,
                        addr: addr.to_string(),
                    });
                }
                drop(list);
                let _ = app.emit("noborder://state", self.snapshot());
            }
            NetEvent::PairSuccess { .. } => {
                self.save_trusted();
                let _ = app.emit("noborder://state", self.snapshot());
            }
            NetEvent::PeerConnected {
                peer_id,
                name,
                os,
                displays,
                addr,
            } => {
                self.manually_disconnected.write().remove(&peer_id);
                let saved_offset = self.layout_offsets.read().get(&peer_id.0).copied();
                {
                    let mut layout = self.layout.write();
                    if let Some((dx, dy)) = saved_offset {
                        let (sx, sy) = layout
                            .node(self.self_id)
                            .map(|n| (n.offset_x, n.offset_y))
                            .unwrap_or((0.0, 0.0));
                        if let Some(existing) = layout.nodes.iter_mut().find(|n| n.peer_id == peer_id)
                        {
                            existing.name = name.clone();
                            existing.os = os;
                            existing.displays = displays;
                            existing.offset_x = sx + dx;
                            existing.offset_y = sy + dy;
                        } else {
                            layout.nodes.push(PeerLayoutNode {
                                peer_id,
                                name: name.clone(),
                                os,
                                offset_x: sx + dx,
                                offset_y: sy + dy,
                                displays,
                            });
                        }
                    } else {
                        layout.upsert_node(PeerLayoutNode {
                            peer_id,
                            name: name.clone(),
                            os,
                            offset_x: 0.0,
                            offset_y: 0.0,
                            displays,
                        });
                    }
                }
                if saved_offset.is_none() {
                    self.record_layout_offsets();
                }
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
                if saved_offset.is_some() || self.self_id.0 < peer_id.0 {
                    if let Some((dx, dy)) = self.layout.read().peer_delta(self.self_id, peer_id) {
                        let _ = self
                            .net
                            .send_control(peer_id, ControlPacket::LayoutSync { dx, dy });
                    }
                }
                let _ = app.emit("noborder://state", self.snapshot());
            }
            NetEvent::PeerDisconnected {
                peer_id,
                user_initiated,
            } => {
                if user_initiated {
                    self.manually_disconnected.write().insert(peer_id);
                }
                if self.router.read().active() == peer_id {
                    self.return_home(None);
                }
                if self.remote_controlled.swap(false, Ordering::Relaxed) {
                    release_all_modifiers();
                    release_injected_buttons();
                }
                self.layout.write().remove_node(peer_id);
                self.peer_statuses.write().remove(&peer_id);
                let _ = app.emit("noborder://state", self.snapshot());
            }
            NetEvent::LatencyMs { peer_id, rtt_ms } => {
                if let Some(st) = self.peer_statuses.write().get_mut(&peer_id) {
                    st.rtt_ms = Some(rtt_ms);
                }
                let _ = app.emit("noborder://state", self.snapshot());
            }
            NetEvent::Datagram { packet, .. } => match packet {
                DatagramPacket::MouseMoveAbs { x, y, .. } => {
                    inject_mouse_move_abs(x, y);
                }
                DatagramPacket::MouseScroll { dx, dy, is_pixel, .. } => {
                    inject_mouse_scroll(dx, dy, is_pixel);
                }
            },
            NetEvent::Control { from, packet } => match packet {
                ControlPacket::EnterScreen { x, y, .. } => {
                    self.remote_controlled.store(true, Ordering::Relaxed);
                    release_all_modifiers();
                    inject_mouse_move_abs(x, y);
                }
                ControlPacket::LeaveScreen => {
                    self.remote_controlled.store(false, Ordering::Relaxed);
                    if self.router.read().active() == from {
                        self.return_home(None);
                    }
                    release_all_modifiers();
                    release_injected_buttons();
                    let _ = app.emit("noborder://state", self.snapshot());
                }
                ControlPacket::LayoutSync { dx, dy } => {
                    self.layout.write().apply_peer_delta(self.self_id, from, dx, dy);
                    self.record_layout_offsets();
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
                    let (mapped_key, mapped_mods) =
                        translate_key_for_os(key, modifiers, source_os, OsKind::current(), swap);
                    inject_key(mapped_key, pressed, mapped_mods);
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

fn load_persisted_state(path: &Path) -> PersistedState {
    let mut state = std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<PersistedState>(&raw).ok())
        .unwrap_or_else(|| PersistedState {
            self_id: Uuid::new_v4(),
            trusted_peers: Vec::new(),
            settings: AppSettings::default(),
            aliases: HashMap::new(),
            layout_offsets: HashMap::new(),
        });
    // The alias is the only user-chosen name; otherwise follow the current hostname.
    state.settings.device_name = state
        .aliases
        .get(&state.self_id)
        .cloned()
        .unwrap_or_else(|| AppSettings::default().device_name);
    if cfg!(target_os = "macos") {
        state.settings.receive_only = true;
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(json: &str) -> PersistedState {
        let path = std::env::temp_dir().join(format!("noborder-test-{}.json", Uuid::new_v4()));
        std::fs::write(&path, json).unwrap();
        let state = load_persisted_state(&path);
        std::fs::remove_file(&path).unwrap();
        state
    }

    #[test]
    fn settings_survive_a_restart() {
        let mut saved = load("");
        saved.settings.receive_only = true;
        saved.settings.swap_cmd_ctrl = false;
        saved.settings.sync_clipboard = false;
        saved.settings.lock_to_current_screen = true;
        saved.layout_offsets.insert(Uuid::new_v4(), (1.5, -2.0));

        let loaded = load(&serde_json::to_string(&saved).unwrap());
        assert!(loaded.settings.receive_only);
        assert!(!loaded.settings.swap_cmd_ctrl);
        assert!(!loaded.settings.sync_clipboard);
        assert!(loaded.settings.lock_to_current_screen);
        assert_eq!(loaded.self_id, saved.self_id);
        assert_eq!(loaded.layout_offsets, saved.layout_offsets);
    }

    #[test]
    fn state_file_from_v0_3_9_keeps_its_identity_and_settings() {
        let id = Uuid::new_v4();
        let peer = Uuid::new_v4();
        let loaded = load(&format!(
            r#"{{"self_id":"{id}","trusted_peers":["{peer}"],"auto_connect":true,
                "launch_at_startup":true,"aliases":{{"{id}":"Desk"}},"layout_offsets":{{"{peer}":[1920.0,0.0]}}}}"#
        ));
        assert_eq!(loaded.self_id, id);
        assert_eq!(loaded.trusted_peers, vec![peer]);
        assert!(loaded.settings.auto_connect && loaded.settings.launch_at_startup);
        assert!(loaded.settings.swap_cmd_ctrl && loaded.settings.sync_clipboard);
        assert_eq!(loaded.settings.device_name, "Desk");
        assert_eq!(loaded.layout_offsets[&peer], (1920.0, 0.0));
    }
}
