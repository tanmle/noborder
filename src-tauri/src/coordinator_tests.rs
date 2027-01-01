//! Two or more whole machines in one process: real networking over loopback,
//! with the operating system replaced by [`FakeOs`].

use std::future::Future;

use noborder_core::{AgentAction, AgentPoint, DisplayInfo, Modifiers};

use super::*;
use crate::platform::Picture;

#[derive(Debug, Clone, PartialEq)]
enum Injected {
    Move(f32, f32),
    Button(MouseBtn, bool),
    Scroll,
    Key(KeyCode, bool),
    Text(String),
    ReleaseModifiers,
    ReleaseButtons,
    Park,
}

struct Capture {
    swallow: Arc<AtomicBool>,
    tx: mpsc::UnboundedSender<LocalInputEvent>,
}

#[derive(Default)]
struct FakeOs {
    displays: Mutex<Vec<DisplayInfo>>,
    display_watch: Mutex<Option<mpsc::UnboundedSender<()>>>,
    capture: Mutex<Option<Capture>>,
    captures_started: AtomicU32,
    injected: Mutex<Vec<Injected>>,
    clipboard: Mutex<(u64, Option<ClipboardContent>)>,
    /// How many more times reading the clipboard fails.
    clipboard_busy: AtomicU32,
    locked: AtomicBool,
}

fn display(id: u32, x: f32, is_primary: bool) -> DisplayInfo {
    DisplayInfo {
        id,
        name: format!("Display {id}"),
        x,
        y: 0.0,
        width: 1920.0,
        height: 1080.0,
        scale_factor: 1.0,
        diagonal_mm: 0.0,
        is_primary,
    }
}

impl Platform for FakeOs {
    fn displays(&self) -> Vec<DisplayInfo> {
        self.displays.lock().clone()
    }
    fn watch_displays(&self, tx: mpsc::UnboundedSender<()>) {
        *self.display_watch.lock() = Some(tx);
    }
    fn has_input_permissions(&self) -> bool {
        true
    }
    fn is_screen_locked(&self) -> bool {
        self.locked.load(Ordering::Relaxed)
    }
    fn start_capture(
        &self,
        swallow: Arc<AtomicBool>,
        tx: mpsc::UnboundedSender<LocalInputEvent>,
    ) -> Result<()> {
        self.captures_started.fetch_add(1, Ordering::Relaxed);
        *self.capture.lock() = Some(Capture { swallow, tx });
        Ok(())
    }
    fn stop_capture(&self) {
        *self.capture.lock() = None;
    }
    fn park_cursor(&self) {
        self.injected.lock().push(Injected::Park);
    }
    fn unpark_cursor(&self) {}
    fn cursor_position(&self) -> Option<(f32, f32)> {
        self.injected.lock().iter().rev().find_map(|i| match i {
            Injected::Move(x, y) => Some((*x, *y)),
            _ => None,
        })
    }
    fn type_text(&self, text: &str) {
        self.injected.lock().push(Injected::Text(text.into()));
    }
    fn screenshot(&self, display: usize) -> Result<Picture> {
        let (width, height) = noborder_core::screenshot_size(&self.displays()[display]);
        Ok(Picture { png: b"a picture".to_vec(), width, height })
    }
    fn move_cursor(&self, x: f32, y: f32) {
        self.injected.lock().push(Injected::Move(x, y));
    }
    fn mouse_button(&self, button: MouseBtn, pressed: bool) {
        self.injected.lock().push(Injected::Button(button, pressed));
    }
    fn scroll(&self, _dx: f32, _dy: f32, _is_pixel: bool) {
        self.injected.lock().push(Injected::Scroll);
    }
    fn key(&self, key: KeyCode, pressed: bool, _modifiers: Modifiers) {
        self.injected.lock().push(Injected::Key(key, pressed));
    }
    fn release_modifiers(&self) {
        self.injected.lock().push(Injected::ReleaseModifiers);
    }
    fn release_buttons(&self) {
        self.injected.lock().push(Injected::ReleaseButtons);
    }
    fn clipboard_change_count(&self) -> u64 {
        self.clipboard.lock().0
    }
    fn read_clipboard(&self) -> Option<ClipboardContent> {
        let busy = &self.clipboard_busy;
        if busy.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1)).is_ok() {
            return None;
        }
        self.clipboard.lock().1.clone()
    }
    fn write_clipboard(&self, content: ClipboardContent) -> Result<()> {
        self.copy(content);
        Ok(())
    }
    fn set_autostart(&self, _enabled: bool) -> Result<(), String> {
        Ok(())
    }
}

impl FakeOs {
    /// What the user (or a remote machine) puts on the clipboard.
    fn copy(&self, content: ClipboardContent) {
        let mut clipboard = self.clipboard.lock();
        *clipboard = (clipboard.0 + 1, Some(content));
    }

    fn clipboard(&self) -> Option<ClipboardContent> {
        self.clipboard.lock().1.clone()
    }

    fn injected(&self) -> Vec<Injected> {
        self.injected.lock().clone()
    }

    fn got(&self, wanted: Injected) -> bool {
        self.injected.lock().contains(&wanted)
    }

    /// Whether local input is being withheld from this machine's own apps.
    fn swallowing(&self) -> bool {
        self.capture
            .lock()
            .as_ref()
            .is_some_and(|c| c.swallow.load(Ordering::Relaxed))
    }
}

