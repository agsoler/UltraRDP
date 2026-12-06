//! The RDP surface belongs to the connection, not to either macOS session.
//! Switching workers or reopening capture forces an IDR on that same surface.

use super::{wire::Frame, Resolution, Session};
use crate::{capture::SharedDesktopSize, h264::Gfx};
use ironrdp_server::{
    DesktopSize, DisplayContext, DisplayUpdate, RdpServerDisplay, RdpServerDisplayUpdates,
    ServerResult,
};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::{sleep, sleep_until, Instant};

const FPS: u32 = 60;
const FRAME_TIME: Duration = Duration::from_nanos(1_000_000_000 / FPS as u64);
type Frames = watch::Receiver<Option<Arc<Frame>>>;

// A same-size EGFX repair replaces the update stream inside one connection.
// Do not tear down its virtual display. Only a new authenticated client or
// an expired repair can end a hold. Stale drops cannot cancel newer streams.
#[derive(Clone)]
pub struct Activity {
    tx: watch::Sender<Option<Session>>,
    generation: Arc<Mutex<u64>>,
}
impl Activity {
    pub fn new(tx: watch::Sender<Option<Session>>) -> Self {
        Self {
            tx,
            generation: Default::default(),
        }
    }
    fn begin(&self, size: Resolution) -> (u64, Session) {
        let mut g = self.generation.lock().unwrap();
        *g += 1;
        let session = Session { id: *g, size };
        self.tx.send_if_modified(|active| {
            if active.is_some() {
                return false;
            }
            *active = Some(session);
            true
        });
        (*g, self.tx.borrow().expect("active stream"))
    }
    fn end(&self, generation: u64) {
        let g = self.generation.lock().unwrap();
        if *g == generation {
            self.tx.send_replace(None);
        }
    }
    fn reset(&self) {
        let mut g = self.generation.lock().unwrap();
        *g += 1;
        self.tx.send_replace(None);
    }
}
impl ironrdp_server::ConnectionHandler for Activity {
    fn on_connection_info(&mut self, _: &ironrdp_server::ConnectionInfo) {
        self.reset();
    }
}

pub fn new_gfx(size: SharedDesktopSize, link_rtt_ms: Arc<AtomicU32>) -> Gfx {
    // The continuous server uses TCP only. Share the same RTT measurement
    // with macrdp's presentation watchdog as the normal server does.
    Gfx::new(
        size,
        FPS,
        20_000_000,
        2.0,
        2,
        0,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        false,
        Arc::new(AtomicU64::new(0)),
        link_rtt_ms,
    )
    .with_in_place_recovery()
}

pub struct Display {
    frames: Frames,
    gfx: Gfx,
    active: Activity,
    shared: SharedDesktopSize,
    fixed: Option<Resolution>,
    negotiated: Option<Resolution>,
}

pub fn make(
    frames: Frames,
    gfx: Gfx,
    active: Activity,
    shared: SharedDesktopSize,
    fixed: Option<Resolution>,
) -> Display {
    Display {
        frames,
        gfx,
        active,
        shared,
        fixed,
        negotiated: Some(fixed.unwrap_or(Resolution::DEFAULT)),
    }
}

#[async_trait::async_trait]
impl RdpServerDisplay for Display {
    async fn size(&mut self) -> DesktopSize {
        self.negotiated.unwrap_or(Resolution::DEFAULT).desktop()
    }

    async fn request_initial_size(&mut self, client: DesktopSize) -> DesktopSize {
        // A graphics reactivation and the login handoff retain the same size.
        // A new authenticated connection resets Activity before negotiation.
        let current = *self.active.tx.borrow();
        self.negotiated = current
            .map(|s| s.size)
            .or(self.fixed)
            .or_else(|| Resolution::requested(client).ok());
        let chosen = self.negotiated.unwrap_or(Resolution::DEFAULT);
        self.shared.set(chosen.width, chosen.height);
        tracing::info!(
            requested_width = client.width,
            requested_height = client.height,
            width = chosen.width,
            height = chosen.height,
            accepted = self.negotiated.is_some(),
            "UltraRDP initial size"
        );
        chosen.desktop()
    }

