use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use noborder_clipboard::{
    decode_png, encode_png, ClipboardBatch, ClipboardContent, FileReceiver, FileTransferProgress,
    OutgoingFile, RichText,
};
use noborder_core::{
    switch_hotkey_index, translate_key_for_os, AgentReply, ControlPacket, DatagramPacket, InputRouter, KeyCode,
    MouseBtn, OsKind, PeerId, PeerLayoutNode, RouteAction, VirtualLayout,
};
use noborder_input::LocalInputEvent;
use noborder_net::{
    get_primary_lan_ip, write_atomic, BulkPacket, DiscoveredPeer, Fingerprint, Identity, MdnsDiscovery, NetEvent,
    NetNode, BULK_QUEUE,
};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::AbortHandle;
use tracing::{info, warn};
use uuid::Uuid;

use crate::agent::AgentGuard;
use crate::mcp::McpServer;
use crate::platform::Platform;

/// What fits in one packet, with room to spare.
const MAX_CLIPBOARD_BYTES: usize = 60 * 1024 * 1024;
/// Another app can have the clipboard open for a moment, and Wi-Fi can blink.
const CLIPBOARD_ATTEMPTS: u32 = 3;
/// How long after its last byte arrived a peer has to confirm a file.
const RECEIPT_TIMEOUT: Duration = Duration::from_secs(10);
/// While we control a peer: how often it is checked on...
const WATCH_INTERVAL: Duration = Duration::from_millis(100);
/// ...and how long it may stay silent before the mouse and keyboard come home.
/// Wi-Fi hiccups are shorter; waiting for the connection to time out takes 15 s.
const SILENCE_LIMIT: Duration = Duration::from_millis(800);
/// While another machine uses this one, this one's own pointer stays on its
/// screen. Once that machine has sent nothing for this long...
const TAKE_BACK_AFTER: Duration = Duration::from_secs(3);
/// ...moving the local mouse this far (more than a nudge) takes the machine back.
const TAKE_BACK_DISTANCE: f32 = 150.0;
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
    /// Runs the MCP server that AI agents on this machine connect to.
    pub agent_server: bool,
    /// Offers the connected machines in Explorer's right-click menu for files.
    pub file_menu: bool,
}

/// The name the user gave this computer.
fn computer_name() -> String {
    // Apps opened from the Finder have no HOSTNAME to read.
    #[cfg(target_os = "macos")]
    let named = std::process::Command::new("/usr/sbin/scutil")
        .args(["--get", "ComputerName"])
        .output()
        .ok()
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string());
    #[cfg(not(target_os = "macos"))]
    let named = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).ok();
    named.filter(|name| !name.is_empty()).unwrap_or_else(|| "My-Computer".into())
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            device_name: computer_name(),
            swap_cmd_ctrl: true,
            sync_clipboard: true,
            corner_deadzone_px: 24.0,
            lock_to_current_screen: false,
            receive_only: cfg!(target_os = "macos"),
            auto_connect: false,
            launch_at_startup: false,
            switch_hotkeys: true,
            agent_server: false,
            file_menu: true,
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
    /// Where each machine sits next to this one, on the physical canvas.
    #[serde(default)]
    positions: HashMap<Uuid, (f32, f32)>,
    /// The same in pixels, from before v0.6. Used once per machine.
    #[serde(default)]
    layout_offsets: HashMap<Uuid, (f32, f32)>,
    /// Machines whose AI agents may use this one. Can include this one itself.
    #[serde(default)]
    agent_allowed: HashSet<Uuid>,
    /// What an agent has to show to the MCP server.
    #[serde(default)]
    agent_token: String,
}

/// A machine on the map, with its edges already worked out.
#[derive(Debug, Clone, Serialize)]
pub struct LayoutNodeDto {
    #[serde(flatten)]
    node: PeerLayoutNode,
    /// `(min_x, min_y, max_x, max_y)` on the canvas.
    bounds: (f32, f32, f32, f32),
}

