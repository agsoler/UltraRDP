//! Text-only CLIPRDR. Only the signed-in worker touches NSPasteboard. Neither
//! side publishes the clipboard already present when the session starts.
use ironrdp_cliprdr::{
    backend::{ClipboardMessage, CliprdrBackend, CliprdrBackendFactory},
    pdu::{
        ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsRequest,
        FileContentsResponse, FormatDataRequest, FormatDataResponse, LockDataId,
        OwnedFormatDataResponse,
    },
};
use ironrdp_server::{CliprdrServerFactory, ServerEvent, ServerEventSender};
use std::{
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
        f.write_str("UltraRDP text clipboard")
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
}

struct Attached {
    enabled: watch::Sender<bool>,
    to_mac: watch::Sender<Text>,
    locked: bool,
}

impl State {
    fn active(&self) -> bool {
        self.ready && self.attached.as_ref().is_some_and(|a| !a.locked)
    }
    fn invalidate(&mut self) {
        self.local = None;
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
    fn push(&self, message: ClipboardMessage, sent: Option<Arc<AtomicBool>>) {
        let Some(tx) = &self.tx else { return };
        let version = Arc::downgrade(&self.version);
        let (completion, _) = oneshot::channel();
        let _ = tx.send(ServerEvent::ClipboardWithValidity {
            message,
            completion,
            is_current: Box::new(move || {
                let current = version.strong_count() != 0;
                if let Some(sent) = &sent {
                    sent.store(current, Ordering::Release);
                }
                current
            }),
        });
    }
    fn advertise(&self) {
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
    pub fn attach(&self) -> (Guard, watch::Receiver<Text>) {
        let mut s = self.0.lock().unwrap();
        s.detach();
        s.worker += 1;
        let (enabled, rx) = watch::channel(false);
        let (to_mac, incoming) = watch::channel(None);
        s.attached = Some(Attached {
            enabled,
            to_mac,
            locked: true,
        });
        (
            Guard {
                broker: self.clone(),
                worker: s.worker,
                enabled: rx,
            },
            incoming,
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
        s.channel += 1;
        Box::new(Backend {
            broker: self.clone(),
            channel: s.channel,
            first: true,
            pending: None,
            wanted: Weak::new(),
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
    pending: Option<(Weak<()>, Arc<AtomicBool>)>,
    wanted: Weak<()>,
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
            .is_some_and(|(_, sent)| sent.load(Ordering::Acquire))
        {
            return;
        }
        let sent = Arc::new(AtomicBool::new(false));
        self.pending = Some((std::mem::take(&mut self.wanted), sent.clone()));
        s.push(ClipboardMessage::SendInitiatePaste(TEXT), Some(sent));
    }
}

impl CliprdrBackend for Backend {
    fn temporary_directory(&self) -> &str {
        "/tmp"
    }
    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::empty()
    }
    fn on_process_negotiated_capabilities(&mut self, _: ClipboardGeneralCapabilityFlags) {}
    fn on_ready(&mut self) {
        let mut s = self.broker.0.lock().unwrap();
        if s.channel != self.channel {
            return;
        }
        s.ready = true;
        if let Some(a) = &s.attached {
            a.enabled.send_replace(!a.locked);
        }
        tracing::info!("UltraRDP Unicode clipboard channel ready");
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
        if ok || s.channel != self.channel || !s.active() || s.local.is_none() || s.retries >= 3 {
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
        if formats.iter().any(|f| f.id == TEXT) {
            self.wanted = Arc::downgrade(&s.version);
            drop(s);
            self.fetch();
        }
    }
    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let Some((version, sent)) = self.pending.take() else {
            return;
        };
        if !sent.load(Ordering::Acquire) {
            self.pending = Some((version, sent));
            return;
        }
        let s = self.broker.0.lock().unwrap();
        if s.channel != self.channel || !s.active() {
            return;
        }
        if version.strong_count() == 0 {
            drop(s);
            self.fetch();
        } else if !response.is_error() {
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
    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        let s = self.broker.0.lock().unwrap();
        if s.channel == self.channel {
            s.push(
                ClipboardMessage::SendFileContentsResponse(FileContentsResponse::new_error(
                    request.stream_id,
                )),
                None,
            );
        }
    }
    fn on_file_contents_response(&mut self, _: FileContentsResponse<'_>) {}
    fn on_lock(&mut self, _: LockDataId) {}
    fn on_unlock(&mut self, _: LockDataId) {}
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
) -> anyhow::Result<()> {
    let live = Arc::new(());
    let mut last = tokio::task::spawn_blocking(count).await?;
    loop {
        tokio::select! {
            _ = to_broker.closed() => return Ok(()),
            r = from_broker.changed() => {
                if r.is_err() { return Ok(()); }
                let text = from_broker.borrow_and_update().clone();
                if let Some(text) = text {
                    let token = Arc::downgrade(&live);
                    if let Some(now) = tokio::task::spawn_blocking(move || write_local(&text, token)).await? {
                        last = now;
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(180)) => {
                if let Some((now, text)) = tokio::task::spawn_blocking(move || local_change(last)).await? {
                    last = now;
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
        let (guard, incoming) = broker.attach();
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
        let (guard, incoming) = broker.attach();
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
        let (before, _) = broker.attach();
        before.set_locked(false);
        before.from_mac("old".into());
        request(&mut *old);
        let mut new = broker.build_cliprdr_backend();
        assert!(next(&mut rx).is_none());
        assert!(next(&mut rx).is_none());
        assert!(!*before.enabled().borrow());
        let (after, _) = broker.attach();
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