struct Machine {
    coord: Arc<Coordinator>,
    os: Arc<FakeOs>,
    dir: PathBuf,
    transfers: Arc<Mutex<Vec<FileTransferProgress>>>,
    finished: Arc<Mutex<Vec<FinishedFile>>>,
}

impl Machine {
    async fn start_in(dir: PathBuf) -> Self {
        let os = Arc::new(FakeOs::default());
        *os.displays.lock() = vec![display(1, 0.0, true)];
        let transfers = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&transfers);
        let finished = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::clone(&finished);
        let coord = Coordinator::init(Config {
            state_dir: dir.join("state"),
            download_dir: dir.join("downloads"),
            clipboard_dir: dir.join("clipboard"),
            port: 0,
            discovery: false,
            agent_port: 0,
            platform: os.clone(),
            on_ui_event: Box::new(move |event| {
                match event {
                    UiEvent::FileProgress(progress) => seen.lock().push(progress),
                    UiEvent::FileDone(file) => done.lock().push(file),
                    _ => {}
                }
            }),
        })
        .await
        .unwrap();
        Self { coord, os, dir, transfers, finished }
    }

    async fn start() -> Self {
        let machine = Self::start_in(std::env::temp_dir().join(format!("noborder-e2e-{}", Uuid::new_v4()))).await;
        // Safe Mode is on by default on macOS; these machines must be able to control.
        let mut settings = machine.coord.snapshot().settings;
        settings.receive_only = false;
        machine.coord.update_settings(settings);
        machine
    }

    fn id(&self) -> PeerId {
        self.coord.self_id
    }

    fn addr(&self) -> SocketAddr {
        format!("127.0.0.1:{}", self.coord.port()).parse().unwrap()
    }

    fn input(&self, event: LocalInputEvent) {
        let capture = self.os.capture.lock();
        capture.as_ref().expect("capture is running").tx.send(event).unwrap();
    }

    fn mouse(&self, x: f32, y: f32, dx: f32, dy: f32) {
        self.input(LocalInputEvent::MouseMove { x, y, dx, dy });
    }

    fn key(&self, key: KeyCode, pressed: bool, modifiers: Modifiers) {
        self.input(LocalInputEvent::Key { key, pressed, modifiers });
    }

    fn controls(&self, other: &Machine) -> bool {
        self.coord.snapshot().active_peer_id == other.id().0.to_string()
    }

    fn file(&self, name: &str, content: &[u8]) -> PathBuf {
        let path = self.dir.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn eventually(what: &str, condition: impl Fn() -> bool) {
    for _ in 0..500 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for: {what}");
}

/// Lets anything wrongly in flight arrive before a "this did not happen" check.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(300)).await;
}

/// Pairs with B's PIN and puts B to the right of A on both machines.
async fn pair(a: &Machine, b: &Machine) {
    pair_through(b.addr(), a, b).await;
}

async fn pair_through(addr: SocketAddr, a: &Machine, b: &Machine) {
    a.coord.pair_with_peer(addr, Some(b.coord.pin())).await.unwrap();
    eventually("both machines to see each other", || {
        a.coord.snapshot().peers.len() == 1 && b.coord.snapshot().peers.len() == 1
    })
    .await;
    // Each puts the other on its right until one of them settles it.
    eventually("both to agree on who sits where", || {
        let to_b = a.coord.layout.read().peer_delta(a.id(), b.id());
        to_b.is_some() && to_b == b.coord.layout.read().peer_delta(a.id(), b.id())
    })
    .await;
    a.coord.move_layout_node(b.id(), 1920.0, 0.0);
    eventually("B to learn it sits right of A", || {
        b.coord.layout.read().peer_delta(b.id(), a.id()) == Some((-1920.0, 0.0))
    })
    .await;
}

/// Pushes A's cursor through its right edge onto B. Also outlasts the router's
/// cooldown between two switches.
async fn cross_to(a: &Machine, b: &Machine) {
    tokio::time::sleep(Duration::from_millis(250)).await;
    a.mouse(1919.0, 540.0, 4.0, 0.0);
    eventually("A to take control of B", || a.controls(b) && a.os.swallowing()).await;
}

/// The network between two machines, which can be cut without either noticing.
struct Cable {
    addr: SocketAddr,
    cut: Arc<AtomicBool>,
}

impl Cable {
    async fn to(target: SocketAddr) -> Self {
        let front = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let back = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        back.connect(target).await.unwrap();
        let (addr, cut) = (front.local_addr().unwrap(), Arc::new(AtomicBool::new(false)));
        let is_cut = Arc::clone(&cut);
        tokio::spawn(async move {
            let (mut out, mut home) = ([0u8; 65536], [0u8; 65536]);
            let mut client = None;
            loop {
                tokio::select! {
                    Ok((n, from)) = front.recv_from(&mut out) => {
                        client = Some(from);
                        if !is_cut.load(Ordering::Relaxed) { let _ = back.send(&out[..n]).await; }
                    }
                    Ok(n) = back.recv(&mut home) => {
                        if let Some(client) = client.filter(|_| !is_cut.load(Ordering::Relaxed)) {
                            let _ = front.send_to(&home[..n], client).await;
                        }
                    }
                }
            }
        });
        Self { addr, cut }
    }
}

