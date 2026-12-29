import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { AlertTriangle, Check, Pencil, Plus, X } from "lucide-react";
import { OS_LABEL, explainPairError, type DashboardState, type Device } from "./types";

const DEFAULT_PORT = 29483;

function NameEditor({
  initial,
  onSave,
  onCancel,
}: {
  initial: string;
  onSave: (name: string) => void;
  onCancel: () => void;
}) {
  const [draft, setDraft] = useState(initial);
  return (
    <div className="inline-edit">
      <input
        className="input"
        aria-label="Device name"
        value={draft}
        autoFocus
        onChange={(e) => setDraft(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === "Enter") onSave(draft);
          if (e.key === "Escape") onCancel();
        }}
      />
      <button className="btn-icon" aria-label="Save name" onClick={() => onSave(draft)}>
        <Check size={14} />
      </button>
    </div>
  );
}

export function Devices({
  state,
  devices,
  dropPeerId,
  onState,
}: {
  state: DashboardState;
  devices: Device[];
  dropPeerId: string | null;
  onState: (next: DashboardState) => void;
}) {
  const [pinFor, setPinFor] = useState<string | null>(null);
  const [pin, setPin] = useState("");
  const [busy, setBusy] = useState<{ id: string; note: string } | null>(null);
  const [errors, setErrors] = useState<Record<string, string>>({});
  const [renaming, setRenaming] = useState<string | null>(null);
  const [showAdd, setShowAdd] = useState(false);
  const [manualAddr, setManualAddr] = useState("");
  const [manualPin, setManualPin] = useState("");

  async function run(command: string, args: Record<string, unknown>) {
    onState(await invoke<DashboardState>(command, args));
  }

  async function connect(id: string, name: string, addr: string, withPin: string | null) {
    setBusy({ id, note: withPin ? "Connecting…" : `Waiting for ${name}…` });
    setErrors(({ [id]: _cleared, ...rest }) => rest);
    try {
      await invoke("pair_peer", { addr, pin: withPin });
      setPinFor(null);
      setPin("");
      onState(await invoke<DashboardState>("get_dashboard_state"));
      return true;
    } catch (err) {
      setErrors((prev) => ({ ...prev, [id]: explainPairError(String(err), name, state.version) }));
      return false;
    } finally {
      setBusy(null);
    }
  }

  async function connectManual() {
    const trimmed = manualAddr.trim();
    if (!trimmed) {
      setErrors((prev) => ({ ...prev, manual: "Type the other machine's IP address, like 192.168.1.25." }));
      return;
    }
    const addr = trimmed.includes(":") ? trimmed : `${trimmed}:${DEFAULT_PORT}`;
    if (await connect("manual", "that machine", addr, manualPin.trim() || null)) {
      setManualAddr("");
      setManualPin("");
      setShowAdd(false);
    }
  }

  return (
    <section className="devices">
      <div className="section-head">
        <h2>Devices</h2>
        <button className="btn-link" onClick={() => setShowAdd((v) => !v)}>
          {showAdd ? <X size={12} /> : <Plus size={12} />}
          <span>{showAdd ? "Close" : "Add by IP address"}</span>
        </button>
      </div>

      {state.pending_pairs.map((req) => (
        <div key={req.peer_id} className="row row-ask">
          <div className="row-text">
            <span className="row-name">
              {req.incoming ? `${req.name} wants to connect` : `Connecting to ${req.name}`}
            </span>
            <span className="row-sub">
              {OS_LABEL[req.os]} · {req.addr}
            </span>
            <span className="pin-code ask-code">
              {req.code.slice(0, 3)} {req.code.slice(3)}
            </span>
            <span className="row-sub">
              Continue only if {req.name} shows this same code. Confirm on both machines.
            </span>
          </div>
          <button className="btn" onClick={() => run("respond_to_pair", { peerId: req.peer_id, accept: false })}>
            {req.incoming ? "Deny" : "Cancel"}
          </button>
          <button
            className="btn btn-primary"
            onClick={() => run("respond_to_pair", { peerId: req.peer_id, accept: true })}
          >
            {req.incoming ? "Allow" : "Codes match"}
          </button>
        </div>
      ))}

      {showAdd && (
        <div className="panel">
          <div className="pin-line">
            <input
              className="input"
              aria-label="IP address"
              placeholder="IP address, like 192.168.1.25"
              value={manualAddr}
              autoFocus
              onChange={(e) => setManualAddr(e.target.value)}
              onKeyDown={(e) => e.key === "Enter" && connectManual()}
            />
            <input
              className="input input-pin"
              aria-label="PIN shown on that machine"
              placeholder="PIN"
              inputMode="numeric"
              maxLength={6}
              value={manualPin}
              onChange={(e) => setManualPin(e.target.value.replace(/\D/g, ""))}
              onKeyDown={(e) => e.key === "Enter" && connectManual()}
            />
            <button className="btn btn-primary" disabled={busy?.id === "manual"} onClick={connectManual}>
              Connect
            </button>
          </div>
          <span className={errors.manual ? "row-sub is-warn" : "row-sub"}>
            {busy?.id === "manual"
              ? busy.note
              : errors.manual ?? "Leave the PIN empty to ask that machine to approve instead."}
          </span>
        </div>
      )}

      {devices.length === 0 && !showAdd && (
        <div className="empty">
          <span className="row-name">Looking for other machines…</span>
          <span className="row-sub">
            Open NoBorder on another computer on this network. It will show up here.
          </span>
        </div>
      )}

      {devices.map((d) => {
        const error = errors[d.peer_id];
        const working = busy?.id === d.peer_id;
        const askingPin = pinFor === d.peer_id && !d.connected;
        return (
          <div
            key={d.peer_id}
            data-peer-id={d.peer_id}
            className={`row-wrap${error && !d.connected ? " is-warn" : ""}${
              dropPeerId === d.peer_id ? " is-drop" : ""
            }`}
          >
            <div className="row">
              {error && !d.connected ? (
                <AlertTriangle size={14} className="warn-icon" aria-hidden="true" />
              ) : (
                <span className={`dot${d.connected ? " is-on" : ""}`} aria-hidden="true" />
              )}
              <div className="row-text">
                {renaming === d.peer_id ? (
                  <NameEditor
                    initial={d.name}
                    onCancel={() => setRenaming(null)}
                    onSave={(alias) => {
                      setRenaming(null);
                      run("set_device_alias", { peerId: d.peer_id, alias });
                    }}
                  />
                ) : (
                  <span className="row-name">
                    {d.name}
                    <button
                      className="btn-icon reveal"
                      aria-label={`Rename ${d.name}`}
                      onClick={() => setRenaming(d.peer_id)}
                    >
                      <Pencil size={11} />
                    </button>
                  </span>
                )}
                <span className={error && !d.connected ? "row-sub is-warn" : "row-sub"}>
                  {d.connected
                    ? `${OS_LABEL[d.os]} · ${d.responding ? "Connected" : "Not responding"}${d.responding && d.rtt_ms != null ? ` · ${d.rtt_ms.toFixed(1)} ms` : ""}`
                    : working
                    ? busy.note
                    : error ?? `${OS_LABEL[d.os]} · ${d.trusted ? "Paired, not connected" : "Not paired yet"}`}
                </span>
              </div>
              {d.connected ? (
                <button className="btn" onClick={() => run("disconnect_peer", { peerId: d.peer_id })}>
                  Disconnect
                </button>
              ) : (
                <>
                  {d.trusted && (
                    <button
                      className="btn"
                      title="This machine will need the PIN again"
                      onClick={() => run("forget_peer", { peerId: d.peer_id })}
                    >
                      Forget
                    </button>
                  )}
                  {d.connectAddr && !askingPin && (
                    <button
                      className="btn btn-primary"
                      disabled={working}
                      onClick={() => {
                        if (d.trusted) connect(d.peer_id, d.name, d.connectAddr!, null);
                        else {
                          setPinFor(d.peer_id);
                          setPin("");
                        }
                      }}
                    >
                      Connect
                    </button>
                  )}
                </>
              )}
            </div>
            {askingPin && d.connectAddr && (
              <div className="panel panel-inset">
                <label htmlFor={`pin-${d.peer_id}`} className="pin-label">
                  Type the 6-digit PIN shown in NoBorder on <b>{d.name}</b>
                </label>
                <div className="pin-line">
                  <input
                    id={`pin-${d.peer_id}`}
                    className="input input-pin input-pin-big"
                    inputMode="numeric"
                    maxLength={6}
                    autoFocus
                    value={pin}
                    onChange={(e) => setPin(e.target.value.replace(/\D/g, ""))}
                    onKeyDown={(e) => {
                      if (e.key === "Enter" && pin.length === 6) connect(d.peer_id, d.name, d.connectAddr!, pin);
                      if (e.key === "Escape") setPinFor(null);
                    }}
                  />
                  <button
                    className="btn btn-primary"
                    disabled={pin.length !== 6 || working}
                    onClick={() => connect(d.peer_id, d.name, d.connectAddr!, pin)}
                  >
                    Connect
                  </button>
                  <button className="btn" onClick={() => setPinFor(null)}>
                    Cancel
                  </button>
                </div>
                <button
                  className="btn-link"
                  disabled={working}
                  onClick={() => connect(d.peer_id, d.name, d.connectAddr!, null)}
                >
                  No PIN at hand? Ask {d.name} to approve instead
                </button>
              </div>
            )}
          </div>
        );
      })}
    </section>
  );
}
