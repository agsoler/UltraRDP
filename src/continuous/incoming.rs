//! Windows → Finder. Stage only sparse placeholders, then fetch from the
//! presenter's operation queue, never on the desktop transport or input task.
use super::files::{transfer_root, Message};
use crate::file_promise::{self, DownloadRouter, SelfChangeCount, LAZY_CHUNK_SIZE};
use crate::file_promise_lazy::{clear_pasteboard_if_stale, ScopedPresenter};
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
// Never reopen a placeholder by name after exposing it to Finder.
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
    presenters: Vec<ScopedPresenter>,
    created: Vec<Arc<Leaf>>,
}
impl Drop for Batch {
    fn drop(&mut self) {
        self.presenters.clear();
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
    // Bound aggregate traffic even when Finder reads many files in parallel.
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

fn stage(
    entries: Vec<Entry>,
    transfer: Arc<Transfer>,
    rt: Handle,
    count: &SelfChangeCount,
) -> Result<Batch> {
    let initial = {
        let _guard = crate::clipboard::pasteboard_guard();
        unsafe { crate::clipboard::pasteboard().changeCount() as i64 }
    };
    let root = transfer_root().context("private transfer directory unavailable")?;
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
            file.set_len(size)?;
            let leaf = batch.created.last().unwrap().clone();
            let (rt, t) = (rt.clone(), transfer.clone());
            let promise =
                ScopedPresenter::new(dst.to_str().context("invalid transfer path")?, move || {
                    let result = rt.block_on(t.fetch(index, &file, size));
                    if result.is_err() {
                        leaf.remove();
                    }
                    result
                });
            batch.presenters.push(promise);
        } else {
            dirs.insert(path, Arc::new(file));
        }
    }
    ensure!(
        file_promise::publish_if_current(&urls, count, |now| {
            now == initial
                && transfer.valid()
                && crate::virtual_display::screen_is_locked() == Some(false)
        }),
        "copy changed before publication"
    );
    Ok(batch)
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
                let n = entries.len();
                match stage(entries, transfer, rt, &count) {
                    Ok(b) => {
                        *batch.lock().unwrap() = Some(b);
                        tracing::info!(items = n, "UltraRDP file promises ready");
                    }
                    Err(e) => tracing::warn!(error=%e,"UltraRDP could not stage file promises"),
                }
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
    fn reject_unknown_or_unreasonable_sizes_without_an_eager_fallback() {
        assert!(plan(vec![]).is_err());
        assert!(plan(vec![FileDescriptor::new("missing")]).is_err());
        assert!(plan(vec![file("empty", 0)]).is_ok());
        assert!(plan(vec![file("big", MAX_FILE + 1)]).is_err());
        assert!(plan(vec![file("a", MAX_FILE), file("b", MAX_FILE), file("c", 1)]).is_err());
        assert!(plan(vec![file("n", 0); MAX_ENTRIES + 1]).is_err());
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
