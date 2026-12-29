use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Bump on any wire-format change; peers with different versions refuse to pair.
pub const PROTOCOL_VERSION: u16 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PeerId(pub Uuid);

impl PeerId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for PeerId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OsKind {
    Windows,
    MacOS,
    Linux,
}

impl OsKind {
    pub fn current() -> Self {
        #[cfg(target_os = "windows")]
        return Self::Windows;
        #[cfg(target_os = "macos")]
        return Self::MacOS;
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        return Self::Linux;
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub id: u32,
    pub name: String,
    /// Logical X position in OS virtual screen space.
    pub x: f32,
    /// Logical Y position in OS virtual screen space.
    pub y: f32,
    /// Logical width (pixels / scale_factor).
    pub width: f32,
    /// Logical height (pixels / scale_factor).
    pub height: f32,
    /// DPI scale factor (e.g. 1.0, 1.5, 2.0).
    pub scale_factor: f32,
    /// Diagonal of the panel in millimetres, or 0 when the OS doesn't know it.
    #[serde(default)]
    pub diagonal_mm: f32,
    pub is_primary: bool,
}

/// Canvas units per inch. A 96 dpi screen has one unit per pixel.
const UNITS_PER_INCH: f32 = 96.0;
const MM_PER_INCH: f32 = 25.4;

impl DisplayInfo {
    /// Size of one OS pixel on the shared canvas, which has physical size.
    pub fn unit_scale(&self) -> f32 {
        let pixels = self.width.hypot(self.height);
        let dpi = pixels / (self.diagonal_mm / MM_PER_INCH);
        // Projectors, virtual machines and some TVs report nonsense.
        if (35.0..=400.0).contains(&dpi) {
            return UNITS_PER_INCH / dpi;
        }
        1.0 / self.scale_factor.clamp(1.0, 4.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseBtn {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
}

/// Platform-independent key codes modeled after USB HID / DOM KeyboardEvent codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum KeyCode {
    // Letters
    KeyA, KeyB, KeyC, KeyD, KeyE, KeyF, KeyG, KeyH, KeyI, KeyJ, KeyK, KeyL, KeyM,
    KeyN, KeyO, KeyP, KeyQ, KeyR, KeyS, KeyT, KeyU, KeyV, KeyW, KeyX, KeyY, KeyZ,
    // Digits
    Digit0, Digit1, Digit2, Digit3, Digit4, Digit5, Digit6, Digit7, Digit8, Digit9,
    // Function keys
    F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12,
    // Control & Editing
    Escape, Tab, CapsLock, Space, Enter, Backspace, Delete, Insert,
    Home, End, PageUp, PageDown,
    ArrowUp, ArrowDown, ArrowLeft, ArrowRight,
    // Modifiers
    ShiftLeft, ShiftRight,
    ControlLeft, ControlRight,
    AltLeft, AltRight,
    MetaLeft, MetaRight,
    // Punctuation
    Minus, Equal, BracketLeft, BracketRight, Backslash,
    Semicolon, Quote, Backquote, Comma, Period, Slash,
    // Numpad
    Numpad0, Numpad1, Numpad2, Numpad3, Numpad4,
    Numpad5, Numpad6, Numpad7, Numpad8, Numpad9,
    NumpadAdd, NumpadSubtract, NumpadMultiply, NumpadDivide, NumpadEnter, NumpadDecimal,
    // Media / System
    VolumeUp, VolumeDown, VolumeMute, MediaPlayPause, MediaNext, MediaPrev,
    PrintScreen, ScrollLock, Pause,
    Unknown(u32),
}

/// Fast unreliable datagrams (QUIC datagram) for ultra-low-latency pointer & scroll.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DatagramPacket {
    /// Absolute cursor position in the receiver's OS coordinates. Idempotent,
    /// so a lost or reordered datagram can never make the cursor drift.
    MouseMoveAbs {
        seq: u32,
        x: f32,
        y: f32,
    },
    MouseScroll {
        seq: u32,
        dx: f32,
        dy: f32,
        is_pixel: bool,
    },
    /// Sent while controlling the receiver, which answers at once with `Pong`.
    /// Silence means it is gone, long before the connection itself times out.
    Ping,
    Pong,
}

/// How a connecting machine asks to be let in.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PairAuth {
    /// Already paired: the certificate is all the proof needed.
    Reconnect,
    /// Opening message of a SPAKE2 exchange over the listener's PIN.
    Pin { message: Vec<u8> },
    /// Both users compare a code. Commits to the nonce revealed later.
    Approval { commitment: [u8; 32] },
}

/// Reliable ordered messages (QUIC stream) for handshake, keys, clicks, clipboard & files.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ControlPacket {
    Hello {
        peer_id: PeerId,
        name: String,
        os: OsKind,
        displays: Vec<DisplayInfo>,
        protocol_version: u16,
    },
    PairRequest {
        peer_id: PeerId,
        name: String,
        os: OsKind,
        auth: PairAuth,
    },
    PairResponse {
        accepted: bool,
        reason: Option<String>,
        /// With a PIN: shows that the listener knows it too. Keep this last, so
        /// older versions can still read the reason they were refused.
        proof: Option<[u8; 32]>,
    },
    /// The sender takes control of the receiver; place the cursor at `(x, y)`.
    EnterScreen {
        from_peer: PeerId,
        x: f32,
        y: f32,
    },
    LeaveScreen,
    /// Carries its own position: the motion before it may still be on its way,
    /// or lost.
    MouseButton {
        seq: u32,
        button: MouseBtn,
        pressed: bool,
        x: f32,
        y: f32,
    },
    KeyEvent {
        key: KeyCode,
        pressed: bool,
        modifiers: Modifiers,
        source_os: OsKind,
    },
    ClipboardText {
        text: String,
        html: Option<String>,
        rtf: Option<Vec<u8>>,
    },
    ClipboardImage {
        png: Vec<u8>,
    },
    /// Closes `batch`: everything in it was sent, and these are its top-level
    /// files and folders, which is what the sender has copied.
    ClipboardFiles {
        batch: Uuid,
        roots: Vec<String>,
        /// Every folder in the batch, so that empty ones arrive too.
        folders: Vec<String>,
        file_count: u32,
    },
    /// The sender copied something it did not bring along, and why.
    ClipboardSkipped {
        reason: String,
    },
    /// Starts a file transfer. Its chunks and `FileEnd` follow on the same stream.
    FileOffer {
        transfer_id: Uuid,
        /// For a clipboard file, its path inside the batch, separated by `/`.
        filename: String,
        size: u64,
        /// Set when this is part of a clipboard copy, not a file the user sent.
        clipboard_batch: Option<Uuid>,
    },
    FileChunk {
        transfer_id: Uuid,
        data: Vec<u8>,
    },
    FileEnd {
        transfer_id: Uuid,
        sha256: [u8; 32],
    },
    /// Screen arrangement sync: `(dx, dy)` is the receiver's offset relative to
    /// the sender in the sender's canvas.
    LayoutSync {
        dx: f32,
        dy: f32,
    },
    /// The sender's monitors changed while connected.
    DisplaysChanged {
        displays: Vec<DisplayInfo>,
    },
    /// Listener's half of the pairing exchange: its SPAKE2 message, or its nonce.
    PairChallenge {
        data: Vec<u8>,
    },
    /// Connecting side's answer: its PIN proof, or the nonce it committed to.
    PairAnswer {
        data: [u8; 32],
    },
    /// The user of the connecting machine says the codes match.
    PairConfirmed,
    /// Whether AI agents running on the receiver may use the sender.
    AgentAccess {
        allowed: bool,
    },
    /// An AI agent on the sender wants this done on the receiver.
    AgentRequest {
        id: Uuid,
        action: AgentAction,
    },
    AgentResponse {
        id: Uuid,
        result: Result<AgentReply, String>,
    },
    /// The receiver of a file it was sent has stored and checked it, or why not.
    /// v0.6.0 does not know this one, so it only ever travels on a bulk stream.
    FileReceipt {
        transfer_id: Uuid,
        error: Option<String>,
    },
}

