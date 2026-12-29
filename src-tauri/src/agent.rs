//! Lets AI agents see and use a machine, on its owner's terms: a machine has to
//! allow it, shows it while it happens, and the person sitting there always wins.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use noborder_clipboard::ClipboardContent;
use noborder_core::{
    screenshot_to_os, AgentAction, AgentPoint, AgentReply, ControlPacket, KeyCode, Modifiers,
    MouseBtn, PeerId,
};
use uuid::Uuid;

use crate::coordinator::{Coordinator, UiEvent};

/// An agent that has done nothing for this long is no longer using the machine.
const SESSION_IDLE: Duration = Duration::from_secs(20);
/// After someone touched the machine, agents stay away until it was left alone
/// for this long.
const USER_QUIET: Duration = Duration::from_secs(10);
/// Pointer motion, in pixels, that is a person and not a bumped desk.
const NUDGE: f32 = 20.0;
const REPLY_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_TEXT_CHARS: usize = 20_000;

/// Who is using this machine: an agent, or a person who took it back.
#[derive(Default)]
pub struct AgentGuard {
    session: Option<(PeerId, Instant)>,
    /// Last activity of the person who interrupted an agent.
    interrupted_at: Option<Instant>,
    /// Distance the person moved the pointer since the agent's last action.
    nudged: f32,
    /// Where the agent left the pointer.
    pointer: Option<(f32, f32)>,
    /// Last time any agent did anything here, for the on-screen sign.
    seen_at: Option<Instant>,
}

impl AgentGuard {
    fn session(&self, now: Instant) -> Option<PeerId> {
        self.session.filter(|(_, at)| now.duration_since(*at) < SESSION_IDLE).map(|(by, _)| by)
    }

    /// How much longer agents have to stay away.
    fn quiet_left(&self, now: Instant) -> Option<Duration> {
        let since = now.duration_since(self.interrupted_at?);
        USER_QUIET.checked_sub(since).filter(|left| !left.is_zero())
    }

    fn act(&mut self, by: PeerId, now: Instant) -> Result<(), String> {
        if let Some(left) = self.quiet_left(now) {
            return Err(format!(
                "Someone at that machine is using it, so agents are paused. Try again after {} s \
                 without input there, and look at the screen first: it may have changed",
                left.as_secs() + 1
            ));
        }
        if self.session(now).is_some_and(|other| other != by) {
            return Err("An agent on another machine is using it right now".into());
        }
        if self.session(now).is_none() {
            self.pointer = None;
        }
        self.session = Some((by, now));
        self.interrupted_at = None;
        self.nudged = 0.0;
        Ok(())
    }

    /// A person did something here; `distance` if it was only pointer motion.
    /// True if that just interrupted an agent.
    fn user_input(&mut self, distance: Option<f32>, now: Instant) -> bool {
        if self.quiet_left(now).is_some() {
            self.interrupted_at = Some(now);
            return false;
        }
        // Without an agent at work, using one's own machine means nothing special.
        if self.session(now).is_none() {
            return false;
        }
        self.nudged += distance.unwrap_or(NUDGE);
        if self.nudged < NUDGE {
            return false;
        }
        self.interrupted_at = Some(now);
        self.session = None;
        true
    }

    fn is_visible(&self, now: Instant) -> bool {
        self.seen_at.is_some_and(|at| now.duration_since(at) < SESSION_IDLE)
    }
}

impl Coordinator {
    /// Runs `action` on `peer` (possibly this machine) for an agent on this one.
    pub async fn ask_as_agent(self: &Arc<Self>, peer: PeerId, action: AgentAction) -> Result<AgentReply, String> {
        if peer == self.self_id {
            return self.perform_for_agent(peer, action).await;
        }
        self.check_agent_ready(peer)?;
        let (tx, answer) = tokio::sync::oneshot::channel();
        let id = Uuid::new_v4();
        self.agent_waiting.lock().insert(id, (peer, tx));
        let sent = self.net.send_bulk(peer, &[ControlPacket::AgentRequest { id, action }]).await;
        let result = match sent {
            Err(e) => Err(e.to_string()),
            Ok(()) => match tokio::time::timeout(REPLY_TIMEOUT, answer).await {
                Ok(Ok(result)) => result,
                Ok(Err(_)) => Err(format!("{} disconnected", self.name_of(peer))),
                Err(_) => Err(format!("{} did not answer in time", self.name_of(peer))),
            },
        };
        self.agent_waiting.lock().remove(&id);
        result
    }

