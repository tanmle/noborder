use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use noborder_core::{ControlPacket, PeerId};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tracing::warn;
use uuid::Uuid;

pub const FILE_CHUNK_SIZE: usize = 256 * 1024;
/// Report progress about this often, not once per chunk.
const PROGRESS_STEP: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone, serde::Serialize)]
pub struct FileTransferProgress {
    pub transfer_id: Uuid,
    pub filename: String,
    pub total_bytes: u64,
    pub transferred_bytes: u64,
    pub incoming: bool,
    /// Part of a clipboard copy: not something to show as a download.
    pub for_clipboard: bool,
    pub completed: bool,
    pub saved_path: Option<String>,
    pub error: Option<String>,
}

/// A file being sent, read one chunk at a time so its size never matters.
pub struct OutgoingFile {
    transfer_id: Uuid,
    file: File,
    filename: String,
    size: u64,
    sent: u64,
    hasher: Option<Sha256>,
}

impl OutgoingFile {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Only files can be sent"));
        }
        Ok(Self {
            transfer_id: Uuid::new_v4(),
            file,
            filename: file_name(path, "file.bin"),
            size: metadata.len(),
            sent: 0,
            hasher: Some(Sha256::new()),
        })
    }

    pub fn transfer_id(&self) -> Uuid {
        self.transfer_id
    }

    pub fn offer(&self, for_clipboard: bool) -> ControlPacket {
        ControlPacket::FileOffer {
            transfer_id: self.transfer_id,
            filename: self.filename.clone(),
            size: self.size,
            for_clipboard,
        }
    }

    /// The next chunk, then the closing `FileEnd`, then `None`.
    pub fn next_packet(&mut self) -> io::Result<Option<ControlPacket>> {
        let Some(hasher) = self.hasher.as_mut() else {
            return Ok(None);
        };
        let mut data = vec![0; FILE_CHUNK_SIZE];
        let mut filled = 0;
        while filled < data.len() {
            match self.file.read(&mut data[filled..])? {
                0 => break,
                n => filled += n,
            }
        }
        if filled == 0 {
            let sha256 = self.hasher.take().map(|h| h.finalize().into()).unwrap_or_default();
            return Ok(Some(ControlPacket::FileEnd {
                transfer_id: self.transfer_id,
                sha256,
            }));
        }
        data.truncate(filled);
        hasher.update(&data);
        self.sent += filled as u64;
        Ok(Some(ControlPacket::FileChunk {
            transfer_id: self.transfer_id,
            data,
        }))
    }

    pub fn progress(&self, error: Option<String>) -> FileTransferProgress {
        FileTransferProgress {
            transfer_id: self.transfer_id,
            filename: self.filename.clone(),
            total_bytes: self.size,
            transferred_bytes: self.sent,
            incoming: false,
            for_clipboard: false,
            completed: self.hasher.is_none() || error.is_some(),
            saved_path: None,
            error,
        }
    }
}

struct Incoming {
    from: PeerId,
    filename: String,
    size: u64,
    received: u64,
    reported: u64,
    hasher: Sha256,
    file: File,
    part_path: PathBuf,
    for_clipboard: bool,
}

/// Writes incoming files straight to disk, then verifies and renames them.
pub struct FileReceiver {
    download_dir: PathBuf,
    /// Files received as someone's clipboard, kept apart from real downloads.
    clipboard_dir: PathBuf,
    incoming: Mutex<HashMap<Uuid, Incoming>>,
    clipboard_files: Mutex<HashMap<Uuid, PathBuf>>,
}

impl FileReceiver {
    /// `clipboard_dir` is ours alone and is emptied here: whatever it holds
    /// belongs to a clipboard from a previous run.
    pub fn new(download_dir: PathBuf, clipboard_dir: PathBuf) -> Self {
        let _ = std::fs::remove_dir_all(&clipboard_dir);
        Self {
            download_dir,
            clipboard_dir,
            incoming: Mutex::new(HashMap::new()),
            clipboard_files: Mutex::new(HashMap::new()),
        }
    }

    pub fn offer(
        &self,
        from: PeerId,
        transfer_id: Uuid,
        filename: &str,
        size: u64,
        for_clipboard: bool,
    ) -> io::Result<()> {
        let dir = self.target_dir(transfer_id, for_clipboard);
        std::fs::create_dir_all(&dir)?;
        let part_path = dir.join(format!("{transfer_id}.part"));
        let file = File::create(&part_path)?;
        self.incoming.lock().insert(
            transfer_id,
            Incoming {
                from,
                // The sender's name is untrusted: keep only its last component.
                filename: file_name(Path::new(filename), "received.bin"),
                size,
                received: 0,
                reported: 0,
                hasher: Sha256::new(),
                file,
                part_path,
                for_clipboard,
            },
        );
        Ok(())
    }

