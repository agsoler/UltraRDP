//! Fixed-size messages between the authenticated RDP server and the active
//! console worker. Never serialize Rust enum layouts or print input values.
//! Bytes 0..3 are the tag and two arguments. Bytes 4..12 hold two signed
//! little-endian words. Every unused byte must be zero. All zeros means reset.

use crate::capture::SharedDesktopSize;
use crate::input::MacInputHandler;
use crate::login_window::hid::HidInputHandler;
use anyhow::{ensure, Result};
use ironrdp_pdu::input::fast_path::SynchronizeFlags;
use ironrdp_server::{
    KeyboardEvent as Key, MouseButton, MouseEvent as Mouse, RdpServerInputHandler,
};
use std::os::unix::fs::MetadataExt;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use tracing::dispatcher::{self, Dispatch};

const HELPER: &str = "/Library/PrivilegedHelperTools/macrdp-vhid";
const KEY_DOWN: u8 = 1;
const KEY_UP: u8 = 2;
const UNICODE_DOWN: u8 = 3;
const UNICODE_UP: u8 = 4;
const SYNC: u8 = 5;
const MOVE: u8 = 6;
const BUTTON: u8 = 7;
const MOVE_REL: u8 = 8;
const BUTTON_REL: u8 = 9;
const WHEEL_V: u8 = 10;
const WHEEL_H: u8 = 11;
const SCROLL: u8 = 12;

fn packet(tag: u8, arg: u8, flag: bool, x: i32, y: i32) -> [u8; 16] {
    let mut buf = [0; 16];
    buf[0] = tag;
    buf[1] = arg;
    buf[2] = u8::from(flag);
    buf[4..8].copy_from_slice(&x.to_le_bytes());
    buf[8..12].copy_from_slice(&y.to_le_bytes());
    buf
}

pub fn encode_keyboard(ev: Key) -> Option<[u8; 16]> {
    Some(match ev {
        Key::Pressed { code, extended } => packet(KEY_DOWN, code, extended, 0, 0),
        Key::Released { code, extended } => packet(KEY_UP, code, extended, 0, 0),
        Key::UnicodePressed(u) => packet(UNICODE_DOWN, 0, false, u.into(), 0),
        Key::UnicodeReleased(u) => packet(UNICODE_UP, 0, false, u.into(), 0),
        Key::Synchronize(flags) => packet(
            SYNC,
            SynchronizeFlags::from_bits(flags.bits())?.bits(),
            false,
            0,
            0,
        ),
    })
}

fn button_id(button: MouseButton) -> Option<u8> {
    Some(match button {
        MouseButton::Left => 1,
        MouseButton::Right => 2,
        MouseButton::Middle => 3,
        MouseButton::X1 => 4,
        MouseButton::X2 => 5,
        _ => return None,
    })
}

fn button_from_id(id: u8) -> Option<MouseButton> {
    Some(match id {
        1 => MouseButton::Left,
        2 => MouseButton::Right,
        3 => MouseButton::Middle,
        4 => MouseButton::X1,
        5 => MouseButton::X2,
        _ => return None,
    })
}

pub fn encode_mouse(ev: Mouse) -> Option<[u8; 16]> {
    Some(match ev {
        Mouse::Move { x, y } => packet(MOVE, 0, false, x.into(), y.into()),
        Mouse::Button {
            x,
            y,
            button,
            pressed,
        } => packet(BUTTON, button_id(button)?, pressed, x.into(), y.into()),
        Mouse::RelMove { x, y } => packet(MOVE_REL, 0, false, x, y),
        Mouse::ButtonRel {
            x,
            y,
            button,
            pressed,
        } => packet(BUTTON_REL, button_id(button)?, pressed, x, y),
        Mouse::VerticalScroll { value } => packet(WHEEL_V, 0, false, value.into(), 0),
        Mouse::HorizontalScroll { value } => packet(WHEEL_H, 0, false, value.into(), 0),
        Mouse::Scroll { x, y } => packet(SCROLL, 0, false, x, y),
        _ => return None,
    })
}

enum Event {
    Reset,
    Keyboard(Key),
    Mouse(Mouse),
}

