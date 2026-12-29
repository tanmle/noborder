import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { MousePointer2 } from "lucide-react";
import type { DashboardState, PeerLayoutNode } from "./types";

interface View {
  height: number;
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
  const [minX, minY, maxX, maxY] = n.bounds;
  return { minX, minY, maxX, maxY };
}

function describeDisplays(n: PeerLayoutNode) {
  if (n.displays.length !== 1) return `${n.displays.length} displays`;
  const [d] = n.displays;
  const inches = d.diagonal_mm / 25.4;
  const size = `${Math.round(d.width)}×${Math.round(d.height)}`;
  return inches >= 5 && inches <= 120 ? `${size} · ${Math.round(inches)}″` : size;
}

const MARGIN = 10;
const MIN_HEIGHT = 110;
const MAX_HEIGHT = 230;

/** Everything is drawn to scale: a box larger than its screen would cover its neighbours. */
function fitView(nodes: PeerLayoutNode[], width: number): View {
  if (!nodes.length) return { height: MIN_HEIGHT, scale: 0.06, originX: 40, originY: 24 };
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
  const scale = Math.min(0.07, (width - 2 * MARGIN) / spanW, (MAX_HEIGHT - 2 * MARGIN) / spanH);
  const height = Math.max(MIN_HEIGHT, spanH * scale + 2 * MARGIN);
  return {
    height,
    scale,
    originX: (width - spanW * scale) / 2 - minX * scale,
    originY: (height - spanH * scale) / 2 - minY * scale,
  };
}

export function ScreenMap({
  state,
  dropPeerId,
  onState,
}: {
  state: DashboardState;
  dropPeerId: string | null;
  onState: (next: DashboardState) => void;
}) {
  const canvasRef = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(380);
  const [drag, setDrag] = useState<Drag | null>(null);

  useEffect(() => {
    const el = canvasRef.current;
    if (!el) return;
    const measure = () => {
      if (el.clientWidth > 0) setWidth(el.clientWidth);
    };
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(el);
    return () => observer.disconnect();
  }, []);

  const nodes = state.layout.nodes;
  // The view stays frozen while a screen is dragged so the others do not rescale under the pointer.
  const view = drag?.view ?? fitView(nodes, width);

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
          title="Lines the screens up. Each one stays on the side you put it"
          onClick={async () => onState(await invoke<DashboardState>("arrange_layout"))}
        >
          Auto-arrange
        </button>
      </div>
      <div className="map-canvas" ref={canvasRef} style={{ height: view.height }}>
        {nodes.map((node) => {
          const b = nodeBounds(node);
          const dragged = drag?.peerId === node.peer_id;
          const isSelf = node.peer_id === state.self_id;
          const isActive = node.peer_id === state.active_peer_id;
          const hotkey = state.switch_order.indexOf(node.peer_id) + 1;
          const showHotkey = state.settings.switch_hotkeys && hotkey >= 1 && hotkey <= 9;
          // One pixel on each side keeps touching screens apart.
          const boxWidth = Math.max(8, (b.maxX - b.minX) * view.scale - 2);
          const boxHeight = Math.max(8, (b.maxY - b.minY) * view.scale - 2);
          const isSmall = boxWidth < 88 || boxHeight < 46;
          return (
            <div
              key={node.peer_id}
              data-peer-id={isSelf ? undefined : node.peer_id}
              title={`${node.name} · ${describeDisplays(node)}`}
              className={`screen${isSmall ? " is-small" : ""}${isActive ? " is-active" : ""}${dragged ? " is-dragged" : ""}${
                dropPeerId === node.peer_id ? " is-drop" : ""
              }`}
              style={{
                width: boxWidth,
                height: boxHeight,
                left: view.originX + b.minX * view.scale + 1 + (dragged ? drag.dx : 0),
                top: view.originY + b.minY * view.scale + 1 + (dragged ? drag.dy : 0),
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
                {isSmall ? null : isActive ? (
                  <MousePointer2 size={13} aria-label="Pointer is here" />
                ) : (
                  isSelf && <span className="screen-tag">You</span>
                )}
              </div>
              {(!isSmall || (showHotkey && boxHeight >= 32)) && (
                <div className="screen-row screen-meta">
                  {!isSmall && <span>{describeDisplays(node)}</span>}
                  {showHotkey && <span>F{hotkey}</span>}
                </div>
              )}
            </div>
          );
        })}
      </div>
    </section>
  );
}
