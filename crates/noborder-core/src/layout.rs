use serde::{Deserialize, Serialize};

use crate::protocol::{DisplayInfo, OsKind, PeerId, ScreenEdge};

/// Distance (in pixels) a landing cursor is placed inside the entry edge.
/// Gives hysteresis so the pointer never ping-pongs between machines.
pub const LANDING_INSET: f32 = 16.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerLayoutNode {
    pub peer_id: PeerId,
    pub name: String,
    pub os: OsKind,
    /// Where this peer's OS origin is on the shared canvas. The canvas has
    /// physical size (96 units per inch), so a 4K and a Retina screen line up
    /// the way they do on the desk.
    pub offset_x: f32,
    pub offset_y: f32,
    pub displays: Vec<DisplayInfo>,
}

impl PeerLayoutNode {
    /// Canvas units per OS pixel. One value for the whole machine, taken from
    /// its primary display, so its monitors keep touching each other.
    pub fn scale(&self) -> f32 {
        self.displays
            .iter()
            .find(|d| d.is_primary)
            .or(self.displays.first())
            .map_or(1.0, DisplayInfo::unit_scale)
    }

    /// Bounding box `(min_x, min_y, max_x, max_y)` in OS coordinates.
    fn local_bounds(&self) -> (f32, f32, f32, f32) {
        if self.displays.is_empty() {
            return (0.0, 0.0, 1920.0, 1080.0);
        }
        self.displays.iter().fold(
            (f32::MAX, f32::MAX, f32::MIN, f32::MIN),
            |(min_x, min_y, max_x, max_y), d| {
                (
                    min_x.min(d.x),
                    min_y.min(d.y),
                    max_x.max(d.x + d.width),
                    max_y.max(d.y + d.height),
                )
            },
        )
    }

    /// Bounding box `(min_x, min_y, max_x, max_y)` in the shared canvas.
    pub fn bounds(&self) -> (f32, f32, f32, f32) {
        let (min_x, min_y, max_x, max_y) = self.local_bounds();
        let (left, top) = self.to_canvas(min_x, min_y);
        let (right, bottom) = self.to_canvas(max_x, max_y);
        (left, top, right, bottom)
    }

    fn to_canvas(&self, x: f32, y: f32) -> (f32, f32) {
        let scale = self.scale();
        (self.offset_x + x * scale, self.offset_y + y * scale)
    }

    /// Keeps a position (OS coordinates) on this machine's desktop.
    pub fn clamp(&self, x: f32, y: f32) -> (f32, f32) {
        let (min_x, min_y, max_x, max_y) = self.local_bounds();
        (x.clamp(min_x, max_x - 1.0), y.clamp(min_y, max_y - 1.0))
    }

    /// Centre of the primary display, in local (OS) coordinates.
    pub fn primary_center(&self) -> (f32, f32) {
        self.displays
            .iter()
            .find(|d| d.is_primary)
            .or(self.displays.first())
            .map_or((960.0, 540.0), |d| (d.x + d.width / 2.0, d.y + d.height / 2.0))
    }

    /// Returns `(display_index, (x0, y0, x1, y1))` in local coordinates for the
    /// display containing `(local_x, local_y)`, or the nearest display if outside.
    fn display_at(&self, local_x: f32, local_y: f32) -> (usize, (f32, f32, f32, f32)) {
        if self.displays.is_empty() {
            return (0, (0.0, 0.0, 1920.0, 1080.0));
        }
        let mut best_idx = 0;
        let mut best_dist = f32::MAX;
        for (i, d) in self.displays.iter().enumerate() {
            let (x0, y0, x1, y1) = (d.x, d.y, d.x + d.width, d.y + d.height);
            if local_x >= x0 && local_x < x1 && local_y >= y0 && local_y < y1 {
                return (i, (x0, y0, x1, y1));
            }
            let dx = if local_x < x0 { x0 - local_x } else if local_x >= x1 { local_x - (x1 - 1.0) } else { 0.0 };
            let dy = if local_y < y0 { y0 - local_y } else if local_y >= y1 { local_y - (y1 - 1.0) } else { 0.0 };
            let dist = dx * dx + dy * dy;
            if dist < best_dist {
                best_dist = dist;
                best_idx = i;
            }
        }
        let d = &self.displays[best_idx];
        (best_idx, (d.x, d.y, d.x + d.width, d.y + d.height))
    }

