//! Text and file CLIPRDR. Only the signed-in worker touches NSPasteboard. Neither
//! side publishes the clipboard already present when the session starts.
use super::files::Message;
use ironrdp_cliprdr::{
    backend::{ClipboardMessage, CliprdrBackend, CliprdrBackendFactory},
    pdu::{
        ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsFlags,
        FileContentsRequest, FileContentsResponse, FileDescriptor, FormatDataRequest,
        FormatDataResponse, LockDataId, OwnedFormatDataResponse,
    },
};
use ironrdp_server::{CliprdrServerFactory, ServerEvent, ServerEventSender};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, watch, Semaphore};

pub const MAX_BYTES: usize = 1024 * 1024;
const TEXT: ClipboardFormatId = ClipboardFormatId::CF_UNICODETEXT;
type Text = Option<String>;

const FILE_QUEUE: usize = 8;
const MAX_CHUNK: u32 = super::file_wire::MAX_DATA as u32;

// Reject a whole offer if any descriptor could be dropped by the RDP codec.
// Otherwise a file index on the wire might refer to another local file.
fn valid_offer(files: &[FileDescriptor]) -> bool {
    (1..=super::file_wire::MAX_FILES).contains(&files.len())
        && files.iter().all(|file| {
            let dir = file.relative_path.as_deref().unwrap_or("");
            let component =
                |s: &str| !matches!(s, "" | "." | "..") && !s.contains(['\0', ':', '/', '\\']);
            component(&file.name)
                && (file.relative_path.is_none() || dir.split('\\').all(component))
                && file.name.encode_utf16().count()
                    + dir.encode_utf16().count()
                    + usize::from(!dir.is_empty())
                    <= 259
        })
}

fn valid_request(r: &FileContentsRequest, count: usize) -> bool {
    usize::try_from(r.index).is_ok_and(|i| i < count)
        && ((r.flags == FileContentsFlags::SIZE && r.position == 0 && r.requested_size == 8)
            || (r.flags == FileContentsFlags::RANGE
                && (1..=MAX_CHUNK).contains(&r.requested_size)
                && r.position
                    .checked_add(u64::from(r.requested_size))
                    .is_some()))
}

// Stream IDs are scoped to a sender. Give each hop a new ID so that a
// delayed answer cannot accidentally satisfy a new copy at the same index.
struct Pending {
    stream: u32,
    size: bool,
    limit: u32,
    lock: Option<u32>,
}
impl Pending {
    fn new(r: &FileContentsRequest) -> Self {
        Self {
            stream: r.stream_id,
            size: r.flags == FileContentsFlags::SIZE,
            limit: r.requested_size,
            lock: r.data_id,
        }
    }
    fn reply(self, r: FileContentsResponse<'_>) -> FileContentsResponse<'static> {
        if r.is_error()
            || r.data().len() > self.limit as usize
            || (self.size && r.data().len() != 8)
        {
            FileContentsResponse::new_error(self.stream)
        } else {
            FileContentsResponse::new_data_response(self.stream, r.data().to_vec())
        }
    }
}

struct LocalFiles {
    id: u32,
    descriptors: Vec<FileDescriptor>,
    dispatched: Arc<AtomicBool>,
}
struct RemoteFiles {
    id: u32,
    count: usize,
    lock: Option<u32>,
}
#[derive(Default)]
struct Transfers {
    local: Option<LocalFiles>,
    remote: Option<RemoteFiles>,
    locks: HashSet<u32>,
    from_windows: HashMap<u32, Pending>,
    from_mac: HashMap<u32, Pending>,
}

fn valid(s: &str) -> bool {
    !s.is_empty() && s.len() <= MAX_BYTES && !s.contains('\0')
}

fn encode(s: &str) -> Vec<u8> {
    s.replace("\r\n", "\n")
        .replace('\n', "\r\n")
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

fn decode(bytes: &[u8]) -> Text {
    // One UTF-8 LF may expand to two UTF-16 code units (CRLF).
    if bytes.len() > 4 * MAX_BYTES + 2 || bytes.len() % 2 != 0 {
        return None;
    }
    let mut text = String::new();
    let units = bytes
        .chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .take_while(|u| *u != 0);
    let mut cr = false;
    for ch in char::decode_utf16(units) {
        let ch = ch.ok()?;
        if cr && ch == '\n' {
            text.pop();
        }
        text.push(ch);
        if text.len() > MAX_BYTES {
            return None;
        }
        cr = ch == '\r';
    }
    valid(&text).then_some(text)
}

#[derive(Clone, Default)]
pub struct Broker(Arc<Mutex<State>>);

// Do not derive Debug on the state. It can hold both clipboard values.
impl std::fmt::Debug for Broker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UltraRDP clipboard")
    }
}

