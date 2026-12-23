import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import {
  AlertTriangle,
  Check,
  Download,
  Monitor,
  Pencil,
  Plus,
  RefreshCw,
} from "lucide-react";

interface DisplayInfo {
  id: number;
  name: string;
  x: number;
  y: number;
  width: number;
  height: number;
  scale_factor: number;
  is_primary: boolean;
}

interface PeerLayoutNode {
  peer_id: string;
  name: string;
  os: "Windows" | "MacOS" | "Linux";
  offset_x: number;
  offset_y: number;
  displays: DisplayInfo[];
}

function getNodeBounds(n: PeerLayoutNode) {
  if (!n.displays.length) {
    return {
      minX: n.offset_x,
      minY: n.offset_y,
      maxX: n.offset_x + 1920,
      maxY: n.offset_y + 1080,
    };
  }
  let minX = Infinity;
  let minY = Infinity;
  let maxX = -Infinity;
  let maxY = -Infinity;
  for (const d of n.displays) {
    minX = Math.min(minX, n.offset_x + d.x);
    minY = Math.min(minY, n.offset_y + d.y);
    maxX = Math.max(maxX, n.offset_x + d.x + d.width);
    maxY = Math.max(maxY, n.offset_y + d.y + d.height);
  }
  return { minX, minY, maxX, maxY };
}

interface DiscoveredPeer {
  peer_id: string;
  name: string;
  os: "Windows" | "MacOS" | "Linux";
  addr: string;
  port: number;
}

interface PeerStatus {
  peer_id: string;
  name: string;
  os: "Windows" | "MacOS" | "Linux";
  connected: boolean;
  rtt_ms: number | null;
  addr: string | null;
}

interface PendingPair {
  peer_id: string;
  name: string;
  os: "Windows" | "MacOS" | "Linux";
  addr: string;
}

interface AppSettings {
  device_name: string;
  swap_cmd_ctrl: boolean;
  sync_clipboard: boolean;
  corner_deadzone_px: number;
  lock_to_current_screen: boolean;
  receive_only: boolean;
  auto_connect: boolean;
  launch_at_startup: boolean;
  switch_hotkeys: boolean;
}

interface UpdateInfo {
  current_version: string;
  latest_version: string;
  has_update: boolean;
  release_url: string;
  asset_url: string | null;
  asset_name: string | null;
  signature_url: string | null;
  release_notes: string | null;
  message: string;
}

interface UpdateProgress {
  stage: string;
  percent: number;
}

interface FileProgress {
  transfer_id: string;
  filename: string;
  total_bytes: number;
  transferred_bytes: number;
  incoming: boolean;
  completed: boolean;
  saved_path: string | null;
  error: string | null;
}

interface DashboardState {
  version: string;
  self_id: string;
  self_name: string;
  self_os: "Windows" | "MacOS" | "Linux";
  local_ip: string | null;
  pin: string;
  port: number;
  has_permissions: boolean;
  active_peer_id: string;
  layout: {
    nodes: PeerLayoutNode[];
    corner_deadzone_px: number;
  };
  switch_order: string[];
  discovered: DiscoveredPeer[];
  peers: PeerStatus[];
  trusted_peer_ids: string[];
  pending_pairs: PendingPair[];
  settings: AppSettings;
}

const CANVAS_SCALE = 0.062;