async fn come_home(a: &Machine) {
    tokio::time::sleep(Duration::from_millis(250)).await;
    a.mouse(0.0, 0.0, -5000.0, 0.0);
    eventually("A to come home", || !a.os.swallowing()).await;
}

fn run<F: Future<Output = ()>>(test: F) {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
        .block_on(test);
}

const NO_MODS: Modifiers = Modifiers { shift: false, ctrl: false, alt: false, meta: false };
const CTRL_ALT: Modifiers = Modifiers { shift: false, ctrl: true, alt: true, meta: false };

#[test]
fn mouse_and_keyboard_follow_the_cursor_to_the_other_machine_and_back() {
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        pair(&a, &b).await;

        cross_to(&a, &b).await;
        eventually("B's cursor to land at its left edge", || b.os.got(Injected::Move(16.0, 540.0))).await;
        assert!(a.os.got(Injected::Park));

        a.key(KeyCode::KeyA, true, NO_MODS);
        a.input(LocalInputEvent::MouseButton { button: MouseBtn::Left, pressed: true });
        a.input(LocalInputEvent::MouseButton { button: MouseBtn::Left, pressed: false });
        a.mouse(0.0, 0.0, 100.0, -40.0);
        a.input(LocalInputEvent::MouseScroll { dx: 0.0, dy: 1.0, is_pixel: false });
        eventually("B to receive the scroll", || b.os.got(Injected::Scroll)).await;
        let on_b = b.os.injected();
        for wanted in [
            Injected::Key(KeyCode::KeyA, true),
            Injected::Button(MouseBtn::Left, true),
            Injected::Button(MouseBtn::Left, false),
            Injected::Move(116.0, 500.0),
        ] {
            assert!(on_b.contains(&wanted), "{wanted:?} missing from {on_b:?}");
        }

        come_home(&a).await;
        assert!(a.os.got(Injected::Move(1903.0, 500.0)));
        a.key(KeyCode::KeyB, true, NO_MODS);
        settle().await;
        assert!(!b.os.got(Injected::Key(KeyCode::KeyB, true)), "keys typed at home leaked to B");
    });
}

#[test]
fn only_what_was_copied_after_connecting_follows_the_cursor() {
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        a.os.copy(ClipboardContent::Text("copied before pairing".into()));
        pair(&a, &b).await;

        cross_to(&a, &b).await;
        a.key(KeyCode::KeyA, true, NO_MODS);
        eventually("B to receive the key", || b.os.got(Injected::Key(KeyCode::KeyA, true))).await;
        settle().await;
        assert_eq!(b.os.clipboard(), None);

        b.os.copy(ClipboardContent::Text("from B".into()));
        come_home(&a).await;
        eventually("B's clipboard to follow the cursor home", || {
            a.os.clipboard() == Some(ClipboardContent::Text("from B".into()))
        })
        .await;

        let image = ClipboardContent::Image { width: 2, height: 1, rgba: vec![1, 2, 3, 255, 9, 8, 7, 255] };
        a.os.copy(image.clone());
        cross_to(&a, &b).await;
        eventually("A's image to reach B", || b.os.clipboard() == Some(image.clone())).await;
    });
}

#[test]
fn clipboard_stays_put_when_sync_is_off() {
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        pair(&a, &b).await;
        let mut settings = a.coord.snapshot().settings;
        settings.sync_clipboard = false;
        a.coord.update_settings(settings);

        a.os.copy(ClipboardContent::Text("private".into()));
        cross_to(&a, &b).await;
        b.os.copy(ClipboardContent::Text("from B".into()));
        come_home(&a).await;
        settle().await;
        assert_eq!(b.os.clipboard(), Some(ClipboardContent::Text("from B".into())));
        assert_eq!(a.os.clipboard(), Some(ClipboardContent::Text("private".into())));
    });
}

#[test]
fn copied_files_can_be_pasted_on_the_other_machine() {
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        pair(&a, &b).await;
        let content: Vec<u8> = (0..700_000).map(|i| (i % 251) as u8).collect();
        let files = vec![a.file("report.pdf", &content), a.file("notes.txt", b"hello")];
        a.os.copy(ClipboardContent::Files(files));

        cross_to(&a, &b).await;
        eventually("B's clipboard to hold the files", || {
            matches!(b.os.clipboard(), Some(ClipboardContent::Files(f)) if f.len() == 2)
        })
        .await;
        let Some(ClipboardContent::Files(received)) = b.os.clipboard() else { unreachable!() };
        assert_eq!(received[0].file_name().unwrap(), "report.pdf");
        assert_eq!(std::fs::read(&received[0]).unwrap(), content);
        assert_eq!(std::fs::read(&received[1]).unwrap(), b"hello");
        assert!(!b.dir.join("downloads").exists(), "clipboard files don't belong in Downloads");
        assert!(b.transfers.lock().is_empty() && b.finished.lock().is_empty());
    });
}

