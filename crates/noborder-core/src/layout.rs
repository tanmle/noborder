use serde::{Deserialize, Serialize};

use crate::protocol::{DisplayInfo, OsKind, PeerId, ScreenEdge};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerLayoutNode {
    pub peer_id: PeerId,
    pub name: String,
    pub os: OsKind,
    /// Offset of this peer's virtual desktop origin in the shared NoBorder canvas.
    pub offset_x: f32,
    pub offset_y: f32,
    pub displays: Vec<DisplayInfo>,
}

impl PeerLayoutNode {
    /// Bounding box `(min_x, min_y, max_x, max_y)` in the shared NoBorder canvas.
    pub fn bounds(&self) -> (f32, f32, f32, f32) {
        if self.displays.is_empty() {
            return (self.offset_x, self.offset_y, self.offset_x + 1920.0, self.offset_y + 1080.0);
        }
        let mut min_x = f32::MAX;
        let mut min_y = f32::MAX;
        let mut max_x = f32::MIN;
        let mut max_y = f32::MIN;
        for d in &self.displays {
            min_x = min_x.min(self.offset_x + d.x);
            min_y = min_y.min(self.offset_y + d.y);
            max_x = max_x.max(self.offset_x + d.x + d.width);
            max_y = max_y.max(self.offset_y + d.y + d.height);
        }
        (min_x, min_y, max_x, max_y)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct EdgeTransition {
    pub target_peer: PeerId,
    pub entry_edge: ScreenEdge,
    pub pos_norm: f32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VirtualLayout {
    pub nodes: Vec<PeerLayoutNode>,
    /// Dead-zone margin in pixels near screen corners to avoid accidental switching when clicking close/minimize buttons.
    pub corner_deadzone_px: f32,
}

impl VirtualLayout {
    pub fn new() -> Self {
        Self {
            nodes: Vec::new(),
            corner_deadzone_px: 24.0,
        }
    }

    pub fn upsert_node(&mut self, node: PeerLayoutNode) {
        if let Some(existing) = self.nodes.iter_mut().find(|n| n.peer_id == node.peer_id) {
            existing.name = node.name;
            existing.os = node.os;
            existing.displays = node.displays;
        } else {
            // Place new node cleanly to the right of existing nodes by default.
            let next_x = self
                .nodes
                .iter()
                .map(|n| n.bounds().2)
                .fold(0.0_f32, f32::max);
            let mut placed = node;
            placed.offset_x = next_x;
            placed.offset_y = 0.0;
            self.nodes.push(placed);
        }
    }

    pub fn move_node(&mut self, peer_id: PeerId, offset_x: f32, offset_y: f32) {
        if let Some(node) = self.nodes.iter_mut().find(|n| n.peer_id == peer_id) {
            node.offset_x = offset_x;
            node.offset_y = offset_y;
        }
    }

    pub fn remove_node(&mut self, peer_id: PeerId) {
        self.nodes.retain(|n| n.peer_id != peer_id);
    }

    /// Checks whether a cursor at `(local_x, local_y)` moving by `(dx, dy)` on `current_peer`
    /// crosses an edge into another peer's screen.
    pub fn check_edge_crossing(
        &self,
        current_peer: PeerId,
        local_x: f32,
        local_y: f32,
        dx: f32,
        dy: f32,
    ) -> Option<EdgeTransition> {
        self.check_edge_crossing_with_deadzone(current_peer, local_x, local_y, dx, dy, self.corner_deadzone_px)
    }

    pub fn check_edge_crossing_with_deadzone(
        &self,
        current_peer: PeerId,
        local_x: f32,
        local_y: f32,
        dx: f32,
        dy: f32,
        deadzone_px: f32,
    ) -> Option<EdgeTransition> {
        let current = self.nodes.iter().find(|n| n.peer_id == current_peer)?;
        let (min_x, min_y, max_x, max_y) = current.bounds();

        // Convert local cursor to shared canvas coordinates
        let cx = current.offset_x + local_x;
        let cy = current.offset_y + local_y;
        let nx = cx + dx;
        let ny = cy + dy;

        let edge = if nx <= min_x && dx < 0.0 {
            Some(ScreenEdge::Left)
        } else if nx >= max_x - 1.0 && dx > 0.0 {
            Some(ScreenEdge::Right)
        } else if ny <= min_y && dy < 0.0 {
            Some(ScreenEdge::Top)
        } else if ny >= max_y - 1.0 && dy > 0.0 {
            Some(ScreenEdge::Bottom)
        } else {
            None
        }?;

        // Corner dead-zone guard
        if deadzone_px > 0.0 {
            match edge {
                ScreenEdge::Left | ScreenEdge::Right => {
                    if cy < min_y + deadzone_px || cy > max_y - deadzone_px {
                        return None;
                    }
                }
                ScreenEdge::Top | ScreenEdge::Bottom => {
                    if cx < min_x + deadzone_px || cx > max_x - deadzone_px {
                        return None;
                    }
                }
            }
        }

        // Find best adjacent peer along that edge
        let tolerance = 64.0;
        let mut best: Option<(f32, &PeerLayoutNode)> = None;

        for candidate in &self.nodes {
            if candidate.peer_id == current_peer {
                continue;
            }
            let (c_min_x, c_min_y, c_max_x, c_max_y) = candidate.bounds();
            let (gap, overlaps) = match edge {
                ScreenEdge::Right => (
                    (c_min_x - max_x).abs(),
                    cy >= c_min_y && cy <= c_max_y,
                ),
                ScreenEdge::Left => (
                    (min_x - c_max_x).abs(),
                    cy >= c_min_y && cy <= c_max_y,
                ),
                ScreenEdge::Bottom => (
                    (c_min_y - max_y).abs(),
                    cx >= c_min_x && cx <= c_max_x,
                ),
                ScreenEdge::Top => (
                    (min_y - c_max_y).abs(),
                    cx >= c_min_x && cx <= c_max_x,
                ),
            };

            if overlaps && gap <= tolerance {
                if best.map_or(true, |(b_gap, _)| gap < b_gap) {
                    best = Some((gap, candidate));
                }
            }
        }

        let (_, target) = best?;
        let (t_min_x, t_min_y, t_max_x, t_max_y) = target.bounds();

        let pos_norm = match edge {
            ScreenEdge::Left | ScreenEdge::Right => {
                ((cy - t_min_y) / (t_max_y - t_min_y).max(1.0)).clamp(0.0, 1.0)
            }
            ScreenEdge::Top | ScreenEdge::Bottom => {
                ((cx - t_min_x) / (t_max_x - t_min_x).max(1.0)).clamp(0.0, 1.0)
            }
        };

        Some(EdgeTransition {
            target_peer: target.peer_id,
            entry_edge: edge.opposite(),
            pos_norm,
        })
    }

    /// Computes the local (x, y) landing coordinates on a target peer given an entry edge and normalized position.
    pub fn landing_coords(&self, target_peer: PeerId, entry_edge: ScreenEdge, pos_norm: f32) -> Option<(f32, f32)> {
        let target = self.nodes.iter().find(|n| n.peer_id == target_peer)?;
        let (min_x, min_y, max_x, max_y) = target.bounds();
        let norm = pos_norm.clamp(0.05, 0.95);
        let inset = 20.0;

        let (canvas_x, canvas_y) = match entry_edge {
            ScreenEdge::Left => (min_x + inset, min_y + norm * (max_y - min_y)),
            ScreenEdge::Right => (max_x - inset, min_y + norm * (max_y - min_y)),
            ScreenEdge::Top => (min_x + norm * (max_x - min_x), min_y + inset),
            ScreenEdge::Bottom => (min_x + norm * (max_x - min_x), max_y - inset),
        };

        Some((canvas_x - target.offset_x, canvas_y - target.offset_y))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_node(name: &str, os: OsKind, w: f32, h: f32, ox: f32, oy: f32) -> PeerLayoutNode {
        PeerLayoutNode {
            peer_id: PeerId::new(),
            name: name.into(),
            os,
            offset_x: ox,
            offset_y: oy,
            displays: vec![DisplayInfo {
                id: 1,
                name: "Primary".into(),
                x: 0.0,
                y: 0.0,
                width: w,
                height: h,
                scale_factor: 1.0,
                is_primary: true,
            }],
        }
    }

    #[test]
    fn crosses_right_edge_into_mac() {
        let mut layout = VirtualLayout::new();
        let win = make_node("WinPC", OsKind::Windows, 1920.0, 1080.0, 0.0, 0.0);
        let mac = make_node("MacBook", OsKind::MacOS, 1512.0, 982.0, 1920.0, 0.0);
        let win_id = win.peer_id;
        let mac_id = mac.peer_id;
        layout.nodes.push(win);
        layout.nodes.push(mac);

        let t = layout
            .check_edge_crossing(win_id, 1918.0, 491.0, 5.0, 0.0)
            .expect("should cross to mac");
        assert_eq!(t.target_peer, mac_id);
        assert_eq!(t.entry_edge, ScreenEdge::Left);
        assert!((t.pos_norm - 0.5).abs() < 0.01);
    }

    #[test]
    fn respects_corner_deadzone() {
        let mut layout = VirtualLayout::new();
        let win = make_node("WinPC", OsKind::Windows, 1920.0, 1080.0, 0.0, 0.0);
        let mac = make_node("MacBook", OsKind::MacOS, 1512.0, 982.0, 1920.0, 0.0);
        let win_id = win.peer_id;
        layout.nodes.push(win);
        layout.nodes.push(mac);

        // Top-right corner (y = 8.0 < 24.0 deadzone) should NOT switch
        let t = layout.check_edge_crossing(win_id, 1918.0, 8.0, 5.0, 0.0);
        assert!(t.is_none());
    }
}