#[derive(Default)]
struct State {
    tx: Option<mpsc::UnboundedSender<ServerEvent>>,
    channel: u64,
    ready: bool,
    worker: u64,
    attached: Option<Attached>,
    local: Text,
    // Replacing this token invalidates queued events and pending replies.
    version: Arc<()>,
    retries: usize,
    stream_files: bool,
    next_id: u32,
    files: Transfers,
}

struct Attached {
    enabled: watch::Sender<bool>,
    to_mac: watch::Sender<Text>,
    file_tx: mpsc::Sender<Message>,
    slots: Arc<Semaphore>,
    locked: bool,
}

impl State {
    fn active(&self) -> bool {
        self.ready && self.attached.as_ref().is_some_and(|a| !a.locked)
    }
    fn invalidate(&mut self) {
        self.local = None;
        // File and text traffic use separate queues. A delayed text update
        // must not overwrite a newer file offer after the file queue drains.
        if let Some(a) = &self.attached {
            a.to_mac.send_if_modified(|old| old.take().is_some());
        }
        self.files = Transfers::default();
        self.version = Arc::new(());
        self.retries = 0;
    }
    fn detach(&mut self) {
        self.invalidate();
        if let Some(a) = self.attached.take() {
            a.enabled.send_replace(false);
            a.to_mac.send_replace(None);
        }
    }
    fn id(&mut self) -> Option<u32> {
        self.next_id = self.next_id.checked_add(1)?;
        Some(self.next_id)
    }
    fn relay(&mut self, message: Message) -> bool {
        if self
            .attached
            .as_ref()
            .is_some_and(|a| a.file_tx.try_send(message).is_ok())
        {
            true
        } else {
            // No further reads or writes after losing a cancellation or a
            // stream reply. Never block the display on a stalled worker.
            self.detach();
            false
        }
    }
    fn push(&self, message: ClipboardMessage, sent: Option<Arc<AtomicBool>>) -> bool {
        let Some(tx) = &self.tx else { return false };
        let permit = if matches!(
            &message,
            ClipboardMessage::SendInitiateFileCopy(_)
                | ClipboardMessage::SendFileContentsRequest(_)
                | ClipboardMessage::SendFileContentsResponse(_)
        ) {
            let Some(slot) = self
                .attached
                .as_ref()
                .and_then(|a| a.slots.clone().try_acquire_owned().ok())
            else {
                return false;
            };
            Some(slot)
        } else {
            None
        };
        let version = Arc::downgrade(&self.version);
        let (completion, _) = oneshot::channel();
        tx.send(ServerEvent::ClipboardWithValidity {
            message,
            completion,
            is_current: Box::new(move || {
                let _hold = &permit;
                let current = version.strong_count() != 0;
                if let Some(sent) = &sent {
                    sent.store(current, Ordering::Release);
                }
                current
            }),
        })
        .is_ok()
    }
    fn advertise(&self) {
        if self.active() && self.stream_files {
            if let Some(files) = &self.files.local {
                self.push(
                    ClipboardMessage::SendInitiateFileCopy(files.descriptors.clone()),
                    Some(files.dispatched.clone()),
                );
                return;
            }
        }
        if self.active() && self.local.is_some() {
            self.push(
                ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(TEXT)]),
                None,
            );
        }
    }
}

pub struct Guard {
    broker: Broker,
    worker: u64,
    enabled: watch::Receiver<bool>,
}

impl Broker {
    pub fn attach(&self) -> (Guard, watch::Receiver<Text>, mpsc::Receiver<Message>) {
        let mut s = self.0.lock().unwrap();
        s.detach();
        s.worker += 1;
        let (enabled, rx) = watch::channel(false);
        let (to_mac, incoming) = watch::channel(None);
        let (file_tx, files) = mpsc::channel(FILE_QUEUE);
        s.attached = Some(Attached {
            enabled,
            to_mac,
            file_tx,
            slots: Arc::new(Semaphore::new(FILE_QUEUE)),
            locked: true,
        });
        (
            Guard {
                broker: self.clone(),
                worker: s.worker,
                enabled: rx,
            },
            incoming,
            files,
        )
    }
}