#[test]
fn formatting_and_whole_folders_come_along() {
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        pair(&a, &b).await;
        let styled = ClipboardContent::Text(RichText {
            text: "bold".into(),
            html: Some("<b>bold</b>".into()),
            rtf: Some(b"{\\rtf1 \\b bold}".to_vec()),
        });
        a.os.copy(styled.clone());
        cross_to(&a, &b).await;
        eventually("the formatting to reach B", || b.os.clipboard() == Some(styled.clone())).await;
        come_home(&a).await;

        let folder = a.dir.join("project");
        std::fs::create_dir_all(folder.join("docs")).unwrap();
        std::fs::write(folder.join("docs").join("plan.md"), b"plan").unwrap();
        a.os.copy(ClipboardContent::Files(vec![folder]));
        cross_to(&a, &b).await;
        eventually("the folder to reach B", || matches!(b.os.clipboard(), Some(ClipboardContent::Files(_)))).await;
        let Some(ClipboardContent::Files(received)) = b.os.clipboard() else { unreachable!() };
        assert_eq!(received[0].file_name().unwrap(), "project");
        assert_eq!(std::fs::read(received[0].join("docs").join("plan.md")).unwrap(), b"plan");
    });
}

#[test]
fn a_clipboard_that_could_not_be_sent_is_tried_again() {
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        pair(&a, &b).await;
        // Busy for longer than one crossing keeps trying.
        a.os.clipboard_busy.store(CLIPBOARD_ATTEMPTS + 1, Ordering::Relaxed);
        a.os.copy(ClipboardContent::Text("stubborn".into()));
        cross_to(&a, &b).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(b.os.clipboard(), None);
        come_home(&a).await;
        cross_to(&a, &b).await;
        eventually("the clipboard to arrive after all", || {
            b.os.clipboard() == Some(ClipboardContent::Text("stubborn".into()))
        })
        .await;
    });
}

#[test]
fn both_machines_say_so_when_copied_files_are_too_large() {
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        pair(&a, &b).await;
        let huge = a.file("disk.iso", b"");
        std::fs::File::options().write(true).open(&huge).unwrap().set_len(600 * 1024 * 1024).unwrap();
        a.os.copy(ClipboardContent::Files(vec![huge]));
        cross_to(&a, &b).await;
        let notice = |m: &Machine| m.coord.snapshot().notice.unwrap_or_default();
        eventually("both to be told", || notice(&a).contains("500 MB") && notice(&b).contains("500 MB")).await;
        assert_eq!(b.os.clipboard(), None);
        b.coord.dismiss_notice();
        assert_eq!(b.coord.snapshot().notice, None);
    });
}

#[test]
fn a_layout_saved_in_pixels_keeps_its_side_on_the_physical_map() {
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        // Both are 27 inch 4K screens now measured in physical units.
        for m in [&a, &b] {
            m.os.displays.lock()[0] =
                DisplayInfo { width: 3840.0, height: 2160.0, diagonal_mm: 685.8, ..display(1, 0.0, true) };
            m.os.display_watch.lock().as_ref().unwrap().send(()).unwrap();
        }
        eventually("the new size to be known", || {
            a.coord.layout.read().nodes[0].scale() < 0.6 && b.coord.layout.read().nodes[0].scale() < 0.6
        })
        .await;
        a.coord.pixel_offsets.lock().insert(b.id().0, (-3840.0, 0.0));
        b.coord.pixel_offsets.lock().insert(a.id().0, (3840.0, 0.0));
        a.coord.pair_with_peer(b.addr(), Some(b.coord.pin())).await.unwrap();
        eventually("the machines to connect", || b.coord.snapshot().peers.len() == 1).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        a.mouse(0.0, 1000.0, -4.0, 0.0);
        eventually("A to reach B through its left edge", || a.controls(&b)).await;
        eventually("the pointer to land at the same height", || {
            b.os.injected().iter().any(|i| matches!(i, Injected::Move(x, y) if *x > 3800.0 && (y - 1000.0).abs() < 1.0))
        })
        .await;
        assert!(a.coord.pixel_offsets.lock().is_empty());
    });
}

/// Talks to a machine's MCP server the way an agent does.
struct Agent {
    http: reqwest::Client,
    url: String,
    token: String,
}

impl Agent {
    async fn on(machine: &Machine) -> Self {
        let mut settings = machine.coord.snapshot().settings;
        settings.agent_server = true;
        machine.coord.update_settings(settings);
        machine.coord.apply_agent_server().await;
        let agent = machine.coord.snapshot().agent;
        Self { http: reqwest::Client::new(), url: agent.url.unwrap(), token: agent.token }
    }

    async fn rpc(&self, method: &str, params: serde_json::Value) -> serde_json::Value {
        let body = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let reply = self.http.post(&self.url).bearer_auth(&self.token).json(&body).send().await.unwrap();
        assert_eq!(reply.status(), 200);
        reply.json().await.unwrap()
    }

    /// The tool's answer, and whether it is an error.
    async fn call(&self, tool: &str, arguments: serde_json::Value) -> (serde_json::Value, bool) {
        let reply = self.rpc("tools/call", serde_json::json!({ "name": tool, "arguments": arguments })).await;
        let failed = reply["result"]["isError"] == true;
        (reply["result"]["content"].clone(), failed)
    }
}