#[derive(Debug, Clone, Serialize)]
pub struct LayoutDto {
    nodes: Vec<LayoutNodeDto>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentDto {
    /// Address of the MCP server while it runs.
    pub url: Option<String>,
    pub token: String,
    /// Machines whose agents may use this one.
    pub allowed: Vec<String>,
    /// Connected machines that let agents here use them.
    pub ready: Vec<String>,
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
    pub layout: LayoutDto,
    /// Machines in the order Ctrl+Alt+F1, F2... select them.
    pub switch_order: Vec<String>,
    pub discovered: Vec<DiscoveredPeer>,
    pub peers: Vec<PeerStatusDto>,
    pub trusted_peer_ids: Vec<String>,
    pub pending_pairs: Vec<PendingPairDto>,
    pub settings: AppSettings,
    pub agent: AgentDto,
    /// Something that did not go as the user expects, until they dismiss it.
    pub notice: Option<String>,
    /// The machine whose mouse and keyboard are on this one right now.
    pub controlled_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FinishedFile {
    pub filename: String,
    /// The machine at the other end.
    pub peer: String,
    pub incoming: bool,
    pub error: Option<String>,
}

/// Something the window should show, if there is one.
pub enum UiEvent {
    StateChanged,
    /// Another machine asks to pair and someone has to answer soon.
    PairRequest,
    FileProgress(FileTransferProgress),
    /// A file sent by a user (not a clipboard) arrived, or failed to.
    FileDone(FinishedFile),
    /// An AI agent started using this machine (with the name of the machine it
    /// runs on), or stopped.
    AgentActive(Option<String>),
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
    /// Preferred TCP port of the MCP server, on this machine only.
    pub agent_port: u16,
    pub platform: Arc<dyn Platform>,
    pub on_ui_event: Box<dyn Fn(UiEvent) + Send + Sync>,
}

struct PeerInfo {
    name: String,
    os: OsKind,
    addr: SocketAddr,
}

/// Another machine's mouse and keyboard are on this one.
struct Controlled {
    by: PeerId,
    last_input: Instant,
    /// How far the local mouse has moved since `by` went quiet.
    local_push: f32,
}

pub struct Coordinator {
    pub(crate) self_id: PeerId,
    pub(crate) platform: Arc<dyn Platform>,
    pub(crate) on_ui_event: Box<dyn Fn(UiEvent) + Send + Sync>,
    pub(crate) net: NetNode,
    discovery: Option<MdnsDiscovery>,
    files: FileReceiver,
    layout: RwLock<VirtualLayout>,
    pub(crate) router: RwLock<InputRouter>,
    settings: RwLock<AppSettings>,
    discovered: RwLock<Vec<DiscoveredPeer>>,
    peers: RwLock<HashMap<PeerId, PeerInfo>>,
    pending_pairs: RwLock<Vec<PendingPairDto>>,
    aliases: RwLock<HashMap<Uuid, String>>,
    positions: RwLock<HashMap<Uuid, (f32, f32)>>,
    pixel_offsets: Mutex<HashMap<Uuid, (f32, f32)>>,
    manually_disconnected: RwLock<HashSet<PeerId>>,
    reconnecting: Mutex<HashSet<PeerId>>,
    /// Per peer, the local clipboard change count that peer is in sync with.
    clipboard_synced: Mutex<HashMap<PeerId, u64>>,
    /// The change count on its way to each peer, and how to call it off.
    clipboard_sending: Mutex<HashMap<PeerId, (u64, AbortHandle)>>,
    /// Files sent and waiting for the peer to confirm them.
    receipts: Mutex<HashMap<Uuid, (PeerId, oneshot::Sender<Option<String>>)>>,
    notice: Mutex<Option<String>>,
    pub(crate) agent_guard: Mutex<AgentGuard>,
    /// One agent action at a time.
    pub(crate) agent_turn: tokio::sync::Mutex<()>,
    pub(crate) agent_allowed: RwLock<HashSet<Uuid>>,
    /// Connected machines that let agents here use them.
    pub(crate) agent_ready: RwLock<HashSet<PeerId>>,
    pub(crate) agent_waiting: Mutex<HashMap<Uuid, (PeerId, oneshot::Sender<Result<AgentReply, String>>)>>,
    pub(crate) agent_token: String,
    agent_port: u16,
    mcp: Mutex<Option<McpServer>>,
    swallow_local: Arc<AtomicBool>,
    controlled: Mutex<Option<Controlled>>,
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
    pub(crate) capture_running: AtomicBool,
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
            agent_port,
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
            positions,
            layout_offsets,
            agent_allowed,
            agent_token,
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
            positions: RwLock::new(positions),
            pixel_offsets: Mutex::new(layout_offsets),
            manually_disconnected: RwLock::new(HashSet::new()),
            reconnecting: Mutex::new(HashSet::new()),
            clipboard_synced: Mutex::new(HashMap::new()),
            clipboard_sending: Mutex::new(HashMap::new()),
            receipts: Mutex::new(HashMap::new()),
            notice: Mutex::new(None),
            agent_guard: Mutex::new(AgentGuard::default()),
            agent_turn: tokio::sync::Mutex::new(()),
            agent_allowed: RwLock::new(agent_allowed),
            agent_ready: RwLock::new(HashSet::new()),
            agent_waiting: Mutex::new(HashMap::new()),
            agent_token,
            agent_port,
            mcp: Mutex::new(None),
            swallow_local,
            controlled: Mutex::new(None),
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

        coord.apply_agent_server().await;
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
        let (nodes, switch_order) = {
            let layout = self.layout.read();
            let nodes = layout.nodes.iter().cloned().map(|mut node| {
                node.name = named(node.peer_id.0, &node.name);
                LayoutNodeDto { bounds: node.bounds(), node }
            });
            (nodes.collect(), layout.switch_order())
        };
        let controlled_by = self.controlled.lock().as_ref().map(|c| c.by);
        let controlled_by = controlled_by.map(|by| {
            let announced = self.peers.read().get(&by).map_or_else(|| "Another machine".into(), |p| p.name.clone());
            named(by.0, &announced)
        });
        let ids = |ids: &mut dyn Iterator<Item = Uuid>| ids.map(|id| id.to_string()).collect();
        let agent = AgentDto {
            url: self.mcp.lock().as_ref().map(McpServer::url),
            token: self.agent_token.clone(),
            allowed: ids(&mut self.agent_allowed.read().iter().copied()),
            ready: ids(&mut self.agent_ready.read().iter().map(|id| id.0)),
        };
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
            switch_order: switch_order.iter().map(|id| id.0.to_string()).collect(),
            layout: LayoutDto { nodes },
            discovered,
            peers,
            trusted_peer_ids: self.net.trusted_peers().keys().map(|id| id.0.to_string()).collect(),
            pending_pairs: self.pending_pairs.read().clone(),
            settings,
            agent,
            notice: self.notice.lock().clone(),
            controlled_by,
        }
    }