impl Guard {
    pub fn enabled(&self) -> watch::Receiver<bool> {
        self.enabled.clone()
    }
    pub fn set_locked(&self, locked: bool) {
        let mut s = self.broker.0.lock().unwrap();
        if s.worker != self.worker {
            return;
        }
        let ready = s.ready;
        if let Some(a) = s.attached.as_mut() {
            if a.locked == locked {
                return;
            }
            a.locked = locked;
            a.enabled.send_replace(ready && !locked);
            a.to_mac.send_replace(None);
            s.invalidate();
        }
    }
    pub fn from_mac(&self, text: String) {
        let mut s = self.broker.0.lock().unwrap();
        if s.worker != self.worker || !s.active() {
            return;
        }
        s.invalidate();
        if valid(&text) {
            s.local = Some(text);
            s.advertise();
        }
    }
    pub fn from_files(&self, message: Message) {
        let mut s = self.broker.0.lock().unwrap();
        if s.worker != self.worker || !s.active() {
            return;
        }
        match message {
            Message::Clear => s.invalidate(),
            Message::Offer(id, descriptors) => {
                s.invalidate();
                if !s.stream_files || !valid_offer(&descriptors) {
                    return;
                }
                s.files.local = Some(LocalFiles {
                    id,
                    descriptors,
                    dispatched: Arc::new(AtomicBool::new(false)),
                });
                s.advertise();
            }
            Message::Request(mut r) => {
                let original = Pending::new(&r);
                let Some(offer) = s.files.remote.as_ref().filter(|offer| {
                    r.data_id == Some(offer.id)
                        && valid_request(&r, offer.count)
                        && s.files.from_windows.len() < FILE_QUEUE
                }) else {
                    s.relay(Message::Reply(FileContentsResponse::new_error(r.stream_id)));
                    return;
                };
                r.data_id = offer.lock;
                let Some(id) = s.id() else {
                    s.detach();
                    return;
                };
                r.stream_id = id;
                if s.push(ClipboardMessage::SendFileContentsRequest(r), None) {
                    s.files.from_windows.insert(id, original);
                } else {
                    s.relay(Message::Reply(FileContentsResponse::new_error(
                        original.stream,
                    )));
                }
            }
            Message::Reply(r) => {
                if let Some(original) = s.files.from_mac.remove(&r.stream_id()) {
                    if !s.push(
                        ClipboardMessage::SendFileContentsResponse(original.reply(r)),
                        None,
                    ) {
                        s.detach();
                    }
                }
            }
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let mut s = self.broker.0.lock().unwrap();
        if self.worker == s.worker {
            s.detach();
        }
    }
}

impl ServerEventSender for Broker {
    fn set_sender(&mut self, sender: mpsc::UnboundedSender<ServerEvent>) {
        self.0.lock().unwrap().tx = Some(sender);
    }
}
impl CliprdrServerFactory for Broker {}
impl CliprdrBackendFactory for Broker {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        let mut s = self.0.lock().unwrap();
        s.detach();
        s.ready = false;
        s.stream_files = false;
        s.channel += 1;
        Box::new(Backend {
            broker: self.clone(),
            channel: s.channel,
            first: true,
            pending: None,
            wanted: Weak::new(),
            want_format: TEXT,
            responses: Arc::new(Semaphore::new(2)),
        })
    }
}

#[derive(Debug)]
struct Backend {
    broker: Broker,
    channel: u64,
    first: bool,
    // A CLIPRDR reply has no ID. Only send a superseding request after
    // draining the already-dispatched reply from the previous clipboard.
    pending: Option<(Weak<()>, Arc<AtomicBool>, ClipboardFormatId)>,
    wanted: Weak<()>,
    want_format: ClipboardFormatId,
    responses: Arc<Semaphore>,
}

impl Drop for Backend {
    fn drop(&mut self) {
        let mut s = self.broker.0.lock().unwrap();
        if s.channel == self.channel {
            s.ready = false;
            s.detach();
        }
    }
}
impl ironrdp_core::AsAny for Backend {
    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn core::any::Any {
        self
    }
}

impl Backend {
    fn fetch(&mut self) {
        let s = self.broker.0.lock().unwrap();
        if s.channel != self.channel || !s.active() || self.wanted.strong_count() == 0 {
            return;
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|(_, sent, _)| sent.load(Ordering::Acquire))
        {
            return;
        }
        let sent = Arc::new(AtomicBool::new(false));
        self.pending = Some((
            std::mem::take(&mut self.wanted),
            sent.clone(),
            self.want_format,
        ));
        s.push(
            ClipboardMessage::SendInitiatePaste(self.want_format),
            Some(sent),
        );
    }
    fn take_response(&mut self) -> Option<(Weak<()>, ClipboardFormatId)> {
        let (version, sent, format) = self.pending.take()?;
        if !sent.load(Ordering::Acquire) {
            self.pending = Some((version, sent, format));
            return None;
        }
        if version.strong_count() == 0 {
            self.fetch();
            return None;
        }
        Some((version, format))
    }
}

