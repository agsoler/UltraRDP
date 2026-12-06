//! Windows → Finder. Finder can clone files without coordinating a read.
//! Publish only complete batches. Run downloads off both the reply and AppKit loops.
use super::files::{transfer_root, Message};
use crate::file_promise::{self, DownloadRouter, SelfChangeCount, LAZY_CHUNK_SIZE};
use crate::file_promise_lazy::clear_pasteboard_if_stale;
use anyhow::{ensure, Context, Result};
use ironrdp_cliprdr::pdu::{
    ClipboardFileAttributes, FileContentsFlags, FileContentsRequest, FileContentsResponse,
    FileDescriptor,
};
use objc2::rc::autoreleasepool;
use std::{
    collections::{HashMap, HashSet},
    ffi::CString,
    fs::{File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicI64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    runtime::Handle,
    sync::{mpsc, Semaphore},
    time::timeout,
};

const MAX_ENTRIES: usize = 128; // one pinned descriptor per staged item
const MAX_FILE: u64 = 8 << 30;
const MAX_TOTAL: u64 = 16 << 30;

struct Entry {
    path: PathBuf,
    index: i32,
    size: Option<u64>, // None only for a directory
}

fn plan(files: Vec<FileDescriptor>) -> Result<Vec<Entry>> {
    ensure!(
        (1..=MAX_ENTRIES).contains(&files.len()),
        "unsupported file count"
    );
    let mut entries = Vec::with_capacity(files.len());
    let mut names = HashSet::new();
    let mut dirs = HashSet::new();
    let mut total = 0u64;
    for (index, f) in files.into_iter().enumerate() {
        let mut path = PathBuf::new();
        let mut units = 0;
        let parents = f
            .relative_path
            .as_deref()
            .into_iter()
            .flat_map(|s| s.split('\\'));
        for part in parents.chain(std::iter::once(f.name.as_str())) {
            ensure!(
                !matches!(part, "" | "." | "..")
                    && !part.contains(['/', '\\', ':', '\0'])
                    && !part.chars().any(char::is_control),
                "unsafe file component"
            );
            units += part.encode_utf16().count() + 1;
            ensure!(units <= 260, "file path too long");
            path.push(part);
        }
        ensure!(path.components().count() <= 32, "file tree too deep");
        ensure!(
            names.insert(path.to_string_lossy().to_lowercase()),
            "duplicate file path"
        );
        let size = if f
            .attributes
            .is_some_and(|a| a.contains(ClipboardFileAttributes::DIRECTORY))
        {
            dirs.insert(path.clone());
            None
        } else {
            let n = f.file_size.context("missing file size")?;
            ensure!(n <= MAX_FILE, "file exceeds size limit");
            total += n;
            ensure!(total <= MAX_TOTAL, "copy exceeds total size limit");
            Some(n)
        };
        entries.push(Entry {
            path,
            index: index as i32,
            size,
        });
    }
    for e in &entries {
        let parent = e.path.parent().unwrap();
        ensure!(
            parent.as_os_str().is_empty() || dirs.contains(parent),
            "missing parent folder"
        );
    }
    entries.sort_by_key(|e| e.path.components().count());
    Ok(entries)
}

// Every operation below acts on a single leaf via a pinned directory.
// Keep cleanup relative to the same pinned directory.
struct Leaf {
    parent: Arc<File>,
    name: CString,
    directory: bool,
}
impl Leaf {
    fn remove(&self) {
        let flags = if self.directory {
            libc::AT_REMOVEDIR
        } else {
            0
        };
        let rc = unsafe { libc::unlinkat(self.parent.as_raw_fd(), self.name.as_ptr(), flags) };
        if rc != 0 && io::Error::last_os_error().kind() != io::ErrorKind::NotFound {
            tracing::warn!("UltraRDP could not remove a staged clipboard item");
        }
    }
}

#[derive(Default)]
struct Batch {
    created: Vec<Arc<Leaf>>,
}
impl Drop for Batch {
    fn drop(&mut self) {
        for leaf in self.created.iter().rev() {
            leaf.remove();
        }
    }
}
impl Batch {
    fn create(&mut self, parent: Arc<File>, name: &str, directory: bool) -> Result<File> {
        let leaf = Arc::new(Leaf {
            parent,
            name: CString::new(name)?,
            directory,
        });
        let dir = leaf.parent.as_raw_fd();
        let component = leaf.name.as_ptr();
        let base = libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let fd = if directory {
            if unsafe { libc::mkdirat(dir, component, 0o700) } != 0 {
                return Err(io::Error::last_os_error().into());
            }
            self.created.push(leaf.clone());
            unsafe { libc::openat(dir, component, base | libc::O_RDONLY | libc::O_DIRECTORY) }
        } else {
            let flags = base | libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
            unsafe { libc::openat(dir, component, flags, 0o600 as libc::c_int) }
        };
        if fd < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let file = unsafe { File::from_raw_fd(fd) };
        if !directory {
            self.created.push(leaf);
        }
        Ok(file)
    }
}

struct Transfer {
    id: u32,
    router: DownloadRouter,
    tx: mpsc::Sender<Message>,
    live: AtomicBool,
    // Allow cancellation to stop queued requests as well as outstanding replies.
    in_flight: Semaphore,
}
impl Transfer {
    fn valid(&self) -> bool {
        self.live.load(Ordering::Acquire) && !self.tx.is_closed()
    }
    async fn range(
        &self,
        index: i32,
        position: u64,
        requested_size: u32,
    ) -> Result<Vec<u8>, String> {
        let _permit = self
            .in_flight
            .acquire()
            .await
            .map_err(|_| "paste cancelled")?;
        let (stream_id, reply) = self.router.register();
        let result = timeout(Duration::from_secs(30), async {
            if !self.valid() {
                return Err("paste cancelled".to_string());
            }
            self.tx
                .send(Message::Request(FileContentsRequest {
                    stream_id,
                    index,
                    flags: FileContentsFlags::RANGE,
                    position,
                    requested_size,
                    data_id: Some(self.id),
                }))
                .await
                .map_err(|_| "file channel closed")?;
            let r = reply.await.map_err(|_| "paste cancelled")?;
            if r.is_error() || r.data().len() > requested_size as usize {
                return Err("invalid remote file response".to_string());
            }
            Ok(r.data().to_vec())
        })
        .await;
        self.router.cancel(stream_id);
        result.map_err(|_| "file request timed out".to_string())?
    }
    async fn fetch(&self, index: i32, file: &File, size: u64) -> Result<(), String> {
        let mut at = 0;
        while at < size {
            let count = (size - at).min(u64::from(LAZY_CHUNK_SIZE)) as u32;
            file_promise::fill_range(at, count, file, |pos, len| self.range(index, pos, len))
                .await?;
            at += u64::from(count);
        }
        Ok(())
    }
}

fn prepare(
    root: PathBuf,
    entries: Vec<Entry>,
    transfer: &Transfer,
    rt: &Handle,
) -> Result<(Batch, Vec<PathBuf>)> {
    ensure!(transfer.valid(), "copy superseded");
    let root_fd = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW_ANY | libc::O_DIRECTORY)
        .open(&root)?;
    let meta = root_fd.metadata()?;
    ensure!(
        meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o777 == 0o700,
        "unsafe private transfer directory"
    );
    let mut random = [0u8; 16];
    getrandom::getrandom(&mut random).map_err(|_| anyhow::anyhow!("random source unavailable"))?;
    let name = format!("rdp-{:032x}", u128::from_ne_bytes(random));
    let mut batch = Batch::default();
    let dir = batch.create(Arc::new(root_fd), &name, true)?;
    let base = root.join(name);
    let mut dirs = HashMap::from([(PathBuf::new(), Arc::new(dir))]);
    let mut urls = Vec::new();
    for Entry { path, index, size } in entries {
        ensure!(transfer.valid(), "copy superseded");
        let parent = path.parent().unwrap();
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .context("bad name")?;
        let file = batch.create(dirs[parent].clone(), name, size.is_none())?;
        let dst = base.join(&path);
        if parent.as_os_str().is_empty() {
            urls.push(dst.clone());
        }
        if let Some(size) = size {
            rt.block_on(transfer.fetch(index, &file, size))
                .map_err(anyhow::Error::msg)?;
            ensure!(file.metadata()?.len() == size, "incomplete file");
        } else {
            dirs.insert(path, Arc::new(file));
        }
    }
    ensure!(transfer.valid(), "copy superseded");
    Ok((batch, urls))
}