/// A position on a screenshot of one display (counted from 0).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AgentPoint {
    pub display: u32,
    pub x: f32,
    pub y: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentAction {
    Screenshot { display: u32 },
    MovePointer { to: AgentPoint },
    Click { at: AgentPoint, button: MouseBtn, count: u8 },
    Drag { from: AgentPoint, to: AgentPoint },
    Scroll { at: AgentPoint, dx: f32, dy: f32 },
    TypeText { text: String },
    /// Pressed together, in this order.
    PressKeys { keys: Vec<KeyCode> },
    ReadClipboard,
    WriteClipboard { text: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentReply {
    Done,
    Screenshot { png: Vec<u8>, width: u32, height: u32 },
    Clipboard { text: Option<String> },
}

/// Long edge of the screenshots agents get. Larger ones cost more to look at
/// without being any easier to read for them.
const SCREENSHOT_EDGE: f32 = 1568.0;

/// Size of an agent's screenshot of `display`. Agents answer with positions on
/// that screenshot, so both directions have to agree on it.
pub fn screenshot_size(display: &DisplayInfo) -> (u32, u32) {
    let shrink = (SCREENSHOT_EDGE / display.width.max(display.height).max(1.0)).min(1.0);
    let side = |length: f32| ((length * shrink).round() as u32).max(1);
    (side(display.width), side(display.height))
}

/// Where a position on that screenshot is, in the machine's OS coordinates.
pub fn screenshot_to_os(display: &DisplayInfo, x: f32, y: f32) -> Option<(f32, f32)> {
    let (width, height) = screenshot_size(display);
    let (width, height) = (width as f32, height as f32);
    if !(0.0..=width).contains(&x) || !(0.0..=height).contains(&y) {
        return None;
    }
    Some((
        display.x + (x * display.width / width).min(display.width - 1.0),
        display.y + (y * display.height / height).min(display.height - 1.0),
    ))
}

impl ControlPacket {
    /// Clipboard and file payloads: large, and never allowed to delay input.
    pub fn is_bulk(&self) -> bool {
        matches!(
            self,
            Self::ClipboardText { .. }
                | Self::ClipboardImage { .. }
                | Self::ClipboardFiles { .. }
                | Self::ClipboardSkipped { .. }
                | Self::FileReceipt { .. }
                | Self::AgentRequest { .. }
                | Self::AgentResponse { .. }
                | Self::FileOffer { .. }
                | Self::FileChunk { .. }
                | Self::FileEnd { .. }
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScreenEdge {
    Left,
    Right,
    Top,
    Bottom,
}

impl ScreenEdge {
    pub fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
        }
    }
}

pub fn encode_datagram(pkt: &DatagramPacket) -> Result<Vec<u8>, bincode::Error> {
    bincode::serialize(pkt)
}

pub fn decode_datagram(bytes: &[u8]) -> Result<DatagramPacket, bincode::Error> {
    bincode::deserialize(bytes)
}

pub fn encode_control(pkt: &ControlPacket) -> Result<Vec<u8>, bincode::Error> {
    bincode::serialize(pkt)
}

pub fn decode_control(bytes: &[u8]) -> Result<ControlPacket, bincode::Error> {
    bincode::deserialize(bytes)
}
