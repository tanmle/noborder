import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { AlertTriangle, RefreshCw, SlidersHorizontal, X } from "lucide-react";
import { Devices } from "./Devices";
import { ScreenMap } from "./ScreenMap";
import { Settings, UpdateButton, type Updater } from "./Settings";
import {
  OS_LABEL,
  listDevices,
  type DashboardState,
  type FileProgress,
  type UpdateInfo,
  type UpdateProgress,
} from "./types";

function describeStatus(state: DashboardState) {
  const connected = state.peers.filter((p) => p.connected);
  const active = state.layout.nodes.find((n) => n.peer_id === state.active_peer_id);
  if (active && active.peer_id !== state.self_id) {
    return {
      tone: "on",
      title: `Controlling ${active.name}`,
      detail: `Mouse and keyboard are on ${active.name}. Press Ctrl+Alt+Esc to bring them back.`,
    };
  }
  if (state.controlled_by) {
    return {
      tone: "on",
      title: `${state.controlled_by} is using this machine`,
      detail: `While its pointer is here, this machine's own pointer stays on this screen. To take over, wait until ${state.controlled_by} is idle, then move this mouse.`,
    };
  }
  if (!connected.length) {
    return {
      tone: "off",
      title: "Not connected",
      detail: "Pick a device below to share this mouse and keyboard with it.",
    };
  }
  const names = connected.length === 1 ? connected[0].name : `${connected.length} devices`;
  if (state.settings.receive_only) {
    return {
      tone: "on",
      title: `Connected to ${names}`,
      detail: "Safe Mode is on. This machine can be controlled but will not control others.",
    };
  }
  if (state.settings.lock_to_current_screen) {
    return {
      tone: "on",
      title: `Connected to ${names}`,
      detail: "The pointer is kept on this screen. Turn that off in Settings to cross over.",
    };
  }
  return {
    tone: "on",
    title: `Connected to ${names}`,
    detail: "Move the pointer past a screen edge to control the next machine.",
  };
}

function useUpdater(): Updater {
  const [info, setInfo] = useState<UpdateInfo | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [checking, setChecking] = useState(false);
  const [installing, setInstalling] = useState(false);
  const [progress, setProgress] = useState<UpdateProgress | null>(null);

  useEffect(() => {
    const unlisten = listen<UpdateProgress>("noborder://update-progress", (e) => setProgress(e.payload));
    return () => {
      unlisten.then((fn) => fn());
    };
  }, []);

  return {
    info,
    error,
    checking,
    installing,
    progress,
    check: async () => {
      setChecking(true);
      setError(null);
      try {
        setInfo(await invoke<UpdateInfo>("check_for_updates"));
      } catch (err) {
        setError(String(err));
      } finally {
        setChecking(false);
      }
    },
    install: async () => {
      if (!info?.asset_url || !info.asset_name || !info.signature_url) return;
      setInstalling(true);
      setError(null);
      try {
        await invoke("install_update", {
          assetUrl: info.asset_url,
          assetName: info.asset_name,
          signatureUrl: info.signature_url,
        });
      } catch (err) {
        setError(String(err));
        setInstalling(false);
      }
    },
  };
}

function TransferLine({ transfer }: { transfer: FileProgress }) {
  const percent = Math.floor((transfer.transferred_bytes / Math.max(1, transfer.total_bytes)) * 100);
  return (
    <div className="transfer" title={transfer.saved_path ?? undefined}>
      <span className="transfer-name">
        {transfer.incoming ? "Receiving" : "Sending"} {transfer.filename}
      </span>
      {transfer.error ? (
        <span className="is-warn">{transfer.error}</span>
      ) : transfer.completed ? (
        <span>{transfer.incoming ? "Saved to Downloads/NoBorder" : "Sent"}</span>
      ) : (
        <span className="progress progress-inline" aria-label={`${percent}%`}>
          <span style={{ width: `${percent}%` }} />
        </span>
      )}
    </div>
  );
}