struct Active {
    transfer: Arc<Transfer>,
    batch: Arc<Mutex<Option<Batch>>>,
}
pub(super) struct Incoming {
    tx: mpsc::Sender<Message>,
    router: DownloadRouter,
    count: SelfChangeCount,
    active: Option<Active>,
}
impl Incoming {
    pub fn new(to_broker: mpsc::Sender<Message>) -> Self {
        Self {
            tx: to_broker,
            router: DownloadRouter::default(),
            count: Arc::new(AtomicI64::new(-1)),
            active: None,
        }
    }
    pub fn offer(&mut self, id: u32, files: Vec<FileDescriptor>) {
        self.clear();
        let entries = match plan(files) {
            Ok(entries) => entries,
            Err(e) => {
                tracing::warn!(error=%e,"UltraRDP rejected a Windows file offer");
                return;
            }
        };
        let transfer = Arc::new(Transfer {
            id,
            router: self.router.clone(),
            tx: self.tx.clone(),
            live: AtomicBool::new(true),
            in_flight: Semaphore::new(1),
        });
        let batch = Arc::new(Mutex::new(None));
        self.active = Some(Active {
            transfer: transfer.clone(),
            batch: batch.clone(),
        });
        let rt = Handle::current();
        let count = self.count.clone();
        crate::runloop_thread::submit(move || {
            autoreleasepool(|_| {
                if !transfer.valid() {
                    return;
                }
                // Snapshot after the previous clear. No pasteboard lock is held
                // while waiting for the broker or writing the private files.
                let initial = {
                    let _guard = crate::clipboard::pasteboard_guard();
                    unsafe { crate::clipboard::pasteboard().changeCount() as i64 }
                };
                let n = entries.len();
                let handle = rt.clone();
                rt.spawn_blocking(move || {
                    let prepared = transfer_root()
                        .context("private transfer directory unavailable")
                        .and_then(|root| prepare(root, entries, &transfer, &handle));
                    let (staged, urls) = match prepared {
                        Ok(b) => b,
                        Err(e) => {
                            if transfer.valid() {
                                tracing::warn!(error=%e,"UltraRDP could not stage Windows files");
                            }
                            return;
                        }
                    };
                    // Publication and clear share one serial queue. A cancelled
                    // download can never revive a previous clipboard offer.
                    crate::runloop_thread::submit(move || {
                        autoreleasepool(|_| {
                            if !transfer.valid() {
                                return;
                            }
                            if file_promise::publish_if_current(&urls, &count, |now| {
                                now == initial
                                    && transfer.valid()
                                    && crate::virtual_display::screen_is_locked() == Some(false)
                            }) {
                                *batch.lock().unwrap() = Some(staged);
                                tracing::info!(
                                    items = n,
                                    "UltraRDP complete files ready for Finder"
                                );
                            } else if transfer.valid() {
                                tracing::warn!("UltraRDP could not publish staged Windows files");
                            }
                        })
                    });
                });
            })
        });
    }
    pub fn reply(&self, r: FileContentsResponse<'static>) {
        self.router.deliver(r);
    }
    pub fn own_change(&self, count: isize) -> bool {
        count >= 0 && self.count.load(Ordering::Acquire) == count as i64
    }
    pub fn clear(&mut self) {
        let Some(active) = self.active.take() else {
            return;
        };
        active.transfer.live.store(false, Ordering::Release);
        active.transfer.in_flight.close();
        self.router.cancel_all();
        let count = self.count.clone();
        // Serial with publication. A newer clipboard owner always wins.
        crate::runloop_thread::submit(move || {
            autoreleasepool(|_| {
                if let Some(batch) = active.batch.lock().unwrap().take() {
                    clear_pasteboard_if_stale(&count);
                    drop(batch);
                }
            })
        });
    }
}
impl Drop for Incoming {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn file(name: &str, size: u64) -> FileDescriptor {
        FileDescriptor::new(name).with_file_size(size)
    }
    #[test]
    fn paths_are_relative_unique_and_keep_the_original_windows_indices() {
        let folder =
            FileDescriptor::new("Folder").with_attributes(ClipboardFileAttributes::DIRECTORY);
        let child = file("notes.txt", 7).with_relative_path("Folder");
        let entries = plan(vec![child.clone(), folder.clone()]).unwrap();
        assert_eq!(entries[0].index, 1);
        assert_eq!(entries[1].index, 0);
        assert_eq!(entries[1].path, PathBuf::from("Folder/notes.txt"));
        assert!(plan(vec![child]).is_err());
        assert!(plan(vec![file("a", 0), file("A", 1)]).is_err());
        assert!(plan(vec![file("x", 0), file("y", 1).with_relative_path("x")]).is_err());
        for s in ["", ".", "..", "a/b", "x\\y", "C:drive", "\0", "a\nb"] {
            assert!(plan(vec![file(s, 0)]).is_err());
        }
        for s in [
            "",
            r"..\Folder",
            r"Folder\..",
            r"Folder\\Folder",
            r"\Folder",
            r"C:\Folder",
            "/tmp",
        ] {
            assert!(plan(vec![
                folder.clone(),
                file("notes.txt", 0).with_relative_path(s)
            ])
            .is_err());
        }
        assert!(plan(vec![file(&"💾".repeat(130), 0)]).is_err());
    }

