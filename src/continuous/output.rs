//! Keep local sound off while RDPSND is active on the signed-in desktop.
//! The mute switch is post-capture. Never write a volume level. Track the
//! actual device, so an output switch can't restore the wrong speakers.
use std::{
    ffi::c_void,
    ptr,
    time::{Duration, Instant},
};

#[repr(C)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}
const MUTE: Address = Address {
    selector: u32::from_be_bytes(*b"mute"),
    scope: u32::from_be_bytes(*b"outp"),
    element: 0,
};
const DEFAULT: Address = Address {
    selector: u32::from_be_bytes(*b"dOut"),
    scope: u32::from_be_bytes(*b"glob"),
    element: 0,
};
#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyData(
        object: u32,
        address: *const Address,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
        out: *mut c_void,
    ) -> i32;
    fn AudioObjectSetPropertyData(
        object: u32,
        address: *const Address,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: u32,
        value: *const c_void,
    ) -> i32;
}

// Both selectors above return one UInt32 on the main element.
fn get(object: u32, address: &Address) -> Option<u32> {
    let mut size = 4u32;
    let mut val = 0u32;
    let rc = unsafe {
        AudioObjectGetPropertyData(
            object,
            address,
            0,
            ptr::null(),
            &mut size,
            ptr::from_mut(&mut val).cast(),
        )
    };
    (rc == 0 && size == 4).then_some(val)
}
fn set(device: u32, muted: bool) -> bool {
    let value = u32::from(muted);
    unsafe {
        AudioObjectSetPropertyData(
            device,
            &MUTE,
            0,
            ptr::null(),
            4,
            ptr::from_ref(&value).cast(),
        ) == 0
    }
}

trait Output: Default {
    fn current(&self) -> Option<u32>;
    fn muted(&self, device: u32) -> Option<bool>;
    fn mute(&mut self, device: u32, value: bool) -> bool;
}
#[derive(Default)]
struct CoreAudio;
impl Output for CoreAudio {
    fn current(&self) -> Option<u32> {
        get(1, &DEFAULT).filter(|&id| id != 0)
    }
    fn muted(&self, device: u32) -> Option<bool> {
        get(device, &MUTE).map(|v| v != 0)
    }
    fn mute(&mut self, device: u32, value: bool) -> bool {
        set(device, value)
    }
}

#[derive(Default)]
struct Lease<T: Output> {
    output: T,
    device: Option<u32>,
    changed: bool,
}
impl<T: Output> Lease<T> {
    fn release(&mut self) {
        if let Some(id) = self.device.take() {
            if std::mem::take(&mut self.changed) {
                if !self.output.mute(id, false) {
                    tracing::warn!("could not restore local output after remote playback");
                } else {
                    tracing::info!("local output mute restored");
                }
            }
        }
    }
    fn update(&mut self, playback: bool) {
        let next = if playback {
            self.output.current()
        } else {
            None
        };
        if next == self.device {
            return;
        }
        self.release();
        if let Some(id) = next {
            self.device = Some(id);
            match self.output.muted(id) {
                Some(true) => tracing::info!("local output was already muted"),
                Some(false) if self.output.mute(id, true) => {
                    self.changed = true;
                    tracing::info!("local output muted for remote playback");
                }
                _ => tracing::warn!("default audio output has no available mute control"),
            }
        }
    }
}
impl<T: Output> Drop for Lease<T> {
    fn drop(&mut self) {
        self.release()
    }
}
#[derive(Default)]
pub(super) struct Playback {
    lease: Lease<CoreAudio>,
    checked: Option<Instant>,
}
impl Playback {
    pub fn update(&mut self, enabled: bool) {
        if !enabled {
            if self.checked.take().is_some() {
                self.lease.release();
            }
        } else if self
            .checked
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            self.checked = Some(Instant::now());
            self.lease.update(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc};
    #[derive(Default)]
    struct Fake {
        id: u32,
        initially_muted: bool,
        writes: Rc<RefCell<Vec<(u32, bool)>>>,
    }
    impl Output for Fake {
        fn current(&self) -> Option<u32> {
            Some(self.id)
        }
        fn muted(&self, _: u32) -> Option<bool> {
            Some(self.initially_muted)
        }
        fn mute(&mut self, id: u32, value: bool) -> bool {
            self.writes.borrow_mut().push((id, value));
            true
        }
    }
    #[test]
    fn only_restore_devices_we_muted() {
        let mut l = Lease::<Fake>::default();
        let log = l.output.writes.clone();
        l.output.initially_muted = true;
        l.update(false);
        l.update(true);
        l.update(false);
        assert!(log.borrow().is_empty());
        l.output.initially_muted = false;
        l.output.id = 1;
        l.update(true);
        l.update(true);
        l.output.id = 2;
        l.update(true);
        l.update(false);
        l.output.id = 3;
        l.update(true);
        drop(l);
        assert_eq!(
            &*log.borrow(),
            &[
                (1, true),
                (1, false),
                (2, true),
                (2, false),
                (3, true),
                (3, false)
            ]
        );
    }
}