    /// True if another local display touches `current_idx` along `edge` at `(local_x, local_y)`.
    fn has_adjacent_display(
        &self,
        current_idx: usize,
        edge: ScreenEdge,
        local_x: f32,
        local_y: f32,
    ) -> bool {
        let Some(cur) = self.displays.get(current_idx) else {
            return false;
        };
        let (cx0, cy0, cx1, cy1) = (cur.x, cur.y, cur.x + cur.width, cur.y + cur.height);
        const SEAM_TOL: f32 = 4.0;
        for (i, o) in self.displays.iter().enumerate() {
            if i == current_idx {
                continue;
            }
            let (ox0, oy0, ox1, oy1) = (o.x, o.y, o.x + o.width, o.y + o.height);
            let touches = match edge {
                ScreenEdge::Left => {
                    (ox1 - cx0).abs() <= SEAM_TOL && local_y >= oy0 - 1.0 && local_y <= oy1 + 1.0
                }
                ScreenEdge::Right => {
                    (ox0 - cx1).abs() <= SEAM_TOL && local_y >= oy0 - 1.0 && local_y <= oy1 + 1.0
                }
                ScreenEdge::Top => {
                    (oy1 - cy0).abs() <= SEAM_TOL && local_x >= ox0 - 1.0 && local_x <= ox1 + 1.0
                }
                ScreenEdge::Bottom => {
                    (oy0 - cy1).abs() <= SEAM_TOL && local_x >= ox0 - 1.0 && local_x <= ox1 + 1.0
                }
            };
            if touches {
                return true;
            }
        }
        false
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
    /// Corner margin (px) where switching is disabled, so clicking a window's
    /// close/minimize button in the corner never throws the cursor away.
    pub corner_deadzone_px: f32,
}

impl VirtualLayout {
    pub fn new() -> Self {
        Self {
            nodes: Vec::new(),
            corner_deadzone_px: 24.0,
        }
    }

    pub fn node(&self, peer_id: PeerId) -> Option<&PeerLayoutNode> {
        self.nodes.iter().find(|n| n.peer_id == peer_id)
    }

    /// Inserts a node (placed to the right of everything) or refreshes its metadata.
    pub fn upsert_node(&mut self, node: PeerLayoutNode) {
        if let Some(existing) = self.nodes.iter_mut().find(|n| n.peer_id == node.peer_id) {
            existing.name = node.name;
            existing.os = node.os;
            existing.displays = node.displays;
            return;
        }
        let next_x = if self.nodes.is_empty() {
            node.offset_x
        } else {
            self.nodes.iter().map(|n| n.bounds().2).fold(f32::MIN, f32::max)
        };
        let top_y = self
            .nodes
            .iter()
            .map(|n| n.bounds().1)
            .fold(f32::MAX, f32::min);
        let mut placed = node;
        if !self.nodes.is_empty() {
            let rel_min_x = placed.bounds().0 - placed.offset_x;
            let rel_min_y = placed.bounds().1 - placed.offset_y;
            placed.offset_x = next_x - rel_min_x;
            placed.offset_y = top_y - rel_min_y;
        }
        self.nodes.push(placed);
    }

