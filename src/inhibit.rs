//! Keeps the screen awake while a video plays.
//!
//! Without this the desktop sees no keyboard or mouse input during a film and
//! dims the screen, then turns it off or locks it, as if nobody were there.
//! The UI holds an inhibition while video frames keep coming
//! ([`SleepInhibitor::set`] from `PlayerView::tick`) and lets it go when they
//! stop: paused, the end of the video, music, or a window that isn't shown.
//!
//! The calls run on a thread of their own, which waits on a channel between
//! changes. The UI thread never blocks on D-Bus.
//!
//! - Linux: `org.freedesktop.ScreenSaver.Inhibit` (KDE: no dimming, screen
//!   off or locking), or the XDG desktop portal's `Inhibit` (GNOME, and inside
//!   Flatpak, which may not talk to the screensaver directly). Both end
//!   on their own if the process dies, as the bus connection closes.
//! - Windows: `SetThreadExecutionState`, which holds only while the thread
//!   that set it lives (this one).
//! - macOS: an IOKit power assertion that prevents idle display sleep.

use std::sync::mpsc;

pub struct SleepInhibitor {
    tx: Option<mpsc::Sender<bool>>,
    on: bool,
}

impl SleepInhibitor {
    pub fn new() -> Self {
        Self { tx: None, on: false }
    }

    /// Asks for the screen to stay on (`true`) or lets it go. Only changes
    /// reach the worker thread, which starts the first time it's needed.
    pub fn set(&mut self, on: bool) {
        if on == self.on {
            return;
        }
        self.on = on;
        if self.tx.is_none() {
            if !on {
                return;
            }
            let (tx, rx) = mpsc::channel();
            let spawned = std::thread::Builder::new().name("inhibit".into()).spawn(move || worker(rx));
            if let Err(e) = spawned {
                log::warn!("screen-sleep inhibitor: no thread: {e}");
                return;
            }
            self.tx = Some(tx);
        }
        if let Some(tx) = &self.tx {
            let _ = tx.send(on);
        }
    }
}

impl Default for SleepInhibitor {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for SleepInhibitor {
    fn drop(&mut self) {
        // The worker releases what it holds once the channel closes.
        self.set(false);
    }
}

fn worker(rx: mpsc::Receiver<bool>) {
    let mut held: Option<platform::Held> = None;
    while let Ok(mut on) = rx.recv() {
        // Only the latest request matters.
        while let Ok(next) = rx.try_recv() {
            on = next;
        }
        if on && held.is_none() {
            held = platform::acquire();
        } else if !on && let Some(h) = held.take() {
            platform::release(h);
        }
    }
    if let Some(h) = held.take() {
        platform::release(h);
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::collections::HashMap;
    use zbus::blocking::Connection;
    use zbus::zvariant::{OwnedObjectPath, Value};

    const REASON: &str = "Playing a video";

    pub enum Held {
        ScreenSaver(Connection, u32),
        Portal(Connection, OwnedObjectPath),
    }

    pub fn acquire() -> Option<Held> {
        let conn = match Connection::session() {
            Ok(c) => c,
            Err(e) => {
                log::warn!("screen-sleep inhibitor: no session bus: {e}");
                return None;
            }
        };
        let screensaver = conn.call_method(
            Some("org.freedesktop.ScreenSaver"),
            "/org/freedesktop/ScreenSaver",
            Some("org.freedesktop.ScreenSaver"),
            "Inhibit",
            &("MavPlayer", REASON),
        );
        match screensaver.and_then(|m| m.body().deserialize::<u32>()) {
            Ok(cookie) => {
                log::debug!("screen-sleep inhibitor: org.freedesktop.ScreenSaver cookie {cookie}");
                return Some(Held::ScreenSaver(conn, cookie));
            }
            Err(e) => log::debug!("screen-sleep inhibitor: org.freedesktop.ScreenSaver: {e}"),
        }
        // Idle (8): no dimming, screen blanking or locking while held.
        let options: HashMap<&str, Value> = HashMap::from([("reason", Value::from(REASON))]);
        let portal = conn.call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.Inhibit"),
            "Inhibit",
            &("", 8u32, options),
        );
        match portal.and_then(|m| m.body().deserialize::<OwnedObjectPath>()) {
            Ok(handle) => {
                log::debug!("screen-sleep inhibitor: portal {}", handle.as_str());
                Some(Held::Portal(conn, handle))
            }
            Err(e) => {
                log::warn!("screen-sleep inhibitor: neither the screensaver nor the portal took it: {e}");
                None
            }
        }
    }

    pub fn release(held: Held) {
        let result = match &held {
            Held::ScreenSaver(conn, cookie) => conn
                .call_method(
                    Some("org.freedesktop.ScreenSaver"),
                    "/org/freedesktop/ScreenSaver",
                    Some("org.freedesktop.ScreenSaver"),
                    "UnInhibit",
                    &(*cookie,),
                )
                .map(drop),
            Held::Portal(conn, handle) => conn
                .call_method(
                    Some("org.freedesktop.portal.Desktop"),
                    handle.as_str(),
                    Some("org.freedesktop.portal.Request"),
                    "Close",
                    &(),
                )
                .map(drop),
        };
        if let Err(e) = result {
            // Dropping the connection below ends it anyway.
            log::debug!("screen-sleep inhibitor: release: {e}");
        }
        log::debug!("screen-sleep inhibitor: released");
    }
}

#[cfg(windows)]
mod platform {
    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
    const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;
    const ES_CONTINUOUS: u32 = 0x8000_0000;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadExecutionState(flags: u32) -> u32;
    }

    pub struct Held;

    pub fn acquire() -> Option<Held> {
        // SAFETY: plain Win32 call; it applies to this (the worker) thread.
        let previous = unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED) };
        (previous != 0).then_some(Held)
    }

    pub fn release(_: Held) {
        // SAFETY: as above.
        unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::{c_char, c_void};

    type CFStringRef = *const c_void;
    const UTF8: u32 = 0x0800_0100; // kCFStringEncodingUTF8
    const LEVEL_ON: u32 = 255; // kIOPMAssertionLevelOn

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(alloc: *const c_void, s: *const c_char, encoding: u32) -> CFStringRef;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionCreateWithName(kind: CFStringRef, level: u32, name: CFStringRef, id: *mut u32) -> i32;
        fn IOPMAssertionRelease(id: u32) -> i32;
    }

    pub struct Held(u32);

    pub fn acquire() -> Option<Held> {
        // SAFETY: both strings are created here and released below; the
        // assertion ID is written by IOKit on success (0 = kIOReturnSuccess).
        unsafe {
            let kind = CFStringCreateWithCString(std::ptr::null(), c"PreventUserIdleDisplaySleep".as_ptr(), UTF8);
            let name = CFStringCreateWithCString(std::ptr::null(), c"MavPlayer: playing a video".as_ptr(), UTF8);
            if kind.is_null() || name.is_null() {
                for s in [kind, name] {
                    if !s.is_null() {
                        CFRelease(s);
                    }
                }
                return None;
            }
            let mut id = 0;
            let ok = IOPMAssertionCreateWithName(kind, LEVEL_ON, name, &mut id) == 0;
            CFRelease(kind);
            CFRelease(name);
            ok.then_some(Held(id))
        }
    }

    pub fn release(held: Held) {
        // SAFETY: `held.0` came from a successful IOPMAssertionCreateWithName.
        unsafe { IOPMAssertionRelease(held.0) };
    }
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
mod platform {
    pub struct Held;

    pub fn acquire() -> Option<Held> {
        None
    }

    pub fn release(_: Held) {}
}