    async fn updates(
        &mut self,
        ctx: DisplayContext,
    ) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        let now = Instant::now();
        let size = self.negotiated.ok_or_else(|| {
            crate::capture::display_error(anyhow::anyhow!(
                "unsupported client dimensions; select a supported desktop size"
            ))
        })?;
        let (generation, session) = self.active.begin(size);
        let stream = Updates {
            frames: self.frames.clone(),
            gfx: self.gfx.clone(),
            active: self.active.clone(),
            generation,
            session,
            repairing: false,
            suppressed: ctx.display_suppressed,
            suppressed_since: None,
            negotiating_since: Some(now),
            pointer: true,
            force_idr: true,
            dirty: true,
            source: None,
            flushes: 0,
            next_send: now,
            black: Vec::new(),
        };
        Ok(Box::new(stream))
    }
}

struct Updates {
    frames: Frames,
    gfx: Gfx,
    active: Activity,
    generation: u64,
    session: Session,
    repairing: bool,
    suppressed: Arc<AtomicBool>,
    suppressed_since: Option<Instant>,
    negotiating_since: Option<Instant>,
    pointer: bool,
    force_idr: bool,
    dirty: bool,
    source: Option<(u64, u64)>,
    flushes: u8,
    next_send: Instant,
    black: Vec<u8>,
}

impl Drop for Updates {
    fn drop(&mut self) {
        if self.repairing {
            let activity = self.active.clone();
            let generation = self.generation;
            tokio::spawn(async move {
                sleep(Duration::from_secs(15)).await;
                activity.end(generation);
            });
        } else {
            self.active.end(self.generation);
        }
    }
}