    /// Whether agents on this machine may use `peer`, as far as we were told.
    pub fn check_agent_ready(&self, peer: PeerId) -> Result<(), String> {
        let name = self.name_of(peer);
        if peer == self.self_id {
            return self.check_agent_allowed(peer);
        }
        if !self.net.is_connected(peer) {
            return Err(format!("{name} is not connected"));
        }
        if !self.agent_ready.read().contains(&peer) {
            return Err(format!(
                "{name} does not let agents on this machine use it. Its user can allow that in NoBorder on {name}: \
                 Settings, AI agents, {}",
                self.name_of(self.self_id)
            ));
        }
        Ok(())
    }

    fn check_agent_allowed(&self, from: PeerId) -> Result<(), String> {
        if self.agent_allowed.read().contains(&from.0) {
            return Ok(());
        }
        Err(format!(
            "Agents may not use this machine. Its user can allow that in NoBorder there: Settings, AI agents, {}",
            self.name_of(from)
        ))
    }

    /// Runs `action` here for an agent on `from`.
    pub async fn perform_for_agent(self: &Arc<Self>, from: PeerId, action: AgentAction) -> Result<AgentReply, String> {
        self.check_agent_allowed(from)?;
        let _turn = self.agent_turn.lock().await;
        if self.platform.is_screen_locked() {
            return Err("That machine is locked".into());
        }
        self.show_agent(from);
        match action {
            AgentAction::Screenshot { display } => {
                let platform = Arc::clone(&self.platform);
                let shot = tokio::task::spawn_blocking(move || platform.screenshot(display as usize)).await;
                let shot = shot.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
                return Ok(AgentReply::Screenshot { png: shot.png, width: shot.width, height: shot.height });
            }
            AgentAction::ReadClipboard => {
                let platform = Arc::clone(&self.platform);
                let content = tokio::task::spawn_blocking(move || platform.read_clipboard()).await;
                let text = match content.map_err(|e| e.to_string())? {
                    Some(ClipboardContent::Text(rich)) => Some(rich.text),
                    Some(ClipboardContent::Files(paths)) => {
                        let paths: Vec<_> = paths.iter().map(|p| p.to_string_lossy()).collect();
                        Some(paths.join("\n"))
                    }
                    Some(ClipboardContent::Image { .. }) | None => None,
                };
                return Ok(AgentReply::Clipboard { text });
            }
            _ => {}
        }

        if !self.platform.has_input_permissions() {
            return Err("macOS has not allowed NoBorder to control that Mac yet. Its user can open NoBorder there and press Grant access".into());
        }
        self.agent_guard.lock().act(from, Instant::now())?;
        self.keep_going(from)?;
        match action {
            AgentAction::MovePointer { to } => self.point_at(self.locate(to)?),
            AgentAction::Click { at, button, count } => {
                self.point_at(self.locate(at)?);
                pause(30).await;
                for _ in 0..count.clamp(1, 3) {
                    self.keep_going(from)?;
                    self.platform.mouse_button(button, true);
                    pause(20).await;
                    self.platform.mouse_button(button, false);
                    pause(40).await;
                }
            }
            AgentAction::Drag { from: start, to } => {
                let (start, end) = (self.locate(start)?, self.locate(to)?);
                self.point_at(start);
                pause(30).await;
                self.keep_going(from)?;
                self.platform.mouse_button(MouseBtn::Left, true);
                let dragged = self.drag(from, start, end).await;
                self.platform.mouse_button(MouseBtn::Left, false);
                dragged?;
            }
            AgentAction::Scroll { at, dx, dy } => {
                self.point_at(self.locate(at)?);
                pause(30).await;
                if !(dx.abs() <= 100.0 && dy.abs() <= 100.0) {
                    return Err("Scroll by at most 100 steps".into());
                }
                // Agents count down as positive, mouse wheels count up.
                self.platform.scroll(dx, -dy, false);
            }
            AgentAction::TypeText { text } => self.type_for_agent(from, &text).await?,
            AgentAction::PressKeys { keys } => self.press_together(&keys).await,
            AgentAction::WriteClipboard { text } => {
                let platform = Arc::clone(&self.platform);
                let write = move || platform.write_clipboard(ClipboardContent::Text(text.as_str().into()));
                tokio::task::spawn_blocking(write)
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.to_string())?;
            }
            AgentAction::Screenshot { .. } | AgentAction::ReadClipboard => {}
        }
        self.keep_going(from)?;
        Ok(AgentReply::Done)
    }

    async fn drag(&self, by: PeerId, start: (f32, f32), end: (f32, f32)) -> Result<(), String> {
        const STEPS: u8 = 20;
        for step in 1..=STEPS {
            pause(10).await;
            self.keep_going(by)?;
            let done = f32::from(step) / f32::from(STEPS);
            self.point_at((start.0 + (end.0 - start.0) * done, start.1 + (end.1 - start.1) * done));
        }
        pause(50).await;
        Ok(())
    }

    async fn type_for_agent(&self, by: PeerId, text: &str) -> Result<(), String> {
        if text.chars().count() > MAX_TEXT_CHARS {
            return Err(format!("Type at most {MAX_TEXT_CHARS} characters at a time, or use the clipboard"));
        }
        let mut waiting = String::new();
        for c in text.chars().filter(|c| *c != '\r') {
            let key = match c {
                '\n' => Some(KeyCode::Enter),
                '\t' => Some(KeyCode::Tab),
                _ => None,
            };
            if key.is_none() {
                waiting.push(c);
            }
            if waiting.len() >= 16 || (key.is_some() && !waiting.is_empty()) {
                self.keep_going(by)?;
                self.platform.type_text(&std::mem::take(&mut waiting));
                pause(8).await;
            }
            if let Some(key) = key {
                self.keep_going(by)?;
                self.press_together(&[key]).await;
            }
        }
        if !waiting.is_empty() {
            self.platform.type_text(&waiting);
            pause(8).await;
        }
        Ok(())
    }

    async fn press_together(&self, keys: &[KeyCode]) {
        let mut held = Modifiers::default();
        let mut set = |key: KeyCode, pressed: bool| {
            match key {
                KeyCode::ShiftLeft | KeyCode::ShiftRight => held.shift = pressed,
                KeyCode::ControlLeft | KeyCode::ControlRight => held.ctrl = pressed,
                KeyCode::AltLeft | KeyCode::AltRight => held.alt = pressed,
                KeyCode::MetaLeft | KeyCode::MetaRight => held.meta = pressed,
                _ => {}
            }
            self.platform.key(key, pressed, held);
        };
        for key in keys {
            set(*key, true);
        }
        pause(20).await;
        for key in keys.iter().rev() {
            set(*key, false);
        }
        pause(10).await;
    }

    fn locate(&self, point: AgentPoint) -> Result<(f32, f32), String> {
        let displays = self.platform.displays();
        let display = displays
            .get(point.display as usize)
            .ok_or_else(|| format!("There is no display {}", point.display + 1))?;
        screenshot_to_os(display, point.x, point.y)
            .ok_or_else(|| format!("({}, {}) is outside the screenshot of that display", point.x, point.y))
    }

    fn point_at(&self, (x, y): (f32, f32)) {
        self.agent_guard.lock().pointer = Some((x, y));
        self.platform.move_cursor(x, y);
    }

    /// Fails as soon as a person has taken the machine back from the agent.
    fn keep_going(&self, by: PeerId) -> Result<(), String> {
        // Without input capture (Safe Mode), a pointer that is not where the
        // agent left it is how we notice a person.
        if !self.capture_running.load(Ordering::Relaxed) {
            let left_at = self.agent_guard.lock().pointer;
            if let (Some((x, y)), Some((now_x, now_y))) = (left_at, self.platform.cursor_position()) {
                let distance = (now_x - x).hypot(now_y - y);
                if distance >= NUDGE {
                    self.note_user_input(Some(distance));
                }
            }
        }
        if self.agent_guard.lock().session(Instant::now()) == Some(by) {
            return Ok(());
        }
        Err("Stopped: someone at that machine took over. Wait until they are done, then look at the screen \
             before continuing"
            .into())
    }

    /// Called for everything a person does with this machine's pointer and keys.
    pub(crate) fn note_user_input(&self, distance: Option<f32>) {
        if self.agent_guard.lock().user_input(distance, Instant::now()) {
            tracing::info!("Someone took over from the agent");
        }
    }

    pub(crate) fn end_agent_session(&self, by: PeerId) {
        let mut guard = self.agent_guard.lock();
        if guard.session.is_some_and(|(peer, _)| peer == by) {
            guard.session = None;
            guard.seen_at = None;
        }
    }

    /// The Stop button: whoever is at work here may not come back until the
    /// user allows it again.
    pub fn stop_agents(&self) {
        let by = self.agent_guard.lock().session.map(|(by, _)| by);
        match by {
            Some(by) => self.set_agent_allowed(by, false),
            // Interrupted just now, so we no longer know who: nobody, then.
            None => {
                let allowed: Vec<Uuid> = self.agent_allowed.read().iter().copied().collect();
                for peer in allowed {
                    self.set_agent_allowed(PeerId(peer), false);
                }
            }
        }
        self.agent_guard.lock().seen_at = None;
        self.state_changed();
    }

    /// Puts up the sign that an agent is at work, and takes it down afterwards.
    fn show_agent(self: &Arc<Self>, by: PeerId) {
        let now = Instant::now();
        {
            let mut guard = self.agent_guard.lock();
            let was_visible = guard.is_visible(now);
            guard.seen_at = Some(now);
            if was_visible {
                return;
            }
        }
        (self.on_ui_event)(UiEvent::AgentActive(Some(self.name_of(by))));
        let c = Arc::clone(self);
        tokio::spawn(async move {
            while c.agent_guard.lock().is_visible(Instant::now()) {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            (c.on_ui_event)(UiEvent::AgentActive(None));
        });
    }
}