export default function App() {
  const [state, setState] = useState<DashboardState | null>(window.__NOBORDER_STATE__ ?? null);
  const [view, setView] = useState<"home" | "settings">("home");
  const [transfers, setTransfers] = useState<FileProgress[]>([]);
  const [dropPeerId, setDropPeerId] = useState<string | null>(null);
  const [fileNote, setFileNote] = useState<string | null>(null);
  const updater = useUpdater();
  const stateRef = useRef<DashboardState | null>(null);
  stateRef.current = state;

  useEffect(() => {
    const refresh = () =>
      invoke<DashboardState>("get_dashboard_state").then(setState).catch(console.error);
    refresh();
    const timer = window.setInterval(refresh, 2000);
    window.addEventListener("focus", refresh);

    const unlistenState = listen<DashboardState>("noborder://state", (e) => setState(e.payload));
    const unlistenFiles = listen<FileProgress>("noborder://file-progress", (e) => {
      setTransfers((prev) =>
        [e.payload, ...prev.filter((t) => t.transfer_id !== e.payload.transfer_id)].slice(0, 3)
      );
    });

    // Files go to the screen or device row they are dropped on, or to the only connected device.
    const peerAt = (pos: { x: number; y: number }) => {
      const connected = (stateRef.current?.peers ?? []).filter((p) => p.connected);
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
          setFileNote("Drop the files on a connected screen or device to send them.");
          return;
        }
        setFileNote(null);
        for (const filePath of drag.paths) {
          invoke("send_file_to_peer", { peerId, filePath }).catch((err) => setFileNote(String(err)));
        }
      }
    });
    return () => {
      window.clearInterval(timer);
      window.removeEventListener("focus", refresh);
      unlistenState.then((fn) => fn());
      unlistenFiles.then((fn) => fn());
      unlistenDrop.then((fn) => fn());
    };
  }, []);

  if (!state) {
    return (
      <div className="starting" role="status" aria-label="Starting NoBorder">
        <span className="spinner" />
      </div>
    );
  }

  if (view === "settings") {
    return (
      <div className="shell">
        <Settings state={state} updater={updater} onState={setState} onBack={() => setView("home")} />
      </div>
    );
  }

  const status = describeStatus(state);
  const hasConnection = state.peers.some((p) => p.connected);

  return (
    <div className="shell">
      <header className="header">
        <div className="brand">
          <svg aria-hidden="true" width="22" height="22" viewBox="0 0 22 22" fill="none">
            <rect x="1.5" y="4.5" width="12" height="9" rx="2" stroke="var(--accent)" strokeWidth="1.6" />
            <rect x="8.5" y="8.5" width="12" height="9" rx="2" fill="var(--bg)" stroke="var(--text)" strokeWidth="1.6" />
          </svg>
          <div className="row-text">
            <span className="brand-name">{state.self_name}</span>
            <span className="row-sub">This machine · {OS_LABEL[state.self_os]}</span>
          </div>
        </div>
        <div className="header-tools">
          <div className="pin" title="Type this PIN on another machine to pair it with this one">
            <span className="pin-tag">PIN</span>
            <span className="pin-code">
              {state.pin.slice(0, 3)} {state.pin.slice(3)}
            </span>
            <button
              className="btn-icon"
              aria-label="Make a new PIN"
              onClick={async () => {
                const pin = await invoke<string>("regenerate_pin");
                setState((prev) => (prev ? { ...prev, pin } : prev));
              }}
            >
              <RefreshCw size={12} />
            </button>
          </div>
          <button className="btn-square" aria-label="Settings" onClick={() => setView("settings")}>
            <SlidersHorizontal size={16} />
          </button>
        </div>
      </header>

      {!state.has_permissions && (
        <div className="banner">
          <AlertTriangle size={14} aria-hidden="true" />
          <span>macOS needs Accessibility access before this Mac can control others.</span>
          <button
            className="btn btn-warn"
            onClick={async () => setState(await invoke<DashboardState>("request_permissions"))}
          >
            Grant access
          </button>
        </div>
      )}

      {state.notice && (
        <div className="banner" role="status">
          <AlertTriangle size={14} aria-hidden="true" />
          <span>{state.notice}</span>
          <button
            className="btn-icon"
            aria-label="Dismiss"
            onClick={async () => setState(await invoke<DashboardState>("dismiss_notice"))}
          >
            <X size={14} />
          </button>
        </div>
      )}

      <div className="body">
        <section className="status">
          <div className="status-title">
            <span className={`dot dot-big${status.tone === "on" ? " is-on" : ""}`} aria-hidden="true" />
            <h1>{status.title}</h1>
          </div>
          <p>{status.detail}</p>
        </section>

        <ScreenMap state={state} dropPeerId={dropPeerId} onState={setState} />
        <Devices state={state} devices={listDevices(state)} dropPeerId={dropPeerId} onState={setState} />

        {transfers.map((t) => (
          <TransferLine key={t.transfer_id} transfer={t} />
        ))}
      </div>

      <footer className="footer">
        <span className={fileNote ? "is-warn" : undefined}>
          {fileNote ?? (hasConnection ? "Drop files on a screen or device to send them" : "")}
        </span>
        {updater.info?.has_update ? <UpdateButton updater={updater} /> : <span>v{state.version}</span>}
      </footer>
    </div>
  );
}
