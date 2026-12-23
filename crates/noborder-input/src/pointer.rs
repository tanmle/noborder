use std::time::{Duration, Instant};

use noborder_core::MouseBtn;

const MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(500);
const MULTI_CLICK_RADIUS: f32 = 5.0;

struct Click {
    button: MouseBtn,
    pos: (f32, f32),
    at: Instant,
    count: i64,
}

/// State of the pointer we drive on behalf of a remote machine. macOS does not
/// derive drags or double-clicks from injected events, so we have to.
pub struct InjectedPointer {
    pos: (f32, f32),
    held: Vec<MouseBtn>,
    last_click: Option<Click>,
}

impl InjectedPointer {
    pub const fn new() -> Self {
        Self {
            pos: (0.0, 0.0),
            held: Vec::new(),
            last_click: None,
        }
    }

    /// Records the new position and returns the button being dragged, if any.
    pub fn move_to(&mut self, x: f32, y: f32) -> Option<MouseBtn> {
        self.pos = (x, y);
        self.held.first().copied()
    }

    /// Records a button change and returns its click count (2 = double-click).
    pub fn button(&mut self, button: MouseBtn, pressed: bool, now: Instant) -> i64 {
        self.held.retain(|b| *b != button);
        let previous = self.last_click.as_ref().filter(|c| c.button == button);
        if !pressed {
            return previous.map_or(1, |c| c.count);
        }
        self.held.push(button);
        let count = previous
            .filter(|c| {
                now.duration_since(c.at) <= MULTI_CLICK_INTERVAL
                    && (self.pos.0 - c.pos.0).abs() <= MULTI_CLICK_RADIUS
                    && (self.pos.1 - c.pos.1).abs() <= MULTI_CLICK_RADIUS
            })
            .map_or(1, |c| c.count + 1);
        self.last_click = Some(Click {
            button,
            pos: self.pos,
            at: now,
            count,
        });
        count
    }

    pub fn held(&self) -> Vec<MouseBtn> {
        self.held.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn click(p: &mut InjectedPointer, button: MouseBtn, now: Instant) -> (i64, i64) {
        (p.button(button, true, now), p.button(button, false, now))
    }

    #[test]
    fn quick_clicks_in_place_count_up() {
        let mut p = InjectedPointer::new();
        let t = Instant::now();
        assert_eq!(click(&mut p, MouseBtn::Left, t), (1, 1));
        assert_eq!(click(&mut p, MouseBtn::Left, t + Duration::from_millis(200)), (2, 2));
        assert_eq!(click(&mut p, MouseBtn::Left, t + Duration::from_millis(400)), (3, 3));
    }

    #[test]
    fn slow_distant_or_other_button_clicks_start_over() {
        let mut p = InjectedPointer::new();
        let t = Instant::now();
        click(&mut p, MouseBtn::Left, t);
        assert_eq!(click(&mut p, MouseBtn::Left, t + Duration::from_millis(600)), (1, 1));
        p.move_to(50.0, 0.0);
        assert_eq!(click(&mut p, MouseBtn::Left, t + Duration::from_millis(700)), (1, 1));
        assert_eq!(click(&mut p, MouseBtn::Right, t + Duration::from_millis(800)), (1, 1));
    }

    #[test]
    fn moving_with_a_button_down_is_a_drag() {
        let mut p = InjectedPointer::new();
        assert_eq!(p.move_to(1.0, 1.0), None);
        p.button(MouseBtn::Left, true, Instant::now());
        assert_eq!(p.move_to(2.0, 2.0), Some(MouseBtn::Left));
        p.button(MouseBtn::Left, false, Instant::now());
        assert_eq!(p.move_to(3.0, 3.0), None);
    }
}