#[test]
fn an_agent_uses_another_machine_only_once_that_machine_allows_it() {
    use serde_json::json;
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        pair(&a, &b).await;
        b.os.displays.lock()[0].width = 3840.0;
        b.os.displays.lock()[0].height = 2160.0;
        let agent = Agent::on(&a).await;
        let hello = agent.rpc("initialize", json!({ "protocolVersion": "2025-06-18" })).await;
        assert_eq!(hello["result"]["protocolVersion"], "2025-06-18");
        assert!(agent.rpc("tools/list", json!({})).await["result"]["tools"].as_array().unwrap().len() > 8);
        let wrong = agent.http.post(&agent.url).bearer_auth("guess").body("{}").send().await.unwrap();
        assert_eq!(wrong.status(), 401);

        let machine = b.id().0.to_string();
        let click = json!({ "machine": machine, "x": 784, "y": 441, "count": 2 });
        let (_, failed) = agent.call("click", click.clone()).await;
        assert!(failed, "nobody allowed this yet");
        // Not even when the asking side forgets to check.
        let sneaky = AgentAction::MovePointer { to: AgentPoint { display: 0, x: 1.0, y: 1.0 } };
        a.coord.agent_ready.write().insert(b.id());
        assert!(a.coord.ask_as_agent(b.id(), sneaky).await.unwrap_err().contains("may not use"));
        assert!(b.os.injected().iter().all(|i| !matches!(i, Injected::Move(..) | Injected::Button(..))));

        b.coord.set_agent_allowed(a.id(), true);
        eventually("A to hear about it", || a.coord.snapshot().agent.ready == [machine.clone()]).await;
        let (_, failed) = agent.call("click", click.clone()).await;
        assert!(!failed);
        let clicks = b.os.injected().iter().filter(|i| **i == Injected::Button(MouseBtn::Left, true)).count();
        assert_eq!(clicks, 2);
        assert!(b.os.got(Injected::Move(1920.0, 1080.0)), "screenshot positions are scaled back up");

        let (shot, _) = agent.call("screenshot", json!({ "machine": machine })).await;
        assert_eq!((&shot[0]["type"], &shot[0]["mimeType"]), (&json!("image"), &json!("image/png")));
        let (_, failed) = agent.call("type_text", json!({ "machine": machine, "text": "Xin chào\n" })).await;
        assert!(!failed && b.os.got(Injected::Text("Xin chào".into())) && b.os.got(Injected::Key(KeyCode::Enter, true)));
        agent.call("press_keys", json!({ "machine": machine, "keys": "ctrl+s" })).await;
        let keys: Vec<_> = b.os.injected().into_iter().filter(|i| matches!(i, Injected::Key(..))).collect();
        assert_eq!(
            keys[keys.len() - 4..],
            [(KeyCode::ControlLeft, true), (KeyCode::KeyS, true), (KeyCode::KeyS, false), (KeyCode::ControlLeft, false)]
                .map(|(key, pressed)| Injected::Key(key, pressed))
        );
        agent.call("write_clipboard", json!({ "machine": machine, "text": "from the agent" })).await;
        let (read, _) = agent.call("read_clipboard", json!({ "machine": machine })).await;
        assert_eq!(read[0]["text"], "from the agent");
        let file = a.file("build.log", b"log");
        let (_, failed) = agent.call("send_file", json!({ "machine": machine, "path": file })).await;
        assert!(!failed);
        eventually("the file to arrive", || b.dir.join("downloads").join("build.log").exists()).await;

        // The Stop button.
        b.coord.stop_agents();
        assert!(agent.call("click", click).await.1);
        assert!(b.coord.snapshot().agent.allowed.is_empty());
    });
}

#[test]
fn a_person_takes_the_machine_back_from_an_agent_at_once() {
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        pair(&a, &b).await;
        b.coord.set_agent_allowed(a.id(), true);
        eventually("A to hear about it", || a.coord.agent_ready.read().contains(&b.id())).await;
        let typing = AgentAction::TypeText { text: "x".repeat(8000) };
        let (asking, target) = (Arc::clone(&a.coord), b.id());
        let task = tokio::spawn(async move { asking.ask_as_agent(target, typing).await });
        eventually("the agent to start typing", || b.os.injected().iter().any(|i| matches!(i, Injected::Text(_)))).await;

        b.key(KeyCode::KeyA, true, NO_MODS);
        assert!(task.await.unwrap().unwrap_err().contains("took over"));
        let typed = b.os.injected().iter().filter(|i| matches!(i, Injected::Text(_))).count();
        assert!(typed < 8000 / 16, "{typed}");
        let again = AgentAction::PressKeys { keys: vec![KeyCode::Enter] };
        assert!(a.coord.ask_as_agent(b.id(), again).await.unwrap_err().contains("paused"));
        // Looking is still fine: the agent has to know what changed.
        assert!(a.coord.ask_as_agent(b.id(), AgentAction::Screenshot { display: 0 }).await.is_ok());

        // In Safe Mode there is no input capture; a moved pointer gives the person away.
        *b.coord.agent_guard.lock() = Default::default();
        let mut settings = b.coord.snapshot().settings;
        settings.receive_only = true;
        b.coord.update_settings(settings);
        let point = |x| AgentAction::MovePointer { to: AgentPoint { display: 0, x, y: 10.0 } };
        a.coord.ask_as_agent(b.id(), point(10.0)).await.unwrap();
        b.os.move_cursor(900.0, 500.0);
        assert!(a.coord.ask_as_agent(b.id(), point(20.0)).await.unwrap_err().contains("took over"));
    });
}

