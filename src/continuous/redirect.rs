//! The desktop opens a second stream on the same peer-checked Unix listener.
//! Large picture writes and clipboard transfers never hold up each other's input.
//! A per-attachment ticket pairs it with the live display. No new TCP port,
//! no persistent files, and no such stream in the privileged login worker.
use super::{clip, console, file_wire::MAX_MESSAGE, files::Message, peer, session_path, sound};
use anyhow::{ensure, Result};
use std::{
    future::{pending, Future},
    path::Path,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::{mpsc, watch},
    time::{interval, timeout, MissedTickBehavior},
};

pub(super) async fn optional(task: impl Future<Output = Result<()>>) {
    if let Err(err) = task.await {
        tracing::warn!(%err, "desktop redirection stopped");
    }
    pending().await
}

type Ticket = [u8; 16];
pub(super) async fn ticket(r: &mut (impl AsyncRead + Unpin)) -> Result<Ticket> {
    let mut t = [0; 16];
    r.read_exact(&mut t).await?;
    ensure!(&t[..4] == b"UR03", "invalid desktop channel ticket");
    Ok(t)
}

const CAPS: u8 = 1;
const LOCK: u8 = 2;
const TEXT: u8 = 3;
const PCM: u8 = 4;
const FILE: u8 = 5;
const AUDIO: u8 = 1;
const CLIP: u8 = 2;
type Writer = tokio::net::unix::OwnedWriteHalf;

fn valid(tag: u8, n: usize) -> bool {
    match tag {
        FILE => (1..=MAX_MESSAGE).contains(&n),
        TEXT => n <= clip::MAX_BYTES,
        PCM => n > 0 && n <= sound::MAX_PCM && n % 4 == 0,
        CAPS | LOCK => n == 1,
        _ => false,
    }
}
async fn send(w: &mut (impl AsyncWrite + Unpin), tag: u8, bytes: &[u8]) -> Result<()> {
    ensure!(valid(tag, bytes.len()), "invalid desktop channel message");
    let mut h = [tag; 5];
    h[1..].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
    w.write_all(&h).await?;
    w.write_all(bytes).await?;
    Ok(())
}

// Only cancel a read when closing the entire stream. Reject bad lengths
// before allocating and never include pasted text or samples in logs.
async fn read(r: &mut (impl AsyncRead + Unpin)) -> Result<(u8, Vec<u8>)> {
    let tag = r.read_u8().await?;
    let n = r.read_u32_le().await? as usize;
    ensure!(valid(tag, n), "invalid desktop channel header");
    let mut data = vec![0; n];
    r.read_exact(&mut data).await?;
    Ok((tag, data))
}

#[derive(Clone, Default)]
pub(super) struct Channels {
    pub audio: sound::Broker,
    pub clip: clip::Broker,
}

pub(super) struct Session {
    pub ticket: Ticket,
    audio: watch::Receiver<bool>,
    source: sound::Source,
    guard: clip::Guard,
    text: watch::Receiver<Option<String>>,
    files: mpsc::Receiver<Message>,
}

