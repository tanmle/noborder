import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  AlertTriangle,
  ClipboardCheck,
  Download,
  Laptop,
  Monitor,
  Plus,
  RefreshCw,
  ShieldCheck,
  Wifi,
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

interface AppSettings {
  device_name: string;
  swap_cmd_ctrl: boolean;
  sync_clipboard: boolean;
  corner_deadzone_px: number;
  lock_to_current_screen: boolean;
}

interface UpdateInfo {
  current_version: string;
  latest_version: string;
  has_update: boolean;
  release_url: string;
  asset_url: string | null;
  asset_name: string | null;
  release_notes: string | null;
  message: string;
}

interface UpdateProgress {
  stage: string;
  percent: number;
}

interface PendingPair {
  peer_id: string;
  name: string;
  os: "Windows" | "MacOS" | "Linux";
  addr: string;
}

interface DashboardState {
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
  discovered: DiscoveredPeer[];
  peers: PeerStatus[];
  pending_pairs: PendingPair[];
  settings: AppSettings;
}

const CANVAS_SCALE = 0.14;

export default function App() {
  const [state, setState] = useState<DashboardState | null>(null);
  const [manualAddr, setManualAddr] = useState("");
  const [pairPin, setPairPin] = useState("");
  const [pairStatus, setPairStatus] = useState<string | null>(null);
  const [checkingUpdate, setCheckingUpdate] = useState(false);
  const [installingUpdate, setInstallingUpdate] = useState(false);
  const [updateProgress, setUpdateProgress] = useState<UpdateProgress | null>(null);
  const [updateInfo, setUpdateInfo] = useState<UpdateInfo | null>(null);
  const [updateError, setUpdateError] = useState<string | null>(null);
  const [dragging, setDragging] = useState<{
    peerId: string;
    startX: number;
    startY: number;
    origX: number;
    origY: number;
  } | null>(null);

  const canvasRef = useRef<HTMLDivElement>(null);
  const [canvasSize, setCanvasSize] = useState({ width: 760, height: 600 });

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
    return () => {
      window.clearInterval(timer);
      window.removeEventListener("focus", refresh);
      unlistenState.then((fn) => fn());
      unlistenProg.then((fn) => fn());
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
      setPairStatus("Connected!");
      setPairPin("");
      const fresh = await invoke<DashboardState>("get_dashboard_state");
      setState(fresh);
    } catch (err) {
      setPairStatus(String(err));
    }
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

  async function handleDisconnect(peerId: string) {
    const updated = await invoke<DashboardState>("disconnect_peer", { peerId });
    setState(updated);
  }

  async function handleInstallUpdate() {
    if (!updateInfo?.asset_url || !updateInfo?.asset_name) return;
    setInstallingUpdate(true);
    setUpdateError(null);
    try {
      await invoke("install_update", {
        assetUrl: updateInfo.asset_url,
        assetName: updateInfo.asset_name,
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
    const dx = (e.clientX - dragging.startX) / CANVAS_SCALE;
    const dy = (e.clientY - dragging.startY) / CANVAS_SCALE;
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
      <div style={{ padding: 32, color: "#9ca3af" }}>
        Starting NoBorder QUIC Engine...
      </div>
    );
  }

  return (
    <div className="app-shell">
      <aside className="sidebar">
        <div className="brand">
          <div className="brand-title">
            <Monitor size={18} color="#38bdf8" />
            <span>NoBorder</span>
          </div>
          <span className="badge">{state.self_os}</span>
        </div>

        <div className="card">
          <div className="card-title">
            <span>This Machine PIN</span>
            <ShieldCheck size={14} color="#34d399" />
          </div>
          <div className="pin-box">
            <span className="pin-digits">{state.pin}</span>
            <button className="btn" onClick={handleRegenPin} title="New PIN">
              <RefreshCw size={13} />
            </button>
          </div>
          <div className="peer-sub">
            {state.local_ip
              ? `LAN: ${state.local_ip}:${state.port}`
              : `Listening on UDP :${state.port}`}{" "}
            · TLS 1.3
          </div>
        </div>

        {state.pending_pairs.length > 0 && (
          <div
            className="card"
            style={{ borderColor: "rgba(56, 189, 248, 0.5)" }}
          >
            <div className="card-title">
              <span>Incoming Connection Request</span>
            </div>
            {state.pending_pairs.map((req) => (
              <div
                key={req.peer_id}
                style={{ display: "flex", flexDirection: "column", gap: 8 }}
              >
                <div className="peer-meta">
                  <span className="peer-name">{req.name}</span>
                  <span className="peer-sub">
                    {req.os} · {req.addr}
                  </span>
                </div>
                <div style={{ display: "flex", gap: 6 }}>
                  <button
                    className="btn btn-primary"
                    style={{ flex: 1, justifyContent: "center" }}
                    onClick={() => handleRespondPair(req.peer_id, true)}
                  >
                    Allow
                  </button>
                  <button
                    className="btn"
                    style={{ flex: 1, justifyContent: "center" }}
                    onClick={() => handleRespondPair(req.peer_id, false)}
                  >
                    Deny
                  </button>
                </div>
              </div>
            ))}
          </div>
        )}

        <div className="card">
          <div className="card-title">
            <span>Nearby Devices ({state.discovered.length})</span>
            <Wifi size={14} />
          </div>
          {state.discovered.length === 0 ? (
            <div className="peer-sub">
              Scanning LAN for NoBorder devices...
            </div>
          ) : (
            <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
              {state.discovered.map((d) => {
                const isConnected = state.peers.some(
                  (p) => p.peer_id === d.peer_id && p.connected
                );
                return (
                  <div key={d.peer_id} className="peer-row">
                    <div className="peer-meta">
                      <span className="peer-name">{d.name}</span>
                      <span className="peer-sub">
                        {d.os} · {d.addr}:{d.port}
                      </span>
                    </div>
                    {isConnected ? (
                      <span
                        className="badge"
                        style={{
                          background: "rgba(52, 211, 153, 0.14)",
                          color: "var(--ok)",
                        }}
                      >
                        Connected
                      </span>
                    ) : (
                      <button
                        className="btn btn-primary"
                        onClick={() => handlePair(`${d.addr}:${d.port}`)}
                      >
                        Connect
                      </button>
                    )}
                  </div>
                );
              })}
            </div>
          )}
          <div style={{ display: "flex", gap: 6 }}>
            <input
              className="input-inline"
              placeholder="Manual IP (e.g. 192.168.1.25)"
              value={manualAddr}
              onChange={(e) => setManualAddr(e.target.value)}
            />
            <button className="btn" onClick={() => handlePair(manualAddr)}>
              <Plus size={14} />
            </button>
          </div>
          <input
            className="input-inline"
            placeholder="Optional 6-digit PIN (blank = 1-click approve)"
            value={pairPin}
            onChange={(e) => setPairPin(e.target.value)}
            maxLength={6}
          />
          {pairStatus && <div className="peer-sub">{pairStatus}</div>}
        </div>

        <div className="card">
          <div className="card-title">
            <span>Connected Peers ({state.peers.length})</span>
          </div>
          {state.peers.length === 0 ? (
            <div className="peer-sub">No peers connected yet.</div>
          ) : (
            state.peers.map((p) => (
              <div
                key={p.peer_id}
                className={`peer-row ${p.connected ? "connected" : ""}`}
              >
                <div className="peer-meta">
                  <span className="peer-name">{p.name}</span>
                  <span className="peer-sub">
                    {p.os} · {p.connected ? "Online" : "Offline"}
                    {p.rtt_ms != null ? ` · ${p.rtt_ms.toFixed(1)} ms` : ""}
                  </span>
                </div>
                {p.connected && (
                  <button
                    className="btn"
                    onClick={() => handleDisconnect(p.peer_id)}
                  >
                    Disconnect
                  </button>
                )}
              </div>
            ))
          )}
        </div>

        <div className="card">
          <div className="card-title">
            <span>Cross-OS & Sync</span>
            <ClipboardCheck size={14} />
          </div>
          <label className="toggle-row">
            <span>Swap Ctrl ↔ Cmd (Win/Mac)</span>
            <input
              type="checkbox"
              checked={state.settings.swap_cmd_ctrl}
              onChange={(e) =>
                handleToggleSetting("swap_cmd_ctrl", e.target.checked)
              }
            />
          </label>
          <label className="toggle-row">
            <span>Clipboard Sync (Text & Img)</span>
            <input
              type="checkbox"
              checked={state.settings.sync_clipboard}
              onChange={(e) =>
                handleToggleSetting("sync_clipboard", e.target.checked)
              }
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

        <div className="card">
          <div className="card-title">
            <span>Updates</span>
            <span className="peer-sub">v0.2.11</span>
          </div>
          <button
            className="btn"
            onClick={handleCheckForUpdates}
            disabled={checkingUpdate}
            style={{ justifyContent: "center" }}
          >
            <RefreshCw size={13} />
            <span>{checkingUpdate ? "Checking..." : "Check for Updates"}</span>
          </button>
          {updateInfo && (
            <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
              <div className="peer-sub">{updateInfo.message}</div>
              {updateInfo.has_update && (
                updateInfo.asset_url ? (
                  <button
                    className="btn btn-primary"
                    onClick={handleInstallUpdate}
                    disabled={installingUpdate}
                    style={{ justifyContent: "center" }}
                  >
                    <Download size={13} />
                    <span>
                      {installingUpdate
                        ? updateProgress?.stage ?? "Updating..."
                        : `Update & Relaunch v${updateInfo.latest_version}`}
                    </span>
                  </button>
                ) : (
                  <a
                    className="btn btn-primary"
                    href={updateInfo.release_url}
                    target="_blank"
                    rel="noreferrer"
                    style={{ justifyContent: "center", textDecoration: "none" }}
                  >
                    <Download size={13} />
                    <span>Open v{updateInfo.latest_version} Release</span>
                  </a>
                )
              )}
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
            </div>
          )}
          {updateError && (
            <div className="peer-sub" style={{ color: "var(--danger)" }}>
              {updateError}
            </div>
          )}
        </div>
      </aside>

      <main className="main-area">
        {!state.has_permissions && (
          <div className="perm-banner" style={{ justifyContent: "space-between" }}>
            <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
              <AlertTriangle size={15} />
              <span>
                macOS Accessibility permission required — enable NoBorder in
                Privacy &amp; Security (Accessibility &amp; Input Monitoring), then quit &amp; reopen NoBorder.
              </span>
            </div>
            <button className="btn btn-primary" onClick={handleRequestPermissions}>
              Grant Permissions
            </button>
          </div>
        )}

        <header className="topbar">
          <div>
            <strong>Display Arrangement</strong>{" "}
            <span className="peer-sub" style={{ marginLeft: 8 }}>
              Drag screens to match your physical desk · Failsafe return:
              Ctrl+Alt+Esc
            </span>
          </div>
          <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
            <button className="btn" onClick={handleArrange}>
              Arrange
            </button>
            <span className="badge">
              Active:{" "}
              {state.layout.nodes.find((n) => n.peer_id === state.active_peer_id)
                ?.name ?? state.self_name}
            </span>
          </div>
        </header>

        <div className="canvas-wrap" ref={canvasRef}>
          {(() => {
            let minX = Infinity;
            let minY = Infinity;
            let maxX = -Infinity;
            let maxY = -Infinity;
            for (const n of state.layout.nodes) {
              const p = n.displays[0] ?? { width: 1920, height: 1080 };
              const nw = Math.max(150, p.width * CANVAS_SCALE);
              const nh = Math.max(96, p.height * CANVAS_SCALE);
              const nx = n.offset_x * CANVAS_SCALE;
              const ny = n.offset_y * CANVAS_SCALE;
              minX = Math.min(minX, nx);
              minY = Math.min(minY, ny);
              maxX = Math.max(maxX, nx + nw);
              maxY = Math.max(maxY, ny + nh);
            }
            const originX = Number.isFinite(minX)
              ? (canvasSize.width - (maxX - minX)) / 2 - minX
              : 120;
            const originY = Number.isFinite(minY)
              ? (canvasSize.height - (maxY - minY)) / 2 - minY
              : 160;

            return state.layout.nodes.map((node) => {
              const primary = node.displays[0] ?? {
                width: 1920,
                height: 1080,
                scale_factor: 1,
              };
              const w = Math.max(150, primary.width * CANVAS_SCALE);
              const h = Math.max(96, primary.height * CANVAS_SCALE);
              const left = originX + node.offset_x * CANVAS_SCALE;
              const top = originY + node.offset_y * CANVAS_SCALE;
              const isSelf = node.peer_id === state.self_id;
              const isActive = node.peer_id === state.active_peer_id;

              return (
                <div
                  key={node.peer_id}
                  className={`monitor-node ${isSelf ? "self-node" : ""} ${
                    isActive ? "active-cursor" : ""
                  }`}
                  style={{ width: w, height: h, left, top }}
                  onPointerDown={(e) => onPointerDownNode(e, node)}
                  onPointerMove={onPointerMoveNode}
                  onPointerUp={onPointerUpNode}
                >
                  <div
                    style={{
                      display: "flex",
                      justifyContent: "space-between",
                      alignItems: "center",
                    }}
                  >
                    <span style={{ fontSize: 13, fontWeight: 600 }}>
                      {node.name} {isSelf ? "(You)" : ""}
                    </span>
                    <Laptop size={14} color="#9ca3af" />
                  </div>
                  <div className="peer-sub">
                    {node.os} · {Math.round(primary.width)}×
                    {Math.round(primary.height)} @{primary.scale_factor}x
                  </div>
                </div>
              );
            });
          })()}
        </div>
      </main>
    </div>
  );
}
