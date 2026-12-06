//! The RDP surface belongs to the connection, not to either macOS session.
//! Switching capture workers changes pixels and forces an IDR on that surface.

use super::{wire::Frame, HEIGHT, WIDTH};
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

const STRIDE: usize = WIDTH as usize * 4;
const PIXELS: usize = STRIDE * HEIGHT as usize;
const FPS: u32 = 60;
const FRAME_TIME: Duration = Duration::from_nanos(1_000_000_000 / FPS as u64);
const DESKTOP: DesktopSize = DesktopSize {
    width: WIDTH,
    height: HEIGHT,
};

type Frames = watch::Receiver<Option<Arc<Frame>>>;

// A same-size EGFX repair replaces the update stream inside one connection.
// Do not tear down its virtual display. Only a new authenticated client or
// an expired repair can end a hold. Stale drops cannot cancel newer streams.
#[derive(Clone)]
pub struct Activity {
    tx: watch::Sender<bool>,
    generation: Arc<Mutex<u64>>,
}
impl Activity {
    pub fn new(tx: watch::Sender<bool>) -> Self {
        Self {
            tx,
            generation: Default::default(),
        }
    }
    fn begin(&self) -> u64 {
        let mut g = self.generation.lock().unwrap();
        *g += 1;
        self.tx.send_if_modified(|active| {
            let was = *active;
            *active = true;
            !was
        });
        *g
    }
    fn end(&self, generation: u64) {
        let g = self.generation.lock().unwrap();
        if *g == generation {
            self.tx.send_replace(false);
        }
    }
    fn reset(&self) {
        let mut g = self.generation.lock().unwrap();
        *g += 1;
        self.tx.send_replace(false);
    }
}
impl ironrdp_server::ConnectionHandler for Activity {
    fn on_connection_info(&mut self, _: &ironrdp_server::ConnectionInfo) {
        self.reset();
    }
}

pub fn new_gfx(size: SharedDesktopSize, link_rtt_ms: Arc<AtomicU32>) -> Gfx {
    size.set(WIDTH, HEIGHT);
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
}

pub struct Display {
    frames: Frames,
    gfx: Gfx,
    active: Activity,
}

pub fn make(frames: Frames, gfx: Gfx, active: Activity) -> Display {
    Display {
        frames,
        gfx,
        active,
    }
}

#[async_trait::async_trait]
impl RdpServerDisplay for Display {
    async fn size(&mut self) -> DesktopSize {
        DESKTOP
    }

    async fn request_initial_size(&mut self, _: DesktopSize) -> DesktopSize {
        DESKTOP
    }

    async fn updates(
        &mut self,
        ctx: DisplayContext,
    ) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        let now = Instant::now();
        let stream = Updates {
            frames: self.frames.clone(),
            gfx: self.gfx.clone(),
            active: self.active.clone(),
            generation: self.active.begin(),
            repairing: false,
            suppressed: ctx.display_suppressed,
            suppressed_since: None,
            negotiating_since: Some(now),
            pointer: true,
            force_idr: true,
            dirty: true,
            epoch: None,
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
    repairing: bool,
    suppressed: Arc<AtomicBool>,
    suppressed_since: Option<Instant>,
    negotiating_since: Option<Instant>,
    pointer: bool,
    force_idr: bool,
    dirty: bool,
    epoch: Option<u64>,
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
            slot.clone()
        };
        let epoch = latest.as_ref().map(|f| f.epoch);
        let bgra = match latest.as_ref() {
            Some(f) => {
                anyhow::ensure!(f.bgra.len() == PIXELS, "invalid continuous desktop size");
                f.bgra.as_slice()
            }
            None => {
                // The outgoing desktop must disappear even if the next
                // worker is delayed or cannot start at all.
                self.black.resize(PIXELS, 0);
                self.black.as_slice()
            }
        };
        let keyframe = self.force_idr || epoch != self.epoch;
        let flush = !self.dirty && !keyframe;
        if !self.gfx.submit_bgra(bgra, STRIDE, keyframe, flush)? {
            // Negotiation changed under us. Retry the current picture, even
            // if the capture worker never sends another update.
            self.negotiating_since = Some(Instant::now());
            self.force_idr = true;
            return Ok(());
        }
        self.epoch = epoch;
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
                return Ok(Some(DisplayUpdate::Resize(DESKTOP)));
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
    #[test]
    fn repair_preserves_worker_but_new_login_resets_it() {
        let (tx, mut rx) = watch::channel(false);
        let activity = Activity::new(tx);
        let first = activity.begin();
        assert!(*rx.borrow_and_update());
        let repair = activity.begin();
        activity.end(first);
        assert!(!rx.has_changed().unwrap());
        assert!(*rx.borrow());
        activity.reset();
        assert!(!*rx.borrow_and_update());
        let second = activity.begin();
        activity.end(repair);
        assert!(*rx.borrow());
        activity.end(second);
        assert!(!*rx.borrow());
    }
}