impl Channels {
    pub fn session(&self) -> Session {
        let mut t = *b"UR03............";
        // Both sockets require the correct peer uid. The ticket distinguishes
        // successive authenticated desktop attachments by the same broker.
        if getrandom::getrandom(&mut t[4..]).is_err() {
            // Fail only optional redirection if randomness is unavailable.
            t[4..].fill(0);
        }
        let (guard, text, files) = self.clip.attach();
        Session {
            ticket: t,
            guard,
            text,
            files,
            audio: self.audio.subscribe(),
            source: self.audio.source(),
        }
    }
}
impl Session {
    pub async fn connect(self, base: &Path, user: u32) -> Result<()> {
        ensure!(self.ticket[4..] != [0; 12], "desktop ticket unavailable");
        let mut stream = UnixStream::connect(session_path(base, false)).await?;
        peer(&stream, user)?;
        ensure!(console() == Some(user), "desktop changed");
        stream.write_all(&self.ticket).await?;
        let (mut r, mut w) = stream.into_split();
        let Self {
            guard,
            mut text,
            mut files,
            mut audio,
            source,
            ..
        } = self;
        let mut clip = guard.enabled();
        let receive = async {
            let mut locked = true;
            loop {
                let (tag, data) = read(&mut r).await?;
                match tag {
                    LOCK if data[0] <= 1 => {
                        locked = data[0] == 1;
                        guard.set_locked(locked);
                        tracing::info!(locked, "desktop redirection lock state");
                    }
                    TEXT if !locked => guard.from_mac(String::from_utf8(data)?),
                    FILE if !locked => guard.from_files(Message::decode(&data)?),
                    PCM if !locked => source.push(data),
                    FILE | TEXT | PCM => (),
                    _ => anyhow::bail!("invalid desktop channel direction"),
                }
            }
            #[allow(unreachable_code)]
            Ok::<_, anyhow::Error>(())
        };
        let transmit = async {
            // A client can decline CLIPRDR and still request RDPSND. Keep
            // delivering its audio even if the clipboard backend is dropped.
            let mut have_clip = true;
            loop {
                let caps = u8::from(*audio.borrow_and_update()) * AUDIO
                    | u8::from(have_clip && *clip.borrow_and_update()) * CLIP;
                send(&mut w, CAPS, &[caps]).await?;
                loop {
                    tokio::select! {
                        biased;
                        c = audio.changed() => { c?; break; }
                        c = clip.changed(), if have_clip => { have_clip = c.is_ok(); break; }
                        file = files.recv(), if have_clip => {
                            let Some(msg) = file else { have_clip=false; break; };
                            if caps & CLIP != 0 {
                                send(&mut w,FILE,&msg.encode()?).await?;
                            }
                        }
                        c = text.changed(), if have_clip => {
                            if c.is_err() { have_clip = false; break; }
                            let value = text.borrow_and_update().clone();
                            if let Some(s) = value.filter(|_| caps & CLIP != 0) {
                                send(&mut w, TEXT, s.as_bytes()).await?;
                            }
                        }
                    }
                }
            }
            #[allow(unreachable_code)]
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! { r = receive => r, r = transmit => r }
    }
}

pub(super) struct Endpoint<'a> {
    pub listener: &'a UnixListener,
    pub broker: u32,
    pub ticket: Ticket,
}
impl Endpoint<'_> {
    pub async fn serve(self, display: u32) -> Result<()> {
        let stream = loop {
            let (mut s, _) = self.listener.accept().await?;
            if peer(&s, self.broker).is_err() {
                continue;
            }
            if let Ok(Ok(t)) = timeout(Duration::from_secs(2), ticket(&mut s)).await {
                if t == self.ticket && t[4..] != [0; 12] {
                    break s;
                }
            }
        };
        let (mut r, w) = stream.into_split();
        let (caps, state) = watch::channel(0u8);
        let (paste, from_client) = watch::channel(None);
        let (publish, destination) = watch::channel::<Option<mpsc::Sender<Message>>>(None);
        let inbound = async {
            loop {
                let (tag, data) = read(&mut r).await?;
                match tag {
                    CAPS if data[0] & !(AUDIO | CLIP) == 0 => {
                        caps.send_replace(data[0]);
                    }
                    TEXT => {
                        if *caps.borrow() & CLIP != 0 && unlocked() {
                            paste.send_replace(Some(String::from_utf8(data)?));
                        }
                    }
                    FILE => {
                        if *caps.borrow() & CLIP != 0 && unlocked() {
                            let dest = destination.borrow().clone();
                            if let Some(dest) = dest {
                                let _ = dest.send(Message::decode(&data)?).await;
                            }
                        }
                    }
                    _ => anyhow::bail!("invalid broker channel direction"),
                }
            }
            #[allow(unreachable_code)]
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            result = inbound => result,
            result = desktop(display, w, state, from_client, publish) => result,
        }
    }
}

fn unlocked() -> bool {
    super::console() == Some(unsafe { libc::geteuid() })
        && crate::virtual_display::screen_is_locked() == Some(false)
}