    /// Machines from left to right (then top to bottom): the order hotkeys count in.
    pub fn switch_order(&self) -> Vec<PeerId> {
        let mut nodes: Vec<_> = self.nodes.iter().map(|n| (n.bounds(), n.peer_id)).collect();
        nodes.sort_by(|(a, _), (b, _)| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
        nodes.into_iter().map(|(_, id)| id).collect()
    }

    /// Turns motion measured on `from` into the same physical distance on `to`.
    pub fn motion_scale(&self, from: PeerId, to: PeerId) -> f32 {
        match (self.node(from), self.node(to)) {
            (Some(from), Some(to)) => (from.scale() / to.scale()).clamp(0.25, 4.0),
            _ => 1.0,
        }
    }

    pub fn remove_node(&mut self, peer_id: PeerId) {
        self.nodes.retain(|n| n.peer_id != peer_id);
    }

    pub fn move_node(&mut self, peer_id: PeerId, offset_x: f32, offset_y: f32) {
        if let Some(node) = self.nodes.iter_mut().find(|n| n.peer_id == peer_id) {
            node.offset_x = offset_x;
            node.offset_y = offset_y;
        }
    }

    /// Offset of `to` relative to `from` (`to.offset - from.offset`).
    pub fn peer_delta(&self, from: PeerId, to: PeerId) -> Option<(f32, f32)> {
        let a = self.node(from)?;
        let b = self.node(to)?;
        Some((b.offset_x - a.offset_x, b.offset_y - a.offset_y))
    }

    /// Applies an arrangement received from `sender`, where `(dx, dy)` is where
    /// *we* sit relative to the sender in the sender's canvas.
    pub fn apply_peer_delta(&mut self, self_id: PeerId, sender: PeerId, dx: f32, dy: f32) {
        let Some(me) = self.node(self_id) else { return };
        let (sx, sy) = (me.offset_x, me.offset_y);
        self.move_node(sender, sx - dx, sy - dy);
    }

    /// Resets `self_id` to `(0, 0)` and arranges all other peers cleanly side-by-side.
    pub fn auto_arrange(&mut self, self_id: PeerId) {
        if let Some(me) = self.nodes.iter_mut().find(|n| n.peer_id == self_id) {
            me.offset_x = 0.0;
            me.offset_y = 0.0;
        }
        let mut cursor_x = self.node(self_id).map(|n| n.bounds().2).unwrap_or(0.0);
        let top_y = self.node(self_id).map(|n| n.bounds().1).unwrap_or(0.0);
        for node in &mut self.nodes {
            if node.peer_id == self_id {
                continue;
            }
            let rel_min_x = node.bounds().0 - node.offset_x;
            let rel_min_y = node.bounds().1 - node.offset_y;
            node.offset_x = cursor_x - rel_min_x;
            node.offset_y = top_y - rel_min_y;
            cursor_x = node.bounds().2;
        }
    }

    /// Snaps a freshly dragged node flush against the closest edge of another
    /// node, guaranteeing a shared border (otherwise the cursor can never cross).
    pub fn snap_node(&mut self, peer_id: PeerId) {
        let Some(idx) = self.nodes.iter().position(|n| n.peer_id == peer_id) else {
            return;
        };
        if self.nodes.len() < 2 {
            return;
        }
        let (nx0, ny0, nx1, ny1) = self.nodes[idx].bounds();
        let (w, h) = (nx1 - nx0, ny1 - ny0);

        let mut best: Option<(f32, f32, f32)> = None; // (distance, new_x0, new_y0)
        for (i, o) in self.nodes.iter().enumerate() {
            if i == idx {
                continue;
            }
            let (ox0, oy0, ox1, oy1) = o.bounds();
            let (ow, oh) = (ox1 - ox0, oy1 - oy0);
            let min_ov_y = (h.min(oh) / 3.0).max(1.0);
            let min_ov_x = (w.min(ow) / 3.0).max(1.0);

            let mut y_side = ny0.clamp(oy0 - h + min_ov_y, oy1 - min_ov_y);
            if (y_side - oy0).abs() < oh * 0.06 {
                y_side = oy0;
            } else if ((y_side + h) - oy1).abs() < oh * 0.06 {
                y_side = oy1 - h;
            }
            let mut x_side = nx0.clamp(ox0 - w + min_ov_x, ox1 - min_ov_x);
            if (x_side - ox0).abs() < ow * 0.06 {
                x_side = ox0;
            } else if ((x_side + w) - ox1).abs() < ow * 0.06 {
                x_side = ox1 - w;
            }

            for (cx, cy) in [
                (ox1, y_side),    // right of other
                (ox0 - w, y_side), // left of other
                (x_side, oy1),    // below other
                (x_side, oy0 - h), // above other
            ] {
                let d = ((cx - nx0).powi(2) + (cy - ny0).powi(2)).sqrt();
                if best.map_or(true, |(bd, _, _)| d < bd) {
                    best = Some((d, cx, cy));
                }
            }
        }

        if let Some((_, x0, y0)) = best {
            let node = &mut self.nodes[idx];
            node.offset_x += x0 - nx0;
            node.offset_y += y0 - ny0;
        }
    }

    pub fn check_edge_crossing(
        &self,
        current_peer: PeerId,
        local_x: f32,
        local_y: f32,
        dx: f32,
        dy: f32,
    ) -> Option<EdgeTransition> {
        self.check_edge_crossing_ex(
            current_peer,
            local_x,
            local_y,
            dx,
            dy,
            self.corner_deadzone_px,
            false,
        )
    }

    /// Detects whether a pointer at `(local_x, local_y)` on `current_peer`
    /// moving by `(dx, dy)` leaves through an edge shared with another peer.
    ///
    /// * `strict = false` (local OS cursor): the OS clamps the cursor at the
    ///   screen border, so sitting on the edge pixel without moving away counts.
    /// * `strict = true` (virtual remote cursor): deltas are exact, so the
    ///   pointer must actually move towards the edge.
    pub fn check_edge_crossing_ex(
        &self,
        current_peer: PeerId,
        local_x: f32,
        local_y: f32,
        dx: f32,
        dy: f32,
        deadzone_px: f32,
        strict: bool,
    ) -> Option<EdgeTransition> {
        let current = self.node(current_peer)?;
        let (min_x, min_y, max_x, max_y) = current.bounds();
        let (d_idx, (lx0, ly0, lx1, ly1)) = current.display_at(local_x, local_y);
        let (d_min_x, d_min_y) = current.to_canvas(lx0, ly0);
        let (d_max_x, d_max_y) = current.to_canvas(lx1, ly1);
        let (cx, cy) = current.to_canvas(local_x, local_y);
        let nx = local_x + dx;
        let ny = local_y + dy;

        let toward = |d: f32, positive: bool| {
            if strict {
                if positive {
                    d > 0.0
                } else {
                    d < 0.0
                }
            } else if positive {
                d >= 0.0
            } else {
                d <= 0.0
            }
        };

        let edge = if nx <= lx0
            && toward(dx, false)
            && !current.has_adjacent_display(d_idx, ScreenEdge::Left, local_x, local_y)
        {
            ScreenEdge::Left
        } else if nx >= lx1 - 1.0
            && toward(dx, true)
            && !current.has_adjacent_display(d_idx, ScreenEdge::Right, local_x, local_y)
        {
            ScreenEdge::Right
        } else if ny <= ly0
            && toward(dy, false)
            && !current.has_adjacent_display(d_idx, ScreenEdge::Top, local_x, local_y)
        {
            ScreenEdge::Top
        } else if ny >= ly1 - 1.0
            && toward(dy, true)
            && !current.has_adjacent_display(d_idx, ScreenEdge::Bottom, local_x, local_y)
        {
            ScreenEdge::Bottom
        } else {
            return None;
        };

        if deadzone_px > 0.0 {
            let in_deadzone = match edge {
                ScreenEdge::Left | ScreenEdge::Right => {
                    local_y < ly0 + deadzone_px || local_y > ly1 - deadzone_px
                }
                ScreenEdge::Top | ScreenEdge::Bottom => {
                    local_x < lx0 + deadzone_px || local_x > lx1 - deadzone_px
                }
            };
            if in_deadzone {
                return None;
            }
        }

        let tolerance = 64.0;
        let mut best: Option<(f32, &PeerLayoutNode)> = None;
        let mut fallback: Option<(f32, &PeerLayoutNode)> = None;
        for candidate in &self.nodes {
            if candidate.peer_id == current_peer {
                continue;
            }
            let (c_min_x, c_min_y, c_max_x, c_max_y) = candidate.bounds();
            let (gap, overlaps, perp_dist) = match edge {
                ScreenEdge::Right => (
                    (c_min_x - d_max_x).abs().min((c_min_x - max_x).abs()),
                    cy >= c_min_y && cy < c_max_y,
                    if cy < c_min_y { c_min_y - cy } else if cy >= c_max_y { cy - c_max_y } else { 0.0 },
                ),
                ScreenEdge::Left => (
                    (d_min_x - c_max_x).abs().min((min_x - c_max_x).abs()),
                    cy >= c_min_y && cy < c_max_y,
                    if cy < c_min_y { c_min_y - cy } else if cy >= c_max_y { cy - c_max_y } else { 0.0 },
                ),
                ScreenEdge::Bottom => (
                    (c_min_y - d_max_y).abs().min((c_min_y - max_y).abs()),
                    cx >= c_min_x && cx < c_max_x,
                    if cx < c_min_x { c_min_x - cx } else if cx >= c_max_x { cx - c_max_x } else { 0.0 },
                ),
                ScreenEdge::Top => (
                    (d_min_y - c_max_y).abs().min((min_y - c_max_y).abs()),
                    cx >= c_min_x && cx < c_max_x,
                    if cx < c_min_x { c_min_x - cx } else if cx >= c_max_x { cx - c_max_x } else { 0.0 },
                ),
            };
            if gap <= tolerance {
                if overlaps {
                    if best.map_or(true, |(g, _)| gap < g) {
                        best = Some((gap, candidate));
                    }
                } else if fallback.map_or(true, |(d, _)| perp_dist < d) {
                    fallback = Some((perp_dist, candidate));
                }
            }
        }

        let (_, target) = best.or(fallback)?;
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

    /// Local (OS) coordinates where the pointer lands on `target_peer`.
    pub fn landing_coords(
        &self,
        target_peer: PeerId,
        entry_edge: ScreenEdge,
        pos_norm: f32,
    ) -> Option<(f32, f32)> {
        let target = self.node(target_peer)?;
        let (min_x, min_y, max_x, max_y) = target.local_bounds();
        let norm = pos_norm.clamp(0.0, 1.0);
        let along_y = (min_y + norm * (max_y - min_y)).clamp(min_y, max_y - 1.0);
        let along_x = (min_x + norm * (max_x - min_x)).clamp(min_x, max_x - 1.0);

        let (mut lx, mut ly) = match entry_edge {
            ScreenEdge::Left => (min_x + LANDING_INSET, along_y),
            ScreenEdge::Right => (max_x - 1.0 - LANDING_INSET, along_y),
            ScreenEdge::Top => (along_x, min_y + LANDING_INSET),
            ScreenEdge::Bottom => (along_x, max_y - 1.0 - LANDING_INSET),
        };
        if target.displays.len() > 1 {
            let (_, (dx0, dy0, dx1, dy1)) = target.display_at(lx, ly);
            match entry_edge {
                ScreenEdge::Left => lx = (dx0 + LANDING_INSET).min(dx1 - 1.0),
                ScreenEdge::Right => lx = (dx1 - 1.0 - LANDING_INSET).max(dx0),
                ScreenEdge::Top => ly = (dy0 + LANDING_INSET).min(dy1 - 1.0),
                ScreenEdge::Bottom => ly = (dy1 - 1.0 - LANDING_INSET).max(dy0),
            }
            lx = lx.clamp(dx0, dx1 - 1.0);
            ly = ly.clamp(dy0, dy1 - 1.0);
        }
        Some((lx, ly))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::protocol::{screenshot_size, screenshot_to_os};

    pub fn make_node(name: &str, w: f32, h: f32, ox: f32, oy: f32) -> PeerLayoutNode {
        PeerLayoutNode {
            peer_id: PeerId::new(),
            name: name.into(),
            os: OsKind::Windows,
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
                diagonal_mm: 0.0,
                is_primary: true,
            }],
        }
    }

    fn with_diagonal(mut node: PeerLayoutNode, inches: f32) -> PeerLayoutNode {
        node.displays[0].diagonal_mm = inches * 25.4;
        node
    }

    #[test]
    fn crossing_keeps_the_physical_height_between_a_4k_monitor_and_a_macbook() {
        let mut layout = VirtualLayout::new();
        let pc = with_diagonal(make_node("PC", 3840.0, 2160.0, 0.0, 0.0), 27.0);
        let mac = with_diagonal(make_node("Mac", 1512.0, 982.0, 0.0, 0.0), 14.2);
        let (pc_id, mac_id) = (pc.peer_id, mac.peer_id);
        layout.upsert_node(pc);
        layout.upsert_node(mac);

        // Tops aligned: 100 mm down on one screen is 100 mm down on the other.
        let px_per_mm = |w: f32, h: f32, inches: f32| w.hypot(h) / (inches * 25.4);
        let y = 100.0 * px_per_mm(3840.0, 2160.0, 27.0);
        let t = layout.check_edge_crossing(pc_id, 3839.0, y, 5.0, 0.0).unwrap();
        assert_eq!(t.target_peer, mac_id);
        let (_, landed) = layout.landing_coords(mac_id, t.entry_edge, t.pos_norm).unwrap();
        assert!((landed - 100.0 * px_per_mm(1512.0, 982.0, 14.2)).abs() < 1.0, "{landed}");

        // ...and back again to where it came from.
        let t = layout.check_edge_crossing_ex(mac_id, 0.0, landed, -5.0, 0.0, 0.0, true).unwrap();
        let (_, back) = layout.landing_coords(pc_id, t.entry_edge, t.pos_norm).unwrap();
        assert!((back - y).abs() < 1.0, "{back} vs {y}");

        let faster = layout.motion_scale(mac_id, pc_id) * layout.motion_scale(pc_id, mac_id);
        assert!((faster - 1.0).abs() < 0.001);
        assert!(layout.motion_scale(mac_id, pc_id) > 1.2);
    }

    #[test]
    fn nonsense_monitor_sizes_fall_back_to_the_ui_scale() {
        let mut display = make_node("TV", 3840.0, 2160.0, 0.0, 0.0).displays.remove(0);
        display.scale_factor = 2.0;
        for diagonal_mm in [0.0, 18.0, 90_000.0, f32::NAN] {
            display.diagonal_mm = diagonal_mm;
            assert_eq!(display.unit_scale(), 0.5);
        }
    }

    #[test]
    fn screenshot_positions_map_back_to_the_screen() {
        let mut display = make_node("PC", 3840.0, 2160.0, 0.0, 0.0).displays.remove(0);
        display.x = -3840.0;
        assert_eq!(screenshot_size(&display), (1568, 882));
        assert_eq!(screenshot_to_os(&display, 784.0, 441.0), Some((-1920.0, 1080.0)));
        assert_eq!(screenshot_to_os(&display, 1568.0, 882.0), Some((-1.0, 2159.0)));
        assert_eq!(screenshot_to_os(&display, 1569.0, 0.0), None);
        assert_eq!(screenshot_to_os(&display, f32::NAN, 0.0), None);
    }

    #[test]
    fn crosses_right_edge_into_mac() {
        let mut layout = VirtualLayout::new();
        let win = make_node("WinPC", 1920.0, 1080.0, 0.0, 0.0);
        let mac = make_node("MacBook", 1512.0, 982.0, 1920.0, 0.0);
        let (win_id, mac_id) = (win.peer_id, mac.peer_id);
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
    fn crossing_onto_narrower_screen_above_works_across_full_width() {
        let mut layout = VirtualLayout::new();
        let win = make_node("WinPC", 1920.0, 1080.0, 0.0, 0.0);
        let mac = make_node("MacBook", 1512.0, 982.0, 0.0, -982.0);
        let (win_id, mac_id) = (win.peer_id, mac.peer_id);
        layout.nodes.push(win);
        layout.nodes.push(mac);
        let t = layout.check_edge_crossing(win_id, 1750.0, 0.0, 0.0, -5.0).unwrap();
        assert_eq!(t.target_peer, mac_id);
        assert_eq!(t.entry_edge, ScreenEdge::Bottom);
    }

    #[test]
    fn respects_corner_deadzone() {
        let mut layout = VirtualLayout::new();
        let win = make_node("WinPC", 1920.0, 1080.0, 0.0, 0.0);
        let mac = make_node("MacBook", 1512.0, 982.0, 1920.0, 0.0);
        let win_id = win.peer_id;
        layout.nodes.push(win);
        layout.nodes.push(mac);
        assert!(layout.check_edge_crossing(win_id, 1918.0, 8.0, 5.0, 0.0).is_none());
    }

    #[test]
    fn clamped_os_cursor_on_edge_pixel_still_crosses() {
        let mut layout = VirtualLayout::new();
        let a = make_node("A", 1920.0, 1080.0, 0.0, 0.0);
        let b = make_node("B", 1920.0, 1080.0, 1920.0, 0.0);
        let (a_id, b_id) = (a.peer_id, b.peer_id);
        layout.nodes.push(a);
        layout.nodes.push(b);
        // Windows reports an unchanged position when the cursor is pinned to the border.
        let t = layout.check_edge_crossing(a_id, 1919.0, 540.0, 0.0, 0.0).unwrap();
        assert_eq!(t.target_peer, b_id);
        // ...but strict mode (virtual cursor) requires real movement.
        assert!(layout
            .check_edge_crossing_ex(a_id, 1919.0, 540.0, 0.0, 3.0, 0.0, true)
            .is_none());
    }

    #[test]
    fn upsert_places_new_node_flush_right() {
        let mut layout = VirtualLayout::new();
        let a = make_node("A", 1920.0, 1080.0, 0.0, 0.0);
        let b = make_node("B", 2560.0, 1440.0, 0.0, 0.0);
        let b_id = b.peer_id;
        layout.upsert_node(a);
        layout.upsert_node(b);
        let n = layout.node(b_id).unwrap();
        assert_eq!((n.offset_x, n.offset_y), (1920.0, 0.0));
    }

    #[test]
    fn snap_makes_dropped_node_share_an_edge() {
        let mut layout = VirtualLayout::new();
        let a = make_node("A", 1920.0, 1080.0, 0.0, 0.0);
        let b = make_node("B", 1920.0, 1080.0, 1850.0, 230.0);
        let (a_id, b_id) = (a.peer_id, b.peer_id);
        layout.nodes.push(a);
        layout.nodes.push(b);
        layout.snap_node(b_id);
        let n = layout.node(b_id).unwrap();
        assert_eq!(n.offset_x, 1920.0);
        assert_eq!(n.offset_y, 230.0);
        assert!(layout.check_edge_crossing(a_id, 1919.0, 600.0, 2.0, 0.0).is_some());
    }

    #[test]
    fn snap_pulls_far_away_node_into_overlap_and_aligns_tops() {
        let mut layout = VirtualLayout::new();
        let a = make_node("A", 1920.0, 1080.0, 0.0, 0.0);
        let b = make_node("B", 1920.0, 1080.0, 2100.0, 40.0);
        let b_id = b.peer_id;
        layout.nodes.push(a);
        layout.nodes.push(b);
        layout.snap_node(b_id);
        let n = layout.node(b_id).unwrap();
        assert_eq!((n.offset_x, n.offset_y), (1920.0, 0.0));
    }

    #[test]
    fn snap_supports_vertical_stacking() {
        let mut layout = VirtualLayout::new();
        let a = make_node("A", 1920.0, 1080.0, 0.0, 0.0);
        let b = make_node("B", 1920.0, 1080.0, 30.0, -1150.0);
        let b_id = b.peer_id;
        layout.nodes.push(a);
        layout.nodes.push(b);
        layout.snap_node(b_id);
        let n = layout.node(b_id).unwrap();
        assert_eq!((n.offset_x, n.offset_y), (0.0, -1080.0));
    }

    #[test]
    fn arrangement_sync_mirrors_between_machines() {
        // Machine A's view: A at 0, B to its right.
        let mut on_a = VirtualLayout::new();
        let a = make_node("A", 1920.0, 1080.0, 0.0, 0.0);
        let b = make_node("B", 1920.0, 1080.0, 1920.0, 0.0);
        let (a_id, b_id) = (a.peer_id, b.peer_id);
        on_a.nodes.push(a.clone());
        on_a.nodes.push(b.clone());

        // Machine B's independent default view: B at 0, A placed to the right (wrong!).
        let mut on_b = VirtualLayout::new();
        let mut b_self = b.clone();
        b_self.offset_x = 0.0;
        on_b.nodes.push(b_self);
        let mut a_remote = a.clone();
        a_remote.offset_x = 1920.0;
        on_b.nodes.push(a_remote);

        let (dx, dy) = on_a.peer_delta(a_id, b_id).unwrap();
        on_b.apply_peer_delta(b_id, a_id, dx, dy);

        let a_on_b = on_b.node(a_id).unwrap();
        assert_eq!((a_on_b.offset_x, a_on_b.offset_y), (-1920.0, 0.0));
        // Moving left on B now correctly reaches A.
        let t = on_b.check_edge_crossing(b_id, 0.0, 540.0, -3.0, 0.0).unwrap();
        assert_eq!(t.target_peer, a_id);
    }

    #[test]
    fn multi_monitor_staggered_top_edge_crossing() {
        let mut layout = VirtualLayout::new();
        let lopc_id = PeerId::new();
        let lopc = PeerLayoutNode {
            peer_id: lopc_id,
            name: "LOPC".into(),
            os: OsKind::Windows,
            offset_x: 0.0,
            offset_y: 0.0,
            displays: vec![
                DisplayInfo {
                    id: 1,
                    name: "Display1".into(),
                    x: 0.0,
                    y: 0.0,
                    width: 1920.0,
                    height: 1080.0,
                    scale_factor: 1.0,
                    diagonal_mm: 0.0,
                    is_primary: true,
                },
                DisplayInfo {
                    id: 2,
                    name: "Display2".into(),
                    x: 1920.0,
                    y: -360.0,
                    width: 2560.0,
                    height: 1440.0,
                    scale_factor: 1.0,
                    diagonal_mm: 0.0,
                    is_primary: false,
                },
            ],
        };
        // MacBook snapped above LOPC's bounding box (min_y = -360).
        let mac = make_node("MacBook", 1512.0, 982.0, 600.0, -360.0 - 982.0);
        let mac_id = mac.peer_id;
        layout.nodes.push(lopc);
        layout.nodes.push(mac);

        // Moving up from Monitor 1's top edge (y = 0) must still reach MacBook.
        let t1 = layout
            .check_edge_crossing(lopc_id, 960.0, 0.0, 0.0, -4.0)
            .unwrap();
        assert_eq!(t1.target_peer, mac_id);
        assert_eq!(t1.entry_edge, ScreenEdge::Bottom);

        // Moving right from Monitor 1 into Monitor 2 (x = 1919) must NOT cross to another PC.
        assert!(layout
            .check_edge_crossing(lopc_id, 1919.0, 540.0, 4.0, 0.0)
            .is_none());

        // Returning from MacBook back onto LOPC lands inside Monitor 1 (y >= 0), not dead space.
        let (lx, ly) = layout
            .landing_coords(lopc_id, ScreenEdge::Top, 0.25)
            .unwrap();
        assert!((0.0..1920.0).contains(&lx));
        assert!(ly >= 0.0 && ly < 1080.0);
    }
}