#[test]
fn a_sent_file_lands_in_the_other_machines_downloads() {
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        pair(&a, &b).await;
        let content: Vec<u8> = (0..5_000_000).map(|i| (i % 253) as u8).collect();

        a.coord.send_file(b.id(), a.file("holiday.mp4", &content)).await.unwrap();
        eventually("B to finish receiving", || b.transfers.lock().iter().any(|t| t.completed)).await;

        let done = b.transfers.lock().last().cloned().unwrap();
        assert_eq!(done.error, None);
        assert_eq!(PathBuf::from(done.saved_path.unwrap()), b.dir.join("downloads").join("holiday.mp4"));
        assert_eq!(std::fs::read(b.dir.join("downloads").join("holiday.mp4")).unwrap(), content);
        assert!(b.transfers.lock().len() > 1, "progress was reported along the way");
        let sent = a.transfers.lock().last().cloned().unwrap();
        assert!(sent.completed && !sent.incoming && sent.transferred_bytes == content.len() as u64);
    });
}

#[test]
fn a_file_only_counts_as_sent_once_the_other_machine_has_saved_it() {
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        pair(&a, &b).await;
        let done = |m: &Machine| m.finished.lock().last().cloned();
        let started = Instant::now();
        a.coord.send_file(b.id(), a.file("ok.txt", b"fine")).await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(5), "confirmed, not timed out");
        assert!(b.dir.join("downloads").join("ok.txt").exists());
        let sent = done(&a).unwrap();
        assert_eq!((sent.filename.as_str(), sent.incoming, sent.error), ("ok.txt", false, None));
        assert_eq!(sent.peer, a.coord.name_of(b.id()));
        eventually("B to report it too", || done(&b).is_some_and(|f| f.incoming && f.error.is_none())).await;

        // B has nowhere to put the next one.
        std::fs::remove_dir_all(b.dir.join("downloads")).unwrap();
        std::fs::write(b.dir.join("downloads"), b"in the way").unwrap();
        let refused = a.coord.send_file(b.id(), a.file("no.txt", b"lost")).await.unwrap_err();
        assert!(refused.to_string().contains("could not save it"), "{refused}");
        assert!(done(&a).unwrap().error.is_some());
    });
}

#[test]
fn hotkeys_jump_between_machines() {
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        pair(&a, &b).await;

        a.key(KeyCode::F2, true, CTRL_ALT);
        eventually("A to jump to B", || a.controls(&b) && a.os.swallowing()).await;
        eventually("B's cursor to appear mid-screen", || b.os.got(Injected::Move(960.0, 540.0))).await;

        a.key(KeyCode::F1, true, CTRL_ALT);
        eventually("A to jump home", || !a.os.swallowing()).await;
        assert!(a.os.got(Injected::Move(960.0, 540.0)));
        settle().await;
        let on_b = b.os.injected();
        assert!(!on_b.iter().any(|i| matches!(i, Injected::Key(KeyCode::F1 | KeyCode::F2, _))), "{on_b:?}");

        let mut settings = a.coord.snapshot().settings;
        settings.switch_hotkeys = false;
        a.coord.update_settings(settings);
        a.key(KeyCode::F2, true, CTRL_ALT);
        settle().await;
        assert!(!a.controls(&b));
    });
}

#[test]
fn safe_mode_stops_capturing_and_coming_back_captures_once() {
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        pair(&a, &b).await;
        cross_to(&a, &b).await;

        let mut settings = a.coord.snapshot().settings;
        settings.receive_only = true;
        a.coord.update_settings(settings.clone());
        assert!(a.os.capture.lock().is_none());
        assert!(!a.controls(&b));

        settings.receive_only = false;
        a.coord.update_settings(settings.clone());
        a.coord.update_settings(settings);
        assert_eq!(a.os.captures_started.load(Ordering::Relaxed), 2);
        cross_to(&a, &b).await;
    });
}

#[test]
fn keys_and_buttons_are_released_when_the_controlling_machine_disconnects() {
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        pair(&a, &b).await;
        cross_to(&a, &b).await;
        a.key(KeyCode::ShiftLeft, true, NO_MODS);
        eventually("B to hold Shift", || b.os.got(Injected::Key(KeyCode::ShiftLeft, true))).await;

        a.coord.disconnect_peer(b.id());
        eventually("B to let go of everything", || {
            let on_b = b.os.injected();
            let held = on_b.iter().rposition(|i| *i == Injected::Key(KeyCode::ShiftLeft, true)).unwrap();
            on_b[held..].contains(&Injected::ReleaseModifiers) && on_b[held..].contains(&Injected::ReleaseButtons)
        })
        .await;
        assert!(!a.os.swallowing());
        eventually("both to drop the connection", || {
            a.coord.snapshot().peers.is_empty() && b.coord.snapshot().peers.is_empty()
        })
        .await;
    });
}

#[test]
fn input_comes_home_within_a_second_when_the_controlled_machine_goes_silent() {
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        let cable = Cable::to(b.addr()).await;
        pair_through(cable.addr, &a, &b).await;
        cross_to(&a, &b).await;
        // An idle but healthy machine keeps control.
        tokio::time::sleep(SILENCE_LIMIT * 2).await;
        assert!(a.controls(&b));

        cable.cut.store(true, Ordering::Relaxed);
        let cut_at = Instant::now();
        eventually("A to come home", || !a.os.swallowing()).await;
        assert!(cut_at.elapsed() < Duration::from_millis(1200), "took {:?}", cut_at.elapsed());
        assert!(!a.controls(&b) && !a.coord.snapshot().peers[0].responding);

        // Its edge is closed until it answers again.
        tokio::time::sleep(Duration::from_millis(250)).await;
        a.mouse(1919.0, 540.0, 4.0, 0.0);
        settle().await;
        assert!(!a.os.swallowing() && !a.controls(&b));

        cable.cut.store(false, Ordering::Relaxed);
        eventually("B to answer again", || a.coord.snapshot().peers[0].responding).await;
        cross_to(&a, &b).await;
    });
}

