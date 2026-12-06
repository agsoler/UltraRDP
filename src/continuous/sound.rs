//! The broker negotiates RDPSND, but only the signed-in worker captures audio.
//! The local protocol carries raw stereo PCM, never client-controlled codecs.
use ironrdp_rdpsnd::{
    pdu::AudioFormat,
    server::{NegotiatedFormat, RdpsndError, RdpsndServerHandler},
};
use ironrdp_server::{
    AudioWave, ConnectionHandler, ConnectionInfo, ServerEvent, ServerEventSender,
    SoundServerFactory,
};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};

// Normally 3,528 bytes (20 ms at 44,100 stereo frames/s). Leave room for
// resampler block-size variation, but never queue a partial stereo frame.
pub(super) const MAX_PCM: usize = 16 * 1024;

#[derive(Debug, Default)]
struct State {
    connection: u64,
    generation: u64,
    sender: Option<mpsc::Sender<AudioWave>>,
    started: Option<Instant>,
    sent_first: bool,
}

#[derive(Debug, Clone)]
pub(super) struct Broker {
    state: Arc<Mutex<State>>,
    enabled: watch::Sender<bool>,
}

impl Default for Broker {
    fn default() -> Self {
        Self {
            state: Default::default(),
            enabled: watch::channel(false).0,
        }
    }
}

impl Broker {
    pub(super) fn subscribe(&self) -> watch::Receiver<bool> {
        self.enabled.subscribe()
    }

    /// Bind this IPC reader to one authenticated client. The worker can still
    /// have bytes in flight when the next client takes over the same broker.
    pub(super) fn source(&self) -> Source {
        Source {
            broker: self.clone(),
            connection: self.state.lock().unwrap().connection,
        }
    }

    fn reset(&self) {
        let mut state = self.state.lock().unwrap();
        state.connection += 1;
        state.started = None;
        self.enabled.send_replace(false);
    }
}

pub(super) struct Source {
    broker: Broker,
    connection: u64,
}

impl Source {
    pub(super) fn push(&self, pcm: Vec<u8>) {
        if pcm.is_empty() || pcm.len() > MAX_PCM || pcm.len() % 4 != 0 {
            return;
        }
        let mut state = self.broker.state.lock().unwrap();
        if self.connection != state.connection {
            return;
        }
        let (Some(start), Some(sender)) = (state.started, &state.sender) else {
            return;
        };
        // The pinned server drains its bounded audio queue on preemption.
        // A slow audio consumer must never stall the picture or controls.
        let wave = (pcm, start.elapsed().as_millis() as u32, None);
        if sender.try_send(wave).is_ok() && !state.sent_first {
            state.sent_first = true;
            tracing::info!("UltraRDP first desktop PCM wave queued for RDPSND");
        }
    }
}

impl ConnectionHandler for Broker {
    fn on_connection_info(&mut self, _: &ConnectionInfo) {
        self.reset();
    }
}

impl ServerEventSender for Broker {
    fn set_sender(&mut self, _: mpsc::UnboundedSender<ServerEvent>) {}
}

impl SoundServerFactory for Broker {
    fn set_audio_sender(&mut self, sender: mpsc::Sender<AudioWave>) {
        self.state.lock().unwrap().sender = Some(sender);
    }

    fn build_backend(&self) -> Box<dyn RdpsndServerHandler> {
        Box::new(Backend::new(self.clone()))
    }
}

#[derive(Debug)]
struct Backend {
    broker: Broker,
    formats: Vec<AudioFormat>,
    generation: Option<u64>,
}

impl Backend {
    fn new(broker: Broker) -> Self {
        Self {
            broker,
            formats: crate::audio::server_audio_formats(false, 0),
            generation: None,
        }
    }

    fn enable(&mut self) {
        let mut state = self.broker.state.lock().unwrap();
        state.generation += 1;
        self.generation = Some(state.generation);
        state.started = Some(Instant::now());
        state.sent_first = false;
        self.broker.enabled.send_replace(true);
        tracing::info!("UltraRDP RDPSND negotiated 44.1 kHz stereo PCM");
    }
}