impl CliprdrBackend for Backend {
    fn temporary_directory(&self) -> &str {
        "/tmp"
    }
    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        // There is no direct access to a Windows drive. With this bit clear,
        // mstsc omits FileGroupDescriptorW and FileContents for Explorer folders.
        // Relative names within the selection still travel in the descriptors.
        ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
            | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
    }
    fn on_process_negotiated_capabilities(&mut self, flags: ClipboardGeneralCapabilityFlags) {
        let mut s = self.broker.0.lock().unwrap();
        if s.channel == self.channel {
            s.stream_files =
                flags.contains(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED);
        }
    }
    fn on_ready(&mut self) {
        let mut s = self.broker.0.lock().unwrap();
        if s.channel != self.channel {
            return;
        }
        s.ready = true;
        if let Some(a) = &s.attached {
            a.enabled.send_replace(!a.locked);
        }
        tracing::info!(files = s.stream_files, "UltraRDP clipboard channel ready");
    }
    fn on_request_format_list(&mut self) {
        let s = self.broker.0.lock().unwrap();
        if s.channel == self.channel {
            s.advertise();
        }
    }
    fn on_format_list_response(&mut self, ok: bool) {
        // mstsc can reject the advertisement while Cmd+C is still held.
        let mut s = self.broker.0.lock().unwrap();
        if ok
            || s.channel != self.channel
            || !s.active()
            || (s.local.is_none() && s.files.local.is_none())
            || s.retries >= 3
        {
            return;
        }
        s.retries += 1;
        let delay = Duration::from_millis(100 << s.retries);
        let version = Arc::downgrade(&s.version);
        let broker = self.broker.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let s = broker.0.lock().unwrap();
            if version.strong_count() != 0 {
                s.advertise();
            }
        });
    }
    fn on_remote_copy(&mut self, formats: &[ClipboardFormat]) {
        if std::mem::take(&mut self.first) {
            return;
        }
        let mut s = self.broker.0.lock().unwrap();
        if s.channel != self.channel || !s.active() {
            return;
        }
        s.invalidate();
        if s.stream_files && !s.relay(Message::Clear) {
            return;
        }
        let files = formats.iter().find(|f| {
            s.stream_files
                && f.id != TEXT
                && f.name
                    .as_ref()
                    .is_some_and(|n| n.value() == "FileGroupDescriptorW")
        });
        if let Some(format) = files.or_else(|| formats.iter().find(|f| f.id == TEXT)) {
            self.want_format = format.id;
            self.wanted = Arc::downgrade(&s.version);
            drop(s);
            self.fetch();
        }
    }
    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let Some((version, TEXT)) = self.take_response() else {
            return;
        };
        let s = self.broker.0.lock().unwrap();
        if s.channel != self.channel || !s.active() {
            return;
        }
        if version.strong_count() != 0 && !response.is_error() {
            if let Some(text) = decode(response.data()) {
                s.attached.as_ref().unwrap().to_mac.send_replace(Some(text));
            }
        }
    }
    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        let s = self.broker.0.lock().unwrap();
        if s.channel != self.channel {
            return;
        }
        if request.format == TEXT && s.active() {
            if let (Some(text), Some(tx), Ok(permit)) =
                (&s.local, &s.tx, self.responses.clone().try_acquire_owned())
            {
                let version = Arc::downgrade(&s.version);
                let (completion, _) = oneshot::channel();
                let _ = tx.send(ServerEvent::ClipboardWithValidity {
                    message: ClipboardMessage::SendFormatData(OwnedFormatDataResponse::new_data(
                        encode(text),
                    )),
                    completion,
                    is_current: Box::new(move || {
                        let _hold = &permit;
                        version.strong_count() != 0
                    }),
                });
                return;
            }
        }
        s.push(
            ClipboardMessage::SendFormatData(OwnedFormatDataResponse::new_error()),
            None,
        );
    }
    fn on_remote_file_list(&mut self, files: &[FileDescriptor], lock: Option<u32>) {
        let Some((version, format)) = self.take_response() else {
            return;
        };
        let mut s = self.broker.0.lock().unwrap();
        if s.channel != self.channel
            || !s.active()
            || !s.stream_files
            || format == TEXT
            || version.strong_count() == 0
            || !valid_offer(files)
        {
            return;
        }
        let Some(id) = s.id() else {
            s.detach();
            return;
        };
        if s.relay(Message::Offer(id, files.to_vec())) {
            s.files.remote = Some(RemoteFiles {
                id,
                count: files.len(),
                lock,
            });
        }
    }
    fn on_file_contents_request(&mut self, mut r: FileContentsRequest) {
        let mut s = self.broker.0.lock().unwrap();
        if s.channel != self.channel {
            return;
        }
        let offer = s.files.local.as_ref().filter(|local| {
            s.active()
                && s.stream_files
                && local.dispatched.load(Ordering::Acquire)
                && r.data_id.is_none_or(|id| s.files.locks.contains(&id))
                && valid_request(&r, local.descriptors.len())
                && s.files.from_mac.len() < FILE_QUEUE
        });
        let Some(offer) = offer else {
            s.push(
                ClipboardMessage::SendFileContentsResponse(FileContentsResponse::new_error(
                    r.stream_id,
                )),
                None,
            );
            return;
        };
        let original = Pending::new(&r);
        r.data_id = Some(offer.id);
        let Some(id) = s.id() else {
            s.detach();
            return;
        };
        r.stream_id = id;
        if s.relay(Message::Request(r)) {
            s.files.from_mac.insert(id, original);
        }
    }
    fn on_file_contents_response(&mut self, r: FileContentsResponse<'_>) {
        let mut s = self.broker.0.lock().unwrap();
        if s.channel != self.channel || !s.active() {
            return;
        }
        if let Some(original) = s.files.from_windows.remove(&r.stream_id()) {
            s.relay(Message::Reply(original.reply(r)));
        }
    }
    fn on_lock(&mut self, id: LockDataId) {
        let mut s = self.broker.0.lock().unwrap();
        if s.channel == self.channel
            && s.active()
            && s.files.locks.len() < 100
            && s.files
                .local
                .as_ref()
                .is_some_and(|f| f.dispatched.load(Ordering::Acquire))
        {
            s.files.locks.insert(id.0);
        }
    }
    fn on_unlock(&mut self, id: LockDataId) {
        let mut s = self.broker.0.lock().unwrap();
        if s.channel == self.channel {
            s.files.locks.remove(&id.0);
            s.files.from_mac.retain(|_, r| r.lock != Some(id.0));
        }
    }
    fn on_outgoing_locks_cleared(&mut self, ids: &[LockDataId]) {
        let mut s = self.broker.0.lock().unwrap();
        if s.channel == self.channel
            && s.files
                .remote
                .as_ref()
                .and_then(|r| r.lock)
                .is_some_and(|lock| ids.iter().any(|id| id.0 == lock))
        {
            s.invalidate();
            s.relay(Message::Clear);
        }
    }
}