#[test]
fn a_link_that_replaces_a_dead_one_leaves_nobody_stuck_on_the_other_screen() {
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        let cable = Cable::to(b.addr()).await;
        pair_through(cable.addr, &a, &b).await;
        cross_to(&a, &b).await;
        eventually("B to know A is using it", || b.coord.snapshot().controlled_by.is_some()).await;

        // A's goodbye is lost with the connection, and A is back on another
        // route before B has noticed that the old one is dead.
        cable.cut.store(true, Ordering::Relaxed);
        eventually("A to come home", || !a.os.swallowing()).await;
        a.coord.pair_with_peer(b.addr(), None).await.unwrap();
        eventually("B to be its own again", || b.coord.snapshot().controlled_by.is_none()).await;

        tokio::time::sleep(Duration::from_millis(250)).await;
        b.mouse(0.0, 540.0, -4.0, 0.0);
        eventually("B's pointer to cross to A", || b.controls(&a)).await;
    });
}

#[test]
fn disconnecting_is_noticed_by_both_even_after_a_link_was_replaced() {
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        pair(&a, &b).await;
        // Both dial, as they do when each sees the other come back.
        b.coord.pair_with_peer(a.addr(), None).await.unwrap();
        settle().await;
        assert!(a.coord.snapshot().peers.len() == 1 && b.coord.snapshot().peers.len() == 1);

        a.coord.disconnect_peer(b.id());
        eventually("both to show the other as gone", || {
            a.coord.snapshot().peers.is_empty() && b.coord.snapshot().peers.is_empty()
        })
        .await;
    });
}

#[test]
fn the_local_mouse_takes_the_machine_back_from_a_controller_gone_quiet() {
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        pair(&a, &b).await;
        cross_to(&a, &b).await;
        eventually("B to know A is using it", || b.coord.snapshot().controlled_by.is_some()).await;

        // While A is at work, B's own mouse (a nudge of the desk) changes nothing.
        b.mouse(500.0, 540.0, -400.0, 0.0);
        settle().await;
        assert!(a.controls(&b) && b.coord.snapshot().controlled_by.is_some());

        tokio::time::sleep(TAKE_BACK_AFTER).await;
        b.mouse(500.0, 540.0, -10.0, 0.0);
        settle().await;
        assert!(a.controls(&b), "a nudge is not someone sitting down at B");
        b.mouse(400.0, 540.0, -200.0, 0.0);
        eventually("A's mouse and keyboard to go home", || !a.os.swallowing() && !a.controls(&b)).await;
        assert!(b.coord.snapshot().controlled_by.is_none());

        tokio::time::sleep(Duration::from_millis(250)).await;
        b.mouse(0.0, 540.0, -4.0, 0.0);
        eventually("B's pointer to cross to A", || b.controls(&a)).await;
    });
}

#[test]
fn a_click_lands_where_the_cursor_is_even_if_motion_was_lost_or_late() {
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        pair(&a, &b).await;
        cross_to(&a, &b).await;
        a.mouse(0.0, 0.0, 100.0, 10.0);
        a.input(LocalInputEvent::MouseButton { button: MouseBtn::Left, pressed: true });
        eventually("B to be clicked", || b.os.got(Injected::Button(MouseBtn::Left, true))).await;
        let on_b = b.os.injected();
        let click = on_b.iter().position(|i| *i == Injected::Button(MouseBtn::Left, true)).unwrap();
        assert_eq!(on_b[click - 1], Injected::Move(116.0, 550.0));

        // Motion older than the click arrives after it.
        let late = DatagramPacket::MouseMoveAbs { seq: 1, x: 1.0, y: 2.0 };
        a.coord.net.send_datagram(b.id(), &late).unwrap();
        settle().await;
        assert!(!b.os.got(Injected::Move(1.0, 2.0)));
    });
}

#[test]
fn approval_shows_the_same_code_on_both_machines_and_needs_both() {
    run(async {
        for (a_says, b_says) in [(true, true), (false, true), (true, false)] {
            let (a, b) = (Arc::new(Machine::start().await), Machine::start().await);
            let (asking, addr) = (Arc::clone(&a), b.addr());
            let attempt = tokio::spawn(async move { asking.coord.pair_with_peer(addr, None).await });
            let pending = |m: &Machine| m.coord.snapshot().pending_pairs;
            eventually("both to be asked", || pending(&a).len() == 1 && pending(&b).len() == 1).await;
            let (on_a, on_b) = (pending(&a).remove(0), pending(&b).remove(0));
            assert_eq!(on_a.code, on_b.code);
            assert!(!on_a.incoming && on_b.incoming);

            b.coord.respond_to_pair(a.id(), b_says);
            a.coord.respond_to_pair(b.id(), a_says);
            assert_eq!(attempt.await.unwrap().is_ok(), a_says && b_says);
            eventually("the questions to go away", || pending(&a).is_empty() && pending(&b).is_empty()).await;
            for m in [&*a, &b] {
                assert_eq!(m.coord.snapshot().trusted_peer_ids.len(), usize::from(a_says && b_says));
            }
        }
    });
}