    /// Whether the window is on screen. Without it we announce ourselves less often.
    pub fn set_ui_visible(&self, visible: bool) {
        if let Some(discovery) = &self.discovery {
            discovery.set_active(visible);
        }
    }

    pub fn dismiss_notice(&self) {
        *self.notice.lock() = None;
    }

    fn notify(&self, notice: String) {
        warn!("{notice}");
        *self.notice.lock() = Some(notice);
        self.state_changed();
    }

    /// This machine and the connected ones.
    pub(crate) fn machines(&self) -> Vec<PeerLayoutNode> {
        self.layout.read().nodes.clone()
    }

    /// The other ones, from left to right.
    pub(crate) fn connected_machines(&self) -> Vec<(PeerId, String)> {
        let order = self.layout.read().switch_order();
        let others = order.into_iter().filter(|id| *id != self.self_id);
        others.map(|id| (id, self.name_of(id))).collect()
    }

    pub(crate) fn wants_file_menu(&self) -> bool {
        self.settings.read().file_menu
    }

    pub(crate) fn name_of(&self, peer: PeerId) -> String {
        if let Some(alias) = self.aliases.read().get(&peer.0) {
            return alias.clone();
        }
        if peer == self.self_id {
            return self.settings.read().device_name.clone();
        }
        self.peers.read().get(&peer).map_or_else(|| "another machine".into(), |p| p.name.clone())
    }

    /// Lets AI agents running on `peer` use this machine, or stops them.
    pub fn set_agent_allowed(&self, peer: PeerId, allowed: bool) {
        if allowed {
            self.agent_allowed.write().insert(peer.0);
        } else {
            self.agent_allowed.write().remove(&peer.0);
            self.end_agent_session(peer);
        }
        self.save_state();
        if peer != self.self_id {
            let _ = self.net.send_control(peer, ControlPacket::AgentAccess { allowed });
        }
    }