    /// Returns progress worth showing, which is not every chunk.
    pub fn chunk(&self, transfer_id: Uuid, data: &[u8]) -> Option<FileTransferProgress> {
        let mut incoming = self.incoming.lock();
        let entry = incoming.get_mut(&transfer_id)?;
        let failure = if entry.received + data.len() as u64 > entry.size {
            Some("Sender sent more data than it announced".to_string())
        } else {
            entry.file.write_all(data).err().map(|e| e.to_string())
        };
        if let Some(error) = failure {
            let entry = incoming.remove(&transfer_id)?;
            return Some(entry.fail(transfer_id, error));
        }
        entry.hasher.update(data);
        entry.received += data.len() as u64;
        if entry.for_clipboard || entry.received - entry.reported < PROGRESS_STEP {
            return None;
        }
        entry.reported = entry.received;
        Some(entry.progress(transfer_id))
    }

    pub fn end(&self, transfer_id: Uuid, sha256: [u8; 32]) -> Option<FileTransferProgress> {
        let entry = self.incoming.lock().remove(&transfer_id)?;
        let actual: [u8; 32] = entry.hasher.clone().finalize().into();
        if actual != sha256 || entry.received != entry.size {
            return Some(entry.fail(transfer_id, "File arrived damaged".into()));
        }
        let dir = self.target_dir(transfer_id, entry.for_clipboard);
        let target = unused_path(&dir, &entry.filename);
        let mut progress = entry.progress(transfer_id);
        progress.completed = true;
        drop(entry.file);
        match std::fs::rename(&entry.part_path, &target) {
            Ok(()) => {
                progress.saved_path = Some(target.to_string_lossy().into_owned());
                if entry.for_clipboard {
                    self.clipboard_files.lock().insert(transfer_id, target);
                }
            }
            Err(e) => {
                let _ = std::fs::remove_file(&entry.part_path);
                progress.error = Some(e.to_string());
            }
        }
        Some(progress)
    }

    /// Paths of finished clipboard transfers, in the order asked for.
    pub fn take_clipboard_files(&self, transfer_ids: &[Uuid]) -> Vec<PathBuf> {
        let mut files = self.clipboard_files.lock();
        transfer_ids.iter().filter_map(|id| files.remove(id)).collect()
    }

    /// Drops half-received files from a peer that went away.
    pub fn abort_from(&self, peer: PeerId) -> Vec<FileTransferProgress> {
        let mut incoming = self.incoming.lock();
        let ids: Vec<Uuid> = incoming
            .iter()
            .filter(|(_, entry)| entry.from == peer)
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .filter_map(|id| Some(incoming.remove(&id)?.fail(id, "Disconnected".into())))
            .collect()
    }

    fn target_dir(&self, transfer_id: Uuid, for_clipboard: bool) -> PathBuf {
        if for_clipboard {
            // One folder per file, so a pasted file keeps its original name.
            self.clipboard_dir.join(transfer_id.to_string())
        } else {
            self.download_dir.clone()
        }
    }
}

impl Incoming {
    fn progress(&self, transfer_id: Uuid) -> FileTransferProgress {
        FileTransferProgress {
            transfer_id,
            filename: self.filename.clone(),
            total_bytes: self.size,
            transferred_bytes: self.received,
            incoming: true,
            for_clipboard: self.for_clipboard,
            completed: false,
            saved_path: None,
            error: None,
        }
    }

    fn fail(self, transfer_id: Uuid, error: String) -> FileTransferProgress {
        warn!("Receiving {} failed: {}", self.filename, error);
        let mut progress = self.progress(transfer_id);
        progress.completed = true;
        progress.error = Some(error);
        drop(self.file);
        let _ = std::fs::remove_file(&self.part_path);
        progress
    }
}

fn file_name(path: &Path, fallback: &str) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(fallback)
        .to_string()
}