export default function App() {
  const [state, setState] = useState<DashboardState | null>(null);
  const [showAddIp, setShowAddIp] = useState(false);
  const [manualAddr, setManualAddr] = useState("");
  const [pairPin, setPairPin] = useState("");
  const [pairStatus, setPairStatus] = useState<string | null>(null);
  const [checkingUpdate, setCheckingUpdate] = useState(false);
  const [installingUpdate, setInstallingUpdate] = useState(false);
  const [updateProgress, setUpdateProgress] = useState<UpdateProgress | null>(null);
  const [updateInfo, setUpdateInfo] = useState<UpdateInfo | null>(null);
  const [updateError, setUpdateError] = useState<string | null>(null);
  const [editingPeerId, setEditingPeerId] = useState<string | null>(null);
  const [aliasDraft, setAliasDraft] = useState("");
  const [dragging, setDragging] = useState<{
    peerId: string;
    startX: number;
    startY: number;
    origX: number;
    origY: number;
  } | null>(null);

  const [dragScale, setDragScale] = useState(CANVAS_SCALE);
  const [transfers, setTransfers] = useState<FileProgress[]>([]);
  const [dropPeerId, setDropPeerId] = useState<string | null>(null);
  const [fileStatus, setFileStatus] = useState<string | null>(null);
  const stateRef = useRef<DashboardState | null>(null);
  stateRef.current = state;

  const canvasRef = useRef<HTMLDivElement>(null);
  const [canvasSize, setCanvasSize] = useState({ width: 380, height: 122 });

  useEffect(() => {
    const refresh = () =>
      invoke<DashboardState>("get_dashboard_state").then(setState).catch(console.error);
    refresh();
    const timer = window.setInterval(refresh, 2000);
    window.addEventListener("focus", refresh);

    const unlistenState = listen<DashboardState>("noborder://state", (e) => {
      setState(e.payload);
    });
    const unlistenProg = listen<UpdateProgress>(
      "noborder://update-progress",
      (e) => {
        setUpdateProgress(e.payload);
      }
    );
    const unlistenFiles = listen<FileProgress>("noborder://file-progress", (e) => {
      setTransfers((prev) =>
        [e.payload, ...prev.filter((t) => t.transfer_id !== e.payload.transfer_id)].slice(0, 4)
      );
    });

    // Files go to the device row they are dropped on, or to the only connected device.
    const peerAt = (pos: { x: number; y: number }) => {
      const connected = stateRef.current?.peers ?? [];
      const row = document
        .elementFromPoint(pos.x / window.devicePixelRatio, pos.y / window.devicePixelRatio)
        ?.closest("[data-peer-id]");
      const id = row?.getAttribute("data-peer-id");
      if (id && connected.some((p) => p.peer_id === id)) return id;
      return connected.length === 1 ? connected[0].peer_id : null;
    };
    const unlistenDrop = getCurrentWebview().onDragDropEvent((e) => {
      const drag = e.payload;
      if (drag.type === "leave") {
        setDropPeerId(null);
      } else if (drag.type !== "drop") {
        setDropPeerId(peerAt(drag.position));
      } else {
        const peerId = peerAt(drag.position);
        setDropPeerId(null);
        if (!peerId) {
          setFileStatus("Drop files on a connected device to send them.");
          return;
        }
        setFileStatus(null);
        for (const filePath of drag.paths) {
          invoke("send_file_to_peer", { peerId, filePath }).catch((err) =>
            setFileStatus(String(err))
          );
        }
      }
    });
    return () => {
      window.clearInterval(timer);
      window.removeEventListener("focus", refresh);
      unlistenState.then((fn) => fn());
      unlistenProg.then((fn) => fn());
      unlistenFiles.then((fn) => fn());
      unlistenDrop.then((fn) => fn());
    };
  }, []);

  useEffect(() => {
    const el = canvasRef.current;
    if (!el) return;
    const update = () => {
      const r = el.getBoundingClientRect();
      if (r.width > 0 && r.height > 0) {
        setCanvasSize({ width: r.width, height: r.height });
      }
    };
    update();
    const ro = new ResizeObserver(update);
    ro.observe(el);
    return () => ro.disconnect();
  }, [state !== null]);

  async function handlePair(rawAddr: string) {
    const trimmed = rawAddr.trim();
    if (!trimmed) {
      setPairStatus("Enter target IP (e.g. 192.168.1.25)");
      return;
    }
    const addr = trimmed.includes(":") ? trimmed : `${trimmed}:29483`;
    const pin = pairPin.trim() ? pairPin.trim() : null;
    setPairStatus(
      pin ? "Connecting with PIN..." : "Waiting for approval on target machine..."
    );
    try {
      await invoke("pair_peer", { addr, pin });
      setPairStatus(null);
      setPairPin("");
      setManualAddr("");
      setShowAddIp(false);
      const fresh = await invoke<DashboardState>("get_dashboard_state");
      setState(fresh);
    } catch (err) {
      setPairStatus(String(err));
    }
  }

  async function handleDisconnect(peerId: string) {
    const updated = await invoke<DashboardState>("disconnect_peer", { peerId });
    setState(updated);
  }

  async function handleForget(peerId: string) {
    const updated = await invoke<DashboardState>("forget_peer", { peerId });
    setState(updated);
  }

  async function handleRespondPair(peerId: string, accept: boolean) {
    const updated = await invoke<DashboardState>("respond_to_pair", {
      peerId,
      accept,
    });
    setState(updated);
  }

  async function handleRegenPin() {
    const newPin = await invoke<string>("regenerate_pin");
    setState((prev) => (prev ? { ...prev, pin: newPin } : prev));
  }

  async function handleRequestPermissions() {
    const updated = await invoke<DashboardState>("request_permissions");
    setState(updated);
  }

  async function handleArrange() {
    const updated = await invoke<DashboardState>("arrange_layout");
    setState(updated);
  }

  async function handleSaveAlias(peerId: string) {
    const updated = await invoke<DashboardState>("set_device_alias", {
      peerId,
      alias: aliasDraft,
    });
    setState(updated);
    setEditingPeerId(null);
  }

  async function handleToggleSetting(key: keyof AppSettings, value: boolean) {
    if (!state) return;
    const nextSettings = { ...state.settings, [key]: value };
    const updated = await invoke<DashboardState>("update_settings", {
      settings: nextSettings,
    });
    setState(updated);
  }

  async function handleCheckForUpdates() {
    setCheckingUpdate(true);
    setUpdateError(null);
    try {
      const info = await invoke<UpdateInfo>("check_for_updates");
      setUpdateInfo(info);
    } catch (err) {
      setUpdateError(String(err));
    } finally {
      setCheckingUpdate(false);
    }
  }

  async function handleInstallUpdate() {
    if (!updateInfo?.asset_url || !updateInfo.asset_name || !updateInfo.signature_url) return;
    setInstallingUpdate(true);
    setUpdateError(null);
    try {
      await invoke("install_update", {
        assetUrl: updateInfo.asset_url,
        assetName: updateInfo.asset_name,
        signatureUrl: updateInfo.signature_url,
      });
    } catch (err) {
      setUpdateError(String(err));
      setInstallingUpdate(false);
    }
  }

  function onPointerDownNode(e: React.PointerEvent, node: PeerLayoutNode) {
    e.currentTarget.setPointerCapture(e.pointerId);
    setDragging({
      peerId: node.peer_id,
      startX: e.clientX,
      startY: e.clientY,
      origX: node.offset_x,
      origY: node.offset_y,
    });
  }

  function onPointerMoveNode(e: React.PointerEvent) {
    if (!dragging || !state) return;
    const dx = (e.clientX - dragging.startX) / dragScale;
    const dy = (e.clientY - dragging.startY) / dragScale;
    setState({
      ...state,
      layout: {
        ...state.layout,
        nodes: state.layout.nodes.map((n) =>
          n.peer_id === dragging.peerId
            ? { ...n, offset_x: dragging.origX + dx, offset_y: dragging.origY + dy }
            : n
        ),
      },
    });
  }

  async function onPointerUpNode() {
    if (!dragging || !state) return;
    const node = state.layout.nodes.find((n) => n.peer_id === dragging.peerId);
    setDragging(null);
    if (node) {
      const updated = await invoke<DashboardState>("move_layout_node", {
        peerId: node.peer_id,
        offsetX: Math.round(node.offset_x),
        offsetY: Math.round(node.offset_y),
      });
      setState(updated);
    }
  }

  if (!state) {
    return (
      <div style={{ padding: 24, color: "#9ca3af", fontSize: 13 }}>
        Starting NoBorder...
      </div>
    );
  }

  // Merge connected peers + discovered peers into a single deduplicated device list
  const deviceMap = new Map<
    string,
    {
      peer_id: string;
      name: string;
      os: "Windows" | "MacOS" | "Linux";
      connected: boolean;
      rtt_ms: number | null;
      connectAddr: string | null;
    }
  >();

  for (const d of state.discovered) {
    deviceMap.set(d.peer_id, {
      peer_id: d.peer_id,
      name: d.name,
      os: d.os,
      connected: false,
      rtt_ms: null,
      connectAddr: `${d.addr}:${d.port}`,
    });
  }
  for (const p of state.peers) {
    const existing = deviceMap.get(p.peer_id);
    deviceMap.set(p.peer_id, {
      peer_id: p.peer_id,
      name: p.name,
      os: p.os,
      connected: p.connected,
      rtt_ms: p.rtt_ms,
      connectAddr: existing?.connectAddr ?? p.addr,
    });
  }
  const devices = Array.from(deviceMap.values());

  return (
    <div className="compact-shell">
      {/* 1-Line Header */}
      <header className="compact-header">
        <div className="brand-title">
          <Monitor size={16} color="#38bdf8" />
          {editingPeerId === state.self_id ? (
            <div style={{ display: "flex", alignItems: "center", gap: 4 }}>
              <input
                className="input-inline"
                style={{ width: 110, padding: "2px 6px", fontSize: 12 }}
                value={aliasDraft}
                autoFocus
                onChange={(e) => setAliasDraft(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") handleSaveAlias(state.self_id);
                  if (e.key === "Escape") setEditingPeerId(null);
                }}
              />
              <button className="btn-icon" onClick={() => handleSaveAlias(state.self_id)}>
                <Check size={13} color="#34d399" />
              </button>
            </div>
          ) : (
            <div style={{ display: "flex", alignItems: "center", gap: 4 }}>
              <span>{state.self_name}</span>
              <button
                className="btn-icon"
                title="Rename this device"
                onClick={() => {
                  setEditingPeerId(state.self_id);
                  setAliasDraft(state.self_name);
                }}
              >
                <Pencil size={11} />
              </button>
            </div>
          )}
          <span className="badge">{state.self_os}</span>
        </div>
        <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
          <span className="peer-sub" style={{ fontFamily: "ui-monospace, monospace" }}>
            {state.local_ip ? `${state.local_ip}:${state.port}` : `:${state.port}`}
          </span>
          <div className="pin-pill" title="Pairing PIN">
            <span>{state.pin}</span>
            <button className="btn-icon" onClick={handleRegenPin} title="New PIN">
              <RefreshCw size={11} />
            </button>
          </div>
        </div>
      </header>

      {!state.has_permissions && (
        <div className="perm-banner">
          <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
            <AlertTriangle size={14} />
            <span>macOS Accessibility required (or keep Safe Mode ON).</span>
          </div>
          <button className="btn btn-primary" onClick={handleRequestPermissions}>
            Grant
          </button>
        </div>
      )}

      <div className="compact-body">
        {/* Compact Display Arrangement (expands when window is maximized) */}
        <div className="card card-arrangement">
          <div className="card-title">
            <span>Display Arrangement</span>
            <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
              <span className="badge">
                {state.layout.nodes.find((n) => n.peer_id === state.active_peer_id)
                  ?.name ?? state.self_name}
              </span>
              <button className="btn" onClick={handleArrange}>
                Arrange
              </button>
            </div>
          </div>

          <div className="canvas-mini" ref={canvasRef}>
            {(() => {
              let minRawX = Infinity;
              let minRawY = Infinity;
              let maxRawX = -Infinity;
              let maxRawY = -Infinity;
              for (const n of state.layout.nodes) {
                const b = getNodeBounds(n);
                minRawX = Math.min(minRawX, b.minX);
                minRawY = Math.min(minRawY, b.minY);
                maxRawX = Math.max(maxRawX, b.maxX);
                maxRawY = Math.max(maxRawY, b.maxY);
              }
              const spanW = Math.max(1, maxRawX - minRawX);
              const spanH = Math.max(1, maxRawY - minRawY);
              const scale = Math.min(
                0.22,
                (canvasSize.width - 20) / spanW,
                (canvasSize.height - 16) / spanH
              );
              if (!dragging && Math.abs(scale - dragScale) > 0.001) {
                setTimeout(() => setDragScale(scale), 0);
              }
              const originX = Number.isFinite(minRawX)
                ? (canvasSize.width - spanW * scale) / 2 - minRawX * scale
                : 40;
              const originY = Number.isFinite(minRawY)
                ? (canvasSize.height - spanH * scale) / 2 - minRawY * scale
                : 24;

              return state.layout.nodes.map((node) => {
                const b = getNodeBounds(node);
                const totalW = b.maxX - b.minX;
                const totalH = b.maxY - b.minY;
                const w = Math.max(72, totalW * scale);
                const h = Math.max(42, totalH * scale);
                const left = originX + b.minX * scale;
                const top = originY + b.minY * scale;
                const isSelf = node.peer_id === state.self_id;
                const isActive = node.peer_id === state.active_peer_id;
                const hotkey = state.switch_order.indexOf(node.peer_id) + 1;

                return (
                  <div
                    key={node.peer_id}
                    className={`monitor-node ${isActive ? "active-cursor" : ""}`}
                    style={{ width: w, height: h, left, top }}
                    onPointerDown={(e) => onPointerDownNode(e, node)}
                    onPointerMove={onPointerMoveNode}
                    onPointerUp={onPointerUpNode}
                  >
                    <span
                      style={{
                        fontSize: 11,
                        fontWeight: 600,
                        whiteSpace: "nowrap",
                        overflow: "hidden",
                        textOverflow: "ellipsis",
                      }}
                    >
                      {node.name} {isSelf ? "(You)" : ""}
                    </span>
                    <span style={{ fontSize: 10, color: "var(--muted)" }}>
                      {Math.round(totalW)}×{Math.round(totalH)}
                      {node.displays.length > 1 ? ` · ${node.displays.length}m` : ""}
                      {state.settings.switch_hotkeys && hotkey >= 1 && hotkey <= 9
                        ? ` · F${hotkey}`
                        : ""}
                    </span>
                  </div>
                );
              });
            })()}
          </div>
        </div>

        {/* Incoming Connection Request */}
        {state.pending_pairs.length > 0 && (
          <div className="card" style={{ borderColor: "rgba(56, 189, 248, 0.5)" }}>
            <div className="card-title">
              <span>Connection Request</span>
            </div>
            {state.pending_pairs.map((req) => (
              <div
                key={req.peer_id}
                style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 8 }}
              >
                <div className="peer-meta">
                  <span className="peer-name">{req.name}</span>
                  <span className="peer-sub">{req.os} · {req.addr}</span>
                </div>
                <div style={{ display: "flex", gap: 6 }}>
                  <button
                    className="btn btn-primary"
                    onClick={() => handleRespondPair(req.peer_id, true)}
                  >
                    Allow
                  </button>
                  <button
                    className="btn"
                    onClick={() => handleRespondPair(req.peer_id, false)}
                  >
                    Deny
                  </button>
                </div>
              </div>
            ))}
          </div>
        )}

        {/* Unified Devices List */}
        <div className="card">
          <div className="card-title">
            <span>Devices ({devices.length})</span>
            <button className="btn" onClick={() => setShowAddIp((v) => !v)}>
              <Plus size={12} />
              <span>Add IP</span>
            </button>
          </div>

          {showAddIp && (
            <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
              <div style={{ display: "flex", gap: 6 }}>
                <input
                  className="input-inline"
                  placeholder="IP (e.g. 192.168.1.25)"
                  value={manualAddr}
                  onChange={(e) => setManualAddr(e.target.value)}
                />
                <input
                  className="input-inline"
                  style={{ width: 96 }}
                  placeholder="PIN (opt)"
                  value={pairPin}
                  onChange={(e) => setPairPin(e.target.value)}
                  maxLength={6}
                />
                <button className="btn btn-primary" onClick={() => handlePair(manualAddr)}>
                  Pair
                </button>
              </div>
            </div>
          )}

          {devices.length === 0 ? (
            <div className="peer-sub">Scanning LAN for NoBorder devices...</div>
          ) : (
            <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
              {devices.map((d) => (
                <div
                  key={d.peer_id}
                  data-peer-id={d.peer_id}
                  className={`peer-row ${d.connected ? "connected" : ""} ${
                    dropPeerId === d.peer_id ? "drop-target" : ""
                  }`}
                >
                  <div className="peer-meta" style={{ flex: 1, marginRight: 8 }}>
                    {editingPeerId === d.peer_id ? (
                      <div style={{ display: "flex", alignItems: "center", gap: 4 }}>
                        <input
                          className="input-inline"
                          style={{ padding: "2px 6px", fontSize: 12 }}
                          value={aliasDraft}
                          autoFocus
                          onChange={(e) => setAliasDraft(e.target.value)}
                          onKeyDown={(e) => {
                            if (e.key === "Enter") handleSaveAlias(d.peer_id);
                            if (e.key === "Escape") setEditingPeerId(null);
                          }}
                        />
                        <button className="btn-icon" onClick={() => handleSaveAlias(d.peer_id)}>
                          <Check size={13} color="#34d399" />
                        </button>
                      </div>
                    ) : (
                      <div style={{ display: "flex", alignItems: "center", gap: 5 }}>
                        <span className="peer-name">{d.name}</span>
                        <button
                          className="btn-icon"
                          title="Rename device"
                          onClick={() => {
                            setEditingPeerId(d.peer_id);
                            setAliasDraft(d.name);
                          }}
                        >
                          <Pencil size={11} />
                        </button>
                      </div>
                    )}
                    <span className="peer-sub">
                      {d.os}
                      {d.connected
                        ? d.rtt_ms != null
                          ? ` · ${d.rtt_ms.toFixed(1)} ms`
                          : " · Online"
                        : d.connectAddr
                        ? ` · ${d.connectAddr}`
                        : ""}
                    </span>
                  </div>
                  {d.connected ? (
                    <button
                      className="btn"
                      onClick={() => handleDisconnect(d.peer_id)}
                    >
                      Disconnect
                    </button>
                  ) : (
                    <div style={{ display: "flex", gap: 6 }}>
                      {state.trusted_peer_ids.includes(d.peer_id) && (
                        <button
                          className="btn"
                          title="Unpair: this device will need approval or the PIN again"
                          onClick={() => handleForget(d.peer_id)}
                        >
                          Forget
                        </button>
                      )}
                      {d.connectAddr && (
                        <button
                          className="btn btn-primary"
                          onClick={() => handlePair(d.connectAddr!)}
                        >
                          Connect
                        </button>
                      )}
                    </div>
                  )}
                </div>
              ))}
            </div>
          )}

          {pairStatus && <div className="peer-sub">{pairStatus}</div>}
          {state.peers.length > 0 && transfers.length === 0 && !fileStatus && (
            <div className="peer-sub">Drop files on a connected device to send them.</div>
          )}
          {fileStatus && (
            <div className="peer-sub" style={{ color: "var(--danger)" }}>
              {fileStatus}
            </div>
          )}
          {transfers.map((t) => (
            <div key={t.transfer_id} className="peer-sub" title={t.saved_path ?? undefined}>
              {t.incoming ? "↓" : "↑"} {t.filename}
              {" · "}
              {t.error ? (
                <span style={{ color: "var(--danger)" }}>{t.error}</span>
              ) : !t.completed ? (
                `${Math.floor((t.transferred_bytes / Math.max(1, t.total_bytes)) * 100)}%`
              ) : t.incoming ? (
                "saved to Downloads/NoBorder"
              ) : (
                "sent"
              )}
            </div>
          ))}
        </div>

        {/* Quick Toggles */}
        <div className="card">
          <div className="card-title">
            <span>Controls &amp; Safety</span>
            <span className="peer-sub">Ctrl+Alt+Esc returns home</span>
          </div>
          <label className="toggle-row">
            <span>Launch at Startup (Tray)</span>
            <input
              type="checkbox"
              checked={state.settings.launch_at_startup}
              onChange={(e) => handleToggleSetting("launch_at_startup", e.target.checked)}
            />
          </label>
          <label className="toggle-row">
            <span>Auto-Connect Trusted Peers</span>
            <input
              type="checkbox"
              checked={state.settings.auto_connect}
              onChange={(e) => handleToggleSetting("auto_connect", e.target.checked)}
            />
          </label>
          <label className="toggle-row">
            <span>Safe Mode (Receive Only)</span>
            <input
              type="checkbox"
              checked={state.settings.receive_only}
              onChange={(e) => handleToggleSetting("receive_only", e.target.checked)}
            />
          </label>
          <label className="toggle-row">
            <span>Ctrl+Alt+F1…F9 Jumps to a Screen</span>
            <input
              type="checkbox"
              checked={state.settings.switch_hotkeys}
              onChange={(e) => handleToggleSetting("switch_hotkeys", e.target.checked)}
            />
          </label>
          <label className="toggle-row">
            <span>Swap Ctrl ↔ Cmd (Win / Mac)</span>
            <input
              type="checkbox"
              checked={state.settings.swap_cmd_ctrl}
              onChange={(e) => handleToggleSetting("swap_cmd_ctrl", e.target.checked)}
            />
          </label>
          <label className="toggle-row">
            <span>Sync Clipboard (Text &amp; Images)</span>
            <input
              type="checkbox"
              checked={state.settings.sync_clipboard}
              onChange={(e) => handleToggleSetting("sync_clipboard", e.target.checked)}
            />
          </label>
          <label className="toggle-row">
            <span>Lock to Current Screen</span>
            <input
              type="checkbox"
              checked={state.settings.lock_to_current_screen}
              onChange={(e) =>
                handleToggleSetting("lock_to_current_screen", e.target.checked)
              }
            />
          </label>
        </div>

        {updateProgress && (
          <div
            style={{
              height: 4,
              background: "#1e293b",
              borderRadius: 99,
              overflow: "hidden",
            }}
          >
            <div
              style={{
                width: `${updateProgress.percent}%`,
                height: "100%",
                background: "var(--accent)",
                transition: "width 0.15s ease",
              }}
            />
          </div>
        )}
        {updateError && (
          <div className="peer-sub" style={{ color: "var(--danger)" }}>
            {updateError}
          </div>
        )}
      </div>

      {/* Compact Footer */}
      <footer className="compact-footer">
        <span>v{state.version}</span>
        <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
          {updateInfo && !updateInfo.has_update && (
            <span style={{ color: "var(--ok)" }}>Up to date</span>
          )}
          {updateInfo?.has_update ? (
            updateInfo.asset_url && updateInfo.signature_url ? (
              <button
                className="btn btn-primary"
                onClick={handleInstallUpdate}
                disabled={installingUpdate}
              >
                <Download size={12} />
                <span>
                  {installingUpdate
                    ? updateProgress?.stage ?? "Updating..."
                    : `Update v${updateInfo.latest_version}`}
                </span>
              </button>
            ) : (
              <a
                className="btn btn-primary"
                href={updateInfo.release_url}
                target="_blank"
                rel="noreferrer"
                style={{ textDecoration: "none" }}
              >
                <Download size={12} />
                <span>v{updateInfo.latest_version}</span>
              </a>
            )
          ) : (
            <button
              className="btn"
              onClick={handleCheckForUpdates}
              disabled={checkingUpdate}
            >
              <RefreshCw size={12} />
              <span>{checkingUpdate ? "Checking..." : "Check for Updates"}</span>
            </button>
          )}
        </div>
      </footer>
    </div>
  );
}
