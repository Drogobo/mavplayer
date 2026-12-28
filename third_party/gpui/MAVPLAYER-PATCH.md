# gpui 0.2.2, patched for MavPlayer

This is the crates.io release of [gpui](https://github.com/zed-industries/zed)
0.2.2 (Apache-2.0), applied through `[patch.crates-io]` in MavPlayer's
`Cargo.toml`. The package's `examples/` folder (and its `[[example]]` entries
in `Cargo.toml`) is left out.

The patch adds `Window::set_window_visible(bool)` (`PlatformWindow::set_visible`,
a no-op by default). "Play in the background" uses it to hide the player
window to the tray while playback goes on, and to bring it back: GPUI ends its
event loop when the last window *closes* on Linux and Windows, so the window
must stay open, only unshown.

- Wayland (`platform/linux/wayland/window.rs`): hiding destroys the toplevel
  (`destroy_toplevel`) and attaches no buffer; `frame` then draws nothing.
  Showing makes a new toplevel on the same surface (`create_toplevel`), sets
  the title, app ID, minimum size, decoration mode, maximized and fullscreen,
  commits without a buffer and draws once the configure is acknowledged, as
  for a new window. The state keeps the title and minimum size for this.
- X11: `UnmapWindow` / `MapWindow` (an unmapped window is withdrawn). `map`
  sets `_NET_WM_STATE` first, so the window comes back maximized or fullscreen,
  and position hints with static gravity keep it where it was
  (`normal_bounds`).
- Windows: `ShowWindowAsync` with `SW_HIDE` / `SW_SHOW`.
- macOS: `orderOut:` / `makeKeyAndOrderFront:`.

So that windows come back where they were, also in a later run:

- `WindowOptions::session` and `Window::session_id` (Wayland,
  `platform/linux/wayland/session.rs`): the compositor remembers the window's
  place through `xdg-session-management-v1` (KWin 6.8 has it) and restores it.
  A client can't ask for or choose a position otherwise. `wayland-protocols`
  has the protocol but no bindings, so `wayland-scanner` makes them from
  `protocols/xdg-session-management-v1.xml` (MIT). KWin remembers the
  geometry a toplevel has when it goes, not the one to restore, so a fullscreen
  one leaves fullscreen first (sent together, nothing is seen). A maximized one
  leaves what is remembered alone instead: it goes back to where it was the last
  time it went unmaximized. (Leaving maximized first started KWin's animation for
  that, which outlasts the one of closing: the window flashed up again after
  fading out.) So does a suspended (minimized) one, which would come back
  minimized; `xdg_wm_base` is bound at version 6 for that state. Dropping the window flushes the
  connection, as the event loop has ended by then when the app quits.
- `WindowOptions::restore_position` (X11): the window manager is told to leave
  the window at the origin of `window_bounds`. Positions are now those on screen:
  events from the server are relative to the window manager's frame, and are
  translated. `window_bounds` reports fullscreen, and the bounds to restore
  rather than the maximized ones. Asking for maximized or fullscreen before the
  window is mapped works (window managers ignore such requests).

On Wayland, no frame is drawn before a window's first configure is acknowledged
(`run_frame`). With `frame_waker` below, a view that asked for a redraw meanwhile
had one drawn: KWin showed the window without its state for a moment, or, if it
hadn't sent the configure yet, ended the connection with a protocol error. A
window that was fullscreen from the start also gets its normal size back when it
leaves fullscreen and the compositor leaves the size to it.

It also adds `Window::activate_window_with_token(&str)`
(`PlatformWindow::activate_with_token`, `activate` by default). A tray host
hands its item an XDG activation token with each click; GPUI's own
`activate_window` asks for one with the window's last input serial, which
KWin refuses when the click was on the panel, so a window shown from the tray
could come up behind others. On Wayland the token is used with
`xdg_activation_v1.activate`; a window that is hidden or not yet configured
keeps it and is activated right after its first frame once mapped.

On Wayland, an idle window no longer wakes at the display's refresh rate.
Upstream asks for a frame callback and commits on every frame, whether it drew
anything or not, so a window with nothing to draw still ran its frame loop 60
times a second (or more on faster displays). Now (`platform/linux/wayland/window.rs`,
`FrameLoop`):

- `completed_frame` asks for the next frame callback and commits only when the
  frame drew (presented) a scene, so the loop stops once nothing changes.
- `PlatformWindow::frame_waker` (`None` elsewhere: other platforms poll) gives
  the window's `WindowInvalidator` a function it calls when the window becomes
  dirty (`invalidate_view`, `set_dirty(true)`), and `Window::on_next_frame` calls
  it too. If no frame callback is pending, it runs a frame from the event loop
  (`insert_idle`), never from inside the caller, and wakes the loop
  (`LoopSignal::wakeup`, passed in by `client.rs`). GPUI runs its tasks in idle
  callbacks, and calloop runs an idle added from inside one only after its
  next poll returns: without the wake-up, a frame waited for an unrelated
  event (a timer), so video frames reached the compositor up to 20 ms late
  and in uneven pairs, which made variable-refresh displays flicker.
- A wake that comes while a frame is running keeps the loop going at the
  compositor's pace for one more frame, even if this one draws nothing, so
  next-frame callbacks that ask for another frame cannot spin.
- Hiding or showing the window forgets a pending callback (one asked for
  before hiding may never come), so showing it can start the loop again.

On Wayland, `PlatformWindow::resize` also records the size as the window's
restore size (`window_bounds`) unless it is maximized or fullscreen. Upstream
kept the last size the compositor configured, so un-maximizing a window the
app had resized brought back an older size.

Besides that, two float literals in `src/taffy.rs` are typed `f32` (a
future-incompatibility warning that path dependencies show). Nothing else is
changed.

`PathPromptOptions` has a `filters` list (`PathFilter`: a name, extensions and,
for the Linux portal, MIME types), so open dialogs can show only the files
MavPlayer can open. Upstream offers no filters at all. The first filter is
selected. The Linux portal gets each as a `FileFilter` (MIME types plus
`*.ext` globs; GTK matches globs case-sensitively but guesses MIME types from
names in any case), Windows as `SetFileTypes`, and macOS, whose open panel has
no list of types, shows only the first filter's extensions
(`setAllowedFileTypes:`). Directory pickers ignore it.

`stacksafe` is raised from 0.1 to 1.0.2 or later. 0.1's macro uses
`proc-macro-error2`, which re-exports a private `extern crate`: Rust warns that
it will become an error (rust-lang/rust#127909), and no fixed release exists.

`image` is built without its default features `avif` (an encoder, with all of
rav1e) and `exr`: neither is used, and they added 42 compile steps.
