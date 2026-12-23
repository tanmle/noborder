//! Pure, deterministic pointer-routing state machine.
//!
//! Decides — from local pointer motion — when control moves to another
//! machine, where the virtual remote cursor is, and when control returns.
//! It has no I/O so every edge case is unit-tested below.

use crate::layout::VirtualLayout;
use crate::protocol::PeerId;

#[derive(Debug, Clone, PartialEq)]
pub enum RouteAction {
    None,
    /// The local pointer left our screen; `peer` now receives input and its
    /// cursor must be placed at `(x, y)` (peer-local OS coordinates).
    Enter { peer: PeerId, x: f32, y: f32 },
    /// Move the remote cursor to absolute `(x, y)` on `peer`.
    Move { peer: PeerId, x: f32, y: f32 },
    /// Control returns home; warp the local cursor to `(x, y)`.
    Return { from: PeerId, x: f32, y: f32 },
    /// Control jumps straight from one remote peer to another.
    Hop { from: PeerId, to: PeerId, x: f32, y: f32 },
}

#[derive(Debug, Clone)]
pub struct InputRouter {
    self_id: PeerId,
    active: PeerId,
    remote_pos: (f32, f32),
    last_switch_ms: Option<u64>,
    /// Minimum time between two screen switches (prevents ping-pong).
    pub cooldown_ms: u64,
}

impl InputRouter {
    pub fn new(self_id: PeerId) -> Self {
        Self {
            self_id,
            active: self_id,
            remote_pos: (0.0, 0.0),
            last_switch_ms: None,
            cooldown_ms: 200,
        }
    }

    pub fn active(&self) -> PeerId {
        self.active
    }

    pub fn is_remote(&self) -> bool {
        self.active != self.self_id
    }

    pub fn remote_pos(&self) -> (f32, f32) {
        self.remote_pos
    }

    /// Forces control back home (hotkey, disconnect, ...). Returns the peer that lost control.
    pub fn reset_to_local(&mut self, now_ms: u64) -> Option<PeerId> {
        if !self.is_remote() {
            return None;
        }
        let prev = self.active;
        self.active = self.self_id;
        self.last_switch_ms = Some(now_ms);
        Some(prev)
    }

    /// Moves control straight to `target` (hotkey), landing mid-screen.
    pub fn jump_to(&mut self, layout: &VirtualLayout, target: PeerId, now_ms: u64) -> RouteAction {
        let from = self.active;
        let Some(node) = layout.node(target).filter(|_| target != from) else {
            return RouteAction::None;
        };
        let (x, y) = node.primary_center();
        self.active = target;
        self.last_switch_ms = Some(now_ms);
        if target == self.self_id {
            return RouteAction::Return { from, x, y };
        }
        self.remote_pos = (x, y);
        if from == self.self_id {
            RouteAction::Enter { peer: target, x, y }
        } else {
            RouteAction::Hop { from, to: target, x, y }
        }
    }

    fn cooling(&self, now_ms: u64) -> bool {
        matches!(self.last_switch_ms, Some(t) if now_ms.saturating_sub(t) < self.cooldown_ms)
    }

