//! A single RDP endpoint across macOS login. Only the unprivileged broker
//! accepts TCP. A worker exports pixels and consumes bounded input locally.
//! Neither the login agent nor the desktop agent knows the RDP credential.
mod clip;
mod display;
#[cfg(test)]
pub(crate) use display::new_gfx as test_continuous_gfx;
mod file_wire;
mod files;
mod incoming;
mod input;
mod output;
mod redirect;
mod resolution;
mod sound;
mod wire;
mod worker;

use anyhow::{bail, ensure, Context, Result};
use ironrdp_server::{
    ConnectionHandler, Credentials, KeyboardEvent, MouseEvent, RdpServer, RdpServerInputHandler,
};
use std::{
    fs,
    net::{Ipv4Addr, SocketAddr},
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{atomic::AtomicU32, Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    net::{UnixListener, UnixStream},
    sync::{mpsc, watch},
    time::sleep,
};

use resolution::{Resolution, Session};
const BASE: &str = "/Library/Application Support/UltraRDP";
type Packet = [u8; 16];
type Feed = watch::Sender<Option<Arc<wire::Frame>>>;

fn console() -> Option<u32> {
    fs::metadata("/dev/console").ok().map(|m| m.uid())
}
fn session_path(base: &Path, login: bool) -> PathBuf {
    base.join(if login {
        "login/frames.sock"
    } else {
        "desktop/frames.sock"
    })
}
fn peer(stream: &UnixStream, uid: u32) -> Result<()> {
    ensure!(
        stream.peer_cred()?.uid() == uid,
        "incorrect local peer identity"
    );
    Ok(())
}
fn uid_at(base: &Path, role: &str) -> Result<u32> {
    let path = base.join(role);
    let file = fs::symlink_metadata(&path)?;
    ensure!(
        file.is_dir() && file.mode() & 0o022 == 0,
        "insecure runtime directory"
    );
    Ok(file.uid())
}
struct Settings {
    username: String,
    address: Ipv4Addr,
    port: u16,
    fixed: Option<Resolution>,
}

impl Settings {
    fn read(base: &Path) -> Result<Self> {
        let path = base.join("server.conf");
        let m = fs::symlink_metadata(&path)?;
        ensure!(
            m.is_file() && m.uid() == 0 && m.mode() & 0o022 == 0 && m.len() <= 256,
            "expected a small, root-owned, protected server.conf"
        );
        Self::parse(&fs::read_to_string(path)?)
    }

    fn parse(contents: &str) -> Result<Self> {
        let mut lines = contents.lines();
        let username = lines.next().context("missing account")?;
        ensure!(
            !username.is_empty()
                && username.len() <= 64
                && username.as_bytes()[0].is_ascii_alphanumeric()
                && username
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
            "invalid account name"
        );
        let address: Ipv4Addr = lines.next().context("missing address")?.parse()?;
        ensure!(
            address.is_private() && !matches!(address.octets()[3], 0 | 255),
            "use a private IPv4 host address on a /24 LAN"
        );
        let port: u16 = lines.next().context("missing port")?.parse()?;
        let fixed = match lines.next() {
            None | Some("auto") => None,
            Some(value) => Some(Resolution::parse(value)?),
        };
        ensure!(
            port >= 1024 && lines.next().is_none(),
            "bad port or extra fields"
        );
        Ok(Self {
            username: username.into(),
            address,
            port,
            fixed,
        })
    }
}

struct Lan(Ipv4Addr);
impl ConnectionHandler for Lan {
    fn on_accept(&mut self, addr: SocketAddr) -> bool {
        matches!(addr.ip(), std::net::IpAddr::V4(a)
            if a.octets()[..3] == self.0.octets()[..3] && !matches!(a.octets()[3], 0 | 255))
    }
}

// Each source receives its own queue. No key typed at the login window can
// migrate with a queued message to a different console. Overflow closes
// the queue so the worker releases all held keys instead of losing key-up.
#[derive(Clone, Default)]
struct Route(Arc<Mutex<Option<mpsc::Sender<Packet>>>>);
impl Route {
    fn send(&self, packet: Option<Packet>) {
        let Some(p) = packet else { return };
        let mut route = self.0.lock().unwrap();
        if let Some(tx) = route.as_ref() {
            if tx.try_send(p).is_err() {
                *route = None;
            }
        }
    }
    fn disconnect(&self) {
        self.0.lock().unwrap().take();
    }
    fn activate(&self) -> mpsc::Receiver<Packet> {
        let (tx, rx) = mpsc::channel(256);
        *self.0.lock().unwrap() = Some(tx);
        rx
    }
}
impl RdpServerInputHandler for Route {
    fn keyboard(&mut self, e: KeyboardEvent) {
        self.send(input::encode_keyboard(e))
    }
    fn mouse(&mut self, e: MouseEvent) {
        self.send(input::encode_mouse(e))
    }
}

async fn follow_console(
    base: PathBuf,
    user: u32,
    mut active: watch::Receiver<Option<Session>>,
    pictures: Feed,
    route: Route,
    channels: redirect::Channels,
    first_frame_limit: Duration,
) -> Result<()> {
    let mut epoch = 0;
    loop {
        route.disconnect();
        pictures.send_replace(None);
        let session = active
            .wait_for(Option::is_some)
            .await?
            .expect("active session");
        let Some(who) = console().filter(|id| *id == 0 || *id == user) else {
            sleep(Duration::from_millis(200)).await;
            continue;
        };
        let stream = match UnixStream::connect(session_path(&base, who == 0)).await {
            Ok(s) if peer(&s, who).is_ok() => s,
            _ => {
                sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let desktop = (who == user).then(|| channels.session());
        if console() != Some(who) || *active.borrow() != Some(session) {
            continue;
        }
        epoch += 1;
        tracing::info!(epoch, login = who == 0, "attaching macOS console");
        let (r, mut w) = stream.into_split();
        let mut changed = pictures.subscribe();
        let control = async {
            w.write_all(&session.size.header()).await?;
            if let Some(d) = &desktop {
                w.write_all(&d.ticket).await?;
            }
            tokio::time::timeout(
                first_frame_limit,
                changed.wait_for(|f| f.as_ref().is_some_and(|f| f.epoch == epoch)),
            )
            .await
            .context("console produced no first frame")??;
            let mut input = route.activate();
            let controls = async {
                while let Some(event) = input.recv().await {
                    if console() != Some(who) {
                        break;
                    }
                    w.write_all(&event).await?;
                }
                Ok::<_, anyhow::Error>(())
            };
            let extras = async {
                if let Some(d) = desktop {
                    d.connect(&base, user).await?;
                }
                Ok(())
            };
            tokio::select! {
                result = controls => result,
                _ = redirect::optional(extras) => unreachable!(),
            }
        };
        let switch = async {
            while console() == Some(who) {
                sleep(Duration::from_millis(100)).await;
            }
        };
        tokio::select! {
            biased;
            result=active.changed()=>{result?;},
            _=switch=>{},
            result=wire::receive(r,&pictures,epoch,session)=>if let Err(e)=result{tracing::info!(%e,"frame source ended")},
            result=control=>if let Err(e)=result{tracing::info!(%e,"input stream ended")},
        }
        route.disconnect();
        pictures.send_replace(None);
        drop(w);
        sleep(Duration::from_millis(60)).await;
    }
}

async fn serve(base: &Path, user: u32) -> Result<()> {
    ensure!(
        unsafe { libc::geteuid() } != 0,
        "refusing a root RDP listener"
    );
    let Settings {
        username,
        address,
        port,
        fixed,
    } = Settings::read(base)?;
    let state = base.join("broker");
    let secret = crate::read_password_file(&state.join("rdp.secret"))?;
    ensure!(
        secret.chars().count() >= 9 && !secret.contains(['\r', '\n']),
        "dedicated RDP password must be a single line of at least 9 characters"
    );
    let tls = crate::make_tls_acceptor(&state, None, None)?;
    let (pictures, frames) = watch::channel(None);
    let (active, connected) = watch::channel(None);
    let route = Route::default();
    let rtt = Arc::new(AtomicU32::new(0));
    let initial = fixed.unwrap_or(Resolution::DEFAULT);
    let shared = crate::capture::SharedDesktopSize::new(initial.width, initial.height);
    let gfx = display::new_gfx(shared.clone(), rtt.clone());
    let activity = display::Activity::new(active);
    let channels = redirect::Channels::default();
    let display = display::make(frames, gfx.clone(), activity.clone(), shared, fixed);
    let client_limit = fixed.is_none().then_some(ironrdp_server::DesktopSize {
        width: Resolution::MAX_EDGE,
        height: Resolution::MAX_EDGE,
    });
    let guard =
        crate::auth_guard::AuthGuardHandler::from_env().context("authentication guard required")?;
    let hooks = crate::conn_hooks::ConnectionHooks::new(vec![
        Box::new(Lan(address)),
        guard,
        Box::new(channels.audio.clone()),
        Box::new(activity),
    ]);
    let mut server = RdpServer::builder()
        .with_addr(SocketAddr::from((address, port)))
        .with_hybrid(tls.acceptor, tls.spki_der)
        .with_input_handler(route.clone())
        .with_display_handler(display)
        .with_sound_factory(Some(Box::new(channels.audio.clone())))
        .with_cliprdr_factory(Some(Box::new(channels.clip.clone())))
        .with_honor_client_desktop_size(client_limit)
        .with_gfx_factory(Some(Box::new(gfx)))
        .with_bitmap_codecs(crate::bitmap_codecs())
        .with_connection_handler(Some(Box::new(hooks)))
        .with_connection_policy(ironrdp_server::ConnectionPolicy::Preempt)
        .build();
    server.set_credentials(Some(Credentials {
        username,
        password: (*secret).clone(),
        domain: None,
    }));
    drop(secret);
    server.set_link_rtt_handle(rtt);
    tracing::info!(port, "starting UltraRDP on the configured LAN");
    tokio::select! {
        result=server.run()=>Ok(result?),
        result=follow_console(base.to_owned(),user,connected,pictures,route,channels,Duration::from_secs(20))=>result,
        _=crate::shutdown_signal()=>Ok(())
    }
}

async fn agent(base: &Path, login: bool, create_display: bool, broker: u32, me: u32) -> Result<()> {
    let path = session_path(base, login);
    if let Ok(m) = fs::symlink_metadata(&path) {
        ensure!(
            m.file_type().is_socket() && m.uid() == me,
            "refusing to replace foreign file"
        );
        fs::remove_file(&path)?;
    }
    let listener = UnixListener::bind(&path)?;
    // Cross-account Unix socket. No handshakes or user data before the
    // kernel verifies the other process's dedicated service uid.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o666))?;
    loop {
        let (mut stream, _) = listener.accept().await?;
        if peer(&stream, broker).is_err() || console() != Some(me) {
            continue;
        }
        let Ok(Ok(size)) =
            tokio::time::timeout(Duration::from_secs(3), Resolution::read(&mut stream)).await
        else {
            tracing::warn!("missing or invalid console size");
            continue;
        };
        if console() != Some(me) {
            continue;
        }
        let extra = if login {
            None
        } else {
            let Ok(Ok(ticket)) =
                tokio::time::timeout(Duration::from_secs(2), redirect::ticket(&mut stream)).await
            else {
                continue;
            };
            Some(redirect::Endpoint {
                listener: &listener,
                broker,
                ticket,
            })
        };
        if let Err(e) = worker::run(login, create_display, stream, size, extra).await {
            tracing::warn!(error=%e,"console worker stopped");
            sleep(Duration::from_millis(500)).await;
        }
    }
}

pub async fn start() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::INFO)
        .with_target(false)
        .init();
    let args: Vec<_> = std::env::args().skip(2).collect();
    ensure!(args.len() == 1, "--continuous needs one role");
    let role = args[0].as_str();
    let uid = unsafe { libc::geteuid() };
    let base = Path::new(BASE);
    let owner = fs::symlink_metadata(base)?;
    ensure!(
        owner.is_dir() && owner.mode() & 0o022 == 0 && owner.uid() == 0,
        "invalid state path"
    );
    let broker = uid_at(base, "broker")?;
    let user = uid_at(base, "desktop")?;
    ensure!(broker != 0 && user >= 500, "invalid service identity");
    ensure!(
        broker != user && uid_at(base, "login")? == 0,
        "separate service identity required"
    );
    let login = match role {
        "broker" if uid == broker => return serve(base, user).await,
        "login" if uid == 0 => true,
        "desktop" if uid == user => false,
        // A global Aqua LaunchAgent starts for every user. Exit successfully
        // for unrelated accounts so launchd won't retry the job indefinitely.
        "desktop" if uid >= 500 => return Ok(()),
        _ => bail!("role not allowed for this account"),
    };
    tokio::select! {
        _=crate::shutdown_signal()=>Ok(()),
        result=agent(base,login,!login,broker,uid)=>result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Exercise the broker with two real Unix connections and one continuous
    // client lifetime. No screen permissions, network ports or input device.
    #[tokio::test]
    async fn replace_worker_without_a_new_network_session() {
        use tokio::io::AsyncReadExt;
        use tokio::time::timeout;
        let me = unsafe { libc::geteuid() };
        if console() != Some(me) || me == 0 {
            return;
        }
        let base = std::env::temp_dir().join(format!("mrdp-{}", std::process::id()));
        let path = session_path(&base, false);
        fs::create_dir(&base).unwrap();
        fs::create_dir(base.join("desktop")).unwrap();
        let listener = UnixListener::bind(&path).unwrap();
        let (active, connected) = watch::channel(None);
        let (pictures, mut frames) = watch::channel(None);
        let route = Route::default();
        let task = tokio::spawn(follow_console(
            base.clone(),
            me,
            connected,
            pictures,
            route.clone(),
            redirect::Channels::default(),
            Duration::from_millis(500),
        ));
        let result = timeout(Duration::from_secs(5), async {
            let session = Session {
                id: 1,
                size: Resolution::new(1366, 768).unwrap(),
            };
            active.send_replace(Some(session));
            // A worker that connects but never produces pixels must lose
            // its lease without seeing input or losing the Windows session.
            let (mut silent, _) = listener.accept().await.unwrap();
            assert_eq!(Resolution::read(&mut silent).await.unwrap(), session.size);
            redirect::ticket(&mut silent).await.unwrap();
            route.send(Some([42; 16]));
            let mut held = [0; 16];
            assert_eq!(silent.read(&mut held).await.unwrap(), 0);
            assert!(route.0.lock().unwrap().is_none());
            assert_eq!(*active.borrow(), Some(session));
            for epoch in [2, 3] {
                let (mut sock, _) = listener.accept().await.unwrap();
                assert_eq!(Resolution::read(&mut sock).await.unwrap(), session.size);
                let ticket = redirect::ticket(&mut sock).await.unwrap();
                let frame = [epoch as u8; 4];
                wire::send_frame(&mut sock, session.size, (0, 0, 1, 1), 4, &frame, false)
                    .await
                    .unwrap();
                frames
                    .wait_for(|f| f.as_ref().is_some_and(|f| f.epoch == epoch))
                    .await
                    .unwrap();
                assert_eq!(&frames.borrow().as_ref().unwrap().bgra[..4], &frame);
                while route.0.lock().unwrap().is_none() {
                    tokio::task::yield_now().await;
                }
                let (mut extra, _) = listener.accept().await.unwrap();
                assert_eq!(redirect::ticket(&mut extra).await.unwrap(), ticket);
                route.send(Some([epoch as u8; 16]));
                let mut packet = [0; 16];
                sock.read_exact(&mut packet).await.unwrap();
                assert_eq!(packet, [epoch as u8; 16]);
                drop(sock);
                frames.wait_for(Option::is_none).await.unwrap();
                assert!(route.0.lock().unwrap().is_none());
                route.send(Some([99; 16]));
                assert_eq!(*active.borrow(), Some(session));
            }
        })
        .await;
        task.abort();
        let _ = task.await;
        drop(listener);
        fs::remove_file(path).unwrap();
        fs::remove_dir(base.join("desktop")).unwrap();
        fs::remove_dir(base).unwrap();
        result.expect("worker switch timed out");
    }
    #[test]
    fn lan_filter() {
        let mut lan = Lan("10.42.7.2".parse().unwrap());
        for (addr, expected) in [
            ("10.42.7.99:9000", true),
            ("10.42.8.99:9000", false),
            ("10.42.7.255:9000", false),
            ("203.0.113.8:9000", false),
            ("[::1]:9000", false),
        ] {
            assert_eq!(lan.on_accept(addr.parse().unwrap()), expected);
        }
    }

    #[test]
    fn server_config_is_explicit_and_private() {
        let ok = Settings::parse("operator\n10.42.7.2\n3393\n").unwrap();
        assert_eq!(ok.username, "operator");
        assert_eq!(ok.port, 3393);
        assert_eq!(ok.fixed, None);
        for (mode, expected) in [
            ("auto", None),
            ("2560x1440", Some(Resolution::new(2560, 1440).unwrap())),
        ] {
            let conf = format!("operator\n10.42.7.2\n3393\n{mode}\n");
            assert_eq!(Settings::parse(&conf).unwrap().fixed, expected);
            assert!(Settings::parse(&(conf + "more\n")).is_err());
        }
        for bad in [
            "operator\n0.0.0.0\n3393",
            "operator\n8.8.8.8\n3393",
            "operator\n10.42.7.0\n3393",
            "operator\n10.42.7.2\n0",
            "operator\n10.42.7.2\n65536",
            "operator\n10.42.7.2\n3393\nextra",
            "\n10.42.7.2\n3393",
            "../operator\n10.42.7.2\n3393",
        ] {
            assert!(Settings::parse(bad).is_err());
        }
    }

    #[test]
    fn input_does_not_cross_login() {
        let route = Route::default();
        let mut old = route.activate();
        route.send(Some([7; 16]));
        route.disconnect();
        route.send(Some([8; 16]));
        let mut new = route.activate();
        assert!(new.try_recv().is_err());
        assert_eq!(old.try_recv().unwrap(), [7; 16]);
        assert!(old.try_recv().is_err());
        route.send(Some([9; 16]));
        assert_eq!(new.try_recv().unwrap(), [9; 16]);
    }
}