/// `name`, or `name (1)`, `name (2)`... so nothing already there is overwritten.
fn unused_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, format!(".{extension}")),
        _ => (name, String::new()),
    };
    (1..)
        .map(|n| dir.join(format!("{stem} ({n}){extension}")))
        .find(|path| !path.exists())
        .expect("an unused file name exists")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        root: PathBuf,
        receiver: FileReceiver,
        peer: PeerId,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("noborder-files-{}", Uuid::new_v4()));
            std::fs::create_dir_all(root.join("src")).unwrap();
            let receiver = FileReceiver::new(root.join("downloads"), root.join("clipboard"));
            Self { root, receiver, peer: PeerId::new() }
        }

        fn source(&self, name: &str, content: &[u8]) -> PathBuf {
            let path = self.root.join("src").join(name);
            std::fs::write(&path, content).unwrap();
            path
        }

        /// Sends `path` through the receiver, optionally corrupting the data on the way.
        fn transfer(&self, path: &Path, for_clipboard: bool, corrupt: bool) -> FileTransferProgress {
            let mut outgoing = OutgoingFile::open(path).unwrap();
            let ControlPacket::FileOffer { transfer_id, filename, size, .. } = outgoing.offer(for_clipboard) else {
                unreachable!()
            };
            self.receiver.offer(self.peer, transfer_id, &filename, size, for_clipboard).unwrap();
            let mut last = None;
            while let Some(packet) = outgoing.next_packet().unwrap() {
                match packet {
                    ControlPacket::FileChunk { mut data, .. } => {
                        if corrupt {
                            data[0] ^= 1;
                        }
                        self.receiver.chunk(transfer_id, &data);
                    }
                    ControlPacket::FileEnd { sha256, .. } => last = self.receiver.end(transfer_id, sha256),
                    other => panic!("unexpected {other:?}"),
                }
            }
            last.unwrap()
        }

        fn downloads(&self) -> Vec<String> {
            let mut names: Vec<_> = std::fs::read_dir(self.root.join("downloads"))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn content(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 % 251) as u8).collect()
    }

    #[test]
    fn multi_chunk_file_arrives_intact() {
        let fx = Fixture::new();
        let data = content(FILE_CHUNK_SIZE * 2 + 12345);
        let done = fx.transfer(&fx.source("video.bin", &data), false, false);
        assert!(done.completed && done.error.is_none());
        assert_eq!(done.transferred_bytes, data.len() as u64);
        assert_eq!(std::fs::read(done.saved_path.unwrap()).unwrap(), data);
        assert_eq!(fx.downloads(), ["video.bin"]);
    }

    #[test]
    fn empty_file_arrives() {
        let fx = Fixture::new();
        let done = fx.transfer(&fx.source("empty.txt", b""), false, false);
        assert_eq!(std::fs::read(done.saved_path.unwrap()).unwrap(), b"");
    }

    #[test]
    fn damaged_file_is_discarded() {
        let fx = Fixture::new();
        let done = fx.transfer(&fx.source("doc.txt", &content(5000)), false, true);
        assert!(done.completed && done.saved_path.is_none());
        assert_eq!(done.error.as_deref(), Some("File arrived damaged"));
        assert!(fx.downloads().is_empty());
    }

    #[test]
    fn existing_files_are_never_overwritten() {
        let fx = Fixture::new();
        let source = fx.source("notes.tar.gz", b"new");
        for _ in 0..3 {
            fx.transfer(&source, false, false);
        }
        assert_eq!(fx.downloads(), ["notes.tar (1).gz", "notes.tar (2).gz", "notes.tar.gz"]);
    }

    #[test]
    fn sender_cannot_choose_where_the_file_lands() {
        let fx = Fixture::new();
        let id = Uuid::new_v4();
        fx.receiver.offer(fx.peer, id, "../../outside/evil.txt", 2, false).unwrap();
        fx.receiver.chunk(id, b"hi");
        let done = fx.receiver.end(id, Sha256::digest(b"hi").into()).unwrap();
        assert_eq!(PathBuf::from(done.saved_path.unwrap()), fx.root.join("downloads").join("evil.txt"));
    }

    #[test]
    fn sender_cannot_send_more_than_it_announced() {
        let fx = Fixture::new();
        let id = Uuid::new_v4();
        fx.receiver.offer(fx.peer, id, "small.txt", 2, false).unwrap();
        let failed = fx.receiver.chunk(id, b"way too much").unwrap();
        assert!(failed.error.is_some());
        assert!(fx.downloads().is_empty());
    }

    #[test]
    fn clipboard_files_keep_their_names_and_stay_out_of_downloads() {
        let fx = Fixture::new();
        let source = fx.source("photo.png", b"pixels");
        let first = fx.transfer(&source, true, false);
        let second = fx.transfer(&source, true, false);
        let files = fx.receiver.take_clipboard_files(&[first.transfer_id, second.transfer_id]);
        assert_eq!(files.len(), 2);
        assert!(files.iter().all(|f| f.file_name().unwrap() == "photo.png" && f.starts_with(fx.root.join("clipboard"))));
        assert!(!fx.root.join("downloads").exists());
        assert!(fx.receiver.take_clipboard_files(&[first.transfer_id]).is_empty());
    }

    #[test]
    fn half_received_files_are_removed_when_the_peer_leaves() {
        let fx = Fixture::new();
        let id = Uuid::new_v4();
        fx.receiver.offer(fx.peer, id, "big.iso", 1_000_000, false).unwrap();
        fx.receiver.chunk(id, &content(1000));
        assert_eq!(fx.downloads().len(), 1);
        let aborted = fx.receiver.abort_from(fx.peer);
        assert_eq!(aborted.len(), 1);
        assert!(fx.downloads().is_empty());
    }
}