async fn pause(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_person_interrupts_an_agent_and_keeps_the_machine_until_it_is_quiet() {
        let (agent, start) = (PeerId::new(), Instant::now());
        let at = |s: f32| start + Duration::from_secs_f32(s);
        let mut guard = AgentGuard::default();

        // The prompt that sets an agent off is typed on the same machine.
        assert!(!guard.user_input(None, at(0.0)));
        assert!(guard.act(agent, at(0.1)).is_ok());
        // A bumped desk is not a person.
        assert!(!guard.user_input(Some(5.0), at(0.2)));
        assert_eq!(guard.session(at(0.3)), Some(agent));

        assert!(guard.user_input(None, at(1.0)));
        assert_eq!(guard.session(at(1.0)), None);
        assert!(guard.act(agent, at(2.0)).is_err());
        assert!(!guard.user_input(Some(1.0), at(9.0)), "already interrupted");
        assert!(guard.act(agent, at(12.0)).is_err(), "the person is still at it");
        assert!(guard.act(agent, at(19.5)).is_ok());
    }

    #[test]
    fn agents_take_turns_and_an_idle_one_makes_way() {
        let (a, b, start) = (PeerId::new(), PeerId::new(), Instant::now());
        let mut guard = AgentGuard::default();
        guard.act(a, start).unwrap();
        assert!(guard.act(b, start + Duration::from_secs(5)).is_err());
        assert!(guard.act(b, start + SESSION_IDLE).is_ok());
    }
}
