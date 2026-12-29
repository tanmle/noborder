use std::collections::{HashMap, VecDeque};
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
/// Copied files travel with the pointer up to these limits.
const MAX_BATCH_FILES: usize = 5000;
const MAX_BATCH_BYTES: u64 = 500 * 1024 * 1024;
/// Received clipboards kept on disk: an older one may still be being pasted.
const BATCHES_KEPT: usize = 3;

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

    pub fn offer(&self) -> ControlPacket {
        ControlPacket::FileOffer {
            transfer_id: self.transfer_id,
            filename: self.filename.clone(),
            size: self.size,
            clipboard_batch: None,
        }
    }

    /// Offers it as `path` inside a clipboard batch.
    pub fn offer_in_batch(&self, batch: Uuid, path: String) -> ControlPacket {
        ControlPacket::FileOffer {
            transfer_id: self.transfer_id,
            filename: path,
            size: self.size,
            clipboard_batch: Some(batch),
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

/// Everything behind a copied set of files and folders.
#[derive(Debug, Default, PartialEq)]
pub struct ClipboardBatch {
    /// Top-level names, unique even if the originals came from different folders.
    pub roots: Vec<String>,
    pub folders: Vec<String>,
    /// Where each file is, and its `/`-separated path inside the batch.
    pub files: Vec<(PathBuf, String)>,
}

impl ClipboardBatch {
    /// Fails, with a reason to show the user, when it is too much to bring along.
    pub fn collect(paths: &[PathBuf]) -> Result<Self, String> {
        let mut batch = Self::default();
        let mut bytes = 0;
        let mut waiting = Vec::new();
        for path in paths {
            let name = file_name(path, "file");
            let root = unused_name(&name, |n| batch.roots.iter().any(|r| r.eq_ignore_ascii_case(n)));
            batch.roots.push(root.clone());
            waiting.push((path.clone(), root, true));
        }
        while let Some((path, inside, is_root)) = waiting.pop() {
            let unreadable = |e: io::Error| format!("{} could not be read: {e}", path.display());
            // Links inside a folder are left out: they can point anywhere, or in circles.
            let metadata = if is_root { path.metadata() } else { path.symlink_metadata() };
            let metadata = metadata.map_err(unreadable)?;
            if metadata.is_dir() {
                for entry in std::fs::read_dir(&path).map_err(unreadable)? {
                    let entry = entry.map_err(unreadable)?;
                    let Ok(name) = entry.file_name().into_string() else { continue };
                    waiting.push((entry.path(), format!("{inside}/{name}"), false));
                }
                batch.folders.push(inside);
            } else if metadata.is_file() {
                bytes += metadata.len();
                batch.files.push((path, inside));
            }
            if bytes > MAX_BATCH_BYTES {
                return Err(format!(
                    "The copied files are larger than {} MB, so they stayed behind. Drop them on the device in NoBorder instead",
                    MAX_BATCH_BYTES / 1024 / 1024
                ));
            }
            if batch.files.len() + batch.folders.len() > MAX_BATCH_FILES {
                return Err(format!("More than {MAX_BATCH_FILES} files were copied, so they stayed behind"));
            }
        }
        Ok(batch)
    }
}

/// A path from another machine, or `None` if it could leave its folder or
/// mean something special to this system.
fn safe_relative(path: &str) -> Option<PathBuf> {
    let mut safe = PathBuf::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." || part == ".." || part.contains(['\\', '\0']) {
            return None;
        }
        safe.push(local_name(part));
    }
    Some(safe)
}

/// macOS allows names that Windows does not.
#[cfg(target_os = "windows")]
fn local_name(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| if c.is_control() || r#"<>:"|?*"#.contains(c) { '_' } else { c })
        .collect();
    let trimmed = name.trim_end_matches(['.', ' ']);
    let stem = trimmed.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let numbered = |prefix: &str| {
        stem.strip_prefix(prefix).is_some_and(|n| n.chars().count() == 1 && !n.starts_with('0'))
    };
    let is_device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") || numbered("COM") || numbered("LPT");
    if trimmed.is_empty() || is_device {
        return format!("_{trimmed}");
    }
    trimmed.to_string()
}

#[cfg(not(target_os = "windows"))]
fn local_name(name: &str) -> String {
    name.to_string()
}

struct Batch {
    from: PeerId,
    bytes: u64,
    offered: usize,
    finished: u32,
}

#[derive(Default)]
struct Batches {
    open: HashMap<Uuid, Batch>,
    done: VecDeque<Uuid>,
    /// Replaced by a newer copy. Packets of theirs may still be on the way.
    dropped: VecDeque<Uuid>,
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
    /// Which clipboard batch it belongs to, and where it goes in there.
    batch: Option<(Uuid, PathBuf)>,
}

