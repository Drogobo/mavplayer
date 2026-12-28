//! MavPlayer patch: has the compositor remember where a window was and how
//! (`xdg-session-management-v1`), and put it back there. A Wayland client can
//! neither ask where its windows are nor choose where they go.

use wayland_client::{Proxy, QueueHandle, protocol::wl_surface};
use wayland_protocols::xdg::shell::client::xdg_toplevel;

use crate::{Globals, WaylandClientStatePtr};
pub(super) use protocol::{xdg_session_manager_v1, xdg_session_v1, xdg_toplevel_session_v1};

/// The bindings: `wayland-protocols` has the protocol, but no module for it.
#[allow(
    dead_code,
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    unused_imports,
    unused_unsafe,
    unused_variables,
    missing_docs,
    clippy::all
)]
mod protocol {
    use wayland_client;
    use wayland_client::protocol::*;
    use wayland_protocols::xdg::shell::client::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        use wayland_protocols::xdg::shell::client::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/xdg-session-management-v1.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_client_code!("protocols/xdg-session-management-v1.xml");
}

/// The window's name in its session, which has no others.
const NAME: &str = "main";

/// A window's session with the compositor.
pub(super) struct WindowSession {
    session: xdg_session_v1::XdgSessionV1,
    /// What to ask for it by next time.
    pub id: Option<String>,
    /// Has the compositor keep what is remembered up to date.
    window: Option<xdg_toplevel_session_v1::XdgToplevelSessionV1>,
}

impl WindowSession {
    /// Goes on with session `id` (empty, or one the compositor doesn't know: a
    /// new one). `None` if the compositor has no such thing.
    pub fn open(globals: &Globals, surface: &wl_surface::WlSurface, id: String) -> Option<Self> {
        let manager = globals.session_manager.as_ref()?;
        let id = Some(id).filter(|id| !id.is_empty());
        let reason = xdg_session_manager_v1::Reason::Launch;
        let session = manager.get_session(reason, id.clone(), &globals.qh, surface.id());
        Some(Self { session, id, window: None })
    }

    /// Has a new toplevel put where the last one was. Before its first commit.
    pub fn restore(
        &mut self,
        toplevel: &xdg_toplevel::XdgToplevel,
        qh: &QueueHandle<WaylandClientStatePtr>,
    ) {
        self.window = Some(self.session.restore_toplevel(toplevel, NAME.into(), qh, ()));
    }

    /// Leaves what is remembered as it is, whatever happens to the window.
    pub fn stop_following(&mut self) {
        if let Some(window) = self.window.take() {
            window.destroy();
        }
    }

    pub fn close(mut self) {
        self.stop_following();
        self.session.destroy();
    }
}