impl Updates {
    // Never hold a watch lock across an encode, or retain an Arc afterwards.
    // The worker can then patch the framebuffer in place between submissions.
    fn submit(&mut self) -> anyhow::Result<()> {
        let latest = {
            let slot = self.frames.borrow_and_update();
            // A change can race the flush timer. Count it as fresh even if
            // the timer won the select, so it gets its own trailing frames.
            self.dirty |= slot.has_changed();
            slot.clone().filter(|frame| frame.session == self.session)
        };
        let source = latest.as_ref().map(|f| f.source());
        let bgra = match latest.as_ref() {
            Some(f) => {
                anyhow::ensure!(
                    f.bgra.len() == self.session.size.bytes(),
                    "invalid continuous desktop size"
                );
                f.bgra.as_slice()
            }
            None => {
                // The outgoing desktop must disappear even if the next
                // worker is delayed or cannot start at all.
                self.black.resize(self.session.size.bytes(), 0);
                self.black.as_slice()
            }
        };
        let keyframe = self.force_idr || source != self.source;
        let flush = !self.dirty && !keyframe;
        if !self
            .gfx
            .submit_bgra(bgra, self.session.size.stride(), keyframe, flush)?
        {
            // Negotiation changed under us. Retry the current picture, even
            // if the capture worker never sends another update.
            self.negotiating_since = Some(Instant::now());
            self.force_idr = true;
            return Ok(());
        }
        if source != self.source && source.is_some_and(|(_, capture)| capture != 0) {
            tracing::info!("requested H.264 keyframe after capture restart");
        }
        self.source = source;
        self.force_idr = false;
        self.dirty = false;
        // As in macrdp's native capture loop, flush mstsc's presentation
        // queue after the final change. Keep polling the blank detector on
        // an idle display, always using the newest picture from the watch.
        self.flushes = if flush {
            self.flushes.saturating_sub(1)
        } else {
            4
        };
        self.next_send = Instant::now()
            + if self.flushes > 0 {
                FRAME_TIME
            } else {
                Duration::from_secs(1)
            };
        Ok(())
    }
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for Updates {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        if std::mem::take(&mut self.pointer) {
            return Ok(Some(DisplayUpdate::DefaultPointer));
        }
        loop {
            // The only reactivation allowed is macrdp's same-size repair of
            // a blank mstsc presentation. Keep the encoder and EGFX surface.
            if self.gfx.take_reactivate_request().is_some() {
                self.repairing = true;
                return Ok(Some(DisplayUpdate::Resize(self.session.size.desktop())));
            }
            if self.frames.has_changed().is_err() {
                return Ok(None);
            }
            let now = Instant::now();
            if !self.gfx.pipeline_ready() {
                if self.negotiating_since.get_or_insert(now).elapsed() > Duration::from_secs(15) {
                    return Err(crate::capture::display_error(anyhow::anyhow!(
                        "continuous desktop requires an H.264-capable RDP graphics channel"
                    )));
                }
                // Do not queue bitmap strips ahead of the graphics channel.
                // The watch coalesces all pre-negotiation updates for us.
                sleep(FRAME_TIME).await;
                continue;
            }
            if self.negotiating_since.take().is_some() {
                self.force_idr = true;
            }
            // mstsc can signal suppression briefly during the handshake.
            // Let the initial IDR and its trailing frames through first.
            if self.suppressed.load(Ordering::Relaxed) {
                if self.suppressed_since.get_or_insert(now).elapsed() >= Duration::from_secs(1) {
                    sleep(Duration::from_millis(50)).await;
                    continue;
                }
            } else if self.suppressed_since.take().is_some() {
                self.force_idr = true;
            }
            if crate::RESYNC_VIDEO.swap(false, Ordering::Relaxed) {
                self.gfx.force_keyframe();
                self.force_idr = true;
            }
            if self.dirty || self.force_idr || now >= self.next_send {
                self.submit().map_err(crate::capture::display_error)?;
                // EGFX ships asynchronously. Let IronRDP process its output
                // and acks even under a continuous stream of desktop updates.
                tokio::task::yield_now().await;
                continue;
            }
            // next_update is cancelled for every competing IronRDP event.
            // Persist the absolute deadline and the dirty bit across calls.
            tokio::select! {
                changed = self.frames.changed() => {
                    if changed.is_err() {
                        return Ok(None);
                    }
                    self.dirty = true;
                }
                _ = sleep_until(self.next_send.min(now + Duration::from_millis(50))) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn client_size_survives_repair_but_a_reconnect_can_select_another_size() {
        let (events, _) = watch::channel(None);
        let active = Activity::new(events);
        let (_, frames) = watch::channel(None);
        let shared = SharedDesktopSize::new(1920, 1080);
        let gfx = new_gfx(shared.clone(), Arc::new(AtomicU32::new(0)));
        let mut display = make(frames, gfx, active.clone(), shared.clone(), None);
        let wide = Resolution::new(3038, 1520).unwrap();
        let hd = Resolution::DEFAULT;
        assert_eq!(
            display.request_initial_size(wide.desktop()).await,
            wide.desktop()
        );
        let (generation, _) = active.begin(wide);
        assert_eq!(
            display.request_initial_size(hd.desktop()).await,
            wide.desktop()
        );
        assert_eq!(shared.get(), (3038, 1520));
        active.end(generation);
        active.reset();
        assert_eq!(
            display.request_initial_size(hd.desktop()).await,
            hd.desktop()
        );
        assert_eq!(shared.get(), (1920, 1080));
        display.fixed = Some(wide);
        assert_eq!(
            display.request_initial_size(hd.desktop()).await,
            wide.desktop()
        );
        assert_eq!(shared.get(), (3038, 1520));
    }

    #[test]
    fn repair_preserves_worker_but_new_login_resets_it() {
        let (tx, mut rx) = watch::channel(None);
        let activity = Activity::new(tx);
        let (first, session) = activity.begin(Resolution::DEFAULT);
        assert_eq!(*rx.borrow_and_update(), Some(session));
        let (repair, same) = activity.begin(Resolution::DEFAULT);
        assert_eq!(same, session);
        activity.end(first);
        assert!(!rx.has_changed().unwrap());
        assert_eq!(*rx.borrow(), Some(session));
        activity.reset();
        assert!(rx.borrow_and_update().is_none());
        let (second, next) = activity.begin(Resolution::new(2560, 1440).unwrap());
        assert_ne!(next.id, session.id);
        activity.end(repair);
        assert_eq!(*rx.borrow(), Some(next));
        activity.end(second);
        assert!(rx.borrow().is_none());
    }
}