/// Writes incoming files straight to disk, then verifies and renames them.
pub struct FileReceiver {
    download_dir: PathBuf,
    /// Files received as someone's clipboard, kept apart from real downloads.
    clipboard_dir: PathBuf,
    incoming: Mutex<HashMap<Uuid, Incoming>>,
    batches: Mutex<Batches>,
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
            batches: Mutex::new(Batches::default()),
        }
    }

    pub fn offer(
        &self,
        from: PeerId,
        transfer_id: Uuid,
        filename: &str,
        size: u64,
        clipboard_batch: Option<Uuid>,
    ) -> io::Result<()> {
        let refuse = |why: &str| Err(io::Error::new(io::ErrorKind::InvalidInput, why.to_string()));
        let (dir, batch) = match clipboard_batch {
            None => (self.download_dir.clone(), None),
            Some(id) => {
                if self.batches.lock().dropped.contains(&id) {
                    return refuse("Replaced by a newer copy");
                }
                let Some(path) = safe_relative(filename) else {
                    return refuse("Unsafe file name");
                };
                self.discard_batches(|other, batch| *other != id && batch.from == from);
                let mut batches = self.batches.lock();
                let batch = batches.open.entry(id).or_insert(Batch { from, bytes: 0, offered: 0, finished: 0 });
                batch.bytes = batch.bytes.saturating_add(size);
                batch.offered += 1;
                if batch.from != from || batch.bytes > MAX_BATCH_BYTES || batch.offered > MAX_BATCH_FILES {
                    return refuse("Too much for a clipboard");
                }
                (self.batch_dir(id), Some((id, path)))
            }
        };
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
                batch,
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
        if entry.batch.is_some() || entry.received - entry.reported < PROGRESS_STEP {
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
        let mut progress = entry.progress(transfer_id);
        progress.completed = true;
        drop(entry.file);
        let moved = match &entry.batch {
            None => {
                let target = unused_path(&self.download_dir, &entry.filename);
                std::fs::rename(&entry.part_path, &target).map(|()| target)
            }
            Some((id, path)) => {
                let target = self.batch_dir(*id).join(path);
                target
                    .parent()
                    .map_or(Ok(()), std::fs::create_dir_all)
                    .and_then(|()| std::fs::rename(&entry.part_path, &target))
                    .map(|()| target)
            }
        };
        match moved {
            Ok(target) => {
                progress.saved_path = Some(target.to_string_lossy().into_owned());
                if let Some((id, _)) = &entry.batch {
                    if let Some(batch) = self.batches.lock().open.get_mut(id) {
                        batch.finished += 1;
                    }
                }
            }
            Err(e) => {
                let _ = std::fs::remove_file(&entry.part_path);
                progress.error = Some(e.to_string());
            }
        }
        Some(progress)
    }

    /// Closes a clipboard batch and returns what to put on the clipboard, or
    /// `None` if any part of it is missing: half a folder is worse than none.
    pub fn finish_batch(
        &self,
        from: PeerId,
        id: Uuid,
        roots: &[String],
        folders: &[String],
        file_count: u32,
    ) -> Option<Vec<PathBuf>> {
        let batch = self.batches.lock().open.remove(&id);
        // A batch of empty folders has no files to open it.
        let batch = batch.unwrap_or(Batch { from, bytes: 0, offered: 0, finished: 0 });
        let dir = self.batch_dir(id);
        let result = (|| {
            if batch.from != from || batch.finished != file_count || folders.len() > MAX_BATCH_FILES {
                return None;
            }
            for folder in folders {
                std::fs::create_dir_all(dir.join(safe_relative(folder)?)).ok()?;
            }
            let paths: Vec<PathBuf> =
                roots.iter().map(|root| Some(dir.join(safe_relative(root)?))).collect::<Option<_>>()?;
            (!paths.is_empty() && paths.iter().all(|p| p.exists())).then_some(paths)
        })();
        if result.is_none() {
            warn!("Copied files arrived incomplete");
            let _ = std::fs::remove_dir_all(&dir);
            return None;
        }
        let mut batches = self.batches.lock();
        batches.done.push_back(id);
        while batches.done.len() > BATCHES_KEPT {
            if let Some(old) = batches.done.pop_front() {
                let _ = std::fs::remove_dir_all(self.batch_dir(old));
            }
        }
        result
    }

    /// Forgets unfinished batches, with whatever part of them had arrived.
    fn discard_batches(&self, which: impl Fn(&Uuid, &Batch) -> bool) {
        let ids: Vec<Uuid> = {
            let mut batches = self.batches.lock();
            let ids: Vec<Uuid> = batches.open.iter().filter(|(id, b)| which(id, b)).map(|(id, _)| *id).collect();
            batches.open.retain(|id, batch| !which(id, batch));
            batches.dropped.extend(&ids);
            let excess = batches.dropped.len().saturating_sub(64);
            batches.dropped.drain(..excess);
            ids
        };
        if ids.is_empty() {
            return;
        }
        // Closes their files, which Windows needs before it can delete them.
        self.incoming
            .lock()
            .retain(|_, entry| !entry.batch.as_ref().is_some_and(|(id, _)| ids.contains(id)));
        for id in ids {
            let _ = std::fs::remove_dir_all(self.batch_dir(id));
        }
    }

    /// Drops half-received files from a peer that went away.
    pub fn abort_from(&self, peer: PeerId) -> Vec<FileTransferProgress> {
        self.discard_batches(|_, batch| batch.from == peer);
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

    fn batch_dir(&self, batch: Uuid) -> PathBuf {
        self.clipboard_dir.join(batch.to_string())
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
            for_clipboard: self.batch.is_some(),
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

fn unused_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(unused_name(name, |candidate| dir.join(candidate).exists()))
}

/// `name`, or `name (1)`, `name (2)`... so nothing already there is overwritten.
fn unused_name(name: &str, is_used: impl Fn(&str) -> bool) -> String {
    if !is_used(name) {
        return name.to_string();
    }
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, format!(".{extension}")),
        _ => (name, String::new()),
    };
    (1..)
        .map(|n| format!("{stem} ({n}){extension}"))
        .find(|candidate| !is_used(candidate))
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
        fn transfer(&self, path: &Path, batch: Option<(Uuid, &str)>, corrupt: bool) -> FileTransferProgress {
            let mut outgoing = OutgoingFile::open(path).unwrap();
            let offer = match batch {
                Some((id, inside)) => outgoing.offer_in_batch(id, inside.into()),
                None => outgoing.offer(),
            };
            let ControlPacket::FileOffer { transfer_id, filename, size, clipboard_batch } = offer else {
                unreachable!()
            };
            self.receiver.offer(self.peer, transfer_id, &filename, size, clipboard_batch).unwrap();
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
        let done = fx.transfer(&fx.source("video.bin", &data), None, false);
        assert!(done.completed && done.error.is_none());
        assert_eq!(done.transferred_bytes, data.len() as u64);
        assert_eq!(std::fs::read(done.saved_path.unwrap()).unwrap(), data);
        assert_eq!(fx.downloads(), ["video.bin"]);
    }

    #[test]
    fn empty_file_arrives() {
        let fx = Fixture::new();
        let done = fx.transfer(&fx.source("empty.txt", b""), None, false);
        assert_eq!(std::fs::read(done.saved_path.unwrap()).unwrap(), b"");
    }

    #[test]
    fn damaged_file_is_discarded() {
        let fx = Fixture::new();
        let done = fx.transfer(&fx.source("doc.txt", &content(5000)), None, true);
        assert!(done.completed && done.saved_path.is_none());
        assert_eq!(done.error.as_deref(), Some("File arrived damaged"));
        assert!(fx.downloads().is_empty());
    }

    #[test]
    fn existing_files_are_never_overwritten() {
        let fx = Fixture::new();
        let source = fx.source("notes.tar.gz", b"new");
        for _ in 0..3 {
            fx.transfer(&source, None, false);
        }
        assert_eq!(fx.downloads(), ["notes.tar (1).gz", "notes.tar (2).gz", "notes.tar.gz"]);
    }

    #[test]
    fn sender_cannot_choose_where_the_file_lands() {
        let fx = Fixture::new();
        let id = Uuid::new_v4();
        fx.receiver.offer(fx.peer, id, "../../outside/evil.txt", 2, None).unwrap();
        fx.receiver.chunk(id, b"hi");
        let done = fx.receiver.end(id, Sha256::digest(b"hi").into()).unwrap();
        assert_eq!(PathBuf::from(done.saved_path.unwrap()), fx.root.join("downloads").join("evil.txt"));
    }

    #[test]
    fn sender_cannot_send_more_than_it_announced() {
        let fx = Fixture::new();
        let id = Uuid::new_v4();
        fx.receiver.offer(fx.peer, id, "small.txt", 2, None).unwrap();
        let failed = fx.receiver.chunk(id, b"way too much").unwrap();
        assert!(failed.error.is_some());
        assert!(fx.downloads().is_empty());
    }

    /// Copies `paths` on one side and returns what lands on the other's clipboard.
    fn copy_across(fx: &Fixture, paths: &[PathBuf]) -> Option<Vec<PathBuf>> {
        let (id, batch) = (Uuid::new_v4(), ClipboardBatch::collect(paths).unwrap());
        for (path, inside) in &batch.files {
            fx.transfer(path, Some((id, inside)), false);
        }
        fx.receiver.finish_batch(fx.peer, id, &batch.roots, &batch.folders, batch.files.len() as u32)
    }

    #[test]
    fn copied_folders_arrive_whole_and_stay_out_of_downloads() {
        let fx = Fixture::new();
        let album = fx.root.join("src").join("Ảnh 2026");
        std::fs::create_dir_all(album.join("raw")).unwrap();
        std::fs::create_dir_all(album.join("empty")).unwrap();
        std::fs::write(album.join("cover.png"), b"cover").unwrap();
        std::fs::write(album.join("raw").join("1.dng"), content(300_000)).unwrap();
        // Same name, copied from another folder.
        let other = fx.root.join("src").join("more").join("Ảnh 2026");
        std::fs::create_dir_all(&other).unwrap();

        let landed = copy_across(&fx, &[album, other]).unwrap();
        let names: Vec<_> = landed.iter().map(|p| p.file_name().unwrap().to_str().unwrap()).collect();
        assert_eq!(names, ["Ảnh 2026", "Ảnh 2026 (1)"]);
        assert_eq!(std::fs::read(landed[0].join("cover.png")).unwrap(), b"cover");
        assert_eq!(std::fs::read(landed[0].join("raw").join("1.dng")).unwrap(), content(300_000));
        assert!(landed[0].join("empty").is_dir() && landed[1].is_dir());
        assert!(landed[0].starts_with(fx.root.join("clipboard")));
        assert!(!fx.root.join("downloads").exists());
    }

    #[test]
    fn only_the_latest_clipboards_stay_on_disk() {
        let fx = Fixture::new();
        let source = fx.source("photo.png", b"pixels");
        let landed: Vec<_> = (0..5).map(|_| copy_across(&fx, &[source.clone()]).unwrap().remove(0)).collect();
        let kept: Vec<_> = landed.iter().map(|p| p.exists()).collect();
        assert_eq!(kept, [false, false, true, true, true]);
    }

    #[test]
    fn an_incomplete_batch_is_never_offered_for_pasting() {
        let fx = Fixture::new();
        let source = fx.source("photo.png", b"pixels");
        let roots = ["photo.png".to_string()];
        let damaged = Uuid::new_v4();
        fx.transfer(&source, Some((damaged, "photo.png")), true);
        assert_eq!(fx.receiver.finish_batch(fx.peer, damaged, &roots, &[], 1), None);

        // A newer copy takes the place of one that was still on its way.
        let (old, new) = (Uuid::new_v4(), Uuid::new_v4());
        fx.receiver.offer(fx.peer, Uuid::new_v4(), "photo.png", 6, Some(old)).unwrap();
        fx.transfer(&source, Some((new, "photo.png")), false);
        assert!(fx.receiver.offer(fx.peer, Uuid::new_v4(), "late.png", 6, Some(old)).is_err());
        assert_eq!(fx.receiver.finish_batch(fx.peer, old, &roots, &[], 1), None);
        assert!(fx.receiver.finish_batch(fx.peer, new, &roots, &[], 1).is_some());
        assert_eq!(std::fs::read_dir(fx.root.join("clipboard")).unwrap().count(), 1);
    }

    #[test]
    fn a_batch_cannot_reach_outside_its_folder() {
        let fx = Fixture::new();
        for path in ["../evil", "a/../../evil", "/etc/evil", "a//b", "..\\evil", "", "."] {
            let offered = fx.receiver.offer(fx.peer, Uuid::new_v4(), path, 1, Some(Uuid::new_v4()));
            assert!(offered.is_err(), "{path}");
            let named = [path.to_string()];
            assert_eq!(fx.receiver.finish_batch(fx.peer, Uuid::new_v4(), &named, &named, 0), None, "{path}");
        }
        let too_big = fx.receiver.offer(fx.peer, Uuid::new_v4(), "a", MAX_BATCH_BYTES + 1, Some(Uuid::new_v4()));
        assert!(too_big.is_err());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn names_windows_cannot_store_are_adapted() {
        for (name, stored) in
            [("a:b?.txt", "a_b_.txt"), ("nul.txt", "_nul.txt"), ("COM1", "_COM1"), ("dots..", "dots"), ("common", "common")]
        {
            assert_eq!(local_name(name), stored);
        }
    }

    #[test]
    fn half_received_files_are_removed_when_the_peer_leaves() {
        let fx = Fixture::new();
        let id = Uuid::new_v4();
        fx.receiver.offer(fx.peer, id, "big.iso", 1_000_000, None).unwrap();
        fx.receiver.chunk(id, &content(1000));
        assert_eq!(fx.downloads().len(), 1);
        let aborted = fx.receiver.abort_from(fx.peer);
        assert_eq!(aborted.len(), 1);
        assert!(fx.downloads().is_empty());
    }
}
