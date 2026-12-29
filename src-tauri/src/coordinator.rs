use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use noborder_clipboard::{
    decode_png, encode_png, ClipboardContent, FileReceiver, FileTransferProgress, OutgoingFile,
};
use noborder_core::{
    switch_hotkey_index, translate_key_for_os, ControlPacket, DatagramPacket, InputRouter, KeyCode,
    MouseBtn, OsKind, PeerId, PeerLayoutNode, RouteAction, VirtualLayout,
};
use noborder_input::LocalInputEvent;
use noborder_net::{
    get_primary_lan_ip, write_atomic, BulkPacket, DiscoveredPeer, Fingerprint, Identity, MdnsDiscovery, NetEvent,
    NetNode, BULK_QUEUE,
};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, Notify};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::platform::Platform;

/// Copied files are sent along on a screen switch only up to these limits;
/// bigger ones are for the explicit "send file" path.
const MAX_CLIPBOARD_FILES: usize = 64;
const MAX_CLIPBOARD_FILES_BYTES: u64 = 100 * 1024 * 1024;
/// While we control a peer: how often it is checked on...
const WATCH_INTERVAL: Duration = Duration::from_millis(100);
/// ...and how long it may stay silent before the mouse and keyboard come home.
/// Wi-Fi hiccups are shorter; waiting for the connection to time out takes 15 s.
const SILENCE_LIMIT: Duration = Duration::from_millis(800);
/// Waits between attempts to get a dropped trusted peer back (about 5 minutes
/// in total; after that, discovery reconnects when the peer shows up again).
const RECONNECT_DELAYS_SECS: [u64; 11] = [1, 2, 4, 8, 15, 30, 30, 30, 60, 60, 60];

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
    pub switch_hotkeys: bool,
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
            switch_hotkeys: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedState {
    self_id: Uuid,
    /// Paired machines and the certificate fingerprint each must present.
    #[serde(default)]
    trusted: HashMap<Uuid, Fingerprint>,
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
    /// False while it is connected but has stopped answering.
    pub responding: bool,
    pub rtt_ms: Option<f32>,
    pub addr: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PendingPairDto {
    pub peer_id: String,
    pub name: String,
    pub os: OsKind,
    pub addr: String,
    /// Shown on both machines; the users check that it is the same.
    pub code: String,
    /// False when this machine is the one asking to connect.
    pub incoming: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DashboardStateDto {
    pub version: &'static str,
    pub self_id: String,
    pub self_name: String,
    pub self_os: OsKind,
    pub local_ip: Option<String>,
    pub pin: String,
    pub port: u16,
    pub has_permissions: bool,
    pub active_peer_id: String,
    pub layout: VirtualLayout,
    /// Machines in the order Ctrl+Alt+F1, F2... select them.
    pub switch_order: Vec<String>,
    pub discovered: Vec<DiscoveredPeer>,
    pub peers: Vec<PeerStatusDto>,
    pub trusted_peer_ids: Vec<String>,
    pub pending_pairs: Vec<PendingPairDto>,
    pub settings: AppSettings,
}

/// Something the window should show, if there is one.
pub enum UiEvent {
    StateChanged,
    /// Another machine asks to pair and someone has to answer soon.
    PairRequest,
    FileProgress(FileTransferProgress),
}

pub struct Config {
    /// Holds `state.json` and this machine's identity.
    pub state_dir: PathBuf,
    pub download_dir: PathBuf,
    /// Scratch space for copied files received from other machines.
    pub clipboard_dir: PathBuf,
    /// Preferred UDP port; another one is used if it is taken.
    pub port: u16,
    pub discovery: bool,
    pub platform: Arc<dyn Platform>,
    pub on_ui_event: Box<dyn Fn(UiEvent) + Send + Sync>,
}

struct PeerInfo {
    name: String,
    os: OsKind,
    addr: SocketAddr,
}

pub struct Coordinator {
    self_id: PeerId,
    platform: Arc<dyn Platform>,
    on_ui_event: Box<dyn Fn(UiEvent) + Send + Sync>,
    net: NetNode,
    discovery: Option<MdnsDiscovery>,
    files: FileReceiver,
    layout: RwLock<VirtualLayout>,
    router: RwLock<InputRouter>,
    settings: RwLock<AppSettings>,
    discovered: RwLock<Vec<DiscoveredPeer>>,
    peers: RwLock<HashMap<PeerId, PeerInfo>>,
    pending_pairs: RwLock<Vec<PendingPairDto>>,
    aliases: RwLock<HashMap<Uuid, String>>,
    layout_offsets: RwLock<HashMap<Uuid, (f32, f32)>>,
    manually_disconnected: RwLock<HashSet<PeerId>>,
    reconnecting: Mutex<HashSet<PeerId>>,
    /// Per peer, the local clipboard change count that peer is in sync with.
    clipboard_synced: Mutex<HashMap<PeerId, u64>>,
    swallow_local: Arc<AtomicBool>,
    remote_controlled: AtomicBool,
    /// When control last moved to a peer, from which its silence is counted.
    entered_at: Mutex<Instant>,
    /// Connected peers that stopped answering. Control does not move to them.
    unresponsive: Mutex<HashSet<PeerId>>,
    /// Newest pointer packet applied per controlling peer. Motion travels on
    /// an unordered lane, and late motion must not undo a newer position.
    pointer_seq: Mutex<HashMap<PeerId, u32>>,
    /// Wakes the watchdog, which only runs while there is a peer to watch.
    entered_remote: Notify,
    input_tx: mpsc::UnboundedSender<LocalInputEvent>,
    capture_running: AtomicBool,
    buttons_mask: AtomicU32,
    seq: AtomicU32,
    epoch: Instant,
    port: u16,
    state_path: PathBuf,
    save_lock: Mutex<()>,
}

impl Coordinator {
    pub async fn init(config: Config) -> Result<Arc<Self>> {
        let Config {
            state_dir,
            download_dir,
            clipboard_dir,
            port,
            discovery,
            platform,
            on_ui_event,
        } = config;
        std::fs::create_dir_all(&state_dir)?;
        let state_path = state_dir.join("state.json");
        let identity = Identity::load_or_create(&state_dir)?;

        let PersistedState {
            self_id,
            trusted,
            settings,
            aliases,
            layout_offsets,
        } = load_persisted_state(&state_path);
        let self_id = PeerId(self_id);
        let trusted: HashMap<PeerId, Fingerprint> =
            trusted.into_iter().map(|(id, fp)| (PeerId(id), fp)).collect();
        let displays = platform.displays();
        let self_os = OsKind::current();

        let (net_tx, mut net_rx) = mpsc::unbounded_channel::<NetEvent>();
        let (bulk_tx, mut bulk_rx) = mpsc::channel::<BulkPacket>(BULK_QUEUE);
        let start = |port| {
            NetNode::start(
                self_id,
                settings.device_name.clone(),
                displays.clone(),
                port,
                &identity,
                trusted.clone(),
                net_tx.clone(),
                bulk_tx.clone(),
            )
        };
        let (net, port) = match start(port).await {
            Ok(started) => started,
            Err(_) => start(0).await?,
        };

        let (discovery_tx, mut discovery_rx) = mpsc::unbounded_channel::<Vec<DiscoveredPeer>>();
        let discovery = discovery
            .then(|| MdnsDiscovery::start(self_id, &settings.device_name, self_os, port, discovery_tx))
            .and_then(|started| started.map_err(|e| warn!("Discovery unavailable: {}", e)).ok());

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

        let swallow_local = Arc::new(AtomicBool::new(false));
        let (input_tx, mut input_rx) = mpsc::unbounded_channel::<LocalInputEvent>();
        let capture_running = !settings.receive_only
            && platform
                .start_capture(Arc::clone(&swallow_local), input_tx.clone())
                .map_err(|e| warn!("Input capture failed to start: {}", e))
                .is_ok();

        let (displays_tx, mut displays_rx) = mpsc::unbounded_channel::<()>();
        platform.watch_displays(displays_tx);

        let coord = Arc::new(Self {
            self_id,
            platform,
            on_ui_event,
            net,
            discovery,
            files: FileReceiver::new(download_dir, clipboard_dir),
            layout: RwLock::new(layout),
            router: RwLock::new(InputRouter::new(self_id)),
            settings: RwLock::new(settings),
            discovered: RwLock::new(Vec::new()),
            peers: RwLock::new(HashMap::new()),
            pending_pairs: RwLock::new(Vec::new()),
            aliases: RwLock::new(aliases),
            layout_offsets: RwLock::new(layout_offsets),
            manually_disconnected: RwLock::new(HashSet::new()),
            reconnecting: Mutex::new(HashSet::new()),
            clipboard_synced: Mutex::new(HashMap::new()),
            swallow_local,
            remote_controlled: AtomicBool::new(false),
            entered_at: Mutex::new(Instant::now()),
            unresponsive: Mutex::new(HashSet::new()),
            pointer_seq: Mutex::new(HashMap::new()),
            entered_remote: Notify::new(),
            input_tx,
            capture_running: AtomicBool::new(capture_running),
            buttons_mask: AtomicU32::new(0),
            seq: AtomicU32::new(1),
            epoch: Instant::now(),
            port,
            state_path,
            save_lock: Mutex::new(()),
        });

        // Discovery updates, and auto-connect to trusted peers that appear.
        let c = Arc::clone(&coord);
        tokio::spawn(async move {
            while let Some(list) = discovery_rx.recv().await {
                *c.discovered.write() = list.clone();
                for d in &list {
                    if c.wants_auto_connect(d.peer_id) && !c.net.is_connected(d.peer_id) {
                        let net = c.net.clone();
                        let addr = SocketAddr::new(d.addr, d.port);
                        tokio::spawn(async move {
                            let _ = net.connect_and_pair(addr, None).await;
                        });
                    }
                }
                c.state_changed();
            }
        });

        // Local input: routing, and forwarding to the machine in control.
        let c = Arc::clone(&coord);
        tokio::spawn(async move {
            while let Some(ev) = input_rx.recv().await {
                c.handle_local_input(ev);
            }
        });

        // Come home if this machine locks, or the one it controls goes silent.
        let c = Arc::clone(&coord);
        tokio::spawn(async move {
            loop {
                c.entered_remote.notified().await;
                while c.watch_peers() {
                    tokio::time::sleep(WATCH_INTERVAL).await;
                }
            }
        });

        let c = Arc::clone(&coord);
        tokio::spawn(async move {
            while let Some(ev) = net_rx.recv().await {
                c.handle_net_event(ev);
            }
        });

        // Clipboard and files, on their own task so they never hold up input.
        let c = Arc::clone(&coord);
        tokio::spawn(async move {
            while let Some(bulk) = bulk_rx.recv().await {
                c.handle_bulk(bulk);
            }
        });

        let c = Arc::clone(&coord);
        tokio::spawn(async move {
            while displays_rx.recv().await.is_some() {
                c.refresh_displays();
            }
        });

        info!("NoBorder Coordinator ready (peer_id={})", self_id.0);
        Ok(coord)
    }

    pub fn snapshot(&self) -> DashboardStateDto {
        let settings = self.settings.read().clone();
        let aliases = self.aliases.read();
        let named = |id: Uuid, name: &str| aliases.get(&id).cloned().unwrap_or_else(|| name.to_string());
        let discovered = self
            .discovered
            .read()
            .iter()
            .cloned()
            .map(|mut d| {
                d.name = named(d.peer_id.0, &d.name);
                d
            })
            .collect();
        let unresponsive = self.unresponsive.lock();
        let peers = self
            .peers
            .read()
            .iter()
            .map(|(id, peer)| PeerStatusDto {
                peer_id: id.0.to_string(),
                name: named(id.0, &peer.name),
                os: peer.os,
                connected: true,
                responding: !unresponsive.contains(id),
                rtt_ms: self.net.rtt_ms(*id),
                addr: Some(peer.addr.to_string()),
            })
            .collect();
        drop(unresponsive);
        let mut layout = self.layout.read().clone();
        for node in &mut layout.nodes {
            node.name = named(node.peer_id.0, &node.name);
        }
        DashboardStateDto {
            version: env!("CARGO_PKG_VERSION"),
            self_id: self.self_id.0.to_string(),
            self_name: named(self.self_id.0, &settings.device_name),
            self_os: OsKind::current(),
            local_ip: get_primary_lan_ip(),
            pin: self.net.pin(),
            port: self.port,
            has_permissions: self.platform.has_input_permissions(),
            active_peer_id: self.router.read().active().0.to_string(),
            switch_order: layout.switch_order().iter().map(|id| id.0.to_string()).collect(),
            layout,
            discovered,
            peers,
            trusted_peer_ids: self.net.trusted_peers().keys().map(|id| id.0.to_string()).collect(),
            pending_pairs: self.pending_pairs.read().clone(),
            settings,
        }
    }

    /// Whether the window is on screen. Without it we announce ourselves less often.
    pub fn set_ui_visible(&self, visible: bool) {
        if let Some(discovery) = &self.discovery {
            discovery.set_active(visible);
        }
    }

    #[cfg(test)]
    fn port(&self) -> u16 {
        self.port
    }

    #[cfg(test)]
    fn pin(&self) -> String {
        self.net.pin()
    }

    pub fn set_device_alias(&self, peer_id: PeerId, alias: String) {
        let trimmed = alias.trim().to_string();
        if trimmed.is_empty() {
            self.aliases.write().remove(&peer_id.0);
        } else {
            self.aliases.write().insert(peer_id.0, trimmed.clone());
            if peer_id == self.self_id {
                self.settings.write().device_name = trimmed;
            }
        }
        self.save_state();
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

    /// Unpairs a machine: it has to be approved or given the PIN again.
    pub fn forget_peer(&self, peer_id: PeerId) {
        self.net.forget_peer(peer_id);
        self.layout_offsets.write().remove(&peer_id.0);
        self.disconnect_peer(peer_id);
        self.save_state();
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
                if let Some(delta) = layout.peer_delta(self.self_id, node.peer_id) {
                    if node.peer_id != self.self_id {
                        offsets.insert(node.peer_id.0, delta);
                    }
                }
            }
        }
        self.save_state();
    }

    fn broadcast_layout_sync(&self) {
        let layout = self.layout.read();
        for peer in self.net.connected_peers() {
            if let Some((dx, dy)) = layout.peer_delta(self.self_id, peer) {
                let _ = self.net.send_control(peer, ControlPacket::LayoutSync { dx, dy });
            }
        }
    }

    pub fn update_settings(&self, new_settings: AppSettings) {
        self.layout.write().corner_deadzone_px = new_settings.corner_deadzone_px;
        let receive_only = new_settings.receive_only;
        let launch_at_startup = new_settings.launch_at_startup;
        let autostart_changed = self.settings.read().launch_at_startup != launch_at_startup;
        *self.settings.write() = new_settings;
        if autostart_changed {
            if let Err(e) = self.platform.set_autostart(launch_at_startup) {
                warn!("Failed to update launch_at_startup: {}", e);
            }
        }
        self.save_state();

        if receive_only {
            if self.capture_running.swap(false, Ordering::SeqCst) {
                self.platform.stop_capture();
                if self.router.read().is_remote() {
                    self.return_home(None);
                }
                self.buttons_mask.store(0, Ordering::Relaxed);
            }
        } else if !self.capture_running.swap(true, Ordering::SeqCst) {
            let started = self
                .platform
                .start_capture(Arc::clone(&self.swallow_local), self.input_tx.clone());
            if let Err(e) = started {
                warn!("Failed to start input capture: {}", e);
                self.capture_running.store(false, Ordering::SeqCst);
            }
        }
    }

    pub fn regenerate_pin(&self) -> String {
        self.net.regenerate_pin()
    }

    /// Sends a file to the peer's Downloads folder, reading it as it goes.
    pub async fn send_file(&self, peer_id: PeerId, path: PathBuf) -> Result<()> {
        let mut file = OutgoingFile::open(&path)?;
        let sent = self.stream_file(peer_id, &mut file).await;
        let error = sent.as_ref().err().map(|e| e.to_string());
        (self.on_ui_event)(UiEvent::FileProgress(file.progress(error)));
        sent
    }

    async fn stream_file(&self, peer_id: PeerId, file: &mut OutgoingFile) -> Result<()> {
        const REPORT_EVERY: u64 = 2 * 1024 * 1024;
        let mut stream = self.net.open_bulk(peer_id).await?;
        stream.send(&file.offer(false)).await?;
        let mut reported = 0;
        while let Some(packet) = file.next_packet()? {
            stream.send(&packet).await?;
            let progress = file.progress(None);
            if progress.transferred_bytes - reported >= REPORT_EVERY && !progress.completed {
                reported = progress.transferred_bytes;
                (self.on_ui_event)(UiEvent::FileProgress(progress));
            }
        }
        stream.finish()
    }

    /// Tells the other machines we are leaving, so none of them is left waiting.
    pub async fn shutdown(&self) {
        self.net.shutdown().await;
    }

    fn state_changed(&self) {
        (self.on_ui_event)(UiEvent::StateChanged);
    }

    fn save_state(&self) {
        // Held while collecting too, so an older state never lands on a newer one.
        let _saving = self.save_lock.lock();
        let state = PersistedState {
            self_id: self.self_id.0,
            trusted: self.net.trusted_peers().into_iter().map(|(id, fp)| (id.0, fp)).collect(),
            settings: self.settings.read().clone(),
            aliases: self.aliases.read().clone(),
            layout_offsets: self.layout_offsets.read().clone(),
        };
        if let Ok(json) = serde_json::to_string_pretty(&state) {
            if let Err(e) = write_atomic(&self.state_path, json.as_bytes()) {
                warn!("Could not save the settings: {}", e);
            }
        }
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    fn wants_auto_connect(&self, peer: PeerId) -> bool {
        self.settings.read().auto_connect
            && self.net.is_trusted(peer)
            && !self.manually_disconnected.read().contains(&peer)
    }

    /// One round of the watchdog. False once there is nobody left to watch.
    fn watch_peers(&self) -> bool {
        let active = self.router.read().active();
        let controlling = active != self.self_id;
        if controlling && self.platform.is_screen_locked() {
            self.return_home(None);
            self.state_changed();
            return true;
        }

        // Those that fell silent are kept an eye on until they answer or drop.
        let recovered = {
            let mut unresponsive = self.unresponsive.lock();
            let before = unresponsive.len();
            unresponsive.retain(|peer| {
                let _ = self.net.send_datagram(*peer, &DatagramPacket::Ping);
                self.net.silent_for(*peer).is_some_and(|silence| silence > SILENCE_LIMIT)
            });
            unresponsive.len() != before
        };
        if recovered {
            self.state_changed();
        }

        if controlling {
            let _ = self.net.send_datagram(active, &DatagramPacket::Ping);
            let since_entered = self.entered_at.lock().elapsed();
            let silence = self.net.silent_for(active).map_or(Duration::ZERO, |s| s.min(since_entered));
            if silence > SILENCE_LIMIT {
                warn!("The controlled machine went silent; taking input back");
                self.unresponsive.lock().insert(active);
                self.return_home(self.home_center());
                self.state_changed();
            }
        }
        controlling || !self.unresponsive.lock().is_empty()
    }

    fn home_center(&self) -> Option<(f32, f32)> {
        self.layout.read().node(self.self_id).map(|n| n.primary_center())
    }

    /// Whether pointer packet `seq` is newer than what `from` last sent.
    fn is_newest_pointer(&self, from: PeerId, seq: u32) -> bool {
        let mut newest = self.pointer_seq.lock();
        let is_newer = newest
            .get(&from)
            .map_or(true, |last| (seq.wrapping_sub(*last) as i32) > 0);
        if is_newer {
            newest.insert(from, seq);
        }
        is_newer
    }

    /// Gives local input back to this machine.
    fn land_home(&self, landing: Option<(f32, f32)>) {
        self.swallow_local.store(false, Ordering::Relaxed);
        self.buttons_mask.store(0, Ordering::Relaxed);
        self.platform.release_modifiers();
        if let Some((x, y)) = landing {
            self.platform.move_cursor(x, y);
        }
    }

    fn return_home(&self, landing: Option<(f32, f32)>) {
        let prev = self.router.write().reset_to_local(self.now_ms());
        self.land_home(landing);
        if let Some(peer) = prev {
            let _ = self.net.send_control(peer, ControlPacket::LeaveScreen);
        }
    }

    fn enter_screen(self: &Arc<Self>, peer: PeerId, x: f32, y: f32) {
        let enter = ControlPacket::EnterScreen {
            from_peer: self.self_id,
            x,
            y,
        };
        *self.entered_at.lock() = Instant::now();
        let _ = self.net.send_control(peer, enter);
        self.push_clipboard(peer);
    }

    fn apply_route(self: &Arc<Self>, action: RouteAction) {
        match action {
            RouteAction::Enter { peer, .. } if self.unresponsive.lock().contains(&peer) => {
                self.router.write().reset_to_local(self.now_ms());
                return;
            }
            RouteAction::Hop { from, to, .. } if self.unresponsive.lock().contains(&to) => {
                self.router.write().reset_to_local(self.now_ms());
                self.land_home(self.home_center());
                let _ = self.net.send_control(from, ControlPacket::LeaveScreen);
            }
            RouteAction::None => return,
            RouteAction::Move { peer, x, y } => {
                let seq = self.seq.fetch_add(1, Ordering::Relaxed);
                let _ = self
                    .net
                    .send_datagram(peer, &DatagramPacket::MouseMoveAbs { seq, x, y });
                return;
            }
            RouteAction::Enter { peer, x, y } => {
                self.swallow_local.store(true, Ordering::Relaxed);
                self.platform.release_modifiers();
                self.platform.park_cursor();
                self.enter_screen(peer, x, y);
                self.entered_remote.notify_one();
            }
            RouteAction::Return { from, x, y } => {
                self.land_home(Some((x, y)));
                let _ = self.net.send_control(from, ControlPacket::LeaveScreen);
            }
            RouteAction::Hop { from, to, x, y } => {
                let _ = self.net.send_control(from, ControlPacket::LeaveScreen);
                self.enter_screen(to, x, y);
            }
        }
        self.state_changed();
    }

    fn handle_local_input(self: &Arc<Self>, ev: LocalInputEvent) {
        // Events captured just before Safe Mode was switched on may still be queued.
        if self.settings.read().receive_only {
            return;
        }
        if self.platform.is_screen_locked() {
            if self.router.read().is_remote() {
                self.return_home(None);
                self.state_changed();
            }
            return;
        }
        let active = self.router.read().active();
        let is_remote = active != self.self_id;

        match ev {
            LocalInputEvent::MouseMove { x, y, dx, dy } => {
                let stays_here = self.settings.read().lock_to_current_screen
                    || self.remote_controlled.load(Ordering::Relaxed);
                if stays_here && !is_remote {
                    return;
                }
                let buttons_down = self.buttons_mask.load(Ordering::Relaxed) != 0;
                let action = {
                    let layout = self.layout.read();
                    self.router
                        .write()
                        .on_move(&layout, x, y, dx, dy, buttons_down, self.now_ms())
                };
                self.apply_route(action);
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
                if is_remote {
                    let (x, y) = self.router.read().remote_pos();
                    let seq = self.seq.fetch_add(1, Ordering::Relaxed);
                    let click = ControlPacket::MouseButton { seq, button, pressed, x, y };
                    let _ = self.net.send_control(active, click);
                }
            }
            LocalInputEvent::MouseScroll { dx, dy, is_pixel } => {
                if is_remote {
                    let seq = self.seq.fetch_add(1, Ordering::Relaxed);
                    let scroll = DatagramPacket::MouseScroll { seq, dx, dy, is_pixel };
                    let _ = self.net.send_datagram(active, &scroll);
                }
            }
            LocalInputEvent::Key {
                key,
                pressed,
                modifiers,
            } => {
                if pressed && self.settings.read().switch_hotkeys {
                    if let Some(index) = switch_hotkey_index(key, modifiers) {
                        let action = {
                            let layout = self.layout.read();
                            match layout.switch_order().get(index) {
                                Some(target) => {
                                    self.router.write().jump_to(&layout, *target, self.now_ms())
                                }
                                None => RouteAction::None,
                            }
                        };
                        self.apply_route(action);
                        return;
                    }
                }
                if !is_remote {
                    return;
                }
                // Ctrl+Alt+Esc: emergency return home.
                if pressed && key == KeyCode::Escape && modifiers.ctrl && modifiers.alt {
                    self.return_home(None);
                    self.state_changed();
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

    fn handle_net_event(self: &Arc<Self>, ev: NetEvent) {
        match ev {
            NetEvent::PairPrompt {
                peer_id,
                name,
                os,
                addr,
                code,
                incoming,
            } => {
                let peer_id = peer_id.0.to_string();
                {
                    let mut pending = self.pending_pairs.write();
                    pending.retain(|p| p.peer_id != peer_id);
                    pending.push(PendingPairDto {
                        peer_id,
                        name,
                        os,
                        addr: addr.to_string(),
                        code,
                        incoming,
                    });
                }
                if incoming {
                    (self.on_ui_event)(UiEvent::PairRequest);
                }
            }
            NetEvent::PairPromptClosed { peer_id } => {
                let peer_id = peer_id.0.to_string();
                self.pending_pairs.write().retain(|p| p.peer_id != peer_id);
            }
            NetEvent::PinChanged => {}
            NetEvent::PairSuccess { .. } => self.save_state(),
            NetEvent::PeerConnected {
                peer_id,
                name,
                os,
                displays,
                addr,
            } => {
                self.manually_disconnected.write().remove(&peer_id);
                // A restarted peer counts from the beginning again.
                self.pointer_seq.lock().remove(&peer_id);
                let saved_offset = self.layout_offsets.read().get(&peer_id.0).copied();
                {
                    let mut layout = self.layout.write();
                    layout.upsert_node(PeerLayoutNode {
                        peer_id,
                        name: name.clone(),
                        os,
                        offset_x: 0.0,
                        offset_y: 0.0,
                        displays,
                    });
                    if let Some((dx, dy)) = saved_offset {
                        let (sx, sy) = layout
                            .node(self.self_id)
                            .map_or((0.0, 0.0), |n| (n.offset_x, n.offset_y));
                        layout.move_node(peer_id, sx + dx, sy + dy);
                    }
                }
                if saved_offset.is_none() {
                    self.record_layout_offsets();
                }
                self.peers.write().insert(peer_id, PeerInfo { name, os, addr });
                // Only what is copied from now on is shared with this peer.
                self.clipboard_synced
                    .lock()
                    .insert(peer_id, self.platform.clipboard_change_count());
                if saved_offset.is_some() || self.self_id.0 < peer_id.0 {
                    if let Some((dx, dy)) = self.layout.read().peer_delta(self.self_id, peer_id) {
                        let _ = self
                            .net
                            .send_control(peer_id, ControlPacket::LayoutSync { dx, dy });
                    }
                }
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
                    self.platform.release_modifiers();
                    self.platform.release_buttons();
                }
                self.layout.write().remove_node(peer_id);
                self.clipboard_synced.lock().remove(&peer_id);
                self.unresponsive.lock().remove(&peer_id);
                for aborted in self.files.abort_from(peer_id) {
                    (self.on_ui_event)(UiEvent::FileProgress(aborted));
                }
                let last_addr = self.peers.write().remove(&peer_id).map(|p| p.addr);
                self.reconnect(peer_id, last_addr);
            }
            NetEvent::Datagram { from, packet } => {
                match packet {
                    DatagramPacket::MouseMoveAbs { seq, x, y } => {
                        if self.is_newest_pointer(from, seq) {
                            self.platform.move_cursor(x, y);
                        }
                    }
                    DatagramPacket::MouseScroll { dx, dy, is_pixel, .. } => {
                        self.platform.scroll(dx, dy, is_pixel)
                    }
                    DatagramPacket::Ping | DatagramPacket::Pong => {}
                }
                return;
            }
            NetEvent::Control { from, packet } => match packet {
                ControlPacket::EnterScreen { x, y, .. } => {
                    self.remote_controlled.store(true, Ordering::Relaxed);
                    self.platform.release_modifiers();
                    self.platform.move_cursor(x, y);
                    return;
                }
                ControlPacket::LeaveScreen => {
                    self.remote_controlled.store(false, Ordering::Relaxed);
                    if self.router.read().active() == from {
                        self.return_home(None);
                    }
                    self.platform.release_modifiers();
                    self.platform.release_buttons();
                    // Whatever was copied here follows the user back.
                    self.push_clipboard(from);
                }
                ControlPacket::LayoutSync { dx, dy } => {
                    self.layout.write().apply_peer_delta(self.self_id, from, dx, dy);
                    self.record_layout_offsets();
                }
                ControlPacket::DisplaysChanged { displays } => {
                    let mut layout = self.layout.write();
                    if let Some(node) = layout.nodes.iter_mut().find(|n| n.peer_id == from) {
                        node.displays = displays;
                    }
                }
                ControlPacket::MouseButton { seq, button, pressed, x, y } => {
                    // Marks older motion as outdated. If newer motion was already
                    // applied, the next packet puts the cursor back there.
                    self.is_newest_pointer(from, seq);
                    self.platform.move_cursor(x, y);
                    self.platform.mouse_button(button, pressed);
                    return;
                }
                ControlPacket::KeyEvent {
                    key,
                    pressed,
                    modifiers,
                    source_os,
                } => {
                    let swap = self.settings.read().swap_cmd_ctrl;
                    let (key, modifiers) =
                        translate_key_for_os(key, modifiers, source_os, OsKind::current(), swap);
                    self.platform.key(key, pressed, modifiers);
                    return;
                }
                _ => return,
            },
        }
        self.state_changed();
    }

    /// Keeps trying to get a trusted peer back after the connection dropped
    /// (sleep, Wi-Fi change), if the user wants trusted peers auto-connected.
    fn reconnect(self: &Arc<Self>, peer: PeerId, last_addr: Option<SocketAddr>) {
        if !self.wants_auto_connect(peer) || !self.reconnecting.lock().insert(peer) {
            return;
        }
        let c = Arc::clone(self);
        tokio::spawn(async move {
            // Both ends notice the drop together. Let one dial first, so they
            // don't each open a connection.
            let head_start = Duration::from_millis(if c.self_id.0 > peer.0 { 500 } else { 0 });
            for delay in RECONNECT_DELAYS_SECS {
                tokio::time::sleep(Duration::from_secs(delay) + head_start).await;
                if !c.wants_auto_connect(peer) || c.net.is_connected(peer) {
                    break;
                }
                let announced = c
                    .discovered
                    .read()
                    .iter()
                    .find(|d| d.peer_id == peer)
                    .map(|d| SocketAddr::new(d.addr, d.port));
                let Some(addr) = announced.or(last_addr) else {
                    continue;
                };
                if c.net.connect_and_pair(addr, None).await.is_ok() {
                    break;
                }
            }
            c.reconnecting.lock().remove(&peer);
        });
    }

    fn refresh_displays(&self) {
        let displays = self.platform.displays();
        {
            let mut layout = self.layout.write();
            let Some(me) = layout.nodes.iter_mut().find(|n| n.peer_id == self.self_id) else {
                return;
            };
            if me.displays == displays {
                return;
            }
            me.displays = displays.clone();
        }
        self.net.update_displays(displays.clone());
        for peer in self.net.connected_peers() {
            let changed = ControlPacket::DisplaysChanged {
                displays: displays.clone(),
            };
            let _ = self.net.send_control(peer, changed);
        }
        self.state_changed();
    }

    /// Sends the local clipboard to `peer` if it changed since they last matched.
    fn push_clipboard(self: &Arc<Self>, peer: PeerId) {
        if !self.settings.read().sync_clipboard {
            return;
        }
        let count = self.platform.clipboard_change_count();
        if self.clipboard_synced.lock().insert(peer, count) == Some(count) {
            return;
        }
        let c = Arc::clone(self);
        tokio::spawn(async move {
            let platform = Arc::clone(&c.platform);
            let read = tokio::task::spawn_blocking(move || platform.read_clipboard()).await;
            if let Ok(Some(content)) = read {
                if let Err(e) = c.send_clipboard(peer, content).await {
                    debug!("Clipboard not sent: {}", e);
                }
            }
        });
    }

    async fn send_clipboard(&self, peer: PeerId, content: ClipboardContent) -> Result<()> {
        match content {
            ClipboardContent::Text(text) => {
                self.net.send_bulk(peer, &[ControlPacket::ClipboardText { text }]).await
            }
            ClipboardContent::Image { width, height, rgba } => {
                let png =
                    tokio::task::spawn_blocking(move || encode_png(width, height, &rgba)).await??;
                self.net.send_bulk(peer, &[ControlPacket::ClipboardImage { png }]).await
            }
            ClipboardContent::Files(paths) => {
                let files = open_clipboard_files(&paths)?;
                let mut stream = self.net.open_bulk(peer).await?;
                let mut transfer_ids = Vec::with_capacity(files.len());
                for mut file in files {
                    stream.send(&file.offer(true)).await?;
                    while let Some(packet) = file.next_packet()? {
                        stream.send(&packet).await?;
                    }
                    transfer_ids.push(file.transfer_id());
                }
                stream.send(&ControlPacket::ClipboardFiles { transfer_ids }).await?;
                stream.finish()
            }
        }
    }

    fn handle_bulk(self: &Arc<Self>, BulkPacket { from, packet }: BulkPacket) {
        let sync_clipboard = self.settings.read().sync_clipboard;
        match packet {
            ControlPacket::ClipboardText { text } => {
                self.receive_clipboard(from, ClipboardContent::Text(text))
            }
            ControlPacket::ClipboardImage { png } => match decode_png(&png) {
                Ok(image) => self.receive_clipboard(from, image),
                Err(e) => warn!("Ignoring clipboard image: {}", e),
            },
            ControlPacket::ClipboardFiles { transfer_ids } => {
                let files = self.files.take_clipboard_files(&transfer_ids);
                if !files.is_empty() {
                    self.receive_clipboard(from, ClipboardContent::Files(files));
                }
            }
            ControlPacket::FileOffer {
                transfer_id,
                filename,
                size,
                for_clipboard,
            } => {
                // Chunks of an offer we don't register are dropped as unknown.
                if for_clipboard && !(sync_clipboard && size <= MAX_CLIPBOARD_FILES_BYTES) {
                    return;
                }
                if let Err(e) = self.files.offer(from, transfer_id, &filename, size, for_clipboard) {
                    warn!("Cannot receive {}: {}", filename, e);
                }
            }
            ControlPacket::FileChunk { transfer_id, data } => {
                if let Some(progress) = self.files.chunk(transfer_id, &data) {
                    (self.on_ui_event)(UiEvent::FileProgress(progress));
                }
            }
            ControlPacket::FileEnd { transfer_id, sha256 } => {
                if let Some(progress) = self.files.end(transfer_id, sha256) {
                    if !progress.for_clipboard {
                        (self.on_ui_event)(UiEvent::FileProgress(progress));
                    }
                }
            }
            _ => {}
        }
    }

    fn receive_clipboard(self: &Arc<Self>, from: PeerId, content: ClipboardContent) {
        if !self.settings.read().sync_clipboard {
            return;
        }
        if let Err(e) = self.platform.write_clipboard(content) {
            warn!("Could not set the clipboard: {}", e);
            return;
        }
        self.clipboard_synced
            .lock()
            .insert(from, self.platform.clipboard_change_count());
        // If we are busy on a third machine, it wants this clipboard too.
        let active = self.router.read().active();
        if active != self.self_id && active != from {
            self.push_clipboard(active);
        }
    }
}

fn open_clipboard_files(paths: &[PathBuf]) -> Result<Vec<OutgoingFile>> {
    if paths.len() > MAX_CLIPBOARD_FILES {
        bail!("{} copied files are too many to bring along", paths.len());
    }
    let mut total = 0;
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        let file = OutgoingFile::open(path)?;
        total += file.progress(None).total_bytes;
        if total > MAX_CLIPBOARD_FILES_BYTES {
            return Err(anyhow!("Copied files are too large to bring along"));
        }
        files.push(file);
    }
    Ok(files)
}

fn load_persisted_state(path: &Path) -> PersistedState {
    let read = |path: &Path| {
        let raw = std::fs::read(path).ok()?;
        serde_json::from_slice::<PersistedState>(&raw).ok().map(|state| (raw, state))
    };
    // The backup is the last state that loaded. Without one, a damaged file
    // would cost this machine its identity and everything paired with it.
    let backup = path.with_extension("json.bak");
    let loaded = match read(path) {
        Some((raw, state)) => {
            if let Err(e) = write_atomic(&backup, &raw) {
                warn!("Could not back up the settings: {}", e);
            }
            Some(state)
        }
        None => read(&backup).map(|(_, state)| {
            warn!("The settings file is missing or damaged; using its backup");
            state
        }),
    };
    let mut state = loaded.unwrap_or_else(|| PersistedState {
        self_id: Uuid::new_v4(),
        trusted: HashMap::new(),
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
    state
}

#[cfg(test)]
#[path = "coordinator_tests.rs"]
mod tests;