    /// Starts or stops the MCP server to match the settings.
    pub async fn apply_agent_server(self: &Arc<Self>) {
        if !self.settings.read().agent_server {
            *self.mcp.lock() = None;
            return;
        }
        if self.mcp.lock().is_some() {
            return;
        }
        match McpServer::start(self, self.agent_port).await {
            Ok(server) => *self.mcp.lock() = Some(server),
            Err(e) => self.notify(format!("The server for AI agents could not start: {e}")),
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
        self.positions.write().remove(&peer_id.0);
        self.pixel_offsets.lock().remove(&peer_id.0);
        self.agent_allowed.write().remove(&peer_id.0);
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
            let mut offsets = self.positions.write();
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
        let mut file = OutgoingFile::open(&path).inspect_err(|e| {
            (self.on_ui_event)(UiEvent::FileDone(FinishedFile {
                filename: path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                peer: self.name_of(peer_id),
                incoming: false,
                error: Some(e.to_string()),
            }));
        })?;
        let (confirm, receipt) = oneshot::channel();
        self.receipts.lock().insert(file.transfer_id(), (peer_id, confirm));
        let sent = self.stream_file(peer_id, &mut file, receipt).await;
        self.receipts.lock().remove(&file.transfer_id());
        let error = sent.as_ref().err().map(|e| e.to_string());
        self.report_file(peer_id, file.progress(error));
        sent
    }

    fn report_file(&self, peer: PeerId, progress: FileTransferProgress) {
        if progress.for_clipboard {
            return;
        }
        let done = progress.completed.then(|| FinishedFile {
            filename: progress.filename.clone(),
            peer: self.name_of(peer),
            incoming: progress.incoming,
            error: progress.error.clone(),
        });
        (self.on_ui_event)(UiEvent::FileProgress(progress));
        if let Some(done) = done {
            (self.on_ui_event)(UiEvent::FileDone(done));
        }
    }

    /// Tells the sender what became of its file.
    fn send_receipt(self: &Arc<Self>, peer: PeerId, transfer_id: Uuid, error: Option<String>) {
        let c = Arc::clone(self);
        tokio::spawn(async move {
            let _ = c.net.send_bulk(peer, &[ControlPacket::FileReceipt { transfer_id, error }]).await;
        });
    }

    async fn stream_file(
        &self,
        peer_id: PeerId,
        file: &mut OutgoingFile,
        mut receipt: oneshot::Receiver<Option<String>>,
    ) -> Result<()> {
        const REPORT_EVERY: u64 = 2 * 1024 * 1024;
        let mut stream = self.net.open_bulk(peer_id).await?;
        stream.send(&file.offer()).await?;
        let mut reported = 0;
        while let Some(packet) = file.next_packet()? {
            // It can fail over there (a full disk) long before the end.
            if let Ok(Some(error)) = receipt.try_recv() {
                bail!("{} could not save it: {error}", self.name_of(peer_id));
            }
            stream.send(&packet).await?;
            let progress = file.progress(None);
            if progress.transferred_bytes - reported >= REPORT_EVERY && !progress.completed {
                reported = progress.transferred_bytes;
                (self.on_ui_event)(UiEvent::FileProgress(progress));
            }
        }
        stream.finish_delivered().await?;
        match tokio::time::timeout(RECEIPT_TIMEOUT, receipt).await {
            Ok(Ok(Some(error))) => bail!("{} could not save it: {error}", self.name_of(peer_id)),
            Ok(Err(_)) => bail!("{} disconnected before confirming it", self.name_of(peer_id)),
            Ok(Ok(None)) => Ok(()),
            // v0.6.0 never confirms, but everything did reach it.
            Err(_) => Ok(()),
        }
    }

    /// Tells the other machines we are leaving, so none of them is left waiting.
    pub async fn shutdown(&self) {
        self.net.shutdown().await;
    }

    pub(crate) fn state_changed(&self) {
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
            positions: self.positions.read().clone(),
            layout_offsets: self.pixel_offsets.lock().clone(),
            agent_allowed: self.agent_allowed.read().clone(),
            agent_token: self.agent_token.clone(),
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
                warn!("{} went silent; taking input back", self.name_of(active));
                self.unresponsive.lock().insert(active);
                self.return_home(self.home_center());
                self.state_changed();
            }
        }
        controlling || !self.unresponsive.lock().is_empty()
    }

    /// Whether another machine is using this one, so that the local pointer
    /// stays on this screen. Someone who really moves the local mouse while
    /// that machine is quiet takes this one back, and sends the other home.
    fn held_by_remote(&self, moved: f32) -> bool {
        let by = {
            let mut controlled = self.controlled.lock();
            let Some(c) = controlled.as_mut() else {
                return false;
            };
            if c.last_input.elapsed() < TAKE_BACK_AFTER {
                c.local_push = 0.0;
                return true;
            }
            c.local_push += moved;
            if c.local_push < TAKE_BACK_DISTANCE {
                return true;
            }
            let by = c.by;
            *controlled = None;
            by
        };
        info!("Taken back from {}, which had gone quiet", self.name_of(by));
        self.platform.release_modifiers();
        self.platform.release_buttons();
        // Brings its mouse and keyboard home if they are still here.
        let _ = self.net.send_control(by, ControlPacket::LeaveScreen);
        self.state_changed();
        false
    }

    fn note_remote_input(&self, from: PeerId) {
        if let Some(c) = self.controlled.lock().as_mut().filter(|c| c.by == from) {
            c.last_input = Instant::now();
            c.local_push = 0.0;
        }
    }

    /// False if `peer` was not the one using this machine.
    fn stop_being_controlled_by(&self, peer: PeerId) -> bool {
        let mut controlled = self.controlled.lock();
        let was = controlled.as_ref().is_some_and(|c| c.by == peer);
        if was {
            *controlled = None;
        }
        was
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
        self.platform.unpark_cursor();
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
        if !is_remote {
            let distance = match &ev {
                LocalInputEvent::MouseMove { dx, dy, .. } => Some(dx.hypot(*dy)),
                _ => None,
            };
            self.note_user_input(distance);
        }

        match ev {
            LocalInputEvent::MouseMove { x, y, dx, dy } => {
                if !is_remote
                    && (self.settings.read().lock_to_current_screen || self.held_by_remote(dx.hypot(dy)))
                {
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
                info!("Connected to {name} at {addr}");
                self.manually_disconnected.write().remove(&peer_id);
                // A restarted peer counts from the beginning again.
                self.pointer_seq.lock().remove(&peer_id);
                // This may be a new link taking over from one that died unnoticed.
                // What was said on the old one may be lost, so nobody is on
                // anybody's screen until they cross again.
                if self.router.read().active() == peer_id {
                    self.return_home(None);
                }
                if self.stop_being_controlled_by(peer_id) {
                    self.platform.release_modifiers();
                    self.platform.release_buttons();
                }
                self.unresponsive.lock().remove(&peer_id);
                let position = self.positions.read().get(&peer_id.0).copied();
                let in_pixels = self.pixel_offsets.lock().remove(&peer_id.0);
                let saved_offset = position.or(in_pixels);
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
                        if position.is_none() {
                            // Same side as before, moved up against the edge again.
                            layout.snap_node(peer_id);
                        }
                    }
                }
                if position.is_none() {
                    self.record_layout_offsets();
                }
                self.peers.write().insert(peer_id, PeerInfo { name, os, addr });
                // Only what is copied from now on is shared with this peer.
                self.clipboard_synced
                    .lock()
                    .insert(peer_id, self.platform.clipboard_change_count());
                let allowed = self.agent_allowed.read().contains(&peer_id.0);
                let _ = self.net.send_control(peer_id, ControlPacket::AgentAccess { allowed });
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
                info!("Disconnected from {} (asked for: {user_initiated})", self.name_of(peer_id));
                if user_initiated {
                    self.manually_disconnected.write().insert(peer_id);
                }
                if self.router.read().active() == peer_id {
                    self.return_home(None);
                }
                if self.stop_being_controlled_by(peer_id) {
                    self.platform.release_modifiers();
                    self.platform.release_buttons();
                }
                self.layout.write().remove_node(peer_id);
                self.clipboard_synced.lock().remove(&peer_id);
                self.agent_ready.write().remove(&peer_id);
                self.agent_waiting.lock().retain(|_, (peer, _)| *peer != peer_id);
                self.end_agent_session(peer_id);
                self.unresponsive.lock().remove(&peer_id);
                self.receipts.lock().retain(|_, (peer, _)| *peer != peer_id);
                for aborted in self.files.abort_from(peer_id) {
                    self.report_file(peer_id, aborted);
                }
                let last_addr = self.peers.write().remove(&peer_id).map(|p| p.addr);
                self.reconnect(peer_id, last_addr);
            }
            NetEvent::Datagram { from, packet } => {
                match packet {
                    DatagramPacket::MouseMoveAbs { seq, x, y } => {
                        if self.is_newest_pointer(from, seq) {
                            self.note_remote_input(from);
                            self.note_user_input(None);
                            self.platform.move_cursor(x, y);
                        }
                    }
                    DatagramPacket::MouseScroll { dx, dy, is_pixel, .. } => {
                        self.note_remote_input(from);
                        self.platform.scroll(dx, dy, is_pixel)
                    }
                    DatagramPacket::Ping | DatagramPacket::Pong => {}
                }
                return;
            }
            NetEvent::Control { from, packet } => match packet {
                ControlPacket::EnterScreen { x, y, .. } => {
                    info!("{} moved its mouse and keyboard here", self.name_of(from));
                    *self.controlled.lock() =
                        Some(Controlled { by: from, last_input: Instant::now(), local_push: 0.0 });
                    self.note_user_input(None);
                    self.platform.release_modifiers();
                    self.platform.move_cursor(x, y);
                }
                ControlPacket::LeaveScreen => {
                    info!("{} took its mouse and keyboard away", self.name_of(from));
                    self.stop_being_controlled_by(from);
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
                ControlPacket::AgentAccess { allowed } => {
                    let mut ready = self.agent_ready.write();
                    if allowed {
                        ready.insert(from);
                    } else {
                        ready.remove(&from);
                    }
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
                    self.note_remote_input(from);
                    self.note_user_input(None);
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
                    self.note_remote_input(from);
                    self.note_user_input(None);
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
    /// It only counts as sent once it is, so a failure is made up for next time.
    fn push_clipboard(self: &Arc<Self>, peer: PeerId) {
        if !self.settings.read().sync_clipboard {
            return;
        }
        let count = self.platform.clipboard_change_count();
        if self.clipboard_synced.lock().get(&peer) == Some(&count) {
            return;
        }
        let mut sending = self.clipboard_sending.lock();
        if let Some((sent, task)) = sending.get(&peer) {
            if *sent == count && !task.is_finished() {
                return;
            }
            // Something newer was copied: don't finish sending the old one.
            task.abort();
        }
        let c = Arc::clone(self);
        let task = tokio::spawn(async move {
            for attempt in 1..=CLIPBOARD_ATTEMPTS {
                match c.send_clipboard(peer).await {
                    Ok(true) => {
                        let mut synced = c.clipboard_synced.lock();
                        // It may have received something newer in the meantime.
                        let newest = synced.entry(peer).or_insert(count);
                        *newest = count.max(*newest);
                        return;
                    }
                    Ok(false) => {}
                    Err(e) => warn!("Clipboard not sent (attempt {attempt}): {e}"),
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        });
        sending.insert(peer, (count, task.abort_handle()));
    }

    /// `Ok(false)` if there was nothing to read.
    async fn send_clipboard(&self, peer: PeerId) -> Result<bool> {
        let platform = Arc::clone(&self.platform);
        let Some(content) = tokio::task::spawn_blocking(move || platform.read_clipboard()).await? else {
            return Ok(false);
        };
        match content {
            ClipboardContent::Text(RichText { text, html, rtf }) => {
                if text.len() > MAX_CLIPBOARD_BYTES - 2 * 8 * 1024 * 1024 {
                    self.skip_clipboard(peer, "The copied text is too long, so it stayed behind".into()).await?;
                    return Ok(true);
                }
                self.net.send_bulk(peer, &[ControlPacket::ClipboardText { text, html, rtf }]).await?;
            }
            ClipboardContent::Image { width, height, rgba } => {
                let png =
                    tokio::task::spawn_blocking(move || encode_png(width, height, &rgba)).await??;
                if png.len() > MAX_CLIPBOARD_BYTES {
                    self.skip_clipboard(peer, "The copied image is too large, so it stayed behind".into()).await?;
                    return Ok(true);
                }
                self.net.send_bulk(peer, &[ControlPacket::ClipboardImage { png }]).await?;
            }
            ClipboardContent::Files(paths) => {
                match tokio::task::spawn_blocking(move || ClipboardBatch::collect(&paths)).await? {
                    Ok(batch) => self.send_clipboard_batch(peer, batch).await?,
                    Err(reason) => self.skip_clipboard(peer, reason).await?,
                }
            }
        }
        Ok(true)
    }

    async fn send_clipboard_batch(&self, peer: PeerId, batch: ClipboardBatch) -> Result<()> {
        let id = Uuid::new_v4();
        let mut stream = self.net.open_bulk(peer).await?;
        let file_count = batch.files.len() as u32;
        for (path, inside) in batch.files {
            let mut file = OutgoingFile::open(&path)?;
            stream.send(&file.offer_in_batch(id, inside)).await?;
            while let Some(packet) = file.next_packet()? {
                stream.send(&packet).await?;
            }
        }
        let done = ControlPacket::ClipboardFiles {
            batch: id,
            roots: batch.roots,
            folders: batch.folders,
            file_count,
        };
        stream.send(&done).await?;
        stream.finish()
    }

    /// Says so on both machines, or the user would paste something old over there.
    async fn skip_clipboard(&self, peer: PeerId, reason: String) -> Result<()> {
        self.notify(format!("{reason}."));
        self.net.send_bulk(peer, &[ControlPacket::ClipboardSkipped { reason }]).await
    }

    fn handle_bulk(self: &Arc<Self>, BulkPacket { from, packet }: BulkPacket) {
        let sync_clipboard = self.settings.read().sync_clipboard;
        match packet {
            ControlPacket::ClipboardText { text, html, rtf } => {
                self.receive_clipboard(from, ClipboardContent::Text(RichText { text, html, rtf }))
            }
            ControlPacket::ClipboardImage { png } => match decode_png(&png) {
                Ok(image) => self.receive_clipboard(from, image),
                Err(e) => warn!("Ignoring clipboard image: {}", e),
            },
            ControlPacket::ClipboardFiles { batch, roots, folders, file_count } if sync_clipboard => {
                match self.files.finish_batch(from, batch, &roots, &folders, file_count) {
                    Some(files) => self.receive_clipboard(from, ClipboardContent::Files(files)),
                    None => self.notify(format!(
                        "Files copied on {} did not arrive completely. Copy them again to retry.",
                        self.name_of(from)
                    )),
                }
            }
            ControlPacket::ClipboardSkipped { reason } if sync_clipboard => {
                self.notify(format!("Copied on {}: {reason}.", self.name_of(from)));
            }
            ControlPacket::AgentRequest { id, action } => {
                let c = Arc::clone(self);
                tokio::spawn(async move {
                    let result = c.perform_for_agent(from, action).await;
                    let _ = c.net.send_bulk(from, &[ControlPacket::AgentResponse { id, result }]).await;
                });
            }
            ControlPacket::AgentResponse { id, result } => {
                let mut waiting = self.agent_waiting.lock();
                // Only the machine that was asked can answer.
                if waiting.get(&id).is_some_and(|(peer, _)| *peer == from) {
                    if let Some((_, answer)) = waiting.remove(&id) {
                        let _ = answer.send(result);
                    }
                }
            }
            ControlPacket::FileOffer {
                transfer_id,
                filename,
                size,
                clipboard_batch,
            } => {
                // Chunks of an offer we don't register are dropped as unknown.
                if clipboard_batch.is_some() && !sync_clipboard {
                    return;
                }
                if let Err(e) = self.files.offer(from, transfer_id, &filename, size, clipboard_batch) {
                    warn!("Cannot receive {}: {}", filename, e);
                    if clipboard_batch.is_none() {
                        self.send_receipt(from, transfer_id, Some(e.to_string()));
                    }
                }
            }
            ControlPacket::FileChunk { transfer_id, data } => {
                if let Some(progress) = self.files.chunk(transfer_id, &data) {
                    if progress.completed && !progress.for_clipboard {
                        self.send_receipt(from, transfer_id, progress.error.clone());
                    }
                    self.report_file(from, progress);
                }
            }
            ControlPacket::FileEnd { transfer_id, sha256 } => {
                if let Some(progress) = self.files.end(transfer_id, sha256) {
                    if !progress.for_clipboard {
                        self.send_receipt(from, transfer_id, progress.error.clone());
                    }
                    self.report_file(from, progress);
                }
            }
            ControlPacket::FileReceipt { transfer_id, error } => {
                let mut receipts = self.receipts.lock();
                if receipts.get(&transfer_id).is_some_and(|(peer, _)| *peer == from) {
                    if let Some((_, confirm)) = receipts.remove(&transfer_id) {
                        let _ = confirm.send(error);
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
        positions: HashMap::new(),
        layout_offsets: HashMap::new(),
        agent_allowed: HashSet::new(),
        agent_token: String::new(),
    });
    if state.agent_token.is_empty() {
        state.agent_token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    }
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
