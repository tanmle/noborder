import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { MousePointer2 } from "lucide-react";
import type { DashboardState, PeerLayoutNode } from "./types";

interface View {
  scale: number;
  originX: number;
  originY: number;
}

interface Drag {
  peerId: string;
  startX: number;
  startY: number;
  dx: number;
  dy: number;
  view: View;
}

function nodeBounds(n: PeerLayoutNode) {
  if (!n.displays.length) {
    return { minX: n.offset_x, minY: n.offset_y, maxX: n.offset_x + 1920, maxY: n.offset_y + 1080 };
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

function fitView(nodes: PeerLayoutNode[], width: number, height: number): View {
  if (!nodes.length) return { scale: 0.06, originX: 40, originY: 24 };
  let minX = Infinity;
  let minY = Infinity;
  let maxX = -Infinity;
  let maxY = -Infinity;
  for (const n of nodes) {
    const b = nodeBounds(n);
    minX = Math.min(minX, b.minX);
    minY = Math.min(minY, b.minY);
    maxX = Math.max(maxX, b.maxX);
    maxY = Math.max(maxY, b.maxY);
  }
  const spanW = Math.max(1, maxX - minX);
  const spanH = Math.max(1, maxY - minY);
  const scale = Math.min(0.07, (width - 24) / spanW, (height - 20) / spanH);
  return {
    scale,
    originX: (width - spanW * scale) / 2 - minX * scale,
    originY: (height - spanH * scale) / 2 - minY * scale,
  };
}

export function ScreenMap({
  state,
  onState,
}: {
  state: DashboardState;
  onState: (next: DashboardState) => void;
}) {
  const canvasRef = useRef<HTMLDivElement>(null);
  const [size, setSize] = useState({ width: 400, height: 140 });
  const [drag, setDrag] = useState<Drag | null>(null);

  useEffect(() => {
    const el = canvasRef.current;
    if (!el) return;
    const measure = () => {
      const r = el.getBoundingClientRect();
      if (r.width > 0 && r.height > 0) setSize({ width: r.width, height: r.height });
    };
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(el);
    return () => observer.disconnect();
  }, []);

  const nodes = state.layout.nodes;
  // The view stays frozen while a screen is dragged so the others do not rescale under the pointer.
  const view = drag?.view ?? fitView(nodes, size.width, size.height);

  async function drop() {
    if (!drag) return;
    const node = nodes.find((n) => n.peer_id === drag.peerId);
    const moved = Math.abs(drag.dx) > 2 || Math.abs(drag.dy) > 2;
    if (node && moved) {
      try {
        onState(
          await invoke<DashboardState>("move_layout_node", {
            peerId: node.peer_id,
            offsetX: Math.round(node.offset_x + drag.dx / drag.view.scale),
            offsetY: Math.round(node.offset_y + drag.dy / drag.view.scale),
          })
        );
      } catch (err) {
        console.error(err);
      }
    }
    setDrag(null);
  }

  return (
    <section className="map">
      <div className="map-bar">
        <span className="hint">
          {nodes.length > 1 ? "Drag screens to match your desk" : "Connected screens appear here"}
        </span>
        <button
          className="btn btn-small"
          disabled={nodes.length < 2}
          onClick={async () => onState(await invoke<DashboardState>("arrange_layout"))}
        >
          Auto-arrange
        </button>
      </div>
      <div className="map-canvas" ref={canvasRef}>
        {nodes.map((node) => {
          const b = nodeBounds(node);
          const dragged = drag?.peerId === node.peer_id;
          const isSelf = node.peer_id === state.self_id;
          const isActive = node.peer_id === state.active_peer_id;
          const hotkey = state.switch_order.indexOf(node.peer_id) + 1;
          const showHotkey = state.settings.switch_hotkeys && hotkey >= 1 && hotkey <= 9;
          return (
            <div
              key={node.peer_id}
              className={`screen${isActive ? " is-active" : ""}${dragged ? " is-dragged" : ""}`}
              style={{
                width: Math.max(88, (b.maxX - b.minX) * view.scale),
                height: Math.max(52, (b.maxY - b.minY) * view.scale),
                left: view.originX + b.minX * view.scale + (dragged ? drag.dx : 0),
                top: view.originY + b.minY * view.scale + (dragged ? drag.dy : 0),
              }}
              onPointerDown={(e) => {
                e.currentTarget.setPointerCapture(e.pointerId);
                setDrag({ peerId: node.peer_id, startX: e.clientX, startY: e.clientY, dx: 0, dy: 0, view });
              }}
              onPointerMove={(e) => {
                if (dragged) {
                  setDrag({ ...drag, dx: e.clientX - drag.startX, dy: e.clientY - drag.startY });
                }
              }}
              onPointerUp={drop}
              onPointerCancel={() => setDrag(null)}
            >
              <div className="screen-row">
                <span className="screen-name">{node.name}</span>
                {isActive ? (
                  <MousePointer2 size={13} aria-label="Pointer is here" />
                ) : (
                  isSelf && <span className="screen-tag">You</span>
                )}
              </div>
              <div className="screen-row screen-meta">
                <span>
                  {node.displays.length > 1
                    ? `${node.displays.length} displays`
                    : `${Math.round(b.maxX - b.minX)}×${Math.round(b.maxY - b.minY)}`}
                </span>
                {showHotkey && <span>F{hotkey}</span>}
              </div>
            </div>
          );
        })}
      </div>
    </section>
  );
}
