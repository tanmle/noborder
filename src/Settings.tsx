import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { ArrowLeft, Download, RefreshCw } from "lucide-react";
import { AgentSettings } from "./AgentSettings";
import { OS_LABEL, type DashboardState, type Os, type ToggleKey, type UpdateInfo, type UpdateProgress } from "./types";

const TOGGLES: { key: ToggleKey; label: string; help: string; only?: Os }[] = [
  {
    key: "sync_clipboard",
    label: "Share the clipboard",
    help: "Copied text, images, files and folders follow the pointer.",
  },
  {
    key: "file_menu",
    label: "Send files from the right-click menu",
    help: "Lists connected machines in File Explorer. On Windows 11, look under Show more options.",
    only: "Windows",
  },
  {
    key: "auto_connect",
    label: "Reconnect automatically",
    help: "Connects to machines you have already paired.",
  },
  {
    key: "switch_hotkeys",
    label: "Jump with Ctrl+Alt+F1…F9",
    help: "Sends the pointer straight to a screen.",
  },
  {
    key: "swap_cmd_ctrl",
    label: "Swap Ctrl and Cmd",
    help: "Keeps shortcuts familiar between Windows and Mac.",
  },
  {
    key: "lock_to_current_screen",
    label: "Keep the pointer on this screen",
    help: "Screen edges stop sending the pointer across.",
  },
  {
    key: "receive_only",
    label: "Safe Mode (receive only)",
    help: "This machine can be controlled but never controls others.",
  },
  {
    key: "launch_at_startup",
    label: "Start with the computer",
    help: "Opens quietly in the tray.",
  },
];

export interface Updater {
  info: UpdateInfo | null;
  error: string | null;
  checking: boolean;
  installing: boolean;
  progress: UpdateProgress | null;
  check: () => void;
  install: () => void;
}

export function UpdateButton({ updater }: { updater: Updater }) {
  const { info } = updater;
  if (!info?.has_update) return null;
  if (!info.asset_url || !info.signature_url) {
    return (
      <a className="btn btn-primary" href={info.release_url} target="_blank" rel="noreferrer">
        <Download size={12} />
        <span>Get v{info.latest_version}</span>
      </a>
    );
  }
  return (
    <button className="btn btn-primary" onClick={updater.install} disabled={updater.installing}>
      <Download size={12} />
      <span>
        {updater.installing
          ? updater.progress?.stage ?? "Updating…"
          : `Update to v${info.latest_version}`}
      </span>
    </button>
  );
}

export function Settings({
  state,
  updater,
  onState,
  onBack,
}: {
  state: DashboardState;
  updater: Updater;
  onState: (next: DashboardState) => void;
  onBack: () => void;
}) {
  const [name, setName] = useState(state.self_name);

  async function saveName() {
    if (name.trim() && name !== state.self_name) {
      onState(await invoke<DashboardState>("set_device_alias", { peerId: state.self_id, alias: name }));
    }
  }

  async function toggle(key: ToggleKey, value: boolean) {
    onState(
      await invoke<DashboardState>("update_settings", {
        settings: { ...state.settings, [key]: value },
      })
    );
  }

  return (
    <>
      <header className="header">
        <button className="btn-square" aria-label="Back" onClick={onBack}>
          <ArrowLeft size={16} />
        </button>
        <h1 className="header-title">Settings</h1>
      </header>

      <div className="body">
        <section className="group">
          <label className="field" htmlFor="device-name">
            <span className="setting-label">Name of this machine</span>
            <input
              id="device-name"
              className="input"
              value={name}
              onChange={(e) => setName(e.target.value)}
              onBlur={saveName}
              onKeyDown={(e) => e.key === "Enter" && e.currentTarget.blur()}
            />
          </label>
          <span className="row-sub">
            {OS_LABEL[state.self_os]} · {state.local_ip ?? "No network"}:{state.port}
          </span>
        </section>

        <section className="group">
          {TOGGLES.filter((t) => !t.only || t.only === state.self_os).map((t) => (
            <label key={t.key} className="setting">
              <span className="row-text">
                <span className="setting-label">{t.label}</span>
                <span className="row-sub">{t.help}</span>
              </span>
              <input
                type="checkbox"
                className="switch"
                checked={state.settings[t.key]}
                onChange={(e) => toggle(t.key, e.target.checked)}
              />
            </label>
          ))}
        </section>

        <AgentSettings state={state} onState={onState} />

        <section className="group">
          <div className="setting">
            <span className="row-text">
              <span className="setting-label">NoBorder {state.version}</span>
              <span className={updater.error ? "row-sub is-warn" : "row-sub"}>
                {updater.error ??
                  (updater.info
                    ? updater.info.has_update
                      ? `Version ${updater.info.latest_version} is available.`
                      : "You have the latest version."
                    : "Updates are checked only when you ask.")}
              </span>
            </span>
            {updater.info?.has_update ? (
              <UpdateButton updater={updater} />
            ) : (
              <button className="btn" onClick={updater.check} disabled={updater.checking}>
                <RefreshCw size={12} />
                <span>{updater.checking ? "Checking…" : "Check for updates"}</span>
              </button>
            )}
          </div>
          {updater.progress && (
            <div className="progress">
              <div style={{ width: `${updater.progress.percent}%` }} />
            </div>
          )}
        </section>
      </div>
    </>
  );
}