    /// Feed one local pointer event.
    ///
    /// `(x, y)` is the local OS cursor position (only meaningful while local),
    /// `(dx, dy)` the physical motion delta.
    #[allow(clippy::too_many_arguments)]
    pub fn on_move(
        &mut self,
        layout: &VirtualLayout,
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
        buttons_down: bool,
        now_ms: u64,
    ) -> RouteAction {
        if !self.is_remote() {
            if buttons_down || self.cooling(now_ms) {
                return RouteAction::None;
            }
            let Some(t) = layout.check_edge_crossing(self.self_id, x, y, dx, dy) else {
                return RouteAction::None;
            };
            let Some((lx, ly)) = layout.landing_coords(t.target_peer, t.entry_edge, t.pos_norm)
            else {
                return RouteAction::None;
            };
            self.active = t.target_peer;
            self.remote_pos = (lx, ly);
            self.last_switch_ms = Some(now_ms);
            return RouteAction::Enter {
                peer: t.target_peer,
                x: lx,
                y: ly,
            };
        }

        let active = self.active;
        let Some(node) = layout.node(active) else {
            // Peer vanished from the layout: fail safe and go home.
            self.active = self.self_id;
            self.last_switch_ms = Some(now_ms);
            let (cx, cy) = layout
                .node(self.self_id)
                .map(|n| {
                    let (a, b, c, d) = n.bounds();
                    ((a + c) / 2.0 - n.offset_x, (b + d) / 2.0 - n.offset_y)
                })
                .unwrap_or((0.0, 0.0));
            return RouteAction::Return {
                from: active,
                x: cx,
                y: cy,
            };
        };

        if dx == 0.0 && dy == 0.0 {
            return RouteAction::None;
        }

        let (rx, ry) = self.remote_pos;
        if !buttons_down && !self.cooling(now_ms) {
            // No corner dead-zone on the way back: corners must never trap the cursor.
            if let Some(t) = layout.check_edge_crossing_ex(active, rx, ry, dx, dy, 0.0, true) {
                if let Some((lx, ly)) =
                    layout.landing_coords(t.target_peer, t.entry_edge, t.pos_norm)
                {
                    self.last_switch_ms = Some(now_ms);
                    if t.target_peer == self.self_id {
                        self.active = self.self_id;
                        return RouteAction::Return {
                            from: active,
                            x: lx,
                            y: ly,
                        };
                    }
                    self.active = t.target_peer;
                    self.remote_pos = (lx, ly);
                    return RouteAction::Hop {
                        from: active,
                        to: t.target_peer,
                        x: lx,
                        y: ly,
                    };
                }
            }
        }

        let (min_x, min_y, max_x, max_y) = node.bounds();
        let nx = (node.offset_x + rx + dx).clamp(min_x, max_x - 1.0) - node.offset_x;
        let ny = (node.offset_y + ry + dy).clamp(min_y, max_y - 1.0) - node.offset_y;
        if nx == rx && ny == ry {
            return RouteAction::None;
        }
        self.remote_pos = (nx, ny);
        RouteAction::Move {
            peer: active,
            x: nx,
            y: ny,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::tests::make_node;
    use crate::layout::LANDING_INSET;

    fn two_side_by_side() -> (VirtualLayout, PeerId, PeerId) {
        let mut layout = VirtualLayout::new();
        let a = make_node("A", 1920.0, 1080.0, 0.0, 0.0);
        let b = make_node("B", 1920.0, 1080.0, 1920.0, 0.0);
        let ids = (a.peer_id, b.peer_id);
        layout.nodes.push(a);
        layout.nodes.push(b);
        (layout, ids.0, ids.1)
    }

    #[test]
    fn enters_remote_at_matching_height() {
        let (layout, a, b) = two_side_by_side();
        let mut r = InputRouter::new(a);
        let act = r.on_move(&layout, 1919.0, 540.0, 4.0, 0.0, false, 1_000);
        assert_eq!(act, RouteAction::Enter { peer: b, x: LANDING_INSET, y: 540.0 });
        assert!(r.is_remote());
    }

    #[test]
    fn pushing_against_border_with_zero_delta_enters() {
        let (layout, a, b) = two_side_by_side();
        let mut r = InputRouter::new(a);
        let act = r.on_move(&layout, 1919.0, 300.0, 0.0, 0.0, false, 1_000);
        assert!(matches!(act, RouteAction::Enter { peer, .. } if peer == b));
    }

    #[test]
    fn remote_cursor_moves_absolutely_and_clamps() {
        let (layout, a, b) = two_side_by_side();
        let mut r = InputRouter::new(a);
        r.on_move(&layout, 1919.0, 540.0, 4.0, 0.0, false, 1_000);
        let act = r.on_move(&layout, 960.0, 540.0, 100.0, -40.0, false, 1_500);
        assert_eq!(act, RouteAction::Move { peer: b, x: LANDING_INSET + 100.0, y: 500.0 });
        // Nothing to the right of B: the cursor is clamped, never lost.
        let act = r.on_move(&layout, 960.0, 540.0, 50_000.0, 50_000.0, false, 1_600);
        assert_eq!(act, RouteAction::Move { peer: b, x: 1919.0, y: 1079.0 });
        let act = r.on_move(&layout, 960.0, 540.0, 10.0, 10.0, false, 1_700);
        assert_eq!(act, RouteAction::None);
    }

    #[test]
    fn returns_home_when_moving_back() {
        let (layout, a, b) = two_side_by_side();
        let mut r = InputRouter::new(a);
        r.on_move(&layout, 1919.0, 540.0, 4.0, 0.0, false, 1_000);
        let act = r.on_move(&layout, 960.0, 540.0, -(LANDING_INSET + 1.0), 0.0, false, 2_000);
        assert_eq!(
            act,
            RouteAction::Return { from: b, x: 1919.0 - LANDING_INSET, y: 540.0 }
        );
        assert!(!r.is_remote());
    }

    #[test]
    fn corners_never_trap_the_cursor_on_the_way_back() {
        let (layout, a, b) = two_side_by_side();
        let mut r = InputRouter::new(a);
        r.on_move(&layout, 1919.0, 540.0, 4.0, 0.0, false, 1_000);
        r.on_move(&layout, 960.0, 540.0, 0.0, -10_000.0, false, 1_500); // top-left corner of B
        assert_eq!(r.remote_pos(), (LANDING_INSET, 0.0));
        let act = r.on_move(&layout, 960.0, 540.0, -40.0, 0.0, false, 2_000);
        assert!(matches!(act, RouteAction::Return { from, .. } if from == b));
    }

    #[test]
    fn holding_a_button_blocks_switching() {
        let (layout, a, _) = two_side_by_side();
        let mut r = InputRouter::new(a);
        assert_eq!(r.on_move(&layout, 1919.0, 540.0, 4.0, 0.0, true, 1_000), RouteAction::None);
        assert!(!r.is_remote());
    }

    #[test]
    fn cooldown_prevents_ping_pong() {
        let (layout, a, _) = two_side_by_side();
        let mut r = InputRouter::new(a);
        r.on_move(&layout, 1919.0, 540.0, 4.0, 0.0, false, 1_000);
        r.on_move(&layout, 0.0, 0.0, -100.0, 0.0, false, 1_500); // back home
        assert_eq!(r.on_move(&layout, 1919.0, 540.0, 4.0, 0.0, false, 1_550), RouteAction::None);
        assert!(matches!(
            r.on_move(&layout, 1919.0, 540.0, 4.0, 0.0, false, 1_800),
            RouteAction::Enter { .. }
        ));
    }

    #[test]
    fn hops_between_two_remote_machines() {
        let mut layout = VirtualLayout::new();
        let a = make_node("A", 1920.0, 1080.0, 0.0, 0.0);
        let b = make_node("B", 1920.0, 1080.0, 1920.0, 0.0);
        let c = make_node("C", 1920.0, 1080.0, 3840.0, 0.0);
        let (a_id, b_id, c_id) = (a.peer_id, b.peer_id, c.peer_id);
        layout.nodes.extend([a, b, c]);
        let mut r = InputRouter::new(a_id);
        r.on_move(&layout, 1919.0, 540.0, 4.0, 0.0, false, 1_000);
        r.on_move(&layout, 0.0, 0.0, 1_000.0, 0.0, false, 1_500); // still inside B
        let act = r.on_move(&layout, 0.0, 0.0, 5_000.0, 0.0, false, 1_600);
        assert_eq!(act, RouteAction::Hop { from: b_id, to: c_id, x: LANDING_INSET, y: 540.0 });
    }

    #[test]
    fn vertical_arrangement_works() {
        let mut layout = VirtualLayout::new();
        let a = make_node("A", 1920.0, 1080.0, 0.0, 0.0);
        let b = make_node("B", 2560.0, 1440.0, 0.0, -1440.0);
        let (a_id, b_id) = (a.peer_id, b.peer_id);
        layout.nodes.extend([a, b]);
        let mut r = InputRouter::new(a_id);
        let act = r.on_move(&layout, 960.0, 0.0, 0.0, -3.0, false, 1_000);
        assert_eq!(act, RouteAction::Enter { peer: b_id, x: 960.0, y: 1439.0 - LANDING_INSET });
        let act = r.on_move(&layout, 0.0, 0.0, 0.0, LANDING_INSET + 1.0, false, 2_000);
        assert_eq!(act, RouteAction::Return { from: b_id, x: 960.0, y: LANDING_INSET });
    }

    #[test]
    fn hotkey_jumps_enter_hop_and_return_mid_screen() {
        let mut layout = VirtualLayout::new();
        let a = make_node("A", 1920.0, 1080.0, 0.0, 0.0);
        let b = make_node("B", 1920.0, 1080.0, 1920.0, 0.0);
        let c = make_node("C", 2560.0, 1440.0, -2560.0, 0.0);
        let (a_id, b_id, c_id) = (a.peer_id, b.peer_id, c.peer_id);
        layout.nodes.extend([a, b, c]);
        assert_eq!(layout.switch_order(), vec![c_id, a_id, b_id]);

        let mut r = InputRouter::new(a_id);
        assert_eq!(r.jump_to(&layout, a_id, 0), RouteAction::None);
        assert_eq!(r.jump_to(&layout, b_id, 0), RouteAction::Enter { peer: b_id, x: 960.0, y: 540.0 });
        assert_eq!(
            r.jump_to(&layout, c_id, 10),
            RouteAction::Hop { from: b_id, to: c_id, x: 1280.0, y: 720.0 }
        );
        // The remote cursor continues from where the jump landed.
        assert_eq!(
            r.on_move(&layout, 0.0, 0.0, 5.0, 0.0, false, 1_000),
            RouteAction::Move { peer: c_id, x: 1285.0, y: 720.0 }
        );
        assert_eq!(r.jump_to(&layout, a_id, 2_000), RouteAction::Return { from: c_id, x: 960.0, y: 540.0 });
        assert!(!r.is_remote());
    }

    #[test]
    fn vanished_peer_fails_safe_to_home() {
        let (mut layout, a, b) = two_side_by_side();
        let mut r = InputRouter::new(a);
        r.on_move(&layout, 1919.0, 540.0, 4.0, 0.0, false, 1_000);
        layout.remove_node(b);
        let act = r.on_move(&layout, 0.0, 0.0, 1.0, 0.0, false, 1_100);
        assert!(matches!(act, RouteAction::Return { from, .. } if from == b));
        assert!(!r.is_remote());
    }
}