use crate::clipboard::{begin_local_write, pasteboard, pasteboard_guard};
use objc2::rc::autoreleasepool;
use objc2_app_kit::{NSPasteboardTypeFileURL, NSPasteboardTypeString};
use objc2_foundation::NSString;

fn count() -> isize {
    let _guard = pasteboard_guard();
    autoreleasepool(|_| unsafe { pasteboard().changeCount() as isize })
}

fn local_change(last: isize) -> Option<(isize, String)> {
    let _guard = pasteboard_guard();
    autoreleasepool(|_| unsafe {
        let pb = pasteboard();
        let now = pb.changeCount() as isize;
        if now == last {
            return None;
        }
        let ignored = || Some((now, String::new()));
        let Some(types) = pb.types() else {
            return ignored();
        };
        let has = |name: &NSString| {
            (0..types.count()).any(|i| types.objectAtIndex(i).isEqualToString(name))
        };
        if !has(NSPasteboardTypeString)
            || has(NSPasteboardTypeFileURL)
            || [
                "org.nspasteboard.ConcealedType",
                "org.nspasteboard.TransientType",
                "org.nspasteboard.AutoGeneratedType",
                "com.apple.is-remote-clipboard",
            ]
            .iter()
            .any(|t| has(&NSString::from_str(t)))
        {
            return ignored();
        }
        let Some(value) = pb.stringForType(NSPasteboardTypeString) else {
            return ignored();
        };
        if pb.changeCount() as isize != now || value.len() > MAX_BYTES {
            return ignored();
        }
        let text = value.to_string();
        if !valid(&text) {
            return ignored();
        }
        Some((now, text))
    })
}

fn write_local(text: &str, live: Weak<()>) -> Option<isize> {
    if !valid(text) {
        return None;
    }
    let _guard = pasteboard_guard();
    autoreleasepool(|_| unsafe {
        let pb = pasteboard();
        let value = NSString::from_str(text);
        if live.strong_count() == 0
            || (!cfg!(test) && crate::virtual_display::screen_is_locked() != Some(false))
        {
            return None;
        }
        begin_local_write(&pb);
        if !pb.setString_forType(&value, NSPasteboardTypeString) {
            tracing::warn!("UltraRDP could not write the local pasteboard");
        }
        Some(pb.changeCount() as isize)
    })
}