fn decode(buf: [u8; 16]) -> Option<Event> {
    let [tag, arg, flag, 0, a, b, c, d, e, f, g, h, 0, 0, 0, 0] = buf else {
        return None;
    };
    let x = i32::from_le_bytes([a, b, c, d]);
    let y = i32::from_le_bytes([e, f, g, h]);
    Some(match (tag, arg, flag, x, y) {
        (0, 0, 0, 0, 0) => Event::Reset,
        (KEY_DOWN, code, 0..=1, 0, 0) => Event::Keyboard(Key::Pressed {
            code,
            extended: flag == 1,
        }),
        (KEY_UP, code, 0..=1, 0, 0) => Event::Keyboard(Key::Released {
            code,
            extended: flag == 1,
        }),
        (UNICODE_DOWN, 0, 0, _, 0) => Event::Keyboard(Key::UnicodePressed(x.try_into().ok()?)),
        (UNICODE_UP, 0, 0, _, 0) => Event::Keyboard(Key::UnicodeReleased(x.try_into().ok()?)),
        (SYNC, bits, 0, 0, 0) => {
            Event::Keyboard(Key::Synchronize(SynchronizeFlags::from_bits(bits)?))
        }
        (MOVE, 0, 0, _, _) => Event::Mouse(Mouse::Move {
            x: x.try_into().ok()?,
            y: y.try_into().ok()?,
        }),
        (BUTTON, id, 0..=1, _, _) => Event::Mouse(Mouse::Button {
            x: x.try_into().ok()?,
            y: y.try_into().ok()?,
            button: button_from_id(id)?,
            pressed: flag == 1,
        }),
        (MOVE_REL, 0, 0, _, _) => Event::Mouse(Mouse::RelMove { x, y }),
        (BUTTON_REL, id, 0..=1, _, _) => Event::Mouse(Mouse::ButtonRel {
            x,
            y,
            button: button_from_id(id)?,
            pressed: flag == 1,
        }),
        (WHEEL_V, 0, 0, _, 0) => Event::Mouse(Mouse::VerticalScroll {
            value: x.try_into().ok()?,
        }),
        (WHEEL_H, 0, 0, _, 0) => Event::Mouse(Mouse::HorizontalScroll {
            value: x.try_into().ok()?,
        }),
        (SCROLL, 0, 0, _, _) => Event::Mouse(Mouse::Scroll { x, y }),
        _ => return None,
    })
}

enum Backend {
    Login(HidInputHandler),
    Desktop(MacInputHandler),
}

struct DisplayWake {
    stopped: Arc<AtomicBool>,
    last_input: Option<Instant>,
    last_wake: Option<Instant>,
    wake: fn(),
    asleep: fn() -> bool,
}

impl DisplayWake {
    fn new(stopped: Arc<AtomicBool>) -> Self {
        Self {
            stopped,
            last_input: None,
            last_wake: None,
            wake: crate::virtual_display::wake_display,
            asleep: crate::virtual_display::any_display_asleep,
        }
    }

    fn on_input(&mut self, event: &Event, now: Instant) {
        // Protocol synchronisation, synthetic releases and resets are not user
        // activity. In particular they must not keep a locked display awake.
        if !matches!(
            event,
            Event::Keyboard(Key::Pressed { .. } | Key::UnicodePressed(_))
                | Event::Mouse(
                    Mouse::Move { .. }
                        | Mouse::RelMove { .. }
                        | Mouse::Button { pressed: true, .. }
                        | Mouse::ButtonRel { pressed: true, .. }
                        | Mouse::HorizontalScroll { .. }
                        | Mouse::VerticalScroll { .. }
                        | Mouse::Scroll { .. }
                )
        ) {
            return;
        }
        let idle = self
            .last_input
            .replace(now)
            .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(2));
        if self
            .last_wake
            .is_some_and(|last| now.duration_since(last) < Duration::from_secs(1))
        {
            return;
        }
        // A sleeping virtual panel can disappear from the online list. Use
        // capture state first, then check for sleep on the first event after
        // a pause in case the stream has not reported its termination yet.
        if self.stopped.load(Ordering::Acquire) || (idle && (self.asleep)()) {
            self.last_wake = Some(now);
            (self.wake)();
            tracing::info!("requested display wake for active console");
        }
    }
}

pub struct Receiver {
    backend: Backend,
    display: DisplayWake,
    // The stock desktop handler has optional tracing of individual keys.
    // Suppress it locally even when the rest of the worker uses debug logging.
    quiet: Dispatch,
}

impl Receiver {
    pub fn new(login: bool, size: SharedDesktopSize, display_id: u32) -> Result<Self> {
        let display = DisplayWake::new(size.capture_stopped.clone());
        let backend = if login {
            // Never execute a helper whose path came from the network process.
            let meta = std::fs::symlink_metadata(HELPER)?;
            ensure!(
                meta.is_file()
                    && meta.uid() == 0
                    && meta.mode() & 0o022 == 0
                    && meta.mode() & 0o100 != 0,
                "expected a root-owned, protected executable for login input"
            );
            Backend::Login(HidInputHandler::new(HELPER, size))
        } else {
            Backend::Desktop(MacInputHandler::new(
                size,
                (display_id != 0).then_some(display_id),
                None,
                None,
                None,
            )?)
        };
        Ok(Self {
            backend,
            display,
            quiet: Dispatch::none(),
        })
    }

