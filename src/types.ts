export type Os = "Windows" | "MacOS" | "Linux";

export interface DisplayInfo {
  id: number;
  name: string;
  x: number;
  y: number;
  width: number;
  height: number;
  scale_factor: number;
  diagonal_mm: number;
  is_primary: boolean;
}

export interface PeerLayoutNode {
  peer_id: string;
  name: string;
  os: Os;
  offset_x: number;
  offset_y: number;
  displays: DisplayInfo[];
  /** Left, top, right and bottom on the map, which has physical size. */
  bounds: [number, number, number, number];
}

export interface DiscoveredPeer {
  peer_id: string;
  name: string;
  os: Os;
  addr: string;
  port: number;
}

export interface PeerStatus {
  peer_id: string;
  name: string;
  os: Os;
  connected: boolean;
  /** False while it is connected but has stopped answering. */
  responding: boolean;
  rtt_ms: number | null;
  addr: string | null;
}

export interface PendingPair {
  peer_id: string;
  name: string;
  os: Os;
  addr: string;
  /** Shown on both machines; the users check that it is the same. */
  code: string;
  /** False when this machine is the one asking to connect. */
  incoming: boolean;
}

export interface AppSettings {
  device_name: string;
  swap_cmd_ctrl: boolean;
  sync_clipboard: boolean;
  corner_deadzone_px: number;
  lock_to_current_screen: boolean;
  receive_only: boolean;
  auto_connect: boolean;
  launch_at_startup: boolean;
  switch_hotkeys: boolean;
  agent_server: boolean;
  file_menu: boolean;
}

export type ToggleKey = {
  [K in keyof AppSettings]: AppSettings[K] extends boolean ? K : never;
}[keyof AppSettings];

export interface UpdateInfo {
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

export interface UpdateProgress {
  stage: string;
  percent: number;
}

export interface FileProgress {
  transfer_id: string;
  filename: string;
  total_bytes: number;
  transferred_bytes: number;
  incoming: boolean;
  completed: boolean;
  saved_path: string | null;
  error: string | null;
}

declare global {
  interface Window {
    /** The state when the window was created, set by the Rust side before the page loads. */
    __NOBORDER_STATE__?: DashboardState | null;
    /** Set in the small sign shown while an AI agent uses this machine. */
    __NOBORDER_AGENT__?: string;
  }
}

export interface DashboardState {
  version: string;
  self_id: string;
  self_name: string;
  self_os: Os;
  local_ip: string | null;
  pin: string;
  port: number;
  has_permissions: boolean;
  active_peer_id: string;
  layout: {
    nodes: PeerLayoutNode[];
  };
  switch_order: string[];
  discovered: DiscoveredPeer[];
  peers: PeerStatus[];
  trusted_peer_ids: string[];
  pending_pairs: PendingPair[];
  /** The machine whose mouse and keyboard are on this one right now. */
  controlled_by: string | null;
  settings: AppSettings;
  agent: AgentState;
  /** Something that did not go as expected, until it is dismissed. */
  notice: string | null;
}

export interface AgentState {
  /** Address of the MCP server while it runs. */
  url: string | null;
  token: string;
  /** Machines whose agents may use this one. */
  allowed: string[];
  /** Connected machines that let agents here use them. */
  ready: string[];
}

export interface Device {
  peer_id: string;
  name: string;
  os: Os;
  connected: boolean;
  responding: boolean;
  rtt_ms: number | null;
  connectAddr: string | null;
  trusted: boolean;
}

export const OS_LABEL: Record<Os, string> = {
  Windows: "Windows",
  MacOS: "macOS",
  Linux: "Linux",
};

export function listDevices(state: DashboardState): Device[] {
  const byId = new Map<string, Device>();
  for (const d of state.discovered) {
    byId.set(d.peer_id, {
      peer_id: d.peer_id,
      name: d.name,
      os: d.os,
      connected: false,
      responding: true,
      rtt_ms: null,
      connectAddr: `${d.addr}:${d.port}`,
      trusted: state.trusted_peer_ids.includes(d.peer_id),
    });
  }
  for (const p of state.peers) {
    byId.set(p.peer_id, {
      peer_id: p.peer_id,
      name: p.name,
      os: p.os,
      connected: p.connected,
      responding: p.responding,
      rtt_ms: p.rtt_ms,
      connectAddr: byId.get(p.peer_id)?.connectAddr ?? p.addr,
      trusted: state.trusted_peer_ids.includes(p.peer_id),
    });
  }
  return Array.from(byId.values()).sort(
    (a, b) => Number(b.connected) - Number(a.connected) || a.name.localeCompare(b.name)
  );
}

export function explainPairError(raw: string, deviceName: string, version: string): string {
  if (raw.includes("handshake_failed")) {
    const wanted = version.split(".").slice(0, 2).join(".");
    return `${deviceName} runs an older NoBorder. Install ${wanted} or newer on it, then connect again.`;
  }
  return raw.replace(/^Error:\s*/, "");
}