/// Run only while the desktop is unlocked and CLIPRDR has negotiated.
/// A pasteboard owner or permission alert can stall a read. Keep every
/// AppKit call off the input/video loop and abandon its result at detach.
pub async fn desktop(
    to_broker: watch::Sender<Text>,
    mut from_broker: watch::Receiver<Text>,
    files_tx: mpsc::Sender<Message>,
    mut files_rx: mpsc::Receiver<Message>,
) -> anyhow::Result<()> {
    use super::{files::Outgoing, incoming::Incoming};
    let mut incoming = Incoming::new(files_tx.clone());
    let mut outgoing: Option<Arc<Outgoing>> = None;
    let live = Arc::new(());
    let mut last = tokio::task::spawn_blocking(count).await?;
    let mut tick = tokio::time::interval(Duration::from_millis(180));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = to_broker.closed() => return Ok(()),
            msg = files_rx.recv() => {
                match msg {
                    None => return Ok(()),
                    Some(Message::Clear) => {
                        outgoing=None;
                        incoming.clear();
                    },
                    Some(Message::Offer(id,files)) => {
                        outgoing=None;
                        tracing::info!(items=files.len(), "Windows file offer received");
                        incoming.offer(id, files);
                    },
                    Some(Message::Reply(r)) => incoming.reply(r),
                    Some(Message::Request(req)) => {
                        let selected=outgoing.clone();
                        let stream=req.stream_id;
                        let reply=tokio::task::spawn_blocking(move || selected?.respond(&req)).await?
                            .unwrap_or_else(||FileContentsResponse::new_error(stream));
                        if files_tx.send(Message::Reply(reply)).await.is_err(){return Ok(());}
                    }
                }
            }
            r = from_broker.changed() => {
                if r.is_err() { return Ok(()); }
                let text = from_broker.borrow_and_update().clone();
                if let Some(text) = text {
                    outgoing=None;
                    incoming.clear();
                    let token = Arc::downgrade(&live);
                    if let Some(now) = tokio::task::spawn_blocking(move || write_local(&text, token)).await? {
                        last = now;
                    }
                }
            }
            _ = tick.tick() => {
                if let Some((now, text)) = tokio::task::spawn_blocking(move || local_change(last)).await? {
                    last = now;
                    if incoming.own_change(now) {continue;}
                    incoming.clear();
                    outgoing=None;
                    if text.is_empty() {
                        if let Some((selection,offer))=tokio::task::spawn_blocking(move || Outgoing::from_pasteboard(now)).await? {
                            outgoing=Some(selection);
                            tracing::info!("Mac file offer ready");
                            if files_tx.send(offer).await.is_err(){return Ok(());}
                            continue;
                        }
                    }
                    if to_broker.send(Some(text)).is_err() { return Ok(()); }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    type Events = mpsc::UnboundedReceiver<ServerEvent>;

    fn channel() -> (Broker, Box<dyn CliprdrBackend>, Events) {
        let mut broker = Broker::default();
        let (tx, rx) = mpsc::unbounded_channel();
        broker.set_sender(tx);
        let backend = broker.build_cliprdr_backend();
        (broker, backend, rx)
    }
    fn offer(backend: &mut dyn CliprdrBackend) {
        backend.on_remote_copy(&[ClipboardFormat::new(TEXT)]);
    }
    fn next(rx: &mut Events) -> Option<ClipboardMessage> {
        let ServerEvent::ClipboardWithValidity {
            message,
            is_current,
            ..
        } = rx.try_recv().expect("missing CLIPRDR event")
        else {
            panic!("unguarded event")
        };
        is_current().then_some(message)
    }
    fn request(backend: &mut dyn CliprdrBackend) {
        backend.on_format_data_request(FormatDataRequest { format: TEXT });
    }
    #[test]
    fn unicode_and_line_endings_are_bounded() {
        assert_eq!(encode("a\nb"), b"a\0\r\0\n\0b\0\0\0");
        let s = "résumé\r\n東京 🎵";
        assert_eq!(decode(&encode(s)).as_deref(), Some("résumé\n東京 🎵"));
        assert_eq!(decode(&[b'a', 0, 0, 0, b'z', 0]).as_deref(), Some("a"));
        for malformed in [&[1][..], &[0, 216, 0, 0], &[0, 0]] {
            assert_eq!(decode(malformed), None);
        }
        assert!(!valid("nul\0here"));
        assert!(decode(&vec![0; 4 * MAX_BYTES + 4]).is_none());
        assert!(decode(&encode(&"x".repeat(MAX_BYTES + 1))).is_none());
    }
    #[test]
    fn no_clipboard_at_login_initial_offer_or_while_locked() {
        let (broker, mut backend, mut rx) = channel();
        let (guard, incoming, _files) = broker.attach();
        let enabled = guard.enabled();
        assert!(!*enabled.borrow());
        guard.set_locked(false);
        assert!(!*enabled.borrow());
        backend.on_ready();
        offer(&mut *backend);
        assert!(*enabled.borrow());
        assert!(rx.is_empty());
        guard.from_mac("temp".into());
        assert!(matches!(
            next(&mut rx),
            Some(ClipboardMessage::SendInitiateCopy(_))
        ));
        request(&mut *backend);
        guard.set_locked(true);
        assert!(next(&mut rx).is_none());
        assert!(!*enabled.borrow());
        offer(&mut *backend);
        guard.from_mac("ignored".into());
        assert!(rx.is_empty());
        guard.set_locked(false);
        request(&mut *backend);
        assert!(matches!(next(&mut rx), Some(ClipboardMessage::SendFormatData(d)) if d.is_error()));
        assert!(incoming.borrow().is_none());
        drop(guard);
        offer(&mut *backend);
        assert!(rx.is_empty());
    }
    #[test]
    fn stale_response_is_drained_before_requesting_new_copy() {
        let (broker, mut backend, mut rx) = channel();
        backend.on_ready();
        offer(&mut *backend);
        let (guard, incoming, _files) = broker.attach();
        guard.set_locked(false);
        offer(&mut *backend);
        assert!(matches!(
            next(&mut rx),
            Some(ClipboardMessage::SendInitiatePaste(TEXT))
        ));
        offer(&mut *backend);
        assert!(rx.is_empty());
        backend.on_format_data_response(FormatDataResponse::new_data(encode("previous")));
        assert!(incoming.borrow().is_none());
        assert!(matches!(
            next(&mut rx),
            Some(ClipboardMessage::SendInitiatePaste(TEXT))
        ));
        backend.on_format_data_response(FormatDataResponse::new_data(encode("current")));
        assert_eq!(incoming.borrow().as_deref(), Some("current"));
        assert!(rx.is_empty());
        guard.set_locked(true);
        assert_eq!(incoming.borrow().as_deref(), None);
    }
    #[test]
    fn a_new_client_cannot_receive_old_data_or_revive_an_old_worker() {
        let (broker, mut old, mut rx) = channel();
        old.on_ready();
        offer(&mut *old);
        let (before, _, _) = broker.attach();
        before.set_locked(false);
        before.from_mac("old".into());
        request(&mut *old);
        let mut new = broker.build_cliprdr_backend();
        assert!(next(&mut rx).is_none());
        assert!(next(&mut rx).is_none());
        assert!(!*before.enabled().borrow());
        let (after, _, _) = broker.attach();
        new.on_ready();
        offer(&mut *new);
        after.set_locked(false);
        before.from_mac("stale".into());
        drop(before);
        drop(old);
        assert!(rx.is_empty());
        after.from_mac("new".into());
        assert!(matches!(
            next(&mut rx),
            Some(ClipboardMessage::SendInitiateCopy(_))
        ));
        request(&mut *new);
        assert!(
            matches!(next(&mut rx),Some(ClipboardMessage::SendFormatData(d))
            if decode(d.data()).as_deref() == Some("new"))
        );
    }
    fn range(stream_id: u32, data_id: Option<u32>) -> FileContentsRequest {
        FileContentsRequest {
            stream_id,
            data_id,
            index: 0,
            position: 0,
            requested_size: 128,
            flags: FileContentsFlags::RANGE,
        }
    }
    #[test]
    fn request_streamed_folder_descriptors_without_source_drive_access() {
        let (_, backend, _) = channel();
        let flags = backend.client_capabilities();
        assert!(flags.contains(
            ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
                | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
        ));
    }
    fn ready_files(backend: &mut dyn CliprdrBackend) {
        let flags = backend.client_capabilities();
        assert!(flags.contains(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED));
        assert!(flags.contains(ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA));
        backend.on_process_negotiated_capabilities(flags);
        backend.on_ready();
        offer(backend);
    }
    fn example_files() -> Vec<FileDescriptor> {
        vec![FileDescriptor::new("東京.txt".to_owned()).with_file_size(3)]
    }
    #[test]
    fn mac_file_read_requires_the_current_offer_and_lock() {
        let (broker, mut backend, mut rx) = channel();
        ready_files(&mut *backend);
        let (guard, _, mut files) = broker.attach();
        guard.set_locked(false);
        guard.from_files(Message::Offer(12, example_files()));
        assert!(matches!(
            next(&mut rx),
            Some(ClipboardMessage::SendInitiateFileCopy(_))
        ));
        backend.on_lock(LockDataId(20));
        backend.on_file_contents_request(range(44, Some(20)));
        let Message::Request(req) = files.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(req.data_id, Some(12));
        guard.from_files(Message::Reply(FileContentsResponse::new_data_response(
            req.stream_id,
            vec![1, 2, 3],
        )));
        assert!(
            matches!(next(&mut rx), Some(ClipboardMessage::SendFileContentsResponse(r)) if
            r.stream_id()==44 && r.data()==[1,2,3])
        );
        backend.on_file_contents_request(range(44, Some(20)));
        let Message::Request(stale) = files.try_recv().unwrap() else {
            panic!()
        };
        guard.from_files(Message::Offer(13, example_files()));
        assert!(matches!(
            next(&mut rx),
            Some(ClipboardMessage::SendInitiateFileCopy(_))
        ));
        guard.from_files(Message::Reply(FileContentsResponse::new_data_response(
            stale.stream_id,
            vec![9],
        )));
        assert!(rx.is_empty());
        backend.on_file_contents_request(range(44, Some(20)));
        assert!(
            matches!(next(&mut rx),Some(ClipboardMessage::SendFileContentsResponse(r)) if r.is_error())
        );
        assert!(files.is_empty());
    }
    #[test]
    fn remote_file_offer_takes_precedence_and_is_cancelled_by_text() {
        let (broker, mut backend, mut rx) = channel();
        ready_files(&mut *backend);
        let (guard, _, mut files) = broker.attach();
        guard.set_locked(false);
        let format = ClipboardFormatId::new(0xc002);
        backend.on_remote_copy(&[
            ClipboardFormat::new(TEXT),
            ClipboardFormat::new(format).with_name(ironrdp_cliprdr::pdu::ClipboardFormatName::new(
                "FileGroupDescriptorW",
            )),
        ]);
        assert!(matches!(files.try_recv(), Ok(Message::Clear)));
        assert!(matches!(next(&mut rx),Some(ClipboardMessage::SendInitiatePaste(f)) if f==format));
        backend.on_remote_file_list(&example_files(), Some(21));
        let Message::Offer(id, list) = files.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(list.len(), 1);
        guard.from_files(Message::Request(range(42, Some(id))));
        let Some(ClipboardMessage::SendFileContentsRequest(req)) = next(&mut rx) else {
            panic!()
        };
        assert_eq!(req.data_id, Some(21));
        backend.on_file_contents_response(FileContentsResponse::new_data_response(
            req.stream_id,
            vec![1, 2, 3],
        ));
        assert!(
            matches!(files.try_recv(),Ok(Message::Reply(r)) if r.stream_id()==42 && r.data()==[1,2,3])
        );
        guard.from_files(Message::Request(range(42, Some(id))));
        let Some(ClipboardMessage::SendFileContentsRequest(stale)) = next(&mut rx) else {
            panic!()
        };
        offer(&mut *backend);
        assert!(matches!(files.try_recv(), Ok(Message::Clear)));
        backend.on_file_contents_response(FileContentsResponse::new_data_response(
            stale.stream_id,
            vec![9],
        ));
        assert!(files.is_empty());
        guard.from_files(Message::Request(range(42, Some(id))));
        assert!(matches!(files.try_recv(),Ok(Message::Reply(r)) if r.is_error()));
    }
    #[test]
    fn invalid_file_requests_and_descriptors_never_reach_the_worker() {
        assert!(!valid_offer(&[]));
        assert!(!valid_offer(&vec![example_files()[0].clone(); 10_001]));
        for dir in ["..", "", "/foo", "a/b"] {
            assert!(!valid_offer(&[
                FileDescriptor::new("a".to_owned()).with_relative_path(dir.to_owned())
            ]));
        }
        assert!(!valid_offer(&[FileDescriptor::new("🎵".repeat(130))]));
        assert!(!valid_request(&range(1, None), 0));
        let mut r = range(1, None);
        r.requested_size = MAX_CHUNK + 1;
        assert!(!valid_request(&r, 1));
        r.requested_size = 4;
        r.position = u64::MAX;
        assert!(!valid_request(&r, 1));
        let p = Pending::new(&range(5, None));
        assert!(p
            .reply(FileContentsResponse::new_data_response(2, vec![0; 129]))
            .is_error());
    }
    #[test]
    fn named_pasteboard_ignores_own_writes_and_concealed_items() {
        // crate::clipboard::pasteboard uses a per-test private board.
        let live = Arc::new(());
        let old = count();
        let now = write_local("café 🎵", Arc::downgrade(&live)).unwrap();
        assert_eq!(local_change(old), Some((now, "café 🎵".into())));
        assert_eq!(local_change(now), None);
        {
            let _guard = pasteboard_guard();
            autoreleasepool(|_| unsafe {
                let pb = pasteboard();
                begin_local_write(&pb);
                pb.setString_forType(&NSString::from_str("hidden"), NSPasteboardTypeString);
                pb.setString_forType(
                    &NSString::from_str("1"),
                    &NSString::from_str("org.nspasteboard.ConcealedType"),
                );
            });
        }
        assert!(local_change(now).unwrap().1.is_empty());
        drop(live);
        assert!(write_local("cancelled", Weak::new()).is_none());
    }
}
