use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use arboard::{Clipboard, ImageData};
use noborder_core::ControlPacket;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tracing::{debug, warn};
use uuid::Uuid;

const FILE_CHUNK_SIZE: usize = 256 * 1024; // 256 KB per QUIC frame

#[derive(Debug, Clone)]
pub enum ClipboardEvent {
    TextChanged(String),
    ImageChanged {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct FileTransferProgress {
    pub transfer_id: Uuid,
    pub filename: String,
    pub total_bytes: u64,
    pub transferred_bytes: u64,
    pub completed: bool,
    pub saved_path: Option<String>,
}

pub struct ClipboardManager {
    last_hash: Arc<Mutex<String>>,
    seq: AtomicU64,
}

impl ClipboardManager {
    pub fn new() -> Self {
        Self {
            last_hash: Arc::new(Mutex::new(String::new())),
            seq: AtomicU64::new(1),
        }
    }

    pub fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::Relaxed)
    }

    pub fn start_watcher(&self, tx: mpsc::UnboundedSender<ClipboardEvent>) {
        let last_hash = Arc::clone(&self.last_hash);
        std::thread::Builder::new()
            .name("noborder-clipboard".into())
            .spawn(move || {
                let Ok(mut cb) = Clipboard::new() else {
                    warn!("Clipboard unavailable on this session");
                    return;
                };
                loop {
                    std::thread::sleep(Duration::from_millis(350));
                    if let Ok(text) = cb.get_text() {
                        if !text.is_empty() {
                            let hash = sha256_hex(text.as_bytes());
                            let mut guard = last_hash.lock();
                            if *guard != hash {
                                *guard = hash;
                                drop(guard);
                                let _ = tx.send(ClipboardEvent::TextChanged(text));
                                continue;
                            }
                        }
                    }
                    if let Ok(img) = cb.get_image() {
                        let hash = sha256_hex(&img.bytes);
                        let mut guard = last_hash.lock();
                        if *guard != hash {
                            *guard = hash;
                            drop(guard);
                            let _ = tx.send(ClipboardEvent::ImageChanged {
                                width: img.width as u32,
                                height: img.height as u32,
                                rgba: img.bytes.into_owned(),
                            });
                        }
                    }
                }
            })
            .ok();
    }

    pub fn set_remote_text(&self, text: &str) -> Result<()> {
        let hash = sha256_hex(text.as_bytes());
        *self.last_hash.lock() = hash;
        let mut cb = Clipboard::new()?;
        cb.set_text(text.to_string())?;
        Ok(())
    }

    pub fn set_remote_image(&self, width: u32, height: u32, rgba: Vec<u8>) -> Result<()> {
        let hash = sha256_hex(&rgba);
        *self.last_hash.lock() = hash;
        let mut cb = Clipboard::new()?;
        cb.set_image(ImageData {
            width: width as usize,
            height: height as usize,
            bytes: rgba.into(),
        })?;
        Ok(())
    }
}

impl Default for ClipboardManager {
    fn default() -> Self {
        Self::new()
    }
}

struct IncomingFile {
    filename: String,
    total_size: u64,
    expected_sha256: [u8; 32],
    received: u64,
    buffer: Vec<u8>,
}

pub struct FileTransferManager {
    download_dir: PathBuf,
    incoming: Mutex<HashMap<Uuid, IncomingFile>>,
}

impl FileTransferManager {
    pub fn new(download_dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&download_dir);
        Self {
            download_dir,
            incoming: Mutex::new(HashMap::new()),
        }
    }

    pub fn prepare_outgoing(&self, path: &Path) -> Result<Vec<ControlPacket>> {
        let data = std::fs::read(path)?;
        let filename = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file.bin")
            .to_string();
        let transfer_id = Uuid::new_v4();
        let size = data.len() as u64;
        let sha256: [u8; 32] = Sha256::digest(&data).into();

        let mut packets = Vec::new();
        packets.push(ControlPacket::FileOffer {
            transfer_id,
            filename,
            size,
            sha256,
        });

        let total_chunks = (data.len() + FILE_CHUNK_SIZE - 1) / FILE_CHUNK_SIZE.max(1);
        for (idx, chunk) in data.chunks(FILE_CHUNK_SIZE).enumerate() {
            packets.push(ControlPacket::FileChunk {
                transfer_id,
                offset: (idx * FILE_CHUNK_SIZE) as u64,
                data: chunk.to_vec(),
                is_last: idx + 1 == total_chunks,
            });
        }

        if data.is_empty() {
            packets.push(ControlPacket::FileChunk {
                transfer_id,
                offset: 0,
                data: Vec::new(),
                is_last: true,
            });
        }

        Ok(packets)
    }

    pub fn handle_offer(
        &self,
        transfer_id: Uuid,
        filename: String,
        size: u64,
        sha256: [u8; 32],
    ) {
        let safe_name = Path::new(&filename)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("received.bin")
            .to_string();
        self.incoming.lock().insert(
            transfer_id,
            IncomingFile {
                filename: safe_name,
                total_size: size,
                expected_sha256: sha256,
                received: 0,
                buffer: Vec::with_capacity(size.min(16 * 1024 * 1024) as usize),
            },
        );
    }

    pub fn handle_chunk(
        &self,
        transfer_id: Uuid,
        data: &[u8],
        is_last: bool,
    ) -> Option<FileTransferProgress> {
        let mut map = self.incoming.lock();
        let entry = map.get_mut(&transfer_id)?;
        entry.buffer.extend_from_slice(data);
        entry.received += data.len() as u64;

        let mut saved_path = None;
        if is_last {
            let actual: [u8; 32] = Sha256::digest(&entry.buffer).into();
            if actual == entry.expected_sha256 {
                let target = self.download_dir.join(&entry.filename);
                if std::fs::write(&target, &entry.buffer).is_ok() {
                    debug!("Saved transferred file to {:?}", target);
                    saved_path = Some(target.to_string_lossy().to_string());
                }
            } else {
                warn!("SHA-256 mismatch for file {}", entry.filename);
            }
        }

        let progress = FileTransferProgress {
            transfer_id,
            filename: entry.filename.clone(),
            total_bytes: entry.total_size,
            transferred_bytes: entry.received,
            completed: is_last,
            saved_path,
        };

        if is_last {
            map.remove(&transfer_id);
        }
        Some(progress)
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
