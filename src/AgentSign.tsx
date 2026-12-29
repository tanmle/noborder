import { invoke } from "@tauri-apps/api/core";

/** Stays on top of everything while an AI agent uses this machine. */
export function AgentSign({ from }: { from: string }) {
  return (
    <div className="agent-sign" role="status">
      <span className="dot is-agent" aria-hidden="true" />
      <span className="agent-sign-text">AI agent from {from} is using this machine</span>
      <button className="btn btn-warn" title="Stops it until you allow it again" onClick={() => invoke("stop_agents")}>
        Stop
      </button>
    </div>
  );
}
