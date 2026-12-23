use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Bump on any wire-format change; peers with different versions refuse to pair.
pub const PROTOCOL_VERSION: u16 = 3;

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
    pub is_primary: bool,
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
        pin_hmac: [u8; 32],
    },
    PairResponse {
        accepted: bool,
        reason: Option<String>,
    },
    /// The sender takes control of the receiver; place the cursor at `(x, y)`.
    EnterScreen {
        from_peer: PeerId,
        x: f32,
        y: f32,
    },
    LeaveScreen,
    MouseButton {
        button: MouseBtn,
        pressed: bool,
    },
    KeyEvent {
        key: KeyCode,
        pressed: bool,
        modifiers: Modifiers,
        source_os: OsKind,
    },
    ClipboardText {
        text: String,
    },
    ClipboardImage {
        png: Vec<u8>,
    },
    /// The files of these finished transfers are what the sender has copied.
    ClipboardFiles {
        transfer_ids: Vec<Uuid>,
    },
    /// Starts a file transfer. Its chunks and `FileEnd` follow on the same stream.
    FileOffer {
        transfer_id: Uuid,
        filename: String,
        size: u64,
        /// Part of a clipboard copy, not a file the user sent explicitly.
        for_clipboard: bool,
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
}

impl ControlPacket {
    /// Clipboard and file payloads: large, and never allowed to delay input.
    pub fn is_bulk(&self) -> bool {
        matches!(
            self,
            Self::ClipboardText { .. }
                | Self::ClipboardImage { .. }
                | Self::ClipboardFiles { .. }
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
