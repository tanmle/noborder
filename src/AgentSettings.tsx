import { useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Copy } from "lucide-react";
import { listDevices, type DashboardState } from "./types";

export function AgentSettings({
  state,
  onState,
}: {
  state: DashboardState;
  onState: (next: DashboardState) => void;
}) {
  const commandRef = useRef<HTMLInputElement>(null);
  const [copied, setCopied] = useState(false);
  const { agent } = state;
  const command = `claude mcp add --transport http noborder ${agent.url} --header "Authorization: Bearer ${agent.token}"`;
  const machines = [
    { id: state.self_id, name: "This machine" },
    ...listDevices(state)
      .filter((d) => d.trusted)
      .map((d) => ({ id: d.peer_id, name: d.name })),
  ];

  async function setServer(on: boolean) {
    onState(
      await invoke<DashboardState>("update_settings", { settings: { ...state.settings, agent_server: on } })
    );
  }

  function copyCommand() {
    commandRef.current?.select();
    setCopied(document.execCommand("copy"));
  }

  return (
    <>
      <h2 className="group-title">AI agents</h2>
      <section className="group">
        <label className="setting">
          <span className="row-text">
            <span className="setting-label">Connect agents on this machine</span>
            <span className="row-sub">
              Lets Claude Code and other MCP clients here use the machines that allow it.
            </span>
          </span>
          <input
            type="checkbox"
            className="switch"
            checked={state.settings.agent_server}
            onChange={(e) => setServer(e.target.checked)}
          />
        </label>
        {agent.url && (
          <div className="field">
            <span className="row-sub">Run this once to add it. It contains a password, so keep it to yourself.</span>
            <div className="pin-line">
              <input
                ref={commandRef}
                className="input agent-command"
                aria-label="Command that connects Claude Code"
                readOnly
                value={command}
                onFocus={(e) => e.currentTarget.select()}
              />
              <button className="btn" onClick={copyCommand}>
                <Copy size={12} />
                <span>{copied ? "Copied" : "Copy"}</span>
              </button>
            </div>
          </div>
        )}
      </section>
      <section className="group">
        <span className="row-sub">
          Whose agents may use this machine? They can see its screen, click, type and read its clipboard. A sign
          shows while they do, and touching the mouse or keyboard pauses them.
        </span>
        {machines.map((m) => (
          <label key={m.id} className="setting">
            <span className="setting-label">{m.id === state.self_id ? m.name : `Agents on ${m.name}`}</span>
            <input
              type="checkbox"
              className="switch"
              checked={agent.allowed.includes(m.id)}
              onChange={async (e) =>
                onState(
                  await invoke<DashboardState>("set_agent_allowed", { peerId: m.id, allowed: e.target.checked })
                )
              }
            />
          </label>
        ))}
      </section>
    </>
  );
}