async fn desktop(
    display: u32,
    mut w: Writer,
    mut caps: watch::Receiver<u8>,
    mut paste: watch::Receiver<Option<String>>,
    publish: watch::Sender<Option<mpsc::Sender<Message>>>,
) -> Result<()> {
    let mut poll = interval(Duration::from_millis(150));
    poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut previous = None;
    let mut capture: Option<sound::Capture> = None;
    let mut playback = super::output::Playback::default();
    let mut forwarder = None;
    let mut files_out = None;
    let (copies, mut copied) = watch::channel(None);
    loop {
        let open = unlocked();
        let requested = *caps.borrow_and_update();
        playback.update(requested & AUDIO != 0);
        let flags = if open { requested } else { 0 };
        if previous != Some((open, flags)) {
            tracing::info!(
                open,
                audio = flags & AUDIO != 0,
                clipboard = flags & CLIP != 0,
                "desktop redirection"
            );
            if previous.map(|p: (bool, u8)| p.0) != Some(open) {
                send(&mut w, LOCK, &[u8::from(!open)]).await?;
            }
            let changed = previous.map_or(0, |p| p.1) ^ flags;
            if changed & AUDIO != 0 {
                capture = (flags & AUDIO != 0).then(|| sound::Capture::start(display));
            }
            if changed & CLIP != 0 {
                // Skip previous clipboard values, including anything copied
                // while locked. Deactivation drops the polling task inline.
                paste.borrow_and_update();
                copied.borrow_and_update();
                publish.send_replace(None);
                forwarder = None;
                files_out = None;
                if flags & CLIP != 0 {
                    let (send_file, outbound) = mpsc::channel(4);
                    let (to_desktop, receive_file) = mpsc::channel(8);
                    publish.send_replace(Some(to_desktop));
                    files_out = Some(outbound);
                    forwarder = Some(Box::pin(clip::desktop(
                        copies.clone(),
                        paste.clone(),
                        send_file,
                        receive_file,
                    )));
                }
            }
            previous = Some((open, flags));
        }
        tokio::select! {
            c = caps.changed() => { c?; }
            _ = poll.tick() => {}
            result = async { forwarder.as_mut().unwrap().as_mut().await }, if forwarder.is_some() => {
                if let Err(e) = result {tracing::warn!(%e,"clipboard stopped");}
                publish.send_replace(None);
                files_out = None;
                forwarder = None;
            }
            file = async { files_out.as_mut().unwrap().recv().await }, if files_out.is_some() => {
                if let Some(msg) = file {
                    if unlocked() {
                        send(&mut w,FILE,&msg.encode()?).await?;
                    }
                } else { files_out = None; }
            }
            c = copied.changed(), if forwarder.is_some() => {
                c?;
                let value = copied.borrow_and_update().clone();
                if let Some(s) = value.filter(|_| unlocked()) {
                    send(&mut w,TEXT,s.as_bytes()).await?;
                }
            }
            pcm = async { capture.as_mut().unwrap().recv().await }, if capture.is_some() => {
                if let Some(data) = pcm {
                    if !unlocked() { continue; }
                    send(&mut w, PCM, &data).await?;
                } else {
                    tracing::warn!("audio capture stopped");
                    capture = None;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn messages_preserve_unicode_and_pcm_boundaries() {
        let mut buf = Vec::new();
        let text = "résumé\r\n東京 🎵";
        send(&mut buf, TEXT, text.as_bytes()).await.unwrap();
        send(&mut buf, PCM, &[1, 2, 3, 4]).await.unwrap();
        send(&mut buf, LOCK, &[1]).await.unwrap();
        let mut s = buf.as_slice();
        assert_eq!(
            read(&mut s).await.unwrap(),
            (TEXT, text.as_bytes().to_vec())
        );
        assert_eq!(read(&mut s).await.unwrap(), (PCM, vec![1, 2, 3, 4]));
        assert_eq!(read(&mut s).await.unwrap(), (LOCK, vec![1]));
        assert!(s.is_empty());
    }
    #[tokio::test]
    async fn reject_oversize_truncated_or_unknown_records() {
        for (tag, len) in [
            (TEXT, clip::MAX_BYTES + 1),
            (PCM, 3),
            (PCM, sound::MAX_PCM + 4),
            (LOCK, 0),
            (CAPS, 2),
            (32, 4),
            (TEXT, usize::MAX),
        ] {
            let mut buf = vec![tag];
            buf.extend_from_slice(&(len as u32).to_le_bytes());
            assert!(read(&mut buf.as_slice()).await.is_err());
            assert!(!valid(tag, len));
        }
        assert!(ticket(&mut b"MR02............".as_slice()).await.is_err());
        assert!(read(&mut b"\x03\x02\x00\x00\x00x".as_slice())
            .await
            .is_err());
    }
}
