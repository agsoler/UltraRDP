//! Per-console capture and input. Only the broker speaks RDP. Its authenticated
//! local stream scopes the lifetime of capture, input and any virtual display.
use super::{input::Receiver, wire, Resolution};
use crate::capture::{CaptureDisplay, SharedDesktopSize};
use crate::{main_display, virtual_display};
use anyhow::{ensure, Context, Result};
use core_graphics::display::CGDisplay;
use ironrdp_server::{DisplayUpdate, PixelFormat, RdpServerDisplayUpdates};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;

struct Screen {
    id: u32,
    // Restore the old main screen before dropping our virtual display.
    _restore: Option<main_display::Guard>,
    owned: Option<virtual_display::VirtualDisplay>,
}

fn matches_size(id: u32, res: Resolution) -> bool {
    let display = CGDisplay::new(id);
    let size = display.bounds().size;
    display.is_active()
        && size.width.round() == f64::from(res.width)
        && size.height.round() == f64::from(res.height)
}

fn existing_screen(res: Resolution) -> Option<u32> {
    let main = CGDisplay::main().id;
    if matches_size(main, res) {
        return Some(main);
    }
    // A running macrdp may already own the intended virtual display. Never
    // attach to a random secondary physical monitor that happens to match.
    virtual_display::online_display_ids()
        .into_iter()
        .find(|&id| {
            matches_size(id, res)
                && virtual_display::online_display(id).identity.vendor == virtual_display::VENDOR_ID
        })
}

impl Screen {
    fn borrow(id: u32) -> Self {
        Self {
            id,
            _restore: None,
            owned: None,
        }
    }

    async fn acquire(login: bool, create_display: bool, res: Resolution) -> Result<Self> {
        tokio::task::spawn_blocking(|| {
            virtual_display::wake_displays_and_wait(Duration::from_secs(2));
        })
        .await?;
        if login {
            // Keep the secure console's actual display. ScreenCaptureKit
            // scales it into the broker's fixed frame with letterboxing.
            return Ok(Self::borrow(CGDisplay::main().id));
        }
        // The installed user agent may be starting at the same time. Allow
        // its panel to register before considering another virtual display.
        for _ in 0..20 {
            if let Some(id) = existing_screen(res) {
                return Ok(Self::borrow(id));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if let Some(id) = existing_screen(res) {
            return Ok(Self::borrow(id));
        }
        if !create_display {
            return Ok(Self::borrow(CGDisplay::main().id));
        }
        let (w, h) = (u32::from(res.width), u32::from(res.height));
        main_display::set_physical_main(CGDisplay::main().id);
        virtual_display::set_panel_size_px(w, h);
        let mut panel = virtual_display::VirtualDisplay::new(w, h, 60, false, 1)
            .context("creating the continuous desktop")?;
        let id = panel.display_id();
        main_display::arrange_as_main(&[(id, 0, 0)])?;
        let restore = main_display::Guard;
        panel.refresh_bounds();
        Ok(Self {
            id: panel.display_id(),
            _restore: Some(restore),
            owned: Some(panel),
        })
    }
}

// Receiver's Drop discards pending HID reports and releases held keys/buttons
// even if capture fails or the outer task is cancelled.
async fn input(mut read: OwnedReadHalf, mut controls: Receiver) -> Result<()> {
    loop {
        let mut packet = [0; 16];
        match read.read_exact(&mut packet).await {
            Ok(_) if packet == [0; 16] => controls.reset(),
            Ok(_) => controls.accept(packet)?,
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e.into()),
        }
    }
}

async fn video(
    res: Resolution,
    mut write: OwnedWriteHalf,
    mut updates: crate::capture::macos::ScreenCaptureUpdates,
) -> Result<()> {
    let mut first = true;
    while let Some(update) = updates.next_update().await? {
        match update {
            DisplayUpdate::Bitmap(b) => {
                let (w, h) = (b.width.get(), b.height.get());
                ensure!(
                    matches!(b.format, PixelFormat::BgrA32),
                    "expected BGRA pixels"
                );
                ensure!(
                    !first || (b.x, b.y, w, h) == (0, 0, res.width, res.height),
                    "first console frame must cover the entire desktop"
                );
                wire::send_frame(
                    &mut write,
                    res,
                    (b.x, b.y, w, h),
                    b.stride.get(),
                    &b.data,
                    updates.take_reopened(),
                )
                .await?;
                first = false;
            }
            DisplayUpdate::Resize(_) => anyhow::bail!("unexpected continuous desktop resize"),
            _ => {} // The broker owns the RDP pointer.
        }
    }
    Ok(())
}

pub async fn run(
    login: bool,
    create_display: bool,
    mut stream: UnixStream,
    res: Resolution,
    extra: Option<super::redirect::Endpoint<'_>>,
) -> Result<()> {
    // No input is valid until the broker has a picture. Cancel setup on EOF
    // and never replay early keys into a future session.
    let startup = async {
        let screen = Screen::acquire(login, create_display, res).await?;
        let size = SharedDesktopSize::new(res.width, res.height);
        // SCK configures size.letterbox before the input handler reads it.
        let updates =
            CaptureDisplay::worker_updates(size.clone(), screen.id, screen.owned.is_some())
                .await
                .context("starting continuous capture")?;
        let controls = Receiver::new(login, size, screen.id)?;
        while !controls.ready() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok::<_, anyhow::Error>((screen, updates, controls))
    };
    let mut early = [0u8; 1];
    let (_screen, updates, controls) = tokio::select! {
        biased;
        n = stream.read(&mut early) => {
            ensure!(n? == 0, "unexpected input before first picture");
            return Ok(());
        }
        ready = tokio::time::timeout(Duration::from_secs(15), startup) =>
            ready.context("capture or virtual input startup timed out")??,
    };
    let (read, write) = stream.into_split();
    let redirects = async {
        if let Some(endpoint) = extra {
            ensure!(!login, "desktop channels are unavailable at login");
            endpoint.serve(_screen.id).await?;
        }
        Ok(())
    };
    // Neither a stalled frame write nor an idle display can block input or
    // delay session teardown. A cancelled operation closes the whole stream.
    tokio::select! {
        result = input(read, controls) => result,
        result = video(res, write, updates) => result,
        _ = super::redirect::optional(redirects) => unreachable!(),
    }
}