#[test]
fn a_damaged_state_file_falls_back_to_the_last_good_one() {
    let dir = std::env::temp_dir().join(format!("noborder-state-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.json");
    let mut saved = load_persisted_state(&path);
    saved.trusted.insert(Uuid::new_v4(), [7; 32]);
    write_atomic(&path, &serde_json::to_vec(&saved).unwrap()).unwrap();
    load_persisted_state(&path); // a normal start

    std::fs::write(&path, b"{\"self_id\":").unwrap();
    let loaded = load_persisted_state(&path);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!((loaded.self_id, loaded.trusted), (saved.self_id, saved.trusted));
}

#[test]
fn locking_this_machine_brings_the_cursor_home() {
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        pair(&a, &b).await;
        cross_to(&a, &b).await;
        a.os.locked.store(true, Ordering::Relaxed);
        eventually("A to come home", || !a.os.swallowing() && !a.controls(&b)).await;
    });
}

#[test]
fn a_monitor_plugged_in_while_connected_shows_up_on_the_other_machine() {
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        pair(&a, &b).await;
        let displays_of_b = || {
            let layout = a.coord.layout.read();
            layout.node(b.id()).map_or(0, |n| n.displays.len())
        };
        assert_eq!(displays_of_b(), 1);

        *b.os.displays.lock() = vec![display(1, 0.0, true), display(2, 1920.0, false)];
        b.os.display_watch.lock().as_ref().unwrap().send(()).unwrap();
        eventually("A to see B's second monitor", || displays_of_b() == 2).await;
    });
}

#[test]
fn a_restarted_machine_is_still_paired_and_strangers_need_approval() {
    run(async {
        let (a, b) = (Machine::start().await, Machine::start().await);
        pair(&a, &b).await;

        // A second start from A's folder is A after a restart: same identity.
        let restarted = Machine::start_in(a.dir.clone()).await;
        assert_eq!(restarted.id(), a.id());
        restarted.coord.pair_with_peer(b.addr(), None).await.unwrap();
        assert!(b.coord.snapshot().pending_pairs.is_empty());

        let stranger = Arc::new(Machine::start().await);
        let asking = Arc::clone(&stranger);
        let addr = b.addr();
        let attempt = tokio::spawn(async move { asking.coord.pair_with_peer(addr, None).await });
        eventually("B to be asked", || b.coord.snapshot().pending_pairs.len() == 1).await;
        b.coord.respond_to_pair(stranger.id(), false);
        assert!(attempt.await.unwrap().is_err());

        b.coord.forget_peer(a.id());
        assert!(!b.coord.snapshot().trusted_peer_ids.contains(&a.id().0.to_string()));
    });
}

#[test]
fn settings_survive_a_restart() {
    let path = std::env::temp_dir().join(format!("noborder-state-{}.json", Uuid::new_v4()));
    let mut saved = load_persisted_state(&path);
    saved.settings.receive_only = !saved.settings.receive_only;
    saved.settings.swap_cmd_ctrl = false;
    saved.settings.sync_clipboard = false;
    saved.settings.lock_to_current_screen = true;
    saved.trusted.insert(Uuid::new_v4(), [7; 32]);
    saved.positions.insert(Uuid::new_v4(), (1.5, -2.0));
    std::fs::write(&path, serde_json::to_string(&saved).unwrap()).unwrap();

    let loaded = load_persisted_state(&path);
    std::fs::remove_file(&path).unwrap();
    std::fs::remove_file(path.with_extension("json.bak")).unwrap();
    assert_eq!(loaded.settings.receive_only, saved.settings.receive_only);
    assert!(!loaded.settings.swap_cmd_ctrl && !loaded.settings.sync_clipboard);
    assert!(loaded.settings.lock_to_current_screen);
    assert_eq!(loaded.self_id, saved.self_id);
    assert_eq!(loaded.trusted, saved.trusted);
    assert_eq!(loaded.positions, saved.positions);
}

#[test]
fn state_file_from_v0_4_0_keeps_identity_and_settings_but_must_pair_again() {
    let (id, peer) = (Uuid::new_v4(), Uuid::new_v4());
    let path = std::env::temp_dir().join(format!("noborder-state-{}.json", Uuid::new_v4()));
    std::fs::write(
        &path,
        format!(
            r#"{{"self_id":"{id}","trusted_peers":["{peer}"],"receive_only":true,"auto_connect":true,
                "aliases":{{"{id}":"Desk"}},"layout_offsets":{{"{peer}":[1920.0,0.0]}}}}"#
        ),
    )
    .unwrap();
    let loaded = load_persisted_state(&path);
    std::fs::remove_file(&path).unwrap();
    std::fs::remove_file(path.with_extension("json.bak")).unwrap();

    assert_eq!(loaded.self_id, id);
    assert!(loaded.settings.receive_only && loaded.settings.auto_connect);
    assert!(loaded.settings.swap_cmd_ctrl && loaded.settings.switch_hotkeys);
    assert_eq!(loaded.settings.device_name, "Desk");
    assert_eq!(loaded.layout_offsets[&peer], (1920.0, 0.0));
    // v0.4.0 trusted a bare peer id, which anyone on the LAN could claim.
    assert!(loaded.trusted.is_empty());
}