    pub fn ready(&self) -> bool {
        match &self.backend {
            Backend::Login(h) => h.is_ready(),
            Backend::Desktop(_) => true,
        }
    }

    pub fn accept(&mut self, packet: [u8; 16]) -> Result<()> {
        ensure!(self.ready(), "virtual input devices went offline");
        let event = match decode(packet) {
            Some(Event::Reset) => {
                self.reset();
                return Ok(());
            }
            Some(event) => event,
            None => {
                self.reset();
                anyhow::bail!("invalid input packet");
            }
        };
        self.display.on_input(&event, Instant::now());
        let handler: &mut dyn RdpServerInputHandler = match &mut self.backend {
            Backend::Login(h) => h,
            Backend::Desktop(h) => h,
        };
        dispatcher::with_default(&self.quiet, || match event {
            Event::Keyboard(ev) => handler.keyboard(ev),
            Event::Mouse(ev) => handler.mouse(ev),
            Event::Reset => unreachable!(),
        });
        Ok(())
    }

    pub fn reset(&mut self) {
        dispatcher::with_default(&self.quiet, || match &self.backend {
            Backend::Login(h) => h.release_handle().release_all("client reset"),
            Backend::Desktop(h) => h.release_handle().release_all("client reset"),
        });
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        dispatcher::with_default(&self.quiet, || match &self.backend {
            // Discard queued reports before the next login session can see them.
            Backend::Login(h) => h.release_handle().release_for_exit("worker disconnected"),
            Backend::Desktop(h) => h.release_handle().release_all("worker disconnected"),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::login_window::hid::test_support::{FakePlatform, RecordingSink, SinkItem};
    use std::sync::Arc;

    fn roundtrip(bytes: [u8; 16]) {
        let again = match decode(bytes).unwrap() {
            Event::Keyboard(k) => encode_keyboard(k),
            Event::Mouse(m) => encode_mouse(m),
            Event::Reset => panic!("ordinary event encoded as reset"),
        };
        assert_eq!(again, Some(bytes));
    }

    #[test]
    fn lossless_event_variants_and_signed_limits() {
        for extended in [false, true] {
            for code in [0, 0x1d, 0xff] {
                roundtrip(encode_keyboard(Key::Pressed { code, extended }).unwrap());
                roundtrip(encode_keyboard(Key::Released { code, extended }).unwrap());
            }
        }
        for unit in [0, 0x20ac, 0xd83d, 0xde80, u16::MAX] {
            roundtrip(encode_keyboard(Key::UnicodePressed(unit)).unwrap());
            roundtrip(encode_keyboard(Key::UnicodeReleased(unit)).unwrap());
        }
        for bits in 0..16 {
            roundtrip(
                encode_keyboard(Key::Synchronize(SynchronizeFlags::from_bits(bits).unwrap()))
                    .unwrap(),
            );
        }
        for button in [
            MouseButton::Left,
            MouseButton::Right,
            MouseButton::Middle,
            MouseButton::X1,
            MouseButton::X2,
        ] {
            for pressed in [false, true] {
                roundtrip(
                    encode_mouse(Mouse::Button {
                        x: 0,
                        y: u16::MAX,
                        button,
                        pressed,
                    })
                    .unwrap(),
                );
                roundtrip(
                    encode_mouse(Mouse::ButtonRel {
                        x: i32::MIN,
                        y: i32::MAX,
                        button,
                        pressed,
                    })
                    .unwrap(),
                );
            }
        }
        for ev in [
            Mouse::Move { x: 65535, y: 0 },
            Mouse::RelMove { x: -1, y: i32::MIN },
            Mouse::VerticalScroll { value: i16::MIN },
            Mouse::HorizontalScroll { value: i16::MAX },
            Mouse::Scroll {
                x: i32::MAX,
                y: i32::MIN,
            },
        ] {
            roundtrip(encode_mouse(ev).unwrap());
        }
    }

    #[test]
    fn malformed_messages_cannot_hide_in_unused_fields() {
        assert!(matches!(decode([0; 16]), Some(Event::Reset)));
        for i in 1..16 {
            let mut buf = [0; 16];
            buf[i] = 1;
            assert!(decode(buf).is_none());
        }
        for corrupt in [
            packet(255, 0, false, 0, 0),
            packet(KEY_DOWN, 9, true, 1, 0),
            packet(UNICODE_UP, 0, false, 65536, 0),
            packet(SYNC, 16, false, 0, 0),
            packet(MOVE, 0, false, -1, 0),
            packet(BUTTON, 1, false, 0, 65536),
            packet(BUTTON_REL, 6, true, 0, 0),
            packet(WHEEL_H, 0, false, 32768, 0),
            packet(WHEEL_V, 0, false, -32769, 0),
        ] {
            assert!(decode(corrupt).is_none());
        }
        let mut buf = packet(BUTTON, 2, true, 1, 1);
        buf[2] = 2;
        assert!(decode(buf).is_none());
    }

    fn login() -> (Receiver, Arc<RecordingSink>) {
        let size = SharedDesktopSize::new(3038, 1520);
        size.set_letterbox(true);
        let sink = Arc::new(RecordingSink::default());
        let handler =
            HidInputHandler::with_parts(sink.clone(), Arc::new(FakePlatform::new()), size);
        (
            Receiver {
                backend: Backend::Login(handler),
                display: DisplayWake {
                    wake: || panic!("unexpected display wake"),
                    asleep: || false,
                    ..DisplayWake::new(Arc::new(AtomicBool::new(false)))
                },
                quiet: Dispatch::none(),
            },
            sink,
        )
    }

    #[test]
    fn sleeping_capture_wakes_once_on_input_and_retries_without_replaying() {
        use std::sync::atomic::AtomicUsize;
        static WAKES: AtomicUsize = AtomicUsize::new(0);
        let (mut receiver, sink) = login();
        receiver.display.wake = || {
            WAKES.fetch_add(1, Ordering::Relaxed);
        };
        receiver.display.stopped.store(true, Ordering::Release);
        for packet in [
            [0; 16],
            packet(SYNC, 0, false, 0, 0),
            packet(KEY_UP, 0x2a, false, 0, 0),
            packet(UNICODE_UP, 0, false, 97, 0),
            packet(BUTTON, 1, false, 100, 200),
        ] {
            receiver.accept(packet).unwrap();
        }
        assert!(receiver.accept([255; 16]).is_err());
        assert_eq!(WAKES.load(Ordering::Relaxed), 0);
        sink.log.lock().unwrap().clear();
        let mouse = packet(MOVE, 0, false, 1000, 750);
        receiver.accept(mouse).unwrap();
        assert_eq!(WAKES.load(Ordering::Relaxed), 1);
        let start = receiver.display.last_wake.unwrap();
        let key = decode(packet(KEY_DOWN, 0x2a, false, 0, 0)).unwrap();
        receiver
            .display
            .on_input(&key, start + Duration::from_millis(30));
        assert_eq!(WAKES.load(Ordering::Relaxed), 1);
        receiver
            .display
            .on_input(&key, start + Duration::from_secs(2));
        assert_eq!(WAKES.load(Ordering::Relaxed), 2);
        receiver.display.stopped.store(false, Ordering::Release);
        receiver
            .display
            .on_input(&key, start + Duration::from_secs(20));
        assert_eq!(WAKES.load(Ordering::Relaxed), 2);
        receiver.display.asleep = || true;
        receiver
            .display
            .on_input(&key, start + Duration::from_secs(40));
        assert_eq!(WAKES.load(Ordering::Relaxed), 3);
        let log = sink.log.lock().unwrap();
        assert_eq!(
            log.iter()
                .filter(|e| matches!(e, SinkItem::Warp(_)))
                .count(),
            1
        );
    }

    #[test]
    fn login_pointer_matches_centred_1080p_capture() {
        let (mut receiver, sink) = login();
        for (x, y) in [(0, 200), (1519, 760), (3037, 1519)] {
            receiver
                .accept(encode_mouse(Mouse::Move { x, y }).unwrap())
                .unwrap();
        }
        let log = sink.log.lock().unwrap();
        assert!(matches!(log[0], SinkItem::Warp((0.0, _))));
        let SinkItem::Warp((x, y)) = log[1] else {
            panic!()
        };
        assert!((x - 960.0).abs() < 0.001 && (y - 540.0).abs() < 0.001);
        assert!(matches!(log[2], SinkItem::Warp((1919.0, 1079.0))));
    }

    #[test]
    fn reset_invalid_input_and_drop_release_everything() {
        let (mut receiver, sink) = login();
        let hold = |rx: &mut Receiver| {
            rx.accept(
                encode_keyboard(Key::Pressed {
                    code: 0x1d,
                    extended: false,
                })
                .unwrap(),
            )
            .unwrap();
            rx.accept(
                encode_mouse(Mouse::Button {
                    x: 500,
                    y: 400,
                    button: MouseButton::Left,
                    pressed: true,
                })
                .unwrap(),
            )
            .unwrap();
            let (keys, buttons) = sink.held.lock().unwrap().unwrap();
            assert_ne!(keys.modifiers, 0);
            assert_eq!(buttons, 1);
        };
        let released = || assert_eq!(*sink.held.lock().unwrap(), Some((Default::default(), 0)));
        hold(&mut receiver);
        receiver.accept([0; 16]).unwrap();
        released();
        hold(&mut receiver);
        assert!(receiver.accept([255; 16]).is_err());
        released();
        hold(&mut receiver);
        drop(receiver);
        released();
    }
}