    #[test]
    fn reject_unknown_or_unreasonable_sizes() {
        assert!(plan(vec![]).is_err());
        assert!(plan(vec![FileDescriptor::new("missing")]).is_err());
        assert!(plan(vec![file("empty", 0)]).is_ok());
        assert!(plan(vec![file("big", MAX_FILE + 1)]).is_err());
        assert!(plan(vec![file("a", MAX_FILE), file("b", MAX_FILE), file("c", 1)]).is_err());
        assert!(plan(vec![file("n", 0); MAX_ENTRIES + 1]).is_err());
    }

    // A normal read must work immediately, with no NSFileCoordinator callback.
    // Exercise short responses, binary data, nested files and partial-batch failure.
    #[tokio::test]
    async fn finder_can_copy_complete_bytes_or_gets_no_batch() {
        use std::os::unix::fs::DirBuilderExt;
        for fail in [false, true] {
            let mut entropy = [0u8; 16];
            getrandom::getrandom(&mut entropy).unwrap();
            let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "ultrardp-test-{:032x}",
                u128::from_ne_bytes(entropy)
            ));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&root)
                .unwrap();
            let folder =
                FileDescriptor::new("Folder").with_attributes(ClipboardFileAttributes::DIRECTORY);
            let bytes: Vec<u8> = (0..LAZY_CHUNK_SIZE + 137)
                .map(|i| i.wrapping_mul(17) as u8)
                .collect();
            let entries = plan(vec![
                file("empty", 0),
                folder,
                file("test.jpg", bytes.len() as u64).with_relative_path("Folder"),
            ])
            .unwrap();
            let (tx, mut rx) = mpsc::channel(2);
            let router = DownloadRouter::default();
            let transfer = Transfer {
                id: 9,
                router: router.clone(),
                tx,
                live: AtomicBool::new(true),
                in_flight: Semaphore::new(1),
            };
            let dir = root.clone();
            let rt = Handle::current();
            let task = tokio::task::spawn_blocking(move || prepare(dir, entries, &transfer, &rt));
            while let Some(Message::Request(r)) = rx.recv().await {
                assert_eq!(r.index, 2);
                let start = r.position as usize;
                let end = start + r.requested_size.min(8191) as usize;
                if fail && start > 0 {
                    router.deliver(FileContentsResponse::new_error(r.stream_id));
                } else {
                    router.deliver(FileContentsResponse::new_data_response(
                        r.stream_id,
                        bytes[start..end].to_vec(),
                    ));
                }
            }
            let result = task.await.unwrap();
            if fail {
                assert!(result.is_err());
            } else {
                let (_batch, urls) = result.unwrap();
                assert_eq!(urls.len(), 2);
                assert!(std::fs::read(&urls[0]).unwrap().is_empty());
                let copy = root.join("copy.jpg");
                std::fs::copy(urls[1].join("test.jpg"), &copy).unwrap();
                assert_eq!(std::fs::read(&copy).unwrap(), bytes);
                std::fs::remove_file(copy).unwrap();
            }
            std::fs::remove_dir(root).unwrap();
        }
    }

    #[tokio::test]
    async fn requests_follow_the_offer_and_late_replies_cannot_fill_the_next_copy() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut incoming = Incoming::new(tx.clone());
        let make = |id| {
            Arc::new(Transfer {
                id,
                tx: tx.clone(),
                router: incoming.router.clone(),
                live: AtomicBool::new(true),
                in_flight: Semaphore::new(1),
            })
        };
        let old = make(6);
        let current = make(7);
        incoming.active = Some(Active {
            transfer: old.clone(),
            batch: Arc::new(Mutex::new(None)),
        });
        let first = tokio::spawn(async move { old.range(1, 0, 3).await });
        let Message::Request(a) = rx.recv().await.unwrap() else {
            panic!()
        };
        assert_eq!(a.data_id, Some(6));
        incoming.clear();
        assert!(first.await.unwrap().is_err());
        let next = tokio::spawn(async move { current.range(2, 5, 3).await });
        let Message::Request(b) = rx.recv().await.unwrap() else {
            panic!()
        };
        assert_eq!(
            (b.data_id, b.index, b.position, b.requested_size),
            (Some(7), 2, 5, 3)
        );
        assert_ne!(a.stream_id, b.stream_id);
        incoming.reply(FileContentsResponse::new_data_response(
            a.stream_id,
            vec![1, 2, 3],
        ));
        incoming.reply(FileContentsResponse::new_data_response(
            b.stream_id,
            vec![4, 5, 6],
        ));
        assert_eq!(next.await.unwrap().unwrap(), vec![4, 5, 6]);
    }
}