impl RdpsndServerHandler for Backend {
    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn choose_format<'a>(
        &mut self,
        common: &'a [NegotiatedFormat],
    ) -> Option<&'a NegotiatedFormat> {
        common.first()
    }

    fn start(&mut self, _: &NegotiatedFormat) -> Result<(), Box<dyn RdpsndError>> {
        self.enable();
        Ok(())
    }

    fn stop(&mut self) {
        let Some(generation) = self.generation.take() else {
            return;
        };
        let mut state = self.broker.state.lock().unwrap();
        if state.generation == generation {
            state.started = None;
            self.broker.enabled.send_replace(false);
        }
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Dropping this handle immediately closes the private PCM queue and retires
/// the capture loop, including while ScreenCaptureKit is silent.
pub(super) struct Capture {
    generation: Arc<AtomicU64>,
    waves: mpsc::Receiver<AudioWave>,
}

impl Capture {
    pub(super) fn start(display: u32) -> Self {
        let (tx, waves) = mpsc::channel(3);
        let generation = Arc::new(AtomicU64::new(1));
        let active = generation.clone();
        let spawn = std::thread::Builder::new()
            .name("ultrardp-desktop-audio".into())
            .spawn(move || {
                crate::audio::boost_audio_qos();
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        tracing::warn!(%e, "cannot start desktop audio runtime");
                        return;
                    }
                };
                runtime.block_on(async move {
                    while !tx.is_closed() && active.load(Ordering::SeqCst) == 1 {
                        let result =
                            crate::audio::capture_desktop_pcm(display, tx.clone(), active.clone())
                                .await;
                        match result {
                            Ok(()) => break,
                            Err(e) => tracing::warn!(%e, "desktop audio unavailable, retrying"),
                        }
                        tokio::select! {
                            _ = tx.closed() => break,
                            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                        }
                    }
                });
            });
        if let Err(e) = spawn {
            tracing::warn!(%e, "cannot start desktop audio thread");
        }
        Self { generation, waves }
    }

    pub(super) async fn recv(&mut self) -> Option<Vec<u8>> {
        self.waves.recv().await.map(|(data, _, _)| data)
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.generation.store(0, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_negotiated_stereo_pcm_reaches_the_bounded_queue() {
        let mut broker = Broker::default();
        let (tx, mut rx) = mpsc::channel(1);
        broker.set_audio_sender(tx);
        let source = broker.source();
        let mut backend = Backend::new(broker.clone());
        let [pcm] = backend.get_formats() else {
            panic!("expected only PCM")
        };
        assert_eq!(pcm.format, ironrdp_rdpsnd::pdu::WaveFormat::PCM);
        assert_eq!(
            (pcm.n_channels, pcm.n_samples_per_sec, pcm.bits_per_sample),
            (2, 44100, 16)
        );
        source.push(vec![1; 4]);
        assert!(rx.try_recv().is_err());
        backend.enable();
        for n in [0, 1, 2, 3, MAX_PCM + 4] {
            source.push(vec![2; n]);
        }
        source.push(vec![3; 3528]);
        source.push(vec![4; 3528]);
        assert_eq!(rx.try_recv().unwrap().0, vec![3; 3528]);
        assert!(rx.try_recv().is_err());
        backend.stop();
        source.push(vec![5; 4]);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn stale_audio_and_stale_backend_shutdown_cannot_reach_replacement() {
        let mut broker = Broker::default();
        let (tx, mut rx) = mpsc::channel(2);
        broker.set_audio_sender(tx);
        let enabled = broker.subscribe();
        let old = broker.source();
        let mut first = Backend::new(broker.clone());
        first.enable();
        broker.reset();
        assert!(!*enabled.borrow());
        let mut second = Backend::new(broker.clone());
        second.enable();
        drop(first);
        assert!(*enabled.borrow());
        old.push(vec![1; 4]);
        broker.source().push(vec![2; 4]);
        assert_eq!(rx.try_recv().unwrap().0, vec![2; 4]);
        assert!(rx.try_recv().is_err());
        drop(second);
        assert!(!*enabled.borrow());
    }
}
