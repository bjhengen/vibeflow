//! One window: the [`WindowApp`] type owns the `Window`, the
//! [`crate::render::Renderer`], and the [`crate::app::App`]. The winit
//! `ApplicationHandler` is [`crate::window_set::WindowSet`], which routes
//! events here and carries out the [`WindowRequest`]s a window records.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use alacritty_terminal::grid::Dimensions; // brings `columns()` / `screen_lines()` into scope
use anyhow::{Context, Result};
use winit::event::{ElementState, WindowEvent};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{Window, WindowId};

use crate::app::App;
use crate::render::tabs::RenameInputState;
use crate::render::Renderer;
use crate::session::{PtySession, SessionEvent, TabId};
use crate::tab_drag::{self, DragPhase, TabDrag};

/// Compute terminal grid dimensions (rows, cols) from a window's physical
/// pixel size and per-cell pixel size. Floor-divides; clamps to at least 1×1
/// so degenerate (0, 0) surfaces still produce a usable grid for the child.
fn pixels_to_grid(width_px: u32, height_px: u32, cell_w: u32, cell_h: u32) -> (u16, u16) {
    let cols = (width_px / cell_w).max(1);
    let rows = (height_px / cell_h).max(1);
    // PTY size fields are u16. Realistic terminal sizes are well under
    // u16::MAX (~65k cells), but we still saturate-cast defensively.
    (
        rows.min(u16::MAX as u32) as u16,
        cols.min(u16::MAX as u32) as u16,
    )
}

/// Translate a pixel position to an alacritty terminal grid `Point`. Returns
/// `None` when the pixel is inside the tab bar (above the cell grid) or when
/// a zero-sized cell pitch would cause a divide-by-zero.
///
/// This is a SEPARATE helper from `pixels_to_grid`. That function returns
/// `(u16, u16)` for PTY resize; this one returns `Point` for mouse routing.
/// They have different semantics and must not be consolidated.
// Coordinate-conversion seam: it inherently needs the cell pitch, the tab-bar
// offset, the pixel position, the scroll offset, and the grid bounds to clamp
// against — passing those as discrete values is clearer here than a bag struct.
#[allow(clippy::too_many_arguments)]
fn pixel_to_grid_point(
    cell_w: u32,
    cell_h: u32,
    bar_height_px: u32,
    px: u32,
    py: u32,
    display_offset: usize,
    cols: usize,
    screen_lines: usize,
) -> Option<alacritty_terminal::index::Point> {
    use alacritty_terminal::index::{Column, Line, Point};
    if cell_w == 0 || cell_h == 0 {
        return None;
    }
    if py < bar_height_px {
        return None; // tab bar — selection is grid-only
    }
    let py_local = py - bar_height_px;
    // Clamp to the grid's real bounds. The window's pixel size is almost never
    // an exact multiple of the cell pitch (`pixels_to_grid` floor-divides), so a
    // cursor in the trailing partial-cell strip on the right/bottom edge would
    // otherwise yield `col == cols` or `line == screen_lines` — one past the
    // last valid index. alacritty's `Grid`/`Row` index ops are raw `Vec`
    // indexes that panic in release on an out-of-range `Point`, and the
    // mouse-up PRIMARY auto-copy indexes the grid with this `Point`, so an
    // unclamped edge drag would crash the whole process (all tabs). Cap the
    // column and the bottom visible line here, at the one boundary where pixels
    // become grid coordinates. Negative lines (scrollback) stay valid because
    // `display_offset` is bounded by the history size, so only the upper edge
    // can overflow.
    let col = ((px / cell_w) as usize).min(cols.saturating_sub(1));
    // Stage 12 lesson: the input path is the third parallel offset path — render adds
    // display_offset, input subtracts it, so the grid Point lands on the scrolled-up
    // row the user actually sees.
    let max_line = screen_lines.saturating_sub(1) as i32;
    let line = ((py_local / cell_h) as i32 - display_offset as i32).min(max_line);
    Some(Point::new(Line(line), Column(col)))
}

/// Translate a winit key press into the bytes the PTY child expects on stdin.
/// Returns `None` for releases, modifier-only events, and any key not in
/// Stage 4's minimal subset (Stage 8 fills in arrows, F-keys, full Alt/Meta
/// handling, etc.).
///
/// Takes decomposed parameters rather than a `&KeyEvent` because winit 0.30's
/// `KeyEvent` has a `pub(crate)` `platform_specific` field that prevents
/// external struct-literal construction in tests.
fn key_to_bytes(
    logical_key: &Key,
    state: ElementState,
    modifiers: ModifiersState,
) -> Option<Vec<u8>> {
    if state != ElementState::Pressed {
        return None;
    }
    match logical_key {
        Key::Character(s) => {
            if modifiers.contains(ModifiersState::CONTROL) {
                // Ctrl+letter → 0x01..=0x1A. Only handle a..=z; leave numbers
                // and punctuation to Stage 8.
                let lower = s.to_ascii_lowercase();
                let mut chars = lower.chars();
                if let (Some(c), None) = (chars.next(), chars.next()) {
                    if c.is_ascii_lowercase() {
                        return Some(vec![(c as u8) - b'`']); // 'a' (0x61) - 0x60 = 0x01
                    }
                }
                None
            } else {
                Some(s.as_bytes().to_vec())
            }
        }
        Key::Named(NamedKey::Enter) => Some(vec![b'\r']),
        Key::Named(NamedKey::Backspace) => Some(vec![0x7f]),
        Key::Named(NamedKey::Tab) => Some(vec![b'\t']),
        Key::Named(NamedKey::Escape) => Some(vec![0x1b]),
        // winit 0.30 routes the spacebar through `NamedKey::Space`, not
        // through `Character(" ")` — so without this arm it falls into the
        // `_ => None` catch-all and the byte never reaches the PTY.
        Key::Named(NamedKey::Space) => Some(vec![b' ']),
        // Stage 13: Ctrl + arrow keys → xterm modifier code 5 sequences.
        // Guards require exactly Ctrl (no Shift/Alt/Super) so they don't shadow
        // future Ctrl+Shift or other combos.
        Key::Named(NamedKey::ArrowUp)
            if modifiers.contains(ModifiersState::CONTROL)
                && !modifiers.contains(ModifiersState::SHIFT)
                && !modifiers.contains(ModifiersState::ALT)
                && !modifiers.contains(ModifiersState::SUPER) =>
        {
            Some(b"\x1b[1;5A".to_vec())
        }
        Key::Named(NamedKey::ArrowDown)
            if modifiers.contains(ModifiersState::CONTROL)
                && !modifiers.contains(ModifiersState::SHIFT)
                && !modifiers.contains(ModifiersState::ALT)
                && !modifiers.contains(ModifiersState::SUPER) =>
        {
            Some(b"\x1b[1;5B".to_vec())
        }
        Key::Named(NamedKey::ArrowRight)
            if modifiers.contains(ModifiersState::CONTROL)
                && !modifiers.contains(ModifiersState::SHIFT)
                && !modifiers.contains(ModifiersState::ALT)
                && !modifiers.contains(ModifiersState::SUPER) =>
        {
            Some(b"\x1b[1;5C".to_vec())
        }
        Key::Named(NamedKey::ArrowLeft)
            if modifiers.contains(ModifiersState::CONTROL)
                && !modifiers.contains(ModifiersState::SHIFT)
                && !modifiers.contains(ModifiersState::ALT)
                && !modifiers.contains(ModifiersState::SUPER) =>
        {
            Some(b"\x1b[1;5D".to_vec())
        }
        // Stage 13: Shift + arrow keys → xterm modifier code 2 sequences.
        Key::Named(NamedKey::ArrowUp)
            if modifiers.contains(ModifiersState::SHIFT)
                && !modifiers.contains(ModifiersState::CONTROL)
                && !modifiers.contains(ModifiersState::ALT)
                && !modifiers.contains(ModifiersState::SUPER) =>
        {
            Some(b"\x1b[1;2A".to_vec())
        }
        Key::Named(NamedKey::ArrowDown)
            if modifiers.contains(ModifiersState::SHIFT)
                && !modifiers.contains(ModifiersState::CONTROL)
                && !modifiers.contains(ModifiersState::ALT)
                && !modifiers.contains(ModifiersState::SUPER) =>
        {
            Some(b"\x1b[1;2B".to_vec())
        }
        Key::Named(NamedKey::ArrowRight)
            if modifiers.contains(ModifiersState::SHIFT)
                && !modifiers.contains(ModifiersState::CONTROL)
                && !modifiers.contains(ModifiersState::ALT)
                && !modifiers.contains(ModifiersState::SUPER) =>
        {
            Some(b"\x1b[1;2C".to_vec())
        }
        Key::Named(NamedKey::ArrowLeft)
            if modifiers.contains(ModifiersState::SHIFT)
                && !modifiers.contains(ModifiersState::CONTROL)
                && !modifiers.contains(ModifiersState::ALT)
                && !modifiers.contains(ModifiersState::SUPER) =>
        {
            Some(b"\x1b[1;2D".to_vec())
        }
        // Plain (unmodified) arrow keys.
        Key::Named(NamedKey::ArrowUp) if modifiers.is_empty() => Some(b"\x1b[A".to_vec()),
        Key::Named(NamedKey::ArrowDown) if modifiers.is_empty() => Some(b"\x1b[B".to_vec()),
        Key::Named(NamedKey::ArrowRight) if modifiers.is_empty() => Some(b"\x1b[C".to_vec()),
        Key::Named(NamedKey::ArrowLeft) if modifiers.is_empty() => Some(b"\x1b[D".to_vec()),
        Key::Named(NamedKey::Home) if modifiers.is_empty() => Some(b"\x1b[H".to_vec()),
        Key::Named(NamedKey::End) if modifiers.is_empty() => Some(b"\x1b[F".to_vec()),
        Key::Named(NamedKey::PageUp) if modifiers.is_empty() => Some(b"\x1b[5~".to_vec()),
        Key::Named(NamedKey::PageDown) if modifiers.is_empty() => Some(b"\x1b[6~".to_vec()),
        Key::Named(NamedKey::Insert) if modifiers.is_empty() => Some(b"\x1b[2~".to_vec()),
        Key::Named(NamedKey::Delete) if modifiers.is_empty() => Some(b"\x1b[3~".to_vec()),
        // Anything else → Stage 8.
        _ => None,
    }
}

/// What a window asks the top layer to do. Recorded during event handling,
/// carried out by `WindowSet` after the handler returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowRequest {
    /// Close this window; its tabs end with it.
    CloseWindow,
    /// Move the live tab `tab` from this window to the window `target`.
    MoveTabToWindow { tab: TabId, target: WindowId },
    /// Move the live tab to a window opened for it.
    MoveTabToNewWindow(TabId),
    /// A tab dragged off the bar was released. `WindowSet` decides what happens.
    TabDropped(TabId),
}

/// What `WindowSet` needs to know about a started drag in this window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DragReport {
    pub tab: TabId,
    pub phase: tab_drag::DragPhase,
    /// Cursor in screen pixels; `None` when the window has no position.
    pub screen: Option<(i32, i32)>,
    pub source_tabs: usize,
}

/// Size and place for a window about to be created.
pub struct NewWindowSpec {
    pub inner_size: winit::dpi::Size,
    pub position: Option<winit::dpi::PhysicalPosition<i32>>,
}

/// Where a window opened by "Move to New Window" goes: `source` shifted by
/// 32 pixels on both axes for each window already open, so the new window
/// does not hide the old one.
#[must_use]
pub fn detached_window_position(
    source: winit::dpi::PhysicalPosition<i32>,
    open_windows: usize,
) -> winit::dpi::PhysicalPosition<i32> {
    let shift = i32::try_from(open_windows)
        .unwrap_or(i32::MAX / 32)
        .saturating_mul(32);
    winit::dpi::PhysicalPosition::new(
        source.x.saturating_add(shift),
        source.y.saturating_add(shift),
    )
}

/// Test stand-in for what the tab drag reads from the OS window and the
/// renderer.
#[cfg(test)]
#[derive(Debug, Clone, Copy)]
struct TestGeometry {
    /// The window's inner top-left corner on screen; `None` for a window
    /// whose position the platform will not give.
    origin: Option<(i32, i32)>,
    /// Surface width in physical pixels.
    width: u32,
    /// Cell height in physical pixels.
    cell_h: u32,
}

/// One vibeflow window. `WindowSet` (the winit `ApplicationHandler`) owns it
/// and drives it.
///
/// Lifecycle:
/// - `new()` builds an empty `App` (no tabs yet) — no winit calls.
/// - `attach()` gives it the OS window and the renderer; `WindowSet` then
///   applies the config and spawns the first tab.
/// - `handle_window_event(...)` routes user events (close, redraw, resize, keys).
/// - `tick(...)` drains `App::poll_all` and `App::tick_all`, logs
///   `SessionEvent`s via tracing, and returns the next wake-up deadline.
/// - Anything only the top layer can do (closing the window) is recorded as a
///   [`WindowRequest`] and collected with `take_requests()`.
pub struct WindowApp {
    /// `None` until `attach` gives it the OS window. After that, `Some` for
    /// the window's lifetime.
    window: Option<Arc<Window>>,
    /// `None` until window is created and wgpu init succeeds. Wrapped in an
    /// `Option` so `attach` can supply it after construction.
    renderer: Option<Renderer>,
    /// The application core. Holds every tab.
    app: App,
    /// Latest modifier state from `WindowEvent::ModifiersChanged`. winit 0.30
    /// delivers modifier state via a separate event rather than as a field on
    /// `KeyEvent`, so we cache it here and pass it into the `key_to_bytes`
    /// helper alongside each key press.
    current_modifiers: ModifiersState,
    /// Latest cursor position from `WindowEvent::CursorMoved`. Used by mouse
    /// click handlers to hit-test the tab bar.
    cursor_pos: Option<(u32, u32)>,
    /// The same position, rounded and signed: a cursor outside the window
    /// during a tab drag (button held) has negative or out-of-range
    /// coordinates. Read only by the tab drag.
    cursor_signed: Option<(i32, i32)>,
    /// System clipboard handle for Ctrl+Shift+C / Ctrl+Shift+V. `None` on
    /// systems without a display server (CI, headless containers).
    clipboard: Option<crate::clipboard::Clipboard>,
    /// #33: performs clipboard *reads* off the UI thread. Writes still go
    /// through `clipboard` on this thread — they do not block.
    clipboard_reader: Option<crate::clipboard::ClipboardReader>,
    /// What this window has asked `WindowSet` to do since the last
    /// `take_requests`, in order.
    requests: Vec<WindowRequest>,
    /// Active shortcut table. Replaces the static Stage 8 lookup.
    shortcut_table: crate::keymap::ShortcutTable,
    /// Banner state for config errors (Stage 9). Empty until first reload reports errors.
    error_banner: crate::config::error_banner::ErrorBannerState,
    /// Path to the config file. Stored so the watcher can be respawned if needed.
    config_path: std::path::PathBuf,
    /// Stage 9: in-progress inline rename of a tab title. None when not renaming.
    rename_state: Option<RenameInputState>,
    /// #9: in-progress tab drag (armed by left-press on a tab body). None
    /// when the last press wasn't on a tab body or the drag ended.
    tab_drag: Option<TabDrag>,
    /// Screen position of the window's inner top-left corner, read once when
    /// the drag was armed. `None` when the window has no position (then the
    /// drag can only reorder).
    drag_origin: Option<(i32, i32)>,
    /// Set when a started drag is torn down by anything but its own release
    /// (`Esc`, a changed tab list, a modal, focus loss) while the button is
    /// still held: the left release that follows is swallowed instead of
    /// routed as a click. The next left press clears it.
    swallow_next_left_release: bool,
    /// A release now would take the dragged tab out of this bar. Set by
    /// `WindowSet`; drawn by the renderer.
    drag_leaving: bool,
    /// Gap where a tab dragged from another window would land in this bar.
    /// Set by `WindowSet`; drawn by the renderer.
    drop_marker: Option<usize>,
    /// The cursor is over another vibeflow window: a drag from this window
    /// is off its bar there. Set by `WindowSet`; read by the next cursor move.
    over_other_window: bool,
    /// Test stand-in for the window origin, surface width and cell height.
    #[cfg(test)]
    test_geometry: Option<TestGeometry>,
    /// Test stand-in for the frame offset (inner minus outer position).
    #[cfg(test)]
    test_frame_offset: Option<(i32, i32)>,
    /// Stage 10: open right-click context menu, if any. At most one open.
    context_menu: Option<crate::render::context_menu::ContextMenuState>,
    /// Stage 12: how many lines a single wheel detent scrolls. Mirrors
    /// `[scrollback] wheel_lines_per_detent`. Cached so `WindowEvent::MouseWheel`
    /// can scale without re-reading config.
    wheel_lines_per_detent: u32,
    /// Stage 12: cached `term.grid().screen_lines()` for the active session.
    /// Updated on `WindowEvent::Resized`. Used by Shift+PageUp/Down for
    /// half-page scroll math.
    last_grid_size_lines: usize,
    /// Stage 13: mirror of `Config.scrollback.snap_on_esc`. When false, Esc
    /// does NOT snap to bottom (only character-producing keys do).
    snap_on_esc: bool,
    /// Stage 13: bell behavior config cache.
    // Stage 13: bell_mode/bell_debounce updated by apply_config in T17.
    bell_mode: crate::config::BellMode,
    bell_debounce: std::time::Duration,
    last_bell_at: Option<std::time::Instant>,
    /// Stage 13: theme registry loaded at startup from
    /// ~/.config/vibeflow/themes/, refreshed on config reload (T17).
    theme_registry: crate::theme::registry::ThemeRegistry,
    /// Stage 13 follow-up: false until the first `RedrawRequested` reconciles
    /// the grid to the true `window.inner_size()`. `WindowSet::resumed` sizes from
    /// `renderer.surface_size()`, which some compositors/VNC report as the
    /// requested size before the real window size is final; this one-shot
    /// reconcile corrects the grid before the first visible frame.
    initial_size_reconciled: bool,
    /// v0.1.2: when `true`, the About overlay is open. ESC, any mouse click,
    /// and any keypress close it (the click/key is swallowed). Mutex-with
    /// `context_menu`: opening About closes any open menu (see
    /// `MenuAction::ShowAbout` dispatch arm).
    about_open: bool,
    /// v0.1.3 confirm-on-close: `Some` while the modal dialog is open
    /// (captured snapshot of busy tabs + total count + focused button).
    /// `None` when no dialog is showing. Mutually exclusive with `about_open`
    /// in practice — `CloseRequested` never fires while About is up because
    /// About consumes all input first.
    confirm_close: Option<crate::render::confirm_close::ConfirmCloseState>,
    /// v0.1.3: mirror of `Config.ui.confirm_on_close` populated by
    /// `apply_config`. Read by the `CloseRequested` gate. Direct field
    /// (not via `self.config`) because `WindowApp` doesn't store the
    /// resolved `Config`; it absorbs config values into primitive fields
    /// at apply time (same pattern as `bell_mode`, `snap_on_esc`, etc.).
    confirm_on_close: bool,
    /// #19: mirror of `Config.ui.indicator_pulse`. When `false`, a `Waiting`
    /// tab does NOT tighten `tick`'s paint cadence to the 100 ms pulse
    /// rate (and the indicator renders steady), so a Waiting tab stops driving
    /// full-surface presents — which a software X server (VNC) re-encodes as
    /// full-screen flicker. Default `true` (matches `Ui::default()`).
    indicator_pulse: bool,
    /// v0.1.2 perf: timestamp of the most recent `request_redraw()` call from
    /// either `tick`'s cadence path or a high-frequency event source
    /// (PTY `TermUpdated`). Used by `tick` to schedule the next pulse
    /// / blink-boundary paint relative to the most recent actual paint, so we
    /// don't double-paint when an event already drew the new state. Set to a
    /// far-past epoch initially so the first cadence-driven paint fires
    /// promptly.
    last_redraw_request: Instant,
    /// v0.1.2 perf: timestamp of the most recent user input or PTY activity.
    /// `tick` tightens its wake deadline to ~8 ms while
    /// activity is recent (last 500 ms) so PTY-echo bytes get drained into
    /// the Term and painted promptly (~vsync latency for typing). After
    /// activity quiesces, cadence falls back to the cursor-blink boundary
    /// for low idle CPU.
    last_activity_at: Instant,
    /// The title last given to the OS window, so `sync_window_title` calls
    /// `set_title` only when it changes.
    last_window_title: String,
    /// The other open windows (id, active tab title) as of the end of the
    /// last event-loop turn, for the tab menu's "Move to Window" entries.
    other_windows: Vec<(WindowId, String)>,
}

/// The OS window title for a window whose active tab shows
/// `active_tab_title`: `"<title> — vibeflow"`, or plain `"vibeflow"` when the
/// tab title is empty or only whitespace. Control characters are dropped
/// first: winit's X11 `set_title` panics on a NUL byte.
#[must_use]
pub fn window_title_for(active_tab_title: &str) -> String {
    let title: String = active_tab_title
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    if title.trim().is_empty() {
        "vibeflow".to_owned()
    } else {
        format!("{title} — vibeflow")
    }
}

impl WindowApp {
    fn activate_focused_menu_item(&mut self) {
        let Some(menu) = self.context_menu.take() else {
            return;
        };
        let Some(item) = menu.items.get(menu.focused) else {
            return;
        };
        if !item.enabled || matches!(item.kind, crate::render::context_menu::ItemKind::Separator) {
            // Re-arm: defensive — should never happen if focus invariants hold.
            return;
        }
        let action = item.action.clone();
        let target_idx = menu.target_idx;
        self.dispatch_menu_action(action, target_idx);
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    /// The id of the tab at `target_idx`, or of the active tab when `None`.
    fn tab_id_at(&self, target_idx: Option<usize>) -> Option<TabId> {
        let idx = target_idx.unwrap_or_else(|| self.app.active());
        self.app.tabs().get(idx).map(|tab| tab.id())
    }

    fn dispatch_menu_action(
        &mut self,
        action: crate::render::context_menu::MenuAction,
        target_idx: Option<usize>,
    ) {
        use crate::render::context_menu::MenuAction;
        match action {
            MenuAction::Shortcut(shortcut) => {
                // For tab-menu actions that target a specific tab, switch
                // active to it first so existing handlers (which key off
                // `App::active()`) operate against the right tab. The Stage 9
                // rename for tab N is the canonical case.
                if let Some(idx) = target_idx {
                    self.app.set_active(idx);
                }
                self.handle_shortcut(shortcut);
            }
            MenuAction::PastePrimary => {
                self.handle_paste_primary();
            }
            MenuAction::ClearBuffer => {
                let target = target_idx.unwrap_or_else(|| self.app.active());
                if let Some(s) = self.app.tabs_mut().get_mut(target) {
                    let _ = s.send_input(&[0x0c]);
                }
            }
            MenuAction::CloseOtherTabs => {
                let target = target_idx.unwrap_or_else(|| self.app.active());
                if self.try_open_confirm_close_for_other_tabs(target) {
                    // Gate engaged: dialog open, action deferred to confirm.
                    return;
                }
                // Close from end to start so indices stay stable for `target`.
                let mut idx = self.app.tabs().len();
                while idx > 0 {
                    idx -= 1;
                    if idx != target {
                        self.app.close_tab(idx);
                    }
                }
                // After closing, the surviving tab is at index 0.
                if !self.app.tabs().is_empty() {
                    self.app.set_active(0);
                }
            }
            MenuAction::OpenConfig => {
                let path = self.config_path.clone();
                let _ = std::process::Command::new("xdg-open")
                    .arg(&path)
                    .spawn()
                    .map_err(|e| {
                        tracing::warn!("xdg-open {} failed: {e}", path.display());
                    });
            }
            MenuAction::ShowAbout => self.open_about(),
            MenuAction::MoveToNewWindow => {
                if let Some(tab) = self.tab_id_at(target_idx) {
                    self.request(WindowRequest::MoveTabToNewWindow(tab));
                }
            }
            MenuAction::MoveToWindow(target) => {
                if let Some(tab) = self.tab_id_at(target_idx) {
                    self.request(WindowRequest::MoveTabToWindow { tab, target });
                }
            }
            MenuAction::SetTheme(name) => {
                let target = target_idx.unwrap_or_else(|| self.app.active());
                if let Some(s) = self.app.tabs_mut().get_mut(target) {
                    s.set_theme(Some(name), &self.theme_registry);
                }
            }
        }
    }

    /// v0.1.3 confirm-on-close: handle a `Pressed` key when the dialog is
    /// open. Returns `true` if consumed; `false` lets the caller fall
    /// through to normal key handling.
    ///
    /// - Esc → dismiss (Cancel)
    /// - Enter → activate focused button (Cancel = dismiss; CloseAnyway = confirm)
    /// - Tab / Shift+Tab → cycle focus
    /// - Left / Right → cycle focus
    /// - Bare modifiers → consumed, no action (per lesson_keypress_clears_selection)
    /// - Anything else → consumed, no action
    fn try_consume_confirm_close_keypress(&mut self, key: &winit::keyboard::Key) -> bool {
        if self.confirm_close.is_none() {
            return false;
        }
        use winit::keyboard::{Key, NamedKey};
        match key {
            Key::Named(NamedKey::Escape) => {
                self.confirm_close = None;
                true
            }
            Key::Named(NamedKey::Enter) => {
                let confirm = matches!(
                    self.confirm_close.as_ref().map(|s| s.focus),
                    Some(crate::render::confirm_close::FocusedButton::CloseAnyway),
                );
                if confirm {
                    self.dispatch_confirm_close_confirm();
                } else {
                    self.confirm_close = None;
                }
                true
            }
            Key::Named(NamedKey::Tab)
            | Key::Named(NamedKey::ArrowLeft)
            | Key::Named(NamedKey::ArrowRight) => {
                if let Some(state) = self.confirm_close.as_mut() {
                    state.cycle_focus();
                }
                true
            }
            Key::Named(
                NamedKey::Control
                | NamedKey::Shift
                | NamedKey::Alt
                | NamedKey::Super
                | NamedKey::Meta
                | NamedKey::Hyper,
            ) => true,
            _ => true,
        }
    }

    /// Open the About overlay (menu item and `Shortcut::ShowAbout`).
    ///
    /// Opening About is mutex-with context menu and rename overlay: the menu
    /// path only fires from an already-closed menu (activate_focused_menu_item
    /// takes the menu before calling us), so we only need to clear the rename
    /// overlay for completeness.
    fn open_about(&mut self) {
        // #9: a modal owns the mouse next — abandon any tab drag.
        self.abandon_tab_drag();
        self.about_open = true;
        self.rename_state = None;
        self.request_redraw_if_attached();
    }

    /// v0.1.2 About overlay: handle a `Pressed` key when `about_open == true`.
    /// Returns `true` if the event was consumed (and the caller must
    /// short-circuit further dispatch); `false` when the overlay is closed
    /// and the caller should continue with normal key handling.
    ///
    /// Behaviour:
    /// - ESC → closes the overlay, consumes the event.
    /// - Bare modifier presses (Ctrl/Shift/Alt/Super alone) → consumed but do
    ///   NOT close, so multi-key combos still feel right.
    /// - Anything else → consumed, overlay stays open.
    fn try_consume_about_keypress(&mut self, key: &winit::keyboard::Key) -> bool {
        if !self.about_open {
            return false;
        }
        use winit::keyboard::{Key, NamedKey};
        match key {
            Key::Named(NamedKey::Escape) => {
                self.about_open = false;
                true
            }
            // #35: the About chord toggles — a second press closes it.
            _ if self.shortcut_table.lookup(key, self.current_modifiers)
                == Some(crate::keymap::Shortcut::ShowAbout) =>
            {
                self.about_open = false;
                true
            }
            // Bare modifier keys must NOT close the overlay (mirrors the
            // selection-clear lesson at lesson_keypress_clears_selection).
            Key::Named(
                NamedKey::Control
                | NamedKey::Shift
                | NamedKey::Alt
                | NamedKey::Super
                | NamedKey::Meta
                | NamedKey::Hyper,
            ) => true,
            _ => true,
        }
    }

    /// v0.1.3 per-tab close amendment: try to gate `Shortcut::CloseTab` /
    /// `TabBarHit::TabClose`. Returns `true` if a dialog was opened (caller
    /// must skip the actual close), `false` if the close should proceed
    /// silently (no confirmation needed, or `confirm_on_close` is off).
    fn try_open_confirm_close_for_single_tab(&mut self, idx: usize) -> bool {
        if self.confirm_close.is_some() {
            return true;
        }
        let ui = crate::config::Ui {
            confirm_on_close: self.confirm_on_close,
            ..crate::config::Ui::default()
        };
        if !self.app.tab_close_needs_confirmation(idx, &ui) {
            return false;
        }
        let busy: Vec<_> = self.app.tab_busy_info(idx).into_iter().collect();
        tracing::info!(
            tab_index = idx,
            "single-tab close requested; showing confirm dialog"
        );
        // #9: a modal owns the mouse next — abandon any tab drag.
        self.abandon_tab_drag();
        self.confirm_close = Some(crate::render::confirm_close::ConfirmCloseState::with_scope(
            busy,
            1,
            crate::render::confirm_close::ConfirmCloseScope::SingleTab { tab_index: idx },
        ));
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
        true
    }

    /// v0.1.3 per-tab close amendment: try to gate `MenuAction::CloseOtherTabs`.
    /// Same return semantics as `try_open_confirm_close_for_single_tab`.
    fn try_open_confirm_close_for_other_tabs(&mut self, keep_idx: usize) -> bool {
        if self.confirm_close.is_some() {
            return true;
        }
        let ui = crate::config::Ui {
            confirm_on_close: self.confirm_on_close,
            ..crate::config::Ui::default()
        };
        if !self.app.close_others_needs_confirmation(keep_idx, &ui) {
            return false;
        }
        let total = self.app.tabs().len();
        let tab_count = total.saturating_sub(if keep_idx < total { 1 } else { 0 });
        let busy = self.app.tabs_busy_except(keep_idx);
        tracing::info!(
            keep_idx,
            tab_count,
            busy_count = busy.len(),
            "close-other-tabs requested; showing confirm dialog"
        );
        // #9: a modal owns the mouse next — abandon any tab drag.
        self.abandon_tab_drag();
        self.confirm_close = Some(crate::render::confirm_close::ConfirmCloseState::with_scope(
            busy,
            tab_count,
            crate::render::confirm_close::ConfirmCloseScope::OtherTabs {
                keep_tab_index: keep_idx,
            },
        ));
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
        true
    }

    /// v0.1.3 per-tab close amendment: dispatch the confirmed close action
    /// based on the dialog's scope. Clears `self.confirm_close`. For
    /// `Window` scope this records [`WindowRequest::CloseWindow`]; for
    /// `SingleTab` and `OtherTabs` it performs the close directly because we
    /// have `App` in scope here. A window left with no tabs is closed by
    /// `WindowSet` after the event.
    fn dispatch_confirm_close_confirm(&mut self) {
        use crate::render::confirm_close::ConfirmCloseScope;
        let Some(state) = self.confirm_close.take() else {
            return;
        };
        match state.scope {
            ConfirmCloseScope::Window => {
                tracing::info!("close dialog accepted; closing this window");
                self.request(WindowRequest::CloseWindow);
            }
            ConfirmCloseScope::SingleTab { tab_index } => {
                self.app.close_tab(tab_index);
                self.context_menu = None;
                if let Some(window) = self.window.as_ref() {
                    window.request_redraw();
                }
            }
            ConfirmCloseScope::OtherTabs { keep_tab_index } => {
                let mut idx = self.app.tabs().len();
                while idx > 0 {
                    idx -= 1;
                    if idx != keep_tab_index {
                        self.app.close_tab(idx);
                    }
                }
                if !self.app.tabs().is_empty() {
                    self.app.set_active(0);
                }
                self.context_menu = None;
                if let Some(window) = self.window.as_ref() {
                    window.request_redraw();
                }
            }
        }
    }

    /// v0.1.3 confirm-on-close: handle a mouse-button event when the dialog
    /// is open. Returns `true` if consumed.
    ///
    /// Logic: only LMB Pressed has effects.
    /// - Inside Cancel button → dismiss.
    /// - Inside Close-anyway button → confirm (for the whole window, record
    ///   [`WindowRequest::CloseWindow`]).
    /// - Inside panel but not on a button → consume, no effect.
    /// - Outside panel → dismiss.
    /// - Any other button or state → consume but no action.
    fn try_consume_confirm_close_mouse(
        &mut self,
        button: winit::event::MouseButton,
        state: winit::event::ElementState,
    ) -> bool {
        if self.confirm_close.is_none() {
            return false;
        }
        // Only act on LMB Pressed; consume everything else (LMB Released,
        // RMB, MMB) so they don't leak to underlying handlers.
        if !(button == winit::event::MouseButton::Left
            && state == winit::event::ElementState::Pressed)
        {
            return true;
        }
        // cursor_pos: Option<(u32, u32)> per window.rs. If we don't have
        // one yet (no CursorMoved fired) treat the click as off-panel and
        // dismiss.
        let Some((px, py)) = self.cursor_pos else {
            self.confirm_close = None;
            return true;
        };
        let click_f = (px as f32, py as f32);
        let window_size = self
            .window
            .as_ref()
            .map(|w| w.inner_size())
            .map(|s| (s.width, s.height))
            .unwrap_or((0, 0));
        let Some(dialog_state) = self.confirm_close.as_ref() else {
            return false;
        };
        if let Some(hit) =
            crate::render::confirm_close::hit_test_buttons(window_size, dialog_state, click_f)
        {
            match hit {
                crate::render::confirm_close::FocusedButton::Cancel => {
                    self.confirm_close = None;
                }
                crate::render::confirm_close::FocusedButton::CloseAnyway => {
                    self.dispatch_confirm_close_confirm();
                }
            }
            return true;
        }
        if !crate::render::confirm_close::click_is_inside_panel(window_size, dialog_state, click_f)
        {
            // Click missed the panel entirely → dismiss.
            self.confirm_close = None;
        }
        true
    }

    /// v0.1.2 About overlay: handle a mouse-button event when
    /// `about_open == true`. Returns `true` if the event was consumed and
    /// the caller must short-circuit further dispatch.
    ///
    /// Rule (spec §4.4): **any** click (LMB/MMB/RMB, anywhere) closes the
    /// overlay on `Pressed` and is consumed. The trailing `Released` of that
    /// gesture sees `about_open == false` (we cleared it on `Pressed`) and
    /// falls through to the normal mouse handlers. A `Released` without a
    /// preceding `Pressed` is a no-op for selection (no drag_anchor was
    /// set), but the tab-bar and context-menu branches do NOT gate on a
    /// matching `Pressed`: a left release in the bar switches, closes or
    /// opens a tab (`tab_bar_left_release`), and a right release anywhere
    /// opens a context menu. So the click that closes About still acts on
    /// its release.
    fn try_consume_about_mouse(
        &mut self,
        _button: winit::event::MouseButton,
        state: winit::event::ElementState,
    ) -> bool {
        if !self.about_open {
            return false;
        }
        if state == winit::event::ElementState::Pressed {
            self.about_open = false;
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn about_open(&self) -> bool {
        self.about_open
    }

    #[cfg(test)]
    pub(crate) fn dispatch_menu_action_for_test(
        &mut self,
        action: crate::render::context_menu::MenuAction,
        target_idx: Option<usize>,
    ) {
        self.dispatch_menu_action(action, target_idx);
    }

    #[cfg(test)]
    pub(crate) fn set_about_open_for_test(&mut self, open: bool) {
        self.about_open = open;
    }

    #[cfg(test)]
    pub(crate) fn try_handle_about_keypress_for_test(
        &mut self,
        key: &winit::keyboard::Key,
    ) -> bool {
        self.try_consume_about_keypress(key)
    }

    #[cfg(test)]
    pub(crate) fn try_handle_about_mouse_for_test(
        &mut self,
        button: winit::event::MouseButton,
        state: winit::event::ElementState,
    ) -> bool {
        self.try_consume_about_mouse(button, state)
    }

    #[cfg(test)]
    pub(crate) fn confirm_close(&self) -> Option<&crate::render::confirm_close::ConfirmCloseState> {
        self.confirm_close.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn open_confirm_close_for_test(
        &mut self,
        state: crate::render::confirm_close::ConfirmCloseState,
    ) {
        self.confirm_close = Some(state);
    }

    #[cfg(test)]
    pub(crate) fn try_handle_confirm_close_keypress_for_test(
        &mut self,
        key: &winit::keyboard::Key,
    ) -> bool {
        self.try_consume_confirm_close_keypress(key)
    }

    /// No OS window yet. Settings are defaults until `config_reloaded`.
    #[must_use]
    pub fn new(
        config_path: PathBuf,
        clipboard_reader: Option<crate::clipboard::ClipboardReader>,
    ) -> Self {
        let clipboard = match crate::clipboard::Clipboard::new() {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::warn!("system clipboard unavailable: {e}");
                None
            }
        };
        let theme_registry = crate::theme::registry::ThemeRegistry::load(
            dirs::config_dir()
                .map(|d| d.join("vibeflow").join("themes"))
                .unwrap_or_default(),
        );
        Self::from_parts(config_path, clipboard, clipboard_reader, theme_registry)
    }

    /// A `WindowApp` for unit tests: no event loop, no display, no config
    /// file, no themes directory, no system clipboard, and no thread.
    #[cfg(test)]
    pub(crate) fn new_for_test() -> Self {
        Self::from_parts(
            PathBuf::new(),
            None,
            None,
            crate::theme::registry::ThemeRegistry::new_empty(),
        )
    }

    /// `new_for_test` with `n` tabs, each running `/bin/sh`.
    #[cfg(test)]
    pub(crate) fn new_for_test_with_tabs(n: usize) -> Self {
        let mut window = Self::new_for_test();
        for _ in 0..n {
            window
                .app
                .new_tab(&["/bin/sh"])
                .expect("spawn /bin/sh for a test tab");
        }
        window
    }

    /// The struct literal shared by `new` and `new_for_test`. A window starts
    /// from `Config::default_values()` and an empty banner; `WindowSet`
    /// applies the loaded config with `config_reloaded` once the renderer is
    /// attached.
    fn from_parts(
        config_path: PathBuf,
        clipboard: Option<crate::clipboard::Clipboard>,
        clipboard_reader: Option<crate::clipboard::ClipboardReader>,
        theme_registry: crate::theme::registry::ThemeRegistry,
    ) -> Self {
        let error_banner = crate::config::error_banner::ErrorBannerState::default();
        // Start from the default bindings; `config_reloaded` replaces them
        // with the user's once `WindowSet` adds the window.
        let shortcut_table =
            build_shortcut_table(&crate::config::Config::default_values().shortcuts);
        // A timestamp far enough in the past that the time-based deadlines
        // (indicator pulse, activity window) read as "already elapsed" at
        // startup, so the first `tick` paint fires promptly.
        // NB: `Instant - Duration` PANICS on underflow, and on Linux `Instant`
        // is anchored at boot — so a plain `Instant::now() - 1h` crashes when
        // vibeflow is launched within an hour of boot. Subtract with a
        // saturating fallback to `now`; degrading to "just now" in that window
        // costs at most one pulse interval and never panics.
        let long_ago = Instant::now()
            .checked_sub(Duration::from_secs(3600))
            .unwrap_or_else(Instant::now);
        Self {
            window: None,
            renderer: None,
            app: App::new(),
            current_modifiers: ModifiersState::empty(),
            cursor_pos: None,
            cursor_signed: None,
            clipboard,
            clipboard_reader,
            requests: Vec::new(),
            shortcut_table,
            error_banner,
            config_path,
            rename_state: None,
            tab_drag: None,
            drag_origin: None,
            swallow_next_left_release: false,
            drag_leaving: false,
            drop_marker: None,
            over_other_window: false,
            #[cfg(test)]
            test_geometry: None,
            #[cfg(test)]
            test_frame_offset: None,
            context_menu: None,
            wheel_lines_per_detent: 3,
            last_grid_size_lines: 24,
            snap_on_esc: true,
            bell_mode: crate::config::BellMode::Visual,
            bell_debounce: std::time::Duration::from_millis(100),
            last_bell_at: None,
            theme_registry,
            initial_size_reconciled: false,
            about_open: false,
            confirm_close: None,
            confirm_on_close: true, // matches Ui::default()
            indicator_pulse: true,  // matches Ui::default()
            // Far-past epoch ensures the first tick paint fires promptly.
            last_redraw_request: long_ago,
            last_activity_at: long_ago,
            last_window_title: "vibeflow".to_owned(),
            other_windows: Vec::new(),
        }
    }

    /// The displayed title of the active tab (`""` with no tabs).
    #[must_use]
    pub fn active_tab_title(&self) -> &str {
        self.app
            .tabs()
            .get(self.app.active())
            .map_or("", |tab| tab.label().title.as_str())
    }

    /// Give the OS window the title that follows its active tab. Does
    /// nothing when the title has not changed; with no OS window (tests) it
    /// still records the title.
    pub fn sync_window_title(&mut self) {
        let title = window_title_for(self.active_tab_title());
        if title == self.last_window_title {
            return;
        }
        if let Some(window) = &self.window {
            window.set_title(&title);
        }
        self.last_window_title = title;
    }

    /// Record the other open windows for the tab menu.
    pub fn set_other_windows(&mut self, others: Vec<(WindowId, String)>) {
        self.other_windows = others;
    }

    #[cfg(test)]
    pub(crate) fn other_windows(&self) -> &[(WindowId, String)] {
        &self.other_windows
    }

    /// True when this window holds `tab` and has another tab besides it, so
    /// the tab can leave without emptying the window.
    #[must_use]
    pub(crate) fn can_detach(&self, tab: TabId) -> bool {
        self.app.index_of(tab).is_some() && self.app.tabs().len() > 1
    }

    /// Size and place for a window opened beside this one, given how many
    /// windows are open now. With no OS window, a default size and no place.
    #[must_use]
    pub(crate) fn new_window_spec(&self, open_windows: usize) -> NewWindowSpec {
        NewWindowSpec {
            inner_size: self.inner_size_for_new_window(),
            position: self
                .window
                .as_ref()
                .and_then(|window| window.outer_position().ok())
                .map(|p| detached_window_position(p, open_windows)),
        }
    }

    /// Inner size for a window opened from this one: this window's size, or a
    /// default with no OS window.
    #[must_use]
    pub(crate) fn inner_size_for_new_window(&self) -> winit::dpi::Size {
        match self.window.as_ref() {
            Some(window) => window.inner_size().into(),
            None => winit::dpi::LogicalSize::new(960, 600).into(),
        }
    }

    /// Give this window its OS window and renderer.
    pub fn attach(&mut self, window: Arc<Window>, renderer: Renderer) {
        self.window = Some(window);
        self.renderer = Some(renderer);
    }

    /// Record something only `WindowSet` can do; it is carried out after the
    /// current event handler returns.
    pub(crate) fn request(&mut self, request: WindowRequest) {
        self.requests.push(request);
    }

    /// The requests recorded since the last call, oldest first. Empties the
    /// queue.
    pub fn take_requests(&mut self) -> Vec<WindowRequest> {
        std::mem::take(&mut self.requests)
    }

    /// True when this window holds no tabs.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.app.tabs().is_empty()
    }

    #[cfg(test)]
    pub(crate) fn app(&self) -> &App {
        &self.app
    }

    #[cfg(test)]
    pub(crate) fn app_mut(&mut self) -> &mut App {
        &mut self.app
    }

    /// Close or settle everything that holds a tab by index, so that the tab
    /// list may change under it: commit an inline rename, close the context
    /// menu, answer the confirm-close dialog as Cancel (no request), and
    /// abandon a tab drag.
    fn dismiss_index_holders(&mut self) {
        self.commit_rename();
        self.context_menu = None;
        self.confirm_close = None;
        self.abandon_tab_drag();
    }

    /// Hand the live tab `tab` over to the caller, shell and scrollback intact.
    /// `None`, with nothing changed, when this window does not hold it.
    pub(crate) fn release_tab(&mut self, tab: TabId) -> Option<PtySession> {
        self.app.index_of(tab)?;
        self.dismiss_index_holders();
        self.drop_marker = None;
        // The rename commit above leaves the index valid; look it up again.
        let idx = self.app.index_of(tab)?;
        let mut session = self.app.take_tab(idx)?;
        session.selection.clear();
        self.request_redraw_if_attached();
        Some(session)
    }

    /// Take in a live tab from another window: appended at the end and made
    /// active.
    #[cfg(test)]
    pub(crate) fn adopt_tab(&mut self, session: PtySession) {
        self.adopt_tab_at(session, None);
    }

    /// Take in a live tab from another window and make it active: inserted
    /// at slot `at` (clamped to the end), or appended when `None`.
    pub(crate) fn adopt_tab_at(&mut self, session: PtySession, at: Option<usize>) {
        self.dismiss_index_holders();
        self.drop_marker = None;
        let idx = at.unwrap_or_else(|| self.app.tabs().len());
        self.app.insert_tab(idx, session);
        // Every tab of this window gets the window's grid size; a tab whose
        // size did not change gets no SIGWINCH from the kernel.
        self.resize_all_to_window();
        self.request_redraw_if_attached();
    }

    /// Ask the OS window for focus, best effort. Nothing without a window.
    pub(crate) fn focus_window(&self) {
        if let Some(window) = self.window.as_ref() {
            window.focus_window();
        }
    }

    fn request_redraw_if_attached(&self) {
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    /// Pretend the last paint was asked for at `at`, which sets this window's
    /// next idle paint deadline to `at` + 500 ms.
    #[cfg(test)]
    pub(crate) fn set_last_redraw_request_for_test(&mut self, at: Instant) {
        self.last_redraw_request = at;
    }

    /// Test window geometry: the window's inner top-left corner on screen,
    /// the surface width and the cell height. Stands in for the OS window and
    /// the renderer wherever the tab drag reads them.
    #[cfg(test)]
    pub(crate) fn set_geometry_for_test(&mut self, origin: (i32, i32), width: u32, cell_h: u32) {
        self.test_geometry = Some(TestGeometry {
            origin: Some(origin),
            width,
            cell_h,
        });
    }

    /// Test window with no position, as when the platform will not give one:
    /// the size set by `set_geometry_for_test` stays.
    #[cfg(test)]
    pub(crate) fn clear_origin_for_test(&mut self) {
        if let Some(geometry) = self.test_geometry.as_mut() {
            geometry.origin = None;
        }
    }

    /// Test frame offset (inner minus outer); `frame_offset()` returns it.
    #[cfg(test)]
    pub(crate) fn set_frame_offset_for_test(&mut self, offset: (i32, i32)) {
        self.test_frame_offset = Some(offset);
    }

    #[cfg(test)]
    pub(crate) fn drag_leaving(&self) -> bool {
        self.drag_leaving
    }

    #[cfg(test)]
    pub(crate) fn drop_marker(&self) -> Option<usize> {
        self.drop_marker
    }

    #[cfg(test)]
    pub(crate) fn over_other_window(&self) -> bool {
        self.over_other_window
    }

    /// Put the cursor at window position `pos`, as `CursorMoved` does.
    #[cfg(test)]
    fn set_cursor_for_test(&mut self, pos: (i32, i32)) {
        self.cursor_signed = Some(pos);
        self.cursor_pos = Some((pos.0.max(0) as u32, pos.1.max(0) as u32));
    }

    /// Put the cursor at the centre of tab `idx`'s body and press the left
    /// button there, through the same code as a real press in the bar. Does
    /// nothing without test geometry (no tab can be hit).
    #[cfg(test)]
    pub(crate) fn press_tab_for_test(&mut self, idx: usize) {
        let Some(body) = self
            .tab_bar_layout()
            .and_then(|layout| layout.tabs.get(idx).map(|tab| tab.body))
        else {
            return;
        };
        let (px, py) = (body.x + body.w / 2, body.y + body.h / 2);
        self.set_cursor_for_test((px as i32, py as i32));
        if self.drag_mouse_button(winit::event::MouseButton::Left, ElementState::Pressed) {
            return;
        }
        self.arm_tab_drag(px, py);
    }

    /// Move the cursor to window position `pos`, through the drag's share of
    /// `CursorMoved`.
    #[cfg(test)]
    pub(crate) fn move_cursor_for_test(&mut self, pos: (i32, i32)) {
        self.set_cursor_for_test(pos);
        self.drag_cursor_moved();
    }

    /// Release the left button, through the same code as a real release: the
    /// drag's share first, then, in the bar, the click.
    #[cfg(test)]
    pub(crate) fn release_left_for_test(&mut self) {
        if self.drag_mouse_button(winit::event::MouseButton::Left, ElementState::Released) {
            return;
        }
        let (Some((_, py)), Some(layout)) = (self.cursor_pos, self.tab_bar_layout()) else {
            return;
        };
        if py < layout.bar_height_px {
            self.tab_bar_left_release();
        }
    }

    /// Press `Esc`, through the drag's share of `KeyboardInput`. True when
    /// the drag consumed it.
    #[cfg(test)]
    pub(crate) fn press_escape_for_test(&mut self) -> bool {
        self.cancel_tab_drag_on_escape()
    }

    #[cfg(test)]
    pub(crate) fn error_banner_visible(&self) -> bool {
        self.error_banner.visible()
    }

    /// Spawn the user's shell as the first tab. `$SHELL` if set; otherwise
    /// `/bin/sh`. The path is logged at info level.
    ///
    /// # Errors
    /// Fails when the shell cannot be spawned.
    pub fn spawn_first_tab(&mut self) -> Result<()> {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        tracing::info!(shell = %shell, "spawning first tab");
        self.app
            .new_tab(&[shell.as_str()])
            .with_context(|| format!("spawn first tab via {shell}"))?;
        Ok(())
    }

    /// React to a single `SessionEvent`. Stage 4 just logs; Stage 5 will route
    /// `PassThrough` bytes into the per-tab `alacritty_terminal` grid and call
    /// `window.request_redraw()` on `StateChanged`.
    fn handle_session_event(&mut self, idx: usize, ev: SessionEvent) {
        match ev {
            SessionEvent::StateChanged(state) => {
                // Debug, not info: terminal output can cause any number of these.
                tracing::debug!(tab = idx, state = ?state, "state changed");
                if let Some(window) = self.window.as_ref() {
                    window.request_redraw();
                }
            }
            SessionEvent::TermUpdated => {
                // Bytes were fed into the per-session Term in PtySession::poll.
                // Request a redraw so the renderer reads the new grid contents.
                tracing::trace!(tab = idx, "term updated");
                let now = Instant::now();
                if let Some(window) = self.window.as_ref() {
                    window.request_redraw();
                    self.last_redraw_request = now;
                }
                // Mark recent PTY activity so about_to_wait tightens its
                // WaitUntil cadence — keeps typing latency at ~vsync.
                self.last_activity_at = now;
            }
            SessionEvent::Died => {
                tracing::warn!(tab = idx, "session died");
                // The session stays in `App.tabs` with `is_alive() == false`.
                // Stage 6 (tab bar) renders the dead-tab banner; closing the
                // tab here would remove the thing the banner needs to draw.
                // The window does not auto-exit on the last tab dying in
                // Stage 4 — the user closes the window with the close button.
            }
            SessionEvent::Bell => {
                tracing::trace!(tab = idx, "bell rung");
                // Stage 13: only react if this is the active tab.
                if idx != self.app.active() {
                    return;
                }
                // Debounce — drop bells closer than `bell_debounce`.
                let now = std::time::Instant::now();
                if let Some(last) = self.last_bell_at {
                    if now.saturating_duration_since(last) < self.bell_debounce {
                        return;
                    }
                }
                self.last_bell_at = Some(now);

                use crate::config::BellMode;
                match self.bell_mode {
                    BellMode::Silent => {}
                    BellMode::Visual => {
                        if let Some(renderer) = self.renderer.as_mut() {
                            renderer.note_bell();
                        }
                        if let Some(window) = self.window.as_ref() {
                            window.request_redraw();
                        }
                    }
                    BellMode::Audible => {
                        crate::render::bell::play_audible_bell();
                    }
                    BellMode::Both => {
                        if let Some(renderer) = self.renderer.as_mut() {
                            renderer.note_bell();
                        }
                        if let Some(window) = self.window.as_ref() {
                            window.request_redraw();
                        }
                        crate::render::bell::play_audible_bell();
                    }
                }
            }
            SessionEvent::Osc52ClipboardWrite { selection, text } => {
                use crate::session::osc::Osc52Selection;
                // self.clipboard is Option<Clipboard> (Stage 8 made it lazy
                // so vibeflow runs even when arboard init fails — e.g. SSH
                // without X forwarding). Skip silently if absent.
                let Some(clipboard) = self.clipboard.as_mut() else {
                    tracing::debug!(tab = idx, "OSC 52 write dropped: no clipboard");
                    return;
                };
                let want_clipboard =
                    matches!(selection, Osc52Selection::Clipboard | Osc52Selection::Both);
                let want_primary =
                    matches!(selection, Osc52Selection::Primary | Osc52Selection::Both);
                if want_clipboard {
                    if let Err(e) = clipboard.copy_clipboard_only(&text) {
                        tracing::warn!(
                            error = %e,
                            tab = idx,
                            "OSC 52 write to system clipboard failed"
                        );
                    }
                }
                if want_primary {
                    if let Err(e) = clipboard.copy_primary(&text) {
                        tracing::warn!(
                            error = %e,
                            tab = idx,
                            "OSC 52 write to primary selection failed"
                        );
                    }
                }
                // No redraw needed — clipboard writes are invisible to the grid.
            }
        }
    }

    /// Recompute the tab-bar layout for the current surface and tab count —
    /// the same inputs the renderer draws from, so hit-tests match what is
    /// on screen. `None` until the renderer exists. Always derived fresh
    /// (never cached): callers must not act on stale geometry after a
    /// resize or a tab-count change.
    fn tab_bar_layout(&self) -> Option<crate::render::tabs::TabBarLayout> {
        let (window_w, cell_h) = self.bar_metrics()?;
        Some(crate::render::tabs::TabBarLayout::compute(
            window_w,
            cell_h,
            self.app.tabs().len(),
        ))
    }

    /// The drag's geometry, size half: the surface width and the cell height
    /// in physical pixels, which the tab bar is laid out from. `None` until
    /// the renderer exists. Tests supply it with `set_geometry_for_test`.
    fn bar_metrics(&self) -> Option<(u32, u32)> {
        #[cfg(test)]
        if let Some(geometry) = self.test_geometry {
            return Some((geometry.width, geometry.cell_h));
        }
        let renderer = self.renderer.as_ref()?;
        let (_, cell_h) = renderer.cell_pitch();
        let (width, _) = renderer.surface_size();
        Some((width, cell_h))
    }

    /// The drag's geometry, position half: the screen position of the
    /// window's inner top-left corner, `None` when the platform will not say.
    /// `inner_position` is a synchronous round trip to the X server, so a
    /// drag reads it once, when it is armed, never per cursor event. Tests
    /// supply it with `set_geometry_for_test`.
    fn window_origin(&self) -> Option<(i32, i32)> {
        #[cfg(test)]
        if let Some(geometry) = self.test_geometry {
            return geometry.origin;
        }
        let position = self.window.as_ref()?.inner_position().ok()?;
        Some((position.x, position.y))
    }

    /// What `WindowSet` needs to know about this window's drag. `None` unless
    /// a drag has started, and `None` once the tab list changed under it
    /// (the next cursor move or release abandons it).
    pub(crate) fn drag_report(&self) -> Option<DragReport> {
        let drag = self.tab_drag.filter(TabDrag::started)?;
        if drag.invalidated_by(self.app.index_of(drag.tab()), self.app.tabs().len()) {
            return None;
        }
        let screen = match (self.drag_origin, self.cursor_signed) {
            (Some((ox, oy)), Some((cx, cy))) => {
                Some((ox.saturating_add(cx), oy.saturating_add(cy)))
            }
            _ => None,
        };
        Some(DragReport {
            tab: drag.tab(),
            phase: drag.phase(),
            screen,
            source_tabs: self.app.tabs().len(),
        })
    }

    /// The tab bar's height in physical pixels, from the size metrics alone
    /// (no round trip to the X server). `None` until the renderer exists.
    pub(crate) fn bar_height(&self) -> Option<i32> {
        let (_, cell_h) = self.bar_metrics()?;
        Some(crate::render::tabs::tab_bar_height_px(cell_h) as i32)
    }

    /// The tab bar's band on screen: the window's full width, the bar's
    /// height. `None` when the window has no position or no renderer.
    pub(crate) fn bar_band_on_screen(&self) -> Option<tab_drag::ScreenRect> {
        let (x, y) = self.window_origin()?;
        let (width, cell_h) = self.bar_metrics()?;
        Some(tab_drag::ScreenRect {
            x,
            y,
            w: width as i32,
            h: crate::render::tabs::tab_bar_height_px(cell_h) as i32,
        })
    }

    /// The slot a tab dropped at window x `local_x` on this bar lands in.
    /// With no renderer, the end of the bar.
    pub(crate) fn drop_index_at(&self, local_x: i32) -> usize {
        self.tab_bar_layout()
            .map_or(self.app.tabs().len(), |layout| {
                tab_drag::insertion_index(&layout, local_x)
            })
    }

    /// This window's inner position minus its outer position: how far the
    /// frame's border and title bar push the content in. `None` when the
    /// platform will not say.
    pub(crate) fn frame_offset(&self) -> Option<(i32, i32)> {
        #[cfg(test)]
        if let Some(offset) = self.test_frame_offset {
            return Some(offset);
        }
        let window = self.window.as_ref()?;
        let inner = window.inner_position().ok()?;
        let outer = window.outer_position().ok()?;
        Some((inner.x - outer.x, inner.y - outer.y))
    }

    /// Mark whether a release now would take the dragged tab out of this bar.
    /// Repaints only when the value changes.
    pub(crate) fn set_drag_leaving(&mut self, leaving: bool) {
        if self.drag_leaving == leaving {
            return;
        }
        self.drag_leaving = leaving;
        self.request_redraw_if_attached();
    }

    /// Show (or hide, with `None`) where a tab from another window would land
    /// in this bar. Repaints only when the value changes.
    pub(crate) fn set_drop_marker(&mut self, at: Option<usize>) {
        if self.drop_marker == at {
            return;
        }
        self.drop_marker = at;
        self.request_redraw_if_attached();
    }

    /// Note whether the cursor is over another vibeflow window. No repaint:
    /// the drag reads it at the next cursor move.
    pub(crate) fn set_over_other_window(&mut self, over: bool) {
        self.over_other_window = over;
    }

    /// True when a `TabDropped(tab)` is queued and not yet taken.
    pub(crate) fn has_pending_drop(&self, tab: TabId) -> bool {
        self.requests.contains(&WindowRequest::TabDropped(tab))
    }

    /// What the renderer draws for the drag: the dragged tab's slot (only
    /// once the drag has started), the leaving flag and the drop marker.
    fn tab_drag_visual(&self) -> crate::render::tabs::TabDragVisual {
        crate::render::tabs::TabDragVisual {
            dragged: self
                .tab_drag
                .filter(TabDrag::started)
                .and_then(|drag| self.app.index_of(drag.tab())),
            leaving: self.drag_leaving,
            marker: self.drop_marker,
        }
    }

    /// #9: a left press at window pixel (`px`, `py`) in the tab bar arms a
    /// drag when it lands on a tab body. Invisible on its own: the click
    /// contract (act on release) is unchanged unless the cursor then travels
    /// far enough to start the drag.
    fn arm_tab_drag(&mut self, px: u32, py: u32) {
        let Some(layout) = self.tab_bar_layout() else {
            return;
        };
        let crate::render::tabs::TabBarHit::TabBody(idx) = layout.hit_test(px, py) else {
            return;
        };
        let Some(tab) = self.app.tabs().get(idx).map(|session| session.id()) else {
            return;
        };
        // Read once per drag: see `window_origin`.
        self.drag_origin = self.window_origin();
        // The press x is rounded the same way as the cursor x the drag later
        // compares it with, so the start threshold is exact.
        let press_x = self.cursor_signed.map_or(px as i32, |(x, _)| x);
        self.tab_drag = Some(TabDrag::new(
            tab,
            press_x,
            self.app.tabs().len(),
            self.drag_origin.is_some(),
        ));
    }

    /// #9: the drag's share of a cursor move, after `cursor_pos` and
    /// `cursor_signed` are updated. Returns true when the event is consumed:
    /// a started drag owns the cursor.
    fn drag_cursor_moved(&mut self) -> bool {
        let Some(mut drag) = self.tab_drag else {
            return false;
        };
        let current = self.app.index_of(drag.tab());
        if drag.invalidated_by(current, self.app.tabs().len()) {
            // The tab list changed under the drag (keyboard-only:
            // Ctrl+Shift+W idle-close has no dialog, Ctrl+Shift+T opens a
            // tab; a dead shell does NOT remove its tab). Abandon rather than
            // guess. Only a started drag consumes the event; an armed one
            // falls through to normal routing.
            return self.abandon_tab_drag();
        }
        let (Some(idx), Some(pos), Some((px, _)), Some((width, cell_h))) = (
            current,
            self.cursor_signed,
            self.cursor_pos,
            self.bar_metrics(),
        ) else {
            return true;
        };
        let layout =
            crate::render::tabs::TabBarLayout::compute(width, cell_h, self.app.tabs().len());
        let geometry = tab_drag::DragGeometry {
            bar_h: layout.bar_height_px as i32,
            win_w: width as i32,
        };
        // The slot follows x only, clamped to the window's left edge.
        let step = drag.on_cursor(
            pos,
            geometry,
            idx,
            layout.slot_at_x(px),
            self.over_other_window,
        );
        if step.started_now {
            self.cancel_rename();
            // The drag owns the mouse from here on. A context menu opened by
            // a mid-arm right-click both goes stale (its tab index) and stops
            // hover-tracking, so dismiss it as the drag engages — once
            // started, no new menu can open (all other buttons are consumed).
            self.context_menu = None;
            if let Some(window) = self.window.as_ref() {
                window.set_cursor(winit::window::CursorIcon::Grabbing);
            }
        }
        if let Some((from, to)) = step.moved {
            self.app.move_tab(from, to);
        }
        self.tab_drag = Some(drag);
        if step.started_now || step.moved.is_some() || step.phase_changed {
            self.request_redraw_if_attached();
        }
        drag.started()
    }

    /// #9: the drag's share of a mouse button event, run before any other
    /// routing. Returns true when the event is consumed.
    ///
    /// - The left release that follows a started drag's teardown (`Esc`, a
    ///   changed tab list, a modal, focus loss) is swallowed; a left press
    ///   clears that latch and carries on.
    /// - A started drag owns the mouse: only the ending left release does
    ///   anything (a release off the bar records `TabDropped`); every other
    ///   button event is swallowed, since it would route to the grid or menu
    ///   branches with the drag live.
    /// - An armed press that never started is a plain click: its release
    ///   clears it and goes on to normal routing.
    fn drag_mouse_button(
        &mut self,
        button: winit::event::MouseButton,
        state: ElementState,
    ) -> bool {
        let left = button == winit::event::MouseButton::Left;
        if left && self.swallow_next_left_release {
            self.swallow_next_left_release = false;
            if state == ElementState::Released {
                return true;
            }
        }
        let left_release = left && state == ElementState::Released;
        if let Some(drag) = self.tab_drag.filter(TabDrag::started) {
            if left_release {
                let current = self.app.index_of(drag.tab());
                if drag.phase() == DragPhase::OffBar
                    && !drag.invalidated_by(current, self.app.tabs().len())
                {
                    self.request(WindowRequest::TabDropped(drag.tab()));
                }
                self.abandon_tab_drag();
                // This is the release that ends the drag: nothing to swallow.
                self.swallow_next_left_release = false;
            }
            return true;
        }
        if left_release {
            self.abandon_tab_drag();
        }
        false
    }

    /// #9: `Esc` with a started drag cancels it. The tab stays in the slot it
    /// has, and the left release that follows is swallowed (set by
    /// `abandon_tab_drag`). Returns true when consumed (never sent to the
    /// shell).
    fn cancel_tab_drag_on_escape(&mut self) -> bool {
        if !self.tab_drag.is_some_and(|drag| drag.started()) {
            return false;
        }
        self.abandon_tab_drag();
        true
    }

    /// A left release in the tab bar (Stage 6 contract: click to switch,
    /// close or open a tab).
    fn tab_bar_left_release(&mut self) {
        // Stage 9: clicking on a different tab while renaming cancels.
        if self.rename_state.is_some() {
            // We don't know which tab was clicked yet; cancel anyway —
            // the existing handler will switch active tab.
            self.cancel_rename();
        }
        self.handle_left_click_release();
    }

    /// Hit-test the latest cursor position against the tab bar and dispatch
    /// the corresponding action.
    fn handle_left_click_release(&mut self) {
        use crate::render::tabs::TabBarHit;

        let Some((px, py)) = self.cursor_pos else {
            return;
        };
        // We need the same layout the renderer draws from; tab_bar_layout()
        // recomputes it from the renderer's atlas + surface.
        let Some(layout) = self.tab_bar_layout() else {
            return;
        };

        match layout.hit_test(px, py) {
            TabBarHit::NewTab => {
                let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
                if let Err(e) = self.app.new_tab(&[shell.as_str()]) {
                    tracing::warn!(error = ?e, "new_tab failed");
                }
                // #6: size the new tab to the current window immediately.
                self.resize_all_to_window();
                if let Some(window) = self.window.as_ref() {
                    window.request_redraw();
                }
            }
            TabBarHit::TabBody(idx) => {
                self.context_menu = None;
                self.app.set_active(idx);
                if let Some(window) = self.window.as_ref() {
                    window.request_redraw();
                }
            }
            TabBarHit::TabClose(idx) => {
                if self.try_open_confirm_close_for_single_tab(idx) {
                    // Gate engaged: dialog opened, close deferred until confirm.
                    return;
                }
                self.app.close_tab(idx);
                // Stage 10: dismiss context menu if one is open when a tab closes.
                if self.context_menu.is_some() {
                    self.context_menu = None;
                }
                if let Some(window) = self.window.as_ref() {
                    window.request_redraw();
                }
            }
            TabBarHit::None => {}
        }
    }

    /// Resize every session's PTY + grid to the current surface size.
    ///
    /// `PtySession::spawn` defaults to 80×24, which is wrong whenever the window
    /// is larger. `WindowSet::resumed` corrects the first tab this way; this helper lets
    /// the new-tab paths do the same so a freshly opened tab fills the window
    /// immediately instead of opening narrow and only correcting on the next
    /// `WindowEvent::Resized` (issue #6). No-op until the renderer exists; redraw
    /// is the caller's responsibility. (The `WindowEvent::Resized` handler keeps
    /// its own path: it sizes from the event-authoritative `new_size` and resizes
    /// the renderer first, which `surface_size()` can lag on some compositors/VNC.)
    pub fn resize_all_to_window(&mut self) {
        let Some(renderer) = self.renderer.as_ref() else {
            return;
        };
        let (width, height) = renderer.surface_size();
        let (cell_w, cell_h) = renderer.cell_pitch();
        // Reserve the tab-bar strip; the PTY only sees the visible cell area.
        let bar_h = crate::render::tabs::tab_bar_height_px(cell_h);
        let visible_h = height.saturating_sub(bar_h);
        let (rows, cols) = pixels_to_grid(width, visible_h, cell_w, cell_h);
        if let Err(e) = self.app.resize_all(rows, cols) {
            tracing::warn!(error = %e, rows, cols, "PTY resize failed");
        }
    }

    fn handle_shortcut(&mut self, shortcut: crate::keymap::Shortcut) {
        use crate::keymap::Shortcut;
        match shortcut {
            Shortcut::NewTab => {
                // `App::new_tab` spawns + appends + sets active in one call.
                let argv = std::env::var("SHELL").unwrap_or_else(|_| "bash".to_string());
                if let Err(e) = self.app.new_tab(&[argv.as_str()]) {
                    tracing::warn!("new tab spawn failed: {e}");
                }
                // #6: size the new tab to the current window immediately, and
                // request a redraw (this path previously did neither).
                self.resize_all_to_window();
                if let Some(window) = self.window.as_ref() {
                    window.request_redraw();
                }
            }
            Shortcut::CloseTab => {
                let idx = self.app.active();
                if self.try_open_confirm_close_for_single_tab(idx) {
                    // Gate engaged: dialog opened, close deferred until confirm.
                    return;
                }
                self.app.close_tab(idx);
                // Stage 10: dismiss context menu when a tab closes.
                if self.context_menu.is_some() {
                    self.context_menu = None;
                }
            }
            Shortcut::NextTab => self.app.cycle_active(1),
            Shortcut::PrevTab => self.app.cycle_active(-1),
            Shortcut::MoveTabLeft => self.move_active_tab(-1),
            Shortcut::MoveTabRight => self.move_active_tab(1),
            Shortcut::ShowAbout => self.open_about(),
            Shortcut::RestartTab => {
                if let Err(e) = self.app.restart_active() {
                    tracing::warn!("restart failed: {e}");
                }
                // Stage 13 FN2: re-resolve the (app-default) theme onto the
                // freshly-restarted session. Note: a per-tab theme override
                // selected via the context menu is intentionally NOT
                // preserved across restart — the restarted tab adopts the
                // current app default, consistent with how history_lines /
                // tools_list propagate (App::restart_active).
                let active = self.app.active();
                let theme_name = self.app.tabs().get(active).and_then(|s| s.theme.clone());
                if let Some(s) = self.app.tabs_mut().get_mut(active) {
                    s.set_theme(theme_name, &self.theme_registry);
                }
            }
            Shortcut::Copy => self.handle_copy(),
            Shortcut::Paste => self.handle_paste(),
            Shortcut::RenameTab => {
                self.start_rename(self.app.active());
            }
            Shortcut::SelectAll => {
                let active = self.app.active();
                let Some(s) = self.app.tabs_mut().get_mut(active) else {
                    return;
                };
                let (sel, term) = s.split_borrow_mouse();
                sel.select_all(term);
                if let Some(window) = self.window.as_ref() {
                    window.request_redraw();
                }
            }
        }
    }

    /// #9: move the active tab one slot in `direction` (clamped at the
    /// strip ends, no wrap). A reorder invalidates an open context menu's
    /// stored tab index (menu dismissed) and any armed mouse drag (abandoned
    /// via `abandon_tab_drag`, which also restores the cursor — its
    /// `tabs_len` snapshot can't see order changes).
    fn move_active_tab(&mut self, direction: i32) {
        self.abandon_tab_drag();
        let active = self.app.active();
        let len = self.app.tabs().len();
        let target = if direction < 0 {
            active.saturating_sub(1)
        } else {
            (active + 1).min(len.saturating_sub(1))
        };
        if target != active {
            self.app.move_tab(active, target);
            self.context_menu = None;
            if let Some(window) = self.window.as_ref() {
                window.request_redraw();
            }
        }
    }

    fn handle_copy(&mut self) {
        let Some(clipboard) = self.clipboard.as_mut() else {
            return;
        };
        let active = self.app.active();
        let Some(s) = self.app.tabs().get(active) else {
            return;
        };
        let Some(text) = s.selection.text(s.term()) else {
            return;
        };
        if let Err(e) = clipboard.copy(&text) {
            tracing::warn!("copy failed: {e}");
        }
    }

    /// Distribute a newly-loaded config to all subscribers.
    fn apply_config(&mut self, config: &crate::config::Config) {
        if let Some(r) = self.renderer.as_mut() {
            r.set_selection_color(config.colors.selection);
            r.set_indicator_colors([
                config.colors.indicator_active,
                config.colors.indicator_working,
                config.colors.indicator_waiting,
                config.colors.indicator_inactive,
                config.colors.indicator_error,
            ]);
            r.set_cursor_blink_ms(config.cursor.blink_ms);
            r.set_font_priorities(&config.fonts.priority);
            r.set_menu_colors(crate::render::context_menu::MenuColors {
                bg: config.colors.menu_bg,
                border: config.colors.menu_border,
                text: config.colors.menu_text,
                text_disabled: config.colors.menu_text_disabled,
                shortcut: config.colors.menu_shortcut,
                focus_bg: config.colors.menu_focus_bg,
            });
            r.set_indicator_pulse(config.ui.indicator_pulse);
        }
        // Rebuild the shortcut table from the bindings.
        self.shortcut_table = build_shortcut_table(&config.shortcuts);
        if let Some(c) = self.clipboard.as_mut() {
            c.set_primary_enabled(config.clipboard.primary);
        }
        // Propagate `respect_osc_title` + `title_strip_prefix` to all current
        // tabs and remember them so future `App::new_tab` spawns inherit.
        let respect = config.tabs.respect_osc_title;
        let prefix = config.tabs.title_strip_prefix.clone();
        let allow_osc52_write = config.clipboard.allow_osc52_write;
        for s in self.app.tabs_mut().iter_mut() {
            s.respect_osc_title = respect;
            s.title_strip_prefix = prefix.clone();
            s.allow_osc52_write = allow_osc52_write;
        }
        self.app.set_default_respect_osc_title(respect);
        self.app.set_default_title_strip_prefix(prefix);
        self.app.set_default_allow_osc52_write(allow_osc52_write);

        // Stage 11: [ai] section.
        let ai = &config.ai;
        let tracker_cfg = crate::session::tracker::TrackerConfig {
            debounce: std::time::Duration::from_millis(ai.debounce_ms),
            heuristic_silence: std::time::Duration::from_millis(ai.heuristic_silence_ms),
            stale_state: std::time::Duration::from_secs(ai.stale_state_timeout_s),
            explicit_stale_state: std::time::Duration::from_secs(ai.explicit_stale_state_s),
        };
        let proc_interval = std::time::Duration::from_millis(ai.foreground_check_interval_ms);
        self.app.set_default_tracker_config(tracker_cfg);
        self.app.set_default_tools_list(ai.tools.clone());
        self.app.set_default_proc_check_interval(proc_interval);
        for s in self.app.tabs_mut().iter_mut() {
            s.set_tracker_config(tracker_cfg);
            s.tools_list = ai.tools.clone();
            s.proc_check_interval = proc_interval;
        }

        // Stage 12: [scrollback] section.
        let sb = &config.scrollback;
        self.wheel_lines_per_detent = sb.wheel_lines_per_detent;
        let fade_ms = sb.scrollbar_fade_ms;
        self.app.set_default_scrollbar_fade_ms(fade_ms);
        self.app.set_default_history_lines(sb.history_lines);
        for s in self.app.tabs_mut().iter_mut() {
            s.scrollbar_fade.set_fade_ms(fade_ms);
        }
        // Stage 13 (T2 carryover): mirror snap_on_esc into the runtime cache
        // so the Esc-snap gate honors config reloads.
        self.snap_on_esc = sb.snap_on_esc;
        // Scrollbar colors (from [colors]).
        if let Some(r) = self.renderer.as_mut() {
            r.set_scrollbar_colors(crate::render::scrollbar::ScrollbarColors {
                track: config.colors.scrollbar_track,
                thumb: config.colors.scrollbar_thumb,
            });
        }
        // Stage 13 (T4 carryover): [bell] section → runtime cache.
        self.bell_mode = config.bell.mode;
        self.bell_debounce = std::time::Duration::from_millis(config.bell.debounce_ms);

        // v0.1.3 [ui] section absorption.
        self.confirm_on_close = config.ui.confirm_on_close;
        // #19: gate the Waiting-tab pulse cadence (about_to_wait).
        self.indicator_pulse = config.ui.indicator_pulse;

        // Stage 13: theme preset. Reload the registry FIRST (so freshly
        // imported themes resolve), set the app default for new/restarted
        // tabs, then propagate to every existing tab.
        let new_preset = config.color_preset.clone();
        self.theme_registry.reload();
        self.app.set_default_theme(new_preset.clone());
        let tab_count = self.app.tabs().len();
        for i in 0..tab_count {
            let preset = new_preset.clone();
            if let Some(s) = self.app.tabs_mut().get_mut(i) {
                s.set_theme(preset, &self.theme_registry);
            }
        }
    }

    fn handle_paste(&mut self) {
        self.request_paste(crate::clipboard::Selection::Clipboard);
    }

    /// #33: ask the reader thread for a selection's text. Returns immediately;
    /// the text comes back as `AppUserEvent::ClipboardText` and is delivered by
    /// `App::paste_into`, which routes by [`crate::session::TabId`] because the
    /// read can outlive the tab's current position (or the tab itself).
    fn request_paste(&mut self, selection: crate::clipboard::Selection) {
        let Some(reader) = self.clipboard_reader.as_ref() else {
            return;
        };
        let active = self.app.active();
        let Some(tab) = self
            .app
            .tabs()
            .get(active)
            .map(crate::session::PtySession::id)
        else {
            return;
        };
        reader.request(tab, selection);
    }

    /// Paste the PRIMARY selection (X11 middle-click clipboard) into the active tab.
    /// Called by both the `MouseButton::Middle` arm and `MenuAction::PastePrimary`.
    fn handle_paste_primary(&mut self) {
        // The PRIMARY gate stays on this thread: it is a config read, not I/O,
        // and it keeps the reader thread free of config mirroring.
        if !self
            .clipboard
            .as_ref()
            .is_some_and(crate::clipboard::Clipboard::primary_enabled)
        {
            return;
        }
        self.request_paste(crate::clipboard::Selection::Primary);
    }

    fn start_rename(&mut self, tab_idx: usize) {
        let title = match self.app.tabs().get(tab_idx) {
            Some(s) => s.label().title.clone(),
            None => return,
        };
        self.rename_state = Some(RenameInputState {
            tab_idx,
            cursor_pos: title.len(),
            buffer: title.clone(),
            original: title,
            // #8: whole name selected on entry — first keystroke/Backspace
            // overwrites; the off-tab caret for a long name is suppressed.
            select_all: true,
        });
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    fn commit_rename(&mut self) {
        let Some(rs) = self.rename_state.take() else {
            return;
        };
        if let Some(s) = self.app.tabs_mut().get_mut(rs.tab_idx) {
            s.set_title(rs.buffer);
            s.user_renamed = true;
        }
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    fn cancel_rename(&mut self) {
        let Some(rs) = self.rename_state.take() else {
            return;
        };
        if let Some(s) = self.app.tabs_mut().get_mut(rs.tab_idx) {
            s.set_title(rs.original);
        }
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    /// #9: tear down an in-progress tab drag, restoring the Grabbing cursor
    /// if the drag had started, and clear the leaving flag. Every teardown
    /// path routes through here — modal opens, invalidation, `Esc`, focus
    /// loss and the end-of-drag release — so the cursor can never be
    /// stranded. A started drag also arms `swallow_next_left_release`, so
    /// the release still to come is not routed as a click; the end-of-drag
    /// release clears it again. Returns true when a STARTED drag was torn
    /// down (the invalidation path uses this to consume the event).
    fn abandon_tab_drag(&mut self) -> bool {
        self.drag_leaving = false;
        self.drag_origin = None;
        let Some(drag) = self.tab_drag.take() else {
            return false;
        };
        if drag.started() {
            self.swallow_next_left_release = true;
            if let Some(window) = self.window.as_ref() {
                window.set_cursor(winit::window::CursorIcon::Default);
                window.request_redraw();
            }
        }
        drag.started()
    }

    /// Open a context menu anchored at (px_x, px_y). `target_idx` is `Some` for
    /// tab menus (set to the tab the user right-clicked) and `None` for grid
    /// menus (action targets the active tab).
    fn open_context_menu(&mut self, anchor: (f32, f32), target_idx: Option<usize>) {
        use crate::render::context_menu::{self, ContextMenuState, MenuFontMetrics, MenuLayout};

        // If a rename is in progress, commit it before opening the menu.
        if self.rename_state.is_some() {
            self.commit_rename();
        }

        // Build items based on context.
        let items = match target_idx {
            Some(idx) => {
                // PtySession exposes `is_alive()` (not `is_dead`). Negate.
                let is_dead = self
                    .app
                    .tabs()
                    .get(idx)
                    .map(|s| !s.is_alive())
                    .unwrap_or(true);
                let tab_count = self.app.tabs().len();
                let theme_names = self.theme_registry.names();
                context_menu::tab_menu(idx, is_dead, tab_count, &theme_names, &self.other_windows)
            }
            None => {
                let active = self.app.active();
                let has_selection = self
                    .app
                    .tabs()
                    .get(active)
                    .and_then(|s| s.selection.current())
                    .is_some();
                context_menu::grid_menu(has_selection)
            }
        };
        // Find the first enabled action for initial focus.
        let focused = items
            .iter()
            .position(|item| matches!(item.kind, context_menu::ItemKind::Action) && item.enabled)
            .unwrap_or(0);
        // Compute layout. Font metrics come from the renderer (cell metrics).
        // `Renderer::cell_pitch()` returns (cell_w, cell_h) in physical px.
        let (cell_w, cell_h) = self
            .renderer
            .as_ref()
            .map(|r| r.cell_pitch())
            .unwrap_or((8, 16));
        let font = MenuFontMetrics {
            item_height_px: cell_h as f32 + 4.0,
            char_width_px: cell_w as f32,
        };
        let window_size = self
            .window
            .as_ref()
            .map(|w| {
                let s = w.inner_size();
                (s.width as f32, s.height as f32)
            })
            .unwrap_or((1024.0, 768.0));
        let layout = MenuLayout::compute(&items, font, anchor, window_size);
        self.context_menu = Some(ContextMenuState {
            anchor,
            items,
            focused,
            target_idx,
            layout,
        });
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    fn handle_rename_keyboard(&mut self, key: &winit::keyboard::Key) {
        use winit::keyboard::{Key, NamedKey};

        enum RenameOutcome {
            None,
            Commit,
            Cancel,
        }

        let outcome = {
            let Some(rs) = self.rename_state.as_mut() else {
                return;
            };
            match key {
                Key::Named(NamedKey::Enter) => RenameOutcome::Commit,
                Key::Named(NamedKey::Escape) => RenameOutcome::Cancel,
                Key::Named(NamedKey::Backspace) => {
                    rs.backspace();
                    RenameOutcome::None
                }
                Key::Named(NamedKey::Delete) => {
                    rs.delete();
                    RenameOutcome::None
                }
                Key::Named(NamedKey::ArrowLeft) => {
                    rs.move_left();
                    RenameOutcome::None
                }
                Key::Named(NamedKey::ArrowRight) => {
                    rs.move_right();
                    RenameOutcome::None
                }
                Key::Named(NamedKey::Home) => {
                    rs.move_home();
                    RenameOutcome::None
                }
                Key::Named(NamedKey::End) => {
                    rs.move_end();
                    RenameOutcome::None
                }
                Key::Named(NamedKey::Space) => {
                    // winit routes spacebar through `Named(Space)`, not
                    // `Character(" ")` — without this arm the space is dropped.
                    rs.insert_str(" ");
                    RenameOutcome::None
                }
                Key::Character(c) => {
                    rs.insert_str(c.as_str());
                    RenameOutcome::None
                }
                _ => RenameOutcome::None,
            }
        };
        match outcome {
            RenameOutcome::Commit => self.commit_rename(),
            RenameOutcome::Cancel => self.cancel_rename(),
            RenameOutcome::None => {}
        }
    }
}

impl WindowApp {
    /// Handle one winit event addressed to this window. Anything only
    /// `WindowSet` can do is recorded with `request`.
    pub fn handle_window_event(&mut self, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                // Rage-quit: second close-request while dialog open → just exit.
                if self.confirm_close.is_some() {
                    tracing::info!(
                        "close requested while confirm dialog open; closing this window"
                    );
                    self.request(WindowRequest::CloseWindow);
                    return;
                }
                // Synthesize a transient Ui struct so we don't pull `crate::config`
                // into this hot path. `App::close_needs_confirmation` just reads
                // the bool — cheaper than threading a borrow through everything.
                let ui = crate::config::Ui {
                    confirm_on_close: self.confirm_on_close,
                    ..crate::config::Ui::default()
                };
                if !self.app.close_needs_confirmation(&ui) {
                    tracing::info!("close requested; no confirmation needed; closing this window");
                    self.request(WindowRequest::CloseWindow);
                    return;
                }
                let busy = self.app.busy_tabs();
                let tab_count = self.app.tabs().len();
                tracing::info!(
                    tab_count,
                    busy_count = busy.len(),
                    "close requested; showing confirm dialog"
                );
                // #9: a modal owns the mouse next — abandon any tab drag.
                self.abandon_tab_drag();
                let mut dialog =
                    crate::render::confirm_close::ConfirmCloseState::new(busy, tab_count);
                // `other_windows` is refreshed every loop turn by
                // `WindowSet::sync_titles`.
                dialog.other_windows_open = !self.other_windows.is_empty();
                self.confirm_close = Some(dialog);
                if let Some(window) = self.window.as_ref() {
                    window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => {
                if !self.initial_size_reconciled {
                    self.initial_size_reconciled = true;
                    // Re-sync BOTH the wgpu surface and the PTY grid to the
                    // TRUE window size. `resumed()` sizes from
                    // `renderer.surface_size()`, which some compositors/VNC
                    // report as the requested size before the real window is
                    // mapped; `RedrawRequested` is the earliest safe point —
                    // by the first repaint the compositor has mapped the
                    // window and finalized its dimensions. Full mirror of the
                    // `WindowEvent::Resized` path (surface resize THEN grid
                    // resize); if either differed from `resumed()`'s guess,
                    // both must be corrected together or the surface and grid
                    // diverge (clipping) on the first frame.
                    // NOTE: three sites now share this resize math (resumed,
                    // Resized, here). If `tab_bar_height_px` / the reserve
                    // changes, update all three or extract a helper.
                    let size = self.window.as_ref().map(|w| w.inner_size());
                    if let (Some(size), Some(renderer)) = (size, self.renderer.as_mut()) {
                        renderer.resize(size.width, size.height);
                        let (cell_w, cell_h) = renderer.cell_pitch();
                        let bar_h = crate::render::tabs::tab_bar_height_px(cell_h);
                        let visible_h = size.height.saturating_sub(bar_h);
                        let (rows, cols) = pixels_to_grid(size.width, visible_h, cell_w, cell_h);
                        if let Err(e) = self.app.resize_all(rows, cols) {
                            tracing::warn!(error = %e, rows, cols, "initial reconcile resize failed");
                        }
                    }
                }
                let drag_visual = self.tab_drag_visual();
                let term = self.app.active_term();
                let Some(renderer) = self.renderer.as_mut() else {
                    return;
                };
                match renderer.render(
                    term,
                    &self.app,
                    &self.error_banner,
                    self.rename_state.as_ref(),
                    drag_visual,
                    self.context_menu.as_ref(),
                    self.about_open,
                    self.confirm_close.as_ref(),
                ) {
                    Ok(()) => {}
                    Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                        // Surface needs to be re-created with current config.
                        // The existing render config (size, format) is reused.
                        renderer.reconfigure();
                    }
                    Err(wgpu::SurfaceError::OutOfMemory) => {
                        tracing::error!("GPU out of memory; closing this window");
                        self.request(WindowRequest::CloseWindow);
                    }
                    Err(wgpu::SurfaceError::Timeout) => {
                        // Frame took longer than the deadline. Skip this frame
                        // and request another. Common during driver hiccups.
                        if let Some(window) = self.window.as_ref() {
                            window.request_redraw();
                        }
                    }
                }
            }
            WindowEvent::Resized(new_size) => {
                // Stage 10: a resize invalidates any open context menu (anchor
                // coordinates shift and the hit regions would be stale).
                if self.context_menu.is_some() {
                    self.context_menu = None;
                }
                let cell_pitch = self.renderer.as_ref().map(|r| r.cell_pitch());
                if let Some(renderer) = self.renderer.as_mut() {
                    renderer.resize(new_size.width, new_size.height);
                }
                if let Some((cell_w, cell_h)) = cell_pitch {
                    let bar_h = crate::render::tabs::tab_bar_height_px(cell_h);
                    let visible_h = new_size.height.saturating_sub(bar_h);
                    let (rows, cols) = pixels_to_grid(new_size.width, visible_h, cell_w, cell_h);
                    if let Err(e) = self.app.resize_all(rows, cols) {
                        tracing::warn!(error = %e, rows, cols, "PTY resize failed");
                    }
                }
                if let Some(window) = self.window.as_ref() {
                    window.request_redraw();
                }
                // Any resize invalidates the current selection — grid coordinates
                // shift when the column count changes, so the selection range no
                // longer refers to the same visual characters.
                for tab in self.app.tabs_mut().iter_mut() {
                    tab.selection.clear();
                }
                // Stage 12: cache for half-page scroll math.
                if let Some(s) = self.app.tabs().get(self.app.active()) {
                    use alacritty_terminal::grid::Dimensions;
                    self.last_grid_size_lines = s.term().grid().screen_lines();
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.current_modifiers = modifiers.state();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                // Log every keypress at trace level so we can diagnose which
                // logical keys reach us and which fall into the catch-all.
                // Run with `RUST_LOG=vibeflow=trace` to see this.
                tracing::trace!(
                    state = ?event.state,
                    logical_key = ?event.logical_key,
                    text = ?event.text,
                    "key event"
                );
                if event.state != ElementState::Pressed {
                    return;
                }
                // Mark recent activity so about_to_wait uses the tight
                // 8 ms wake cadence — keeps PTY-echo latency at ~vsync.
                self.last_activity_at = Instant::now();
                // v0.1.3 confirm-close overlay: runs BEFORE About so the dialog
                // consumes input first when both could theoretically be open.
                if self.try_consume_confirm_close_keypress(&event.logical_key) {
                    if let Some(window) = self.window.as_ref() {
                        window.request_redraw();
                    }
                    return;
                }
                // v0.1.2 About overlay (mutex-with menu + rename overlays).
                // The About panel sits on top of all other layers in
                // render order; its input capture mirrors that priority.
                // Must run BEFORE the context_menu / rename branches.
                if self.about_open && self.try_consume_about_keypress(&event.logical_key) {
                    if let Some(window) = self.window.as_ref() {
                        window.request_redraw();
                    }
                    return;
                }
                // #9: Esc with a started tab drag cancels it and is not sent
                // to the shell. Before the menu, rename and terminal routing.
                if matches!(event.logical_key, Key::Named(NamedKey::Escape))
                    && self.cancel_tab_drag_on_escape()
                {
                    return;
                }
                // Stage 10: if a context menu is open, it gets first crack at
                // keyboard input. Arrow keys navigate, Enter activates, Escape
                // closes, bare modifier presses keep the menu alive, and any
                // other typed key closes the menu and falls through to the grid.
                if self.context_menu.is_some() {
                    use winit::keyboard::{Key, NamedKey};
                    if event.state == ElementState::Pressed {
                        match &event.logical_key {
                            Key::Named(NamedKey::ArrowDown) => {
                                if let Some(menu) = self.context_menu.as_mut() {
                                    menu.focus_next();
                                }
                                if let Some(window) = self.window.as_ref() {
                                    window.request_redraw();
                                }
                                return;
                            }
                            Key::Named(NamedKey::ArrowUp) => {
                                if let Some(menu) = self.context_menu.as_mut() {
                                    menu.focus_prev();
                                }
                                if let Some(window) = self.window.as_ref() {
                                    window.request_redraw();
                                }
                                return;
                            }
                            Key::Named(NamedKey::Enter) => {
                                self.activate_focused_menu_item();
                                return;
                            }
                            Key::Named(NamedKey::Escape) => {
                                self.context_menu = None;
                                if let Some(window) = self.window.as_ref() {
                                    window.request_redraw();
                                }
                                return;
                            }
                            // Modifier-only presses keep the menu alive (per
                            // Stage 8 lesson: bare modifiers are key events
                            // too). Detect by checking that the key is one of
                            // the modifier NamedKeys.
                            Key::Named(
                                NamedKey::Control
                                | NamedKey::Shift
                                | NamedKey::Alt
                                | NamedKey::Super
                                | NamedKey::Meta,
                            ) => {
                                // Don't close on modifier-only press.
                            }
                            _ => {
                                // Any other typed key: close, then fall
                                // through to normal handling so the keystroke
                                // reaches the grid.
                                self.context_menu = None;
                            }
                        }
                    }
                }
                // Stage 9: while renaming a tab, capture all keystrokes.
                if event.state == ElementState::Pressed && self.rename_state.is_some() {
                    self.handle_rename_keyboard(&event.logical_key);
                    if let Some(window) = self.window.as_ref() {
                        window.request_redraw();
                    }
                    return;
                }
                // Esc dismisses the config-error banner (Stage 9) before any
                // other handling so the Escape byte is not forwarded to the PTY
                // while the banner is visible.
                if matches!(
                    event.logical_key,
                    winit::keyboard::Key::Named(winit::keyboard::NamedKey::Escape)
                ) && self.error_banner.visible()
                {
                    self.error_banner.dismiss();
                    if let Some(window) = self.window.as_ref() {
                        window.request_redraw();
                    }
                    return;
                }
                // Shortcut dispatch FIRST. If the combo matches, suppress the
                // literal byte fallthrough.
                if let Some(shortcut) = self
                    .shortcut_table
                    .lookup(&event.logical_key, self.current_modifiers)
                {
                    self.handle_shortcut(shortcut);
                    return;
                }
                // Stage 12: scrollback keyboard chords. These go AFTER Stage
                // 10's menu intercept and AFTER Stage 9's rename handler (both
                // return early above), but BEFORE key_to_bytes so chord keys
                // are not double-handled as PTY bytes.
                //
                // Plain (no-modifier) PageUp/PageDown still fall through to
                // key_to_bytes and emit \x1b[5~ / \x1b[6~ (Stage 8 behavior).
                {
                    let mods = self.current_modifiers;
                    let shift = mods.shift_key();
                    let ctrl = mods.control_key();

                    let active_idx = self.app.active();
                    if let Some(s) = self.app.tabs_mut().get_mut(active_idx) {
                        let now = Instant::now();
                        match &event.logical_key {
                            Key::Named(NamedKey::PageUp) if shift => {
                                let half = (self.last_grid_size_lines / 2).max(1) as i32;
                                s.scroll_by(-half, now);
                                if let Some(w) = self.window.as_ref() {
                                    w.request_redraw();
                                }
                                return;
                            }
                            Key::Named(NamedKey::PageDown) if shift => {
                                let half = (self.last_grid_size_lines / 2).max(1) as i32;
                                s.scroll_by(half, now);
                                if let Some(w) = self.window.as_ref() {
                                    w.request_redraw();
                                }
                                return;
                            }
                            Key::Named(NamedKey::Home) if ctrl => {
                                s.scroll_to_top(now);
                                if let Some(w) = self.window.as_ref() {
                                    w.request_redraw();
                                }
                                return;
                            }
                            Key::Named(NamedKey::End) if ctrl => {
                                s.scroll_to_bottom(now);
                                if let Some(w) = self.window.as_ref() {
                                    w.request_redraw();
                                }
                                return;
                            }
                            _ => {}
                        }
                    }
                }
                // Otherwise: typed-input fallthrough. Selection clears only
                // when a key actually produces PTY bytes — bare modifier
                // presses (Ctrl, Shift, Alt, Super) must NOT clear the
                // selection, or shortcuts like Ctrl+Shift+C never see the
                // selection their action depends on (the user presses Ctrl
                // first, then Shift, then C, and we only want the selection
                // to survive long enough for the C event to read it).
                if let Some(bytes) =
                    key_to_bytes(&event.logical_key, event.state, self.current_modifiers)
                {
                    tracing::trace!(?bytes, "key → pty bytes");
                    let active = self.app.active();
                    let mut acknowledged = false;
                    if let Some(s) = self.app.tabs_mut().get_mut(active) {
                        s.selection.clear();
                        acknowledged = s.note_user_input();
                        if let Err(e) = s.send_input(&bytes) {
                            tracing::warn!(error = %e, "send_input failed");
                        }
                    }
                    if acknowledged {
                        if let Some(w) = self.window.as_ref() {
                            w.request_redraw();
                        }
                    }
                    // Stage 12: any input-producing key snaps to bottom of
                    // scrollback. This only runs when key_to_bytes returns
                    // Some — bare modifier presses (Ctrl alone, Shift alone)
                    // never reach here, per Stage 8 lesson.
                    // Stage 13: when snap_on_esc is false, skip the snap for
                    // Esc specifically. All other input-producing keys still snap.
                    let is_esc = matches!(&event.logical_key, Key::Named(NamedKey::Escape));
                    if !is_esc || self.snap_on_esc {
                        let active_idx = self.app.active();
                        if let Some(s) = self.app.tabs_mut().get_mut(active_idx) {
                            if s.display_offset() > 0 {
                                s.scroll_to_bottom(Instant::now());
                                if let Some(w) = self.window.as_ref() {
                                    w.request_redraw();
                                }
                            }
                        }
                    }
                } else {
                    tracing::trace!(
                        logical_key = ?event.logical_key,
                        "press dropped (no key_to_bytes mapping)"
                    );
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let (px, py) = (position.x as u32, position.y as u32);
                self.cursor_pos = Some((px, py));
                // The drag's copy: signed, so a cursor off the window's top or
                // left edge reads as negative instead of 0.
                self.cursor_signed = Some((position.x.round() as i32, position.y.round() as i32));

                // #9: an armed/started tab drag runs before the bar/grid split:
                // it follows the cursor wherever it is (grab semantics). Once
                // started it consumes the move.
                if self.drag_cursor_moved() {
                    return;
                }

                // Stage 10: update hover focus when a context menu is open.
                if let Some(menu) = self.context_menu.as_mut() {
                    let cursor = (position.x as f32, position.y as f32);
                    if let crate::render::context_menu::HitRegion::Inside(idx) =
                        menu.layout.hit_test(cursor)
                    {
                        if matches!(
                            menu.items[idx].kind,
                            crate::render::context_menu::ItemKind::Action
                        ) && menu.items[idx].enabled
                            && menu.focused != idx
                        {
                            menu.focused = idx;
                            if let Some(window) = self.window.as_ref() {
                                window.request_redraw();
                            }
                        }
                    }
                }

                let Some(renderer) = self.renderer.as_ref() else {
                    return;
                };
                let (cell_w, cell_h) = renderer.cell_pitch();
                let bar_h = crate::render::tabs::tab_bar_height_px(cell_h);

                if py < bar_h {
                    return; // tab bar — no drag tracking
                }
                // Fetch display_offset via an immutable tabs() borrow BEFORE tabs_mut() below —
                // and before pixel_to_grid_point — so selection lands on the scrolled-up row.
                // Do not move this down next to tabs_mut().
                let active = self.app.active();
                let (display_offset, grid_cols, grid_lines) = self
                    .app
                    .tabs()
                    .get(active)
                    .map(|s| {
                        (
                            s.display_offset(),
                            s.term().columns(),
                            s.term().screen_lines(),
                        )
                    })
                    .unwrap_or((0, 1, 1));
                let Some(point) = pixel_to_grid_point(
                    cell_w,
                    cell_h,
                    bar_h,
                    px,
                    py,
                    display_offset,
                    grid_cols,
                    grid_lines,
                ) else {
                    return;
                };
                let shift = self.current_modifiers.shift_key();

                let Some(s) = self.app.tabs_mut().get_mut(active) else {
                    return;
                };

                let mode_on = s.term().mode().intersects(
                    alacritty_terminal::term::TermMode::MOUSE_REPORT_CLICK
                        | alacritty_terminal::term::TermMode::MOUSE_DRAG
                        | alacritty_terminal::term::TermMode::MOUSE_MOTION,
                );
                let sgr = s
                    .term()
                    .mode()
                    .contains(alacritty_terminal::term::TermMode::SGR_MOUSE);
                let drag_tracking = s.term().mode().intersects(
                    alacritty_terminal::term::TermMode::MOUSE_DRAG
                        | alacritty_terminal::term::TermMode::MOUSE_MOTION,
                );

                if mode_on && drag_tracking && !shift {
                    // Same stale-drag guard as MouseInput — clear an in-progress
                    // selection if mouse mode kicked in mid-drag.
                    if s.selection.is_dragging() {
                        s.selection.clear();
                    }
                    let bytes = crate::render::mouse_encoder::encode_drag(
                        crate::render::mouse_encoder::Button::Left,
                        point,
                        sgr,
                    );
                    // #31: a motion report is a resampled position, not an
                    // event. If the tab's app has stopped reading its stdin,
                    // drop it rather than queue it — 1722 of these were backed
                    // up behind a blocked write when the window froze on
                    // 2026-08-26. Button and wheel events still use send_input.
                    let _ = s.send_input_droppable(&bytes);
                } else if s.selection.is_dragging() {
                    let (sel, term) = s.split_borrow_mouse();
                    sel.mouse_drag(point, term);
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                use winit::event::{ElementState, MouseButton};
                // #9: the tab drag first (see `drag_mouse_button`).
                if self.drag_mouse_button(button, state) {
                    return;
                }
                let Some((px, py)) = self.cursor_pos else {
                    return;
                };

                // v0.1.3 confirm-close overlay: runs BEFORE About.
                if self.try_consume_confirm_close_mouse(button, state) {
                    if let Some(window) = self.window.as_ref() {
                        window.request_redraw();
                    }
                    return;
                }
                // v0.1.2 About overlay: any click while open closes it and
                // swallows the event. Must run BEFORE the context-menu and
                // grid/tab-bar branches.
                if self.try_consume_about_mouse(button, state) {
                    if let Some(window) = self.window.as_ref() {
                        window.request_redraw();
                    }
                    return;
                }

                // Stage 10 fix: when a context menu is open, intercept ALL
                // left-button events FIRST — before tab-strip or grid routing.
                // - Pressed: consume; do not propagate to selection.mouse_down
                //   (otherwise drag_anchor gets set and mouse-move drags after
                //   the menu dismisses, leaving the user in selection mode).
                // - Released: hit-test the menu; Inside(enabled+Action)
                //   activates; Outside dismisses; both consume the click.
                // The menu's bbox can span both the tab-strip and grid areas
                // (e.g., tab menus anchored within the tab strip), so this
                // branch MUST run before the `py < bar_h` split.
                if self.context_menu.is_some() && button == MouseButton::Left {
                    if state == ElementState::Pressed {
                        return;
                    }
                    if state == ElementState::Released {
                        let cursor = (px as f32, py as f32);
                        let Some(menu) = self.context_menu.as_ref() else {
                            return;
                        };
                        match menu.layout.hit_test(cursor) {
                            crate::render::context_menu::HitRegion::Inside(idx) => {
                                let item = &menu.items[idx];
                                if item.enabled
                                    && matches!(
                                        item.kind,
                                        crate::render::context_menu::ItemKind::Action
                                    )
                                {
                                    // Reuse the keyboard activation path with focused = clicked.
                                    if let Some(menu) = self.context_menu.as_mut() {
                                        menu.focused = idx;
                                    }
                                    self.activate_focused_menu_item();
                                }
                                // Disabled or separator: no-op (menu stays open).
                                return;
                            }
                            crate::render::context_menu::HitRegion::Outside => {
                                // Dismiss; consume the click.
                                self.context_menu = None;
                                if let Some(window) = self.window.as_ref() {
                                    window.request_redraw();
                                }
                                return;
                            }
                        }
                    }
                }

                // Resolve cell metrics.
                let Some(renderer) = self.renderer.as_ref() else {
                    return;
                };
                let (cell_w, cell_h) = renderer.cell_pitch();
                let bar_h = crate::render::tabs::tab_bar_height_px(cell_h);

                // Tab bar passthrough: route Released-Left (Stage 6 contract —
                // click to switch / close / new) to the existing handler. Press
                // in the tab bar and any non-Left buttons in the tab bar are
                // ignored (no-op).
                if py < bar_h {
                    // #9: left-press on a tab body arms a potential drag.
                    if state == ElementState::Pressed && button == MouseButton::Left {
                        self.arm_tab_drag(px, py);
                        return;
                    }
                    // Stage 10: right-click anywhere in the tab bar opens a context menu.
                    // Hit-test determines whether to show a tab menu (click on a tab body)
                    // or a grid menu (click in the gutters / empty area of the tab bar).
                    if state == ElementState::Released && button == MouseButton::Right {
                        let anchor = (px as f32, py as f32);
                        let tab_idx = self.tab_bar_layout().and_then(|layout| {
                            // Stage 9 used TabBarHit::TabBody; we mirror that pattern
                            // but only care about the index, not the hit variant.
                            if let crate::render::tabs::TabBarHit::TabBody(idx) =
                                layout.hit_test(px, py)
                            {
                                Some(idx)
                            } else {
                                None
                            }
                        });
                        match tab_idx {
                            Some(idx) => self.open_context_menu(anchor, Some(idx)),
                            None => {
                                // Click in tab-bar gutter → grid menu targeting active tab.
                                self.open_context_menu(anchor, None);
                            }
                        }
                        return; // consumed
                    }
                    // Existing Stage 8 release-left handler (preserve behavior):
                    if state == ElementState::Released && button == MouseButton::Left {
                        self.tab_bar_left_release();
                    }
                    return;
                }

                // Below the tab bar: cell-grid mouse routing.
                // Fetch display_offset via an immutable tabs() borrow BEFORE tabs_mut() below —
                // and before pixel_to_grid_point — so selection lands on the scrolled-up row.
                // Do not move this down next to tabs_mut().
                let active = self.app.active();
                let (display_offset, grid_cols, grid_lines) = self
                    .app
                    .tabs()
                    .get(active)
                    .map(|s| {
                        (
                            s.display_offset(),
                            s.term().columns(),
                            s.term().screen_lines(),
                        )
                    })
                    .unwrap_or((0, 1, 1));
                let Some(point) = pixel_to_grid_point(
                    cell_w,
                    cell_h,
                    bar_h,
                    px,
                    py,
                    display_offset,
                    grid_cols,
                    grid_lines,
                ) else {
                    return;
                };
                let pressed = state == ElementState::Pressed;
                let released = state == ElementState::Released;
                let shift = self.current_modifiers.shift_key();

                // Stage 9: click in cell area cancels in-progress rename.
                if pressed && self.rename_state.is_some() {
                    self.cancel_rename();
                    // Fall through to selection / mouse-mode logic.
                }

                // Stage 10: right-click in the grid area opens the grid context menu.
                // We consume this before any mouse-mode routing so the right-click
                // does not get forwarded to the PTY as a mouse event.
                if released && button == MouseButton::Right {
                    let anchor = (px as f32, py as f32);
                    self.open_context_menu(anchor, None);
                    return; // consumed
                }

                let Some(s) = self.app.tabs_mut().get_mut(active) else {
                    return;
                };

                let mode_on = s.term().mode().intersects(
                    alacritty_terminal::term::TermMode::MOUSE_REPORT_CLICK
                        | alacritty_terminal::term::TermMode::MOUSE_DRAG
                        | alacritty_terminal::term::TermMode::MOUSE_MOTION,
                );
                let sgr = s
                    .term()
                    .mode()
                    .contains(alacritty_terminal::term::TermMode::SGR_MOUSE);
                let encoder_button = match button {
                    MouseButton::Left => Some(crate::render::mouse_encoder::Button::Left),
                    MouseButton::Middle => Some(crate::render::mouse_encoder::Button::Middle),
                    MouseButton::Right => Some(crate::render::mouse_encoder::Button::Right),
                    _ => None,
                };

                // Stage 9: middle-click in NON-mouse-mode pastes PRIMARY.
                // Let `s` go out of scope so `handle_paste_primary` can take `&mut self`.
                if button == MouseButton::Middle && released && !mode_on {
                    let _ = s; // end the borrow
                    self.handle_paste_primary();
                    return;
                }

                if mode_on && !shift {
                    // If a selection drag was started before mouse mode engaged,
                    // discard it so it doesn't haunt us when mouse mode toggles back off.
                    if s.selection.is_dragging() {
                        s.selection.clear();
                    }
                    // Pass to PTY as encoded mouse event.
                    if let Some(b) = encoder_button {
                        let bytes = if pressed {
                            crate::render::mouse_encoder::encode_press(b, point, sgr)
                        } else if released {
                            crate::render::mouse_encoder::encode_release(b, point, sgr)
                        } else {
                            return;
                        };
                        let _ = s.send_input(&bytes);
                    }
                    return;
                }

                // Selection path — only Left button creates / clears selection.
                // Right and Middle buttons are no-ops in the selection world.
                if button != MouseButton::Left {
                    return;
                }
                if pressed {
                    let now = std::time::Instant::now();
                    let (sel, term) = s.split_borrow_mouse();
                    sel.mouse_down(point, shift, self.current_modifiers.alt_key(), term, now);
                } else if released {
                    s.selection.mouse_up();
                    // Stage 9: if a finalized selection exists AND PRIMARY is
                    // enabled, auto-copy to PRIMARY (X11 middle-click semantic).
                    // CLIPBOARD is unaffected — Ctrl+Shift+C still copies there.
                    if let Some(text) = s.selection.text(s.term()) {
                        if let Some(clipboard) = self.clipboard.as_mut() {
                            #[cfg(target_os = "linux")]
                            if clipboard.primary_enabled() {
                                let _ = clipboard.copy_primary(&text);
                            }
                        }
                    }
                }
            }
            // Stage 10: losing focus dismisses the context menu to avoid a
            // stale overlay. The Focused arm didn't exist before Stage 10 so
            // this is a new arm (not a modification of an existing handler).
            WindowEvent::Focused(false)
                if self.context_menu.is_some() || self.tab_drag.is_some() =>
            {
                self.context_menu = None;
                // #9: focus loss mid-drag (grab broken by the compositor or a focus
                // steal) would otherwise leave the drag live with a stuck grab cursor.
                self.abandon_tab_drag();
                if let Some(window) = self.window.as_ref() {
                    window.request_redraw();
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                use alacritty_terminal::term::TermMode;
                use winit::event::MouseScrollDelta;
                let active_idx = self.app.active();
                let Some(s) = self.app.tabs_mut().get_mut(active_idx) else {
                    return;
                };
                let now = Instant::now();

                // Stage 8: if mouse mode is on, encode wheel as mouse button press.
                let mouse_mode = s.term().mode().intersects(
                    TermMode::MOUSE_REPORT_CLICK | TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION,
                );
                if mouse_mode {
                    // Compute cursor point in grid coordinates.
                    let (grid_cols, grid_lines) = (s.term().columns(), s.term().screen_lines());
                    let cursor_point = self
                        .cursor_pos
                        .and_then(|(px, py)| {
                            let (cell_w, cell_h) = self
                                .renderer
                                .as_ref()
                                .map(|r| r.cell_pitch())
                                .unwrap_or((8, 16));
                            let bar_h = crate::render::tabs::tab_bar_height_px(cell_h);
                            pixel_to_grid_point(cell_w, cell_h, bar_h, px, py, 0 /* mouse-report: cursor coords must be viewport-relative (the TUI defines row 0); the vibeflow scrollback offset is intentionally not reported to the app */, grid_cols, grid_lines)
                        })
                        .unwrap_or_else(|| {
                            alacritty_terminal::index::Point::new(
                                alacritty_terminal::index::Line(0),
                                alacritty_terminal::index::Column(0),
                            )
                        });

                    let button = match delta {
                        MouseScrollDelta::LineDelta(_, y) if y > 0.0 => {
                            crate::render::mouse_encoder::Button::WheelUp
                        }
                        MouseScrollDelta::LineDelta(_, _) => {
                            crate::render::mouse_encoder::Button::WheelDown
                        }
                        MouseScrollDelta::PixelDelta(p) if p.y > 0.0 => {
                            crate::render::mouse_encoder::Button::WheelUp
                        }
                        MouseScrollDelta::PixelDelta(_) => {
                            crate::render::mouse_encoder::Button::WheelDown
                        }
                    };
                    let sgr = s.term().mode().intersects(TermMode::SGR_MOUSE);
                    let bytes =
                        crate::render::mouse_encoder::encode_press(button, cursor_point, sgr);
                    let _ = s.send_input(&bytes);
                } else {
                    // Plain shell: vibeflow scrollback.
                    let lines_raw = match delta {
                        MouseScrollDelta::LineDelta(_, y) => -(y.round() as i32),
                        MouseScrollDelta::PixelDelta(p) => {
                            let cell_h_f = self
                                .renderer
                                .as_ref()
                                .map(|r| r.cell_pitch().1 as f64)
                                .unwrap_or(16.0);
                            -((p.y / cell_h_f).round() as i32)
                        }
                    };
                    let lines = lines_raw * (self.wheel_lines_per_detent as i32);
                    s.scroll_by(lines, now);
                }
                if let Some(w) = self.window.as_ref() {
                    w.request_redraw();
                }
            }
            _ => {}
        }
    }

    /// Poll and tick every tab, request a paint when one is due, and return
    /// when this window next needs to wake.
    pub fn tick(&mut self, now: Instant) -> Instant {
        use crate::session::tracker::TabState;

        for (idx, ev) in self.app.poll_all(now) {
            self.handle_session_event(idx, ev);
        }
        for (idx, ev) in self.app.tick_all(now) {
            self.handle_session_event(idx, ev);
        }

        let any_waiting = self
            .app
            .tabs()
            .iter()
            .any(|tab| tab.state() == TabState::Waiting);

        // v0.1.2 dirty-redraw: paint only when a deadline actually elapses,
        // NOT on every about_to_wait wake-up. winit on X11 (especially over
        // VNC) wakes about_to_wait far more often than vsync rate from
        // background X11 events — a previous version called request_redraw
        // unconditionally here, which drove paint rate to ~60 FPS even on a
        // completely idle terminal.
        //
        // Paint cadence (governs request_redraw):
        // - Waiting tab → 100 ms pulse animation (10 FPS, plenty for the slow
        //   1.4 s sine wave). Was 60 FPS pre-v0.1.2.
        // - No Waiting tab → next cursor-blink toggle boundary (~2 FPS idle).
        //
        // Wake cadence (governs WaitUntil) is independent and tighter:
        // - Recent activity (typing / PTY echo within the last 500 ms) →
        //   8 ms wake so PTY-echo bytes get drained into the Term and
        //   painted at ~vsync latency. Without this, PTY data sits in the
        //   reader-channel queue until the next blink boundary fires
        //   about_to_wait — felt as ~250 ms typing lag on a quiet X11
        //   display (e.g. VNC without other input traffic).
        // - Otherwise → same as the paint deadline (no wasted wakes).
        // #19: only tighten to the 100 ms (10 FPS) pulse cadence when the
        // indicator pulse is enabled. With it off, a Waiting tab paints at the
        // idle 500 ms cadence and renders steady — so it stops forcing the
        // per-frame full-surface presents that flicker under VNC/remote X.
        let pulse_interval = if any_waiting && self.indicator_pulse {
            Duration::from_millis(100)
        } else {
            Duration::from_millis(500)
        };
        let pulse_deadline = self.last_redraw_request + pulse_interval;
        let cursor_next = self
            .renderer
            .as_ref()
            .and_then(|r| r.cursor_next_toggle_at(now));
        let paint_deadline = match cursor_next {
            Some(c) if c < pulse_deadline => c,
            _ => pulse_deadline,
        };

        // Only paint when the deadline has actually elapsed — gates against
        // X11 / VNC event spam that wakes about_to_wait at >60 Hz.
        if now >= paint_deadline {
            if let Some(window) = self.window.as_ref() {
                window.request_redraw();
                self.last_redraw_request = now;
            }
        }

        // Wake-cadence floor when input/PTY activity is recent — keeps typing
        // latency low without holding the event loop in a tight loop on idle.
        const ACTIVE_WINDOW: Duration = Duration::from_millis(500);
        const ACTIVE_WAKE_INTERVAL: Duration = Duration::from_millis(4);
        // The wake deadline, returned to `WindowSet`.
        if self.app.any_output_pending() {
            // #10: a poll stopped at the per-poll byte budget with backlog left.
            // Re-wake immediately to finish draining — winit services pending
            // keyboard events between these back-to-back cycles, so a big output
            // burst catches up at full throughput while staying responsive,
            // instead of one multi-second frozen drain.
            now
        } else if now.duration_since(self.last_activity_at) < ACTIVE_WINDOW {
            let active_wake = now + ACTIVE_WAKE_INTERVAL;
            std::cmp::min(active_wake, paint_deadline)
        } else {
            paint_deadline
        }
    }

    /// Deliver clipboard text to the tab `tab`. Returns `true` when this
    /// window holds that tab.
    pub fn deliver_paste(&mut self, tab: crate::session::TabId, text: &str) -> bool {
        // #33: clipboard text read off the UI thread. Routed by TabId —
        // the read can take seconds, during which tabs may have been
        // reordered or closed.
        let outcome = self.app.paste_into(tab, text);
        if outcome == crate::app::PasteOutcome::Delivered {
            if let Some(window) = self.window.as_ref() {
                window.request_redraw();
            }
        }
        outcome != crate::app::PasteOutcome::TabGone
    }

    /// Apply a newly loaded config and show its errors (none clears the banner).
    pub fn config_reloaded(
        &mut self,
        config: &crate::config::Config,
        errors: Vec<crate::config::ConfigError>,
    ) {
        self.apply_config(config);
        self.error_banner.update(errors);
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    /// Show a config error that came without a new config; the current
    /// settings stay.
    pub fn config_error(&mut self, err: crate::config::ConfigError) {
        self.error_banner.update(vec![err]);
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }
}

fn prev_grapheme(s: &str, pos: usize) -> usize {
    use unicode_segmentation::UnicodeSegmentation;
    s.grapheme_indices(true)
        .map(|(i, _)| i)
        .rfind(|&i| i < pos)
        .unwrap_or(0)
}

fn next_grapheme(s: &str, pos: usize) -> usize {
    use unicode_segmentation::UnicodeSegmentation;
    s.grapheme_indices(true)
        .map(|(i, _)| i)
        .find(|&i| i > pos)
        .unwrap_or(s.len())
}

/// Edit operations for an in-progress tab rename. Extracted from
/// `WindowApp::handle_rename_keyboard` so the production logic is unit-testable
/// (the keyboard handler is a thin winit-`Key` → method translator).
impl crate::render::tabs::RenameInputState {
    /// Clear the whole-buffer selection (#8) if active, emptying the buffer.
    /// Returns true if a selection was cleared. Callers that replace the
    /// selection (insert) discard the empty buffer; callers that delete it
    /// (Backspace/Delete) keep it empty.
    fn take_select_all(&mut self) -> bool {
        if self.select_all {
            self.select_all = false;
            self.buffer.clear();
            self.cursor_pos = 0;
            true
        } else {
            false
        }
    }

    /// Insert literal text at the cursor. With the whole buffer selected (#8),
    /// the insert replaces it.
    fn insert_str(&mut self, s: &str) {
        self.take_select_all();
        self.buffer.insert_str(self.cursor_pos, s);
        self.cursor_pos += s.len();
    }

    /// Delete the grapheme before the cursor — or the whole selection (#8).
    fn backspace(&mut self) {
        if self.take_select_all() {
            return;
        }
        if self.cursor_pos > 0 {
            let new_pos = prev_grapheme(&self.buffer, self.cursor_pos);
            self.buffer.replace_range(new_pos..self.cursor_pos, "");
            self.cursor_pos = new_pos;
        }
    }

    /// Delete the grapheme at the cursor — or the whole selection (#8).
    fn delete(&mut self) {
        if self.take_select_all() {
            return;
        }
        if self.cursor_pos < self.buffer.len() {
            let new_end = next_grapheme(&self.buffer, self.cursor_pos);
            self.buffer.replace_range(self.cursor_pos..new_end, "");
        }
    }

    /// Move the cursor one grapheme left. With the whole buffer selected (#8),
    /// collapse the selection to the start (keep the text).
    fn move_left(&mut self) {
        if self.select_all {
            self.select_all = false;
            self.cursor_pos = 0;
            return;
        }
        if self.cursor_pos > 0 {
            self.cursor_pos = prev_grapheme(&self.buffer, self.cursor_pos);
        }
    }

    /// Move the cursor one grapheme right. With the whole buffer selected (#8),
    /// collapse the selection to the end (keep the text).
    fn move_right(&mut self) {
        if self.select_all {
            self.select_all = false;
            self.cursor_pos = self.buffer.len();
            return;
        }
        if self.cursor_pos < self.buffer.len() {
            self.cursor_pos = next_grapheme(&self.buffer, self.cursor_pos);
        }
    }

    /// Move the cursor to the start (collapses any #8 selection).
    fn move_home(&mut self) {
        self.select_all = false;
        self.cursor_pos = 0;
    }

    /// Move the cursor to the end (collapses any #8 selection).
    fn move_end(&mut self) {
        self.select_all = false;
        self.cursor_pos = self.buffer.len();
    }
}

fn build_shortcut_table(
    bindings: &crate::config::ShortcutBindings,
) -> crate::keymap::ShortcutTable {
    // For now, when the user supplies a config, replace the default table
    // wholesale. The default still applies if a Shortcut variant has no
    // entry in `bindings`.
    let mut table = crate::keymap::ShortcutTable::with_default_bindings();
    table.replace_from_bindings(bindings);
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixels_to_grid_uses_floor_division() {
        // 960 / 8 = 120, 600 / 16 = 37 (with 8 px remainder ignored).
        assert_eq!(pixels_to_grid(960, 600, 8, 16), (37, 120));
    }

    #[test]
    fn pixels_to_grid_clamps_to_minimum_one_cell() {
        // A degenerate 0×0 surface should still produce 1×1 — terminal
        // children expect at least one row and one column.
        assert_eq!(pixels_to_grid(0, 0, 8, 16), (1, 1));
    }

    #[test]
    fn pixels_to_grid_handles_unusual_cell_sizes() {
        // Square cells, 100×100 surface.
        assert_eq!(pixels_to_grid(100, 100, 10, 10), (10, 10));
    }

    use winit::event::ElementState;
    use winit::keyboard::{Key, ModifiersState, NamedKey, SmolStr};

    #[test]
    fn key_to_bytes_printable_ascii() {
        assert_eq!(
            key_to_bytes(
                &Key::Character(SmolStr::new("a")),
                ElementState::Pressed,
                ModifiersState::empty()
            ),
            Some(b"a".to_vec())
        );
    }

    #[test]
    fn key_to_bytes_printable_unicode() {
        assert_eq!(
            key_to_bytes(
                &Key::Character(SmolStr::new("é")),
                ElementState::Pressed,
                ModifiersState::empty()
            ),
            Some("é".as_bytes().to_vec())
        );
    }

    #[test]
    fn key_to_bytes_enter_returns_carriage_return() {
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::Enter),
                ElementState::Pressed,
                ModifiersState::empty()
            ),
            Some(vec![b'\r'])
        );
    }

    #[test]
    fn key_to_bytes_backspace_returns_del() {
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::Backspace),
                ElementState::Pressed,
                ModifiersState::empty()
            ),
            Some(vec![0x7f])
        );
    }

    #[test]
    fn key_to_bytes_ctrl_c_returns_etx() {
        assert_eq!(
            key_to_bytes(
                &Key::Character(SmolStr::new("c")),
                ElementState::Pressed,
                ModifiersState::CONTROL
            ),
            Some(vec![0x03])
        );
    }

    #[test]
    fn key_to_bytes_ctrl_d_returns_eot() {
        assert_eq!(
            key_to_bytes(
                &Key::Character(SmolStr::new("d")),
                ElementState::Pressed,
                ModifiersState::CONTROL
            ),
            Some(vec![0x04])
        );
    }

    #[test]
    fn key_to_bytes_space_returns_space_byte() {
        // Regression: winit 0.30 routes the spacebar through NamedKey::Space,
        // not Character(" "). Without this arm the byte never reached the PTY.
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::Space),
                ElementState::Pressed,
                ModifiersState::empty()
            ),
            Some(vec![b' '])
        );
    }

    #[test]
    fn key_to_bytes_ignores_release_events() {
        assert_eq!(
            key_to_bytes(
                &Key::Character(SmolStr::new("a")),
                ElementState::Released,
                ModifiersState::empty()
            ),
            None
        );
    }

    #[test]
    fn key_to_bytes_ignores_unhandled_named_keys() {
        // F5 is not in Stage 4's subset; Stage 8 will handle it.
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::F5),
                ElementState::Pressed,
                ModifiersState::empty()
            ),
            None
        );
    }

    #[test]
    fn pixels_to_grid_with_real_jbm_metrics() {
        // JetBrains Mono Regular at 16 px: advance_width ≈ 9.6 px → ceil = 10,
        // line metrics' new_line_size ≈ 21.6 px → ceil = 22. Verify the math
        // works for that pitch (we don't hardcode the values here because they
        // depend on the font binary's hinting, but we sanity-check that
        // 800/10 = 80 columns, not 800/8 = 100.
        let (rows_jbm, cols_jbm) = pixels_to_grid(800, 480, 10, 22);
        assert_eq!(cols_jbm, 80);
        assert_eq!(rows_jbm, 21);

        // The Stage-4 placeholder pitch (8×16) would have given different math.
        // This contrast test makes the bug obvious if someone re-introduces
        // the placeholders.
        let (rows_placeholder, cols_placeholder) = pixels_to_grid(800, 480, 8, 16);
        assert_eq!(cols_placeholder, 100);
        assert_eq!(rows_placeholder, 30);
        assert_ne!(
            (rows_jbm, cols_jbm),
            (rows_placeholder, cols_placeholder),
            "real font metrics should produce different grid dims than the \
             Stage-4 placeholder 8×16 pitch — if these are equal, window.rs \
             is still using the placeholders"
        );
    }

    #[test]
    fn key_to_bytes_arrow_up_emits_csi_a() {
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::ArrowUp),
                ElementState::Pressed,
                ModifiersState::empty()
            ),
            Some(b"\x1b[A".to_vec())
        );
    }

    #[test]
    fn key_to_bytes_arrow_down_emits_csi_b() {
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::ArrowDown),
                ElementState::Pressed,
                ModifiersState::empty()
            ),
            Some(b"\x1b[B".to_vec())
        );
    }

    #[test]
    fn key_to_bytes_arrow_right_emits_csi_c() {
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::ArrowRight),
                ElementState::Pressed,
                ModifiersState::empty()
            ),
            Some(b"\x1b[C".to_vec())
        );
    }

    #[test]
    fn key_to_bytes_arrow_left_emits_csi_d() {
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::ArrowLeft),
                ElementState::Pressed,
                ModifiersState::empty()
            ),
            Some(b"\x1b[D".to_vec())
        );
    }

    #[test]
    fn key_to_bytes_home_emits_csi_h() {
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::Home),
                ElementState::Pressed,
                ModifiersState::empty()
            ),
            Some(b"\x1b[H".to_vec())
        );
    }

    #[test]
    fn key_to_bytes_end_emits_csi_f() {
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::End),
                ElementState::Pressed,
                ModifiersState::empty()
            ),
            Some(b"\x1b[F".to_vec())
        );
    }

    #[test]
    fn key_to_bytes_page_up_emits_csi_5_tilde() {
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::PageUp),
                ElementState::Pressed,
                ModifiersState::empty()
            ),
            Some(b"\x1b[5~".to_vec())
        );
    }

    #[test]
    fn key_to_bytes_page_down_emits_csi_6_tilde() {
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::PageDown),
                ElementState::Pressed,
                ModifiersState::empty()
            ),
            Some(b"\x1b[6~".to_vec())
        );
    }

    #[test]
    fn key_to_bytes_insert_emits_csi_2_tilde() {
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::Insert),
                ElementState::Pressed,
                ModifiersState::empty()
            ),
            Some(b"\x1b[2~".to_vec())
        );
    }

    #[test]
    fn key_to_bytes_delete_emits_csi_3_tilde() {
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::Delete),
                ElementState::Pressed,
                ModifiersState::empty()
            ),
            Some(b"\x1b[3~".to_vec())
        );
    }

    fn rename_state_init(buffer: &str, cursor: usize) -> crate::render::tabs::RenameInputState {
        crate::render::tabs::RenameInputState {
            tab_idx: 0,
            buffer: buffer.to_string(),
            cursor_pos: cursor,
            original: buffer.to_string(),
            select_all: false,
        }
    }

    #[test]
    fn rename_backspace_deletes_grapheme() {
        let mut rs = rename_state_init("hello", 5);
        rs.backspace();
        assert_eq!(rs.buffer, "hell");
        assert_eq!(rs.cursor_pos, 4);
    }

    #[test]
    fn rename_backspace_handles_multibyte() {
        let mut rs = rename_state_init("café", 5);
        rs.backspace();
        assert_eq!(rs.buffer, "caf");
        assert_eq!(rs.cursor_pos, 3);
    }

    #[test]
    fn rename_arrow_left_moves_by_grapheme() {
        let mut rs = rename_state_init("abc", 3);
        rs.move_left();
        assert_eq!(rs.cursor_pos, 2);
    }

    #[test]
    fn rename_home_jumps_to_zero() {
        let mut rs = rename_state_init("abc", 2);
        rs.move_home();
        assert_eq!(rs.cursor_pos, 0);
    }

    #[test]
    fn rename_end_jumps_to_len() {
        let mut rs = rename_state_init("abc", 0);
        rs.move_end();
        assert_eq!(rs.cursor_pos, 3);
    }

    #[test]
    fn rename_insert_at_cursor() {
        let mut rs = rename_state_init("ab", 1);
        rs.insert_str("X");
        assert_eq!(rs.buffer, "aXb");
        assert_eq!(rs.cursor_pos, 2);
    }

    // #8: with the whole buffer selected on entry, the first insert replaces it.
    #[test]
    fn rename_select_all_insert_replaces_buffer() {
        let mut rs = rename_state_init("oldname", 7);
        rs.select_all = true;
        rs.insert_str("x");
        assert_eq!(rs.buffer, "x");
        assert_eq!(rs.cursor_pos, 1);
        assert!(!rs.select_all, "first edit clears select_all");
    }

    // #8: Backspace with the whole buffer selected clears it entirely.
    #[test]
    fn rename_select_all_backspace_clears_buffer() {
        let mut rs = rename_state_init("oldname", 7);
        rs.select_all = true;
        rs.backspace();
        assert_eq!(rs.buffer, "");
        assert_eq!(rs.cursor_pos, 0);
        assert!(!rs.select_all);
    }

    // #8: Delete with the whole buffer selected also clears it entirely.
    #[test]
    fn rename_select_all_delete_clears_buffer() {
        let mut rs = rename_state_init("oldname", 0);
        rs.select_all = true;
        rs.delete();
        assert_eq!(rs.buffer, "");
        assert_eq!(rs.cursor_pos, 0);
        assert!(!rs.select_all);
    }

    // #8: ←/Home collapse the selection to the start without clearing text.
    #[test]
    fn rename_select_all_left_collapses_to_start() {
        let mut rs = rename_state_init("oldname", 7);
        rs.select_all = true;
        rs.move_left();
        assert!(!rs.select_all);
        assert_eq!(rs.cursor_pos, 0);
        assert_eq!(rs.buffer, "oldname", "text preserved on deselect");
    }

    #[test]
    fn rename_select_all_home_collapses_to_start() {
        let mut rs = rename_state_init("oldname", 7);
        rs.select_all = true;
        rs.move_home();
        assert!(!rs.select_all);
        assert_eq!(rs.cursor_pos, 0);
        assert_eq!(rs.buffer, "oldname");
    }

    // #8: →/End collapse the selection to the end without clearing text.
    #[test]
    fn rename_select_all_right_collapses_to_end() {
        let mut rs = rename_state_init("oldname", 0);
        rs.select_all = true;
        rs.move_right();
        assert!(!rs.select_all);
        assert_eq!(rs.cursor_pos, "oldname".len());
        assert_eq!(rs.buffer, "oldname");
    }

    #[test]
    fn rename_select_all_end_collapses_to_end() {
        let mut rs = rename_state_init("oldname", 0);
        rs.select_all = true;
        rs.move_end();
        assert!(!rs.select_all);
        assert_eq!(rs.cursor_pos, "oldname".len());
        assert_eq!(rs.buffer, "oldname");
    }

    #[test]
    fn key_to_bytes_arrow_up_with_ctrl_emits_modifier_5() {
        // Stage 13: Ctrl+ArrowUp now emits the xterm modifier-5 sequence.
        // Previously this returned None as a placeholder "until Stage 10+";
        // T5 is that implementation — the placeholder behavior is now replaced.
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::ArrowUp),
                ElementState::Pressed,
                ModifiersState::CONTROL
            ),
            Some(b"\x1b[1;5A".to_vec())
        );
    }

    #[test]
    fn ctrl_arrows_emit_xterm_modifier_5_sequences() {
        let pressed = ElementState::Pressed;
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::ArrowLeft),
                pressed,
                ModifiersState::CONTROL
            ),
            Some(b"\x1b[1;5D".to_vec())
        );
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::ArrowRight),
                pressed,
                ModifiersState::CONTROL
            ),
            Some(b"\x1b[1;5C".to_vec())
        );
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::ArrowUp),
                pressed,
                ModifiersState::CONTROL
            ),
            Some(b"\x1b[1;5A".to_vec())
        );
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::ArrowDown),
                pressed,
                ModifiersState::CONTROL
            ),
            Some(b"\x1b[1;5B".to_vec())
        );
    }

    #[test]
    fn shift_arrows_emit_xterm_modifier_2_sequences() {
        let pressed = ElementState::Pressed;
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::ArrowLeft),
                pressed,
                ModifiersState::SHIFT
            ),
            Some(b"\x1b[1;2D".to_vec())
        );
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::ArrowRight),
                pressed,
                ModifiersState::SHIFT
            ),
            Some(b"\x1b[1;2C".to_vec())
        );
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::ArrowUp),
                pressed,
                ModifiersState::SHIFT
            ),
            Some(b"\x1b[1;2A".to_vec())
        );
        assert_eq!(
            key_to_bytes(
                &Key::Named(NamedKey::ArrowDown),
                pressed,
                ModifiersState::SHIFT
            ),
            Some(b"\x1b[1;2B".to_vec())
        );
    }

    #[test]
    fn plain_arrows_still_emit_unmodified_sequences() {
        let pressed = ElementState::Pressed;
        let none = ModifiersState::empty();
        assert_eq!(
            key_to_bytes(&Key::Named(NamedKey::ArrowUp), pressed, none),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(NamedKey::ArrowDown), pressed, none),
            Some(b"\x1b[B".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(NamedKey::ArrowRight), pressed, none),
            Some(b"\x1b[C".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(NamedKey::ArrowLeft), pressed, none),
            Some(b"\x1b[D".to_vec())
        );
    }

    #[test]
    fn pixel_to_grid_point_subtracts_scrollback_offset() {
        use alacritty_terminal::index::{Column, Line, Point};
        // cell 10x20, bar 30, grid 80x24. Click at py=30+2*20=70 -> screen row 2.
        // offset 0 -> Line(2); offset 5 -> Line(2-5) = Line(-3) (scrollback).
        assert_eq!(
            super::pixel_to_grid_point(10, 20, 30, 5, 70, 0, 80, 24),
            Some(Point::new(Line(2), Column(0)))
        );
        assert_eq!(
            super::pixel_to_grid_point(10, 20, 30, 5, 70, 1, 80, 24),
            Some(Point::new(Line(1), Column(0)))
        );
        assert_eq!(
            super::pixel_to_grid_point(10, 20, 30, 5, 70, 5, 80, 24),
            Some(Point::new(Line(-3), Column(0)))
        );
    }

    #[test]
    fn pixel_to_grid_point_clamps_to_grid_edges() {
        // Regression (pre-launch audit): a window width/height that is not an
        // exact multiple of the cell pitch leaves a trailing partial-cell strip
        // on the right/bottom edge. A cursor there must NOT produce a Point one
        // past the last valid column/line — alacritty indexes the grid with a
        // raw Vec index that panics in release, and the mouse-up auto-copy then
        // crashes the whole process. cell 10x20, bar 30, grid 80x24.
        use alacritty_terminal::index::{Column, Line};
        // px=805 is in the right-edge strip (80*10=800 <= 805): unclamped col 80.
        let right = super::pixel_to_grid_point(10, 20, 30, 805, 70, 0, 80, 24).unwrap();
        assert_eq!(right.column, Column(79), "column capped at cols-1");
        // py just into the bottom strip with no scroll: unclamped line 24.
        let bottom = super::pixel_to_grid_point(10, 20, 30, 5, 30 + 20 * 24, 0, 80, 24).unwrap();
        assert_eq!(bottom.line, Line(23), "line capped at screen_lines-1");
        // Both edges at once.
        let corner = super::pixel_to_grid_point(10, 20, 30, 805, 30 + 20 * 24, 0, 80, 24).unwrap();
        assert_eq!((corner.line, corner.column), (Line(23), Column(79)));
        // Degenerate 1x1 grid must not underflow saturating_sub.
        let tiny = super::pixel_to_grid_point(10, 20, 30, 805, 30 + 20 * 24, 0, 1, 1).unwrap();
        assert_eq!((tiny.line, tiny.column), (Line(0), Column(0)));
    }

    #[test]
    fn reconcile_recomputes_grid_for_true_window_size() {
        // resumed() may have sized for the requested 960x600; the real
        // window is larger. The reconcile must recompute via pixels_to_grid
        // on the true size (tab-bar strip reserved) and yield more rows/cols.
        let cell_w = 10u32;
        let cell_h = 20u32;
        let bar_h = crate::render::tabs::tab_bar_height_px(cell_h);
        let requested = pixels_to_grid(960, 600u32.saturating_sub(bar_h), cell_w, cell_h);
        let actual = pixels_to_grid(1920, 1080u32.saturating_sub(bar_h), cell_w, cell_h);
        assert!(
            actual.0 > requested.0,
            "more rows on the larger real window"
        );
        assert!(
            actual.1 > requested.1,
            "more cols on the larger real window"
        );
    }

    #[test]
    fn show_about_shortcut_opens_about() {
        let mut app = super::WindowApp::new_for_test();
        app.handle_shortcut(crate::keymap::Shortcut::ShowAbout);
        assert!(app.about_open);
    }

    #[test]
    fn show_about_chord_while_open_closes_it() {
        let mut app = super::WindowApp::new_for_test();
        app.handle_shortcut(crate::keymap::Shortcut::ShowAbout);
        app.current_modifiers = ModifiersState::CONTROL | ModifiersState::SHIFT;
        let key = winit::keyboard::Key::Character("I".into());
        assert!(
            app.try_consume_about_keypress(&key),
            "the chord is consumed"
        );
        assert!(!app.about_open, "a second press closes About");
    }

    #[test]
    fn show_about_action_sets_about_open_true() {
        let mut app = super::WindowApp::new_for_test();
        // Pre-condition: overlay closed.
        assert!(!app.about_open(), "about_open must start false");

        // Dispatch the menu action directly (no menu setup needed).
        app.dispatch_menu_action_for_test(crate::render::context_menu::MenuAction::ShowAbout, None);
        assert!(app.about_open(), "ShowAbout must set about_open = true");
    }

    /// Test-only wrapper that simulates an `ElementState::Pressed` keypress
    /// while `about_open == true` and returns whether the overlay closed.
    /// Bypasses the full winit event-loop machinery; verifies only the
    /// branch-cover for the input-capture rule.
    #[test]
    fn escape_while_about_open_closes_overlay() {
        let mut app = super::WindowApp::new_for_test();
        app.set_about_open_for_test(true);
        let consumed = app.try_handle_about_keypress_for_test(&winit::keyboard::Key::Named(
            winit::keyboard::NamedKey::Escape,
        ));
        assert!(consumed, "ESC must be consumed by overlay");
        assert!(!app.about_open(), "ESC must close the overlay");
    }

    #[test]
    fn random_key_while_about_open_keeps_overlay_and_is_consumed() {
        let mut app = super::WindowApp::new_for_test();
        app.set_about_open_for_test(true);
        let consumed =
            app.try_handle_about_keypress_for_test(&winit::keyboard::Key::Character("a".into()));
        assert!(consumed, "key press must be swallowed by overlay");
        assert!(app.about_open(), "random key must NOT close the overlay");
    }

    #[test]
    fn keypress_when_about_closed_is_not_consumed() {
        let mut app = super::WindowApp::new_for_test();
        // about_open stays false (default).
        let consumed =
            app.try_handle_about_keypress_for_test(&winit::keyboard::Key::Character("a".into()));
        assert!(
            !consumed,
            "key event must fall through when overlay is closed"
        );
    }

    #[test]
    fn mouse_press_while_about_open_closes_overlay_and_is_consumed() {
        let mut app = super::WindowApp::new_for_test();
        app.set_about_open_for_test(true);
        // Press at (100, 100) — anywhere is fine; rule is uniform.
        let consumed = app.try_handle_about_mouse_for_test(
            winit::event::MouseButton::Left,
            winit::event::ElementState::Pressed,
        );
        assert!(consumed, "mouse Pressed must be consumed by overlay");
        assert!(
            !app.about_open(),
            "any click while overlay is open closes it"
        );
    }

    #[test]
    fn mouse_release_after_overlay_close_falls_through() {
        // After the close-on-Pressed step, about_open is false. The trailing
        // Released the OS delivers must NOT be consumed — it falls through
        // to the normal mouse handlers. (Safe because mouse_up without a
        // preceding mouse_down is a no-op for the selection tracker.)
        let mut app = super::WindowApp::new_for_test();
        let consumed = app.try_handle_about_mouse_for_test(
            winit::event::MouseButton::Left,
            winit::event::ElementState::Released,
        );
        assert!(!consumed, "with overlay closed, events fall through");
    }

    #[test]
    fn mouse_event_when_about_closed_is_not_consumed() {
        let mut app = super::WindowApp::new_for_test();
        let consumed = app.try_handle_about_mouse_for_test(
            winit::event::MouseButton::Left,
            winit::event::ElementState::Pressed,
        );
        assert!(
            !consumed,
            "mouse event must fall through when overlay is closed"
        );
    }

    use crate::render::confirm_close::{ConfirmCloseState, FocusedButton};

    #[test]
    fn open_confirm_close_dialog_for_test_sets_field() {
        let mut app = super::WindowApp::new_for_test();
        assert!(app.confirm_close().is_none());
        app.open_confirm_close_for_test(ConfirmCloseState::new(Vec::new(), 2));
        assert!(app.confirm_close().is_some());
    }

    #[test]
    fn try_consume_confirm_close_keypress_returns_false_when_closed() {
        let mut app = super::WindowApp::new_for_test();
        use winit::keyboard::{Key, NamedKey};
        assert!(!app.try_handle_confirm_close_keypress_for_test(&Key::Named(NamedKey::Escape)));
    }

    #[test]
    fn esc_dismisses_dialog() {
        let mut app = super::WindowApp::new_for_test();
        app.open_confirm_close_for_test(ConfirmCloseState::new(Vec::new(), 2));
        use winit::keyboard::{Key, NamedKey};
        let consumed =
            app.try_handle_confirm_close_keypress_for_test(&Key::Named(NamedKey::Escape));
        assert!(consumed);
        assert!(
            app.confirm_close().is_none(),
            "Esc should clear the dialog state"
        );
    }

    #[test]
    fn tab_cycles_focus_between_buttons() {
        let mut app = super::WindowApp::new_for_test();
        app.open_confirm_close_for_test(ConfirmCloseState::new(Vec::new(), 2));
        use winit::keyboard::{Key, NamedKey};
        let consumed = app.try_handle_confirm_close_keypress_for_test(&Key::Named(NamedKey::Tab));
        assert!(consumed);
        assert_eq!(
            app.confirm_close().unwrap().focus,
            FocusedButton::CloseAnyway
        );
        let _ = app.try_handle_confirm_close_keypress_for_test(&Key::Named(NamedKey::Tab));
        assert_eq!(app.confirm_close().unwrap().focus, FocusedButton::Cancel);
    }

    #[test]
    fn close_requested_with_no_tabs_records_close_window() {
        let mut app = super::WindowApp::new_for_test();
        app.handle_window_event(WindowEvent::CloseRequested);
        assert_eq!(app.take_requests(), vec![super::WindowRequest::CloseWindow]);
        assert!(app.take_requests().is_empty(), "taking empties the queue");
    }

    #[test]
    fn second_close_request_while_the_dialog_is_open_records_close_window() {
        let mut app = super::WindowApp::new_for_test();
        app.open_confirm_close_for_test(ConfirmCloseState::new(vec![], 2));
        app.handle_window_event(WindowEvent::CloseRequested);
        assert_eq!(app.take_requests(), vec![super::WindowRequest::CloseWindow]);
    }

    #[test]
    fn close_anyway_records_close_window_at_once() {
        let mut app = super::WindowApp::new_for_test();
        let mut state = ConfirmCloseState::new(vec![], 2);
        state.focus = FocusedButton::CloseAnyway;
        app.open_confirm_close_for_test(state);
        assert!(app.try_handle_confirm_close_keypress_for_test(&Key::Named(NamedKey::Enter)));
        assert_eq!(app.take_requests(), vec![super::WindowRequest::CloseWindow]);
    }

    #[test]
    fn cancel_records_nothing() {
        let mut app = super::WindowApp::new_for_test();
        app.open_confirm_close_for_test(ConfirmCloseState::new(vec![], 2));
        assert!(app.try_handle_confirm_close_keypress_for_test(&Key::Named(NamedKey::Escape)));
        assert!(app.take_requests().is_empty());
    }

    #[test]
    fn closing_a_window_beside_others_asks_to_close_this_window() {
        let mut app = super::WindowApp::new_for_test_with_tabs(2);
        app.set_other_windows(vec![(WindowId::from(2u64), "build".to_owned())]);
        app.handle_window_event(WindowEvent::CloseRequested);
        let dialog = app.confirm_close().expect("two tabs open the dialog");
        assert_eq!(
            crate::render::confirm_close::title_text(dialog),
            "Close this window?"
        );
    }

    // ===== Stage 2: the window's two-phase tab drag =====

    use crate::tab_drag::{DragPhase, ScreenRect};

    fn drag_window(tabs: usize) -> WindowApp {
        let mut w = WindowApp::new_for_test_with_tabs(tabs);
        w.set_geometry_for_test((1000, 500), 800, 20);
        w
    }

    #[test]
    fn a_drag_names_its_tab_by_id_and_reorders_in_the_bar() {
        let mut w = drag_window(3);
        let id = w.app().tabs()[0].id();
        w.press_tab_for_test(0);
        let tab_w = crate::render::tabs::TabBarLayout::compute(800, 20, 3).tabs[0]
            .body
            .w;
        w.move_cursor_for_test((tab_w as i32 + tab_w as i32 / 2, 10));
        assert_eq!(w.app().index_of(id), Some(1));
        assert_eq!(w.drag_report().map(|r| r.phase), Some(DragPhase::InBar));
    }

    #[test]
    fn pulling_down_reports_off_bar_with_a_screen_position() {
        let mut w = drag_window(2);
        w.press_tab_for_test(0);
        w.move_cursor_for_test((40, 200));
        let r = w.drag_report().expect("started");
        assert_eq!(r.phase, DragPhase::OffBar);
        assert_eq!(r.screen, Some((1040, 700)));
        assert_eq!(r.source_tabs, 2);
    }

    #[test]
    fn a_release_off_the_bar_records_a_drop_and_ends_the_drag() {
        let mut w = drag_window(2);
        let id = w.app().tabs()[0].id();
        w.press_tab_for_test(0);
        w.move_cursor_for_test((40, 200));
        w.release_left_for_test();
        assert!(matches!(w.take_requests()[..], [WindowRequest::TabDropped(t)] if t == id));
        assert!(w.drag_report().is_none());
    }

    #[test]
    fn a_release_above_the_window_is_a_drop_not_a_click() {
        let mut w = drag_window(2);
        let active = w.app().active();
        w.press_tab_for_test(0);
        w.move_cursor_for_test((40, -200));
        w.release_left_for_test();
        assert!(matches!(
            w.take_requests()[..],
            [WindowRequest::TabDropped(_)]
        ));
        assert_eq!(w.app().active(), active);
    }

    #[test]
    fn a_release_in_the_bar_records_nothing() {
        let mut w = drag_window(3);
        w.press_tab_for_test(0);
        w.move_cursor_for_test((60, 10));
        w.release_left_for_test();
        assert!(w.take_requests().is_empty());
    }

    #[test]
    fn a_tab_closed_under_an_off_bar_drag_abandons_it() {
        let mut w = drag_window(3);
        w.press_tab_for_test(0);
        w.move_cursor_for_test((40, 200));
        w.app_mut().close_tab(2);
        w.move_cursor_for_test((41, 200));
        assert!(w.drag_report().is_none());
        w.release_left_for_test();
        assert!(w.take_requests().is_empty());
    }

    #[test]
    fn a_release_after_an_invalidated_drag_is_not_a_click() {
        let mut w = drag_window(3);
        w.app_mut().set_active(1);
        w.press_tab_for_test(0);
        w.move_cursor_for_test((40, -200));
        w.app_mut().close_tab(2);
        w.move_cursor_for_test((41, -200));
        let (active, tabs) = (w.app().active(), w.app().tabs().len());
        // Above the window `cursor_pos` is row 0, over tab 0: a routed click
        // would make it active.
        w.release_left_for_test();
        assert_eq!(w.app().active(), active);
        assert_eq!(w.app().tabs().len(), tabs);
        assert!(w.take_requests().is_empty());
    }

    #[test]
    fn escape_cancels_a_drag_and_keeps_the_slot() {
        let mut w = drag_window(2);
        let id = w.app().tabs()[0].id();
        w.press_tab_for_test(0);
        w.move_cursor_for_test((40, 200));
        assert!(w.press_escape_for_test(), "Esc is consumed");
        assert!(w.drag_report().is_none());
        assert_eq!(w.app().index_of(id), Some(0));
        w.release_left_for_test();
        assert!(w.take_requests().is_empty());
    }

    #[test]
    fn the_release_after_escape_is_swallowed() {
        let mut w = drag_window(2);
        w.press_tab_for_test(0);
        w.move_cursor_for_test((40, 200));
        w.press_escape_for_test();
        // Over the `+` button: a routed click would open a third tab.
        w.move_cursor_for_test((790, 10));
        w.release_left_for_test();
        assert_eq!(w.app().tabs().len(), 2);
        assert!(w.take_requests().is_empty());
        // The latch is spent: the next press and release behave normally.
        w.app_mut().set_active(1);
        w.press_tab_for_test(0);
        w.release_left_for_test();
        assert_eq!(w.app().active(), 0);
    }

    #[test]
    fn a_pending_drop_can_be_seen_before_it_is_taken() {
        let mut w = drag_window(2);
        let id = w.app().tabs()[0].id();
        w.press_tab_for_test(0);
        w.move_cursor_for_test((40, 200));
        assert!(!w.has_pending_drop(id));
        w.release_left_for_test();
        assert!(w.has_pending_drop(id));
        w.take_requests();
        assert!(!w.has_pending_drop(id));
    }

    #[test]
    fn escape_with_no_drag_is_not_consumed_by_the_drag() {
        let mut w = drag_window(2);
        assert!(!w.press_escape_for_test());
    }

    #[test]
    fn without_a_position_the_drag_stays_a_reorder() {
        // A window whose position the platform will not give: the drag can
        // only reorder, so pulling down never leaves the bar or drops.
        let mut w = drag_window(2);
        w.clear_origin_for_test();
        w.press_tab_for_test(0);
        w.move_cursor_for_test((40, 200));
        let report = w.drag_report();
        assert_ne!(report.map(|r| r.phase), Some(DragPhase::OffBar));
        assert!(report.and_then(|r| r.screen).is_none());
        w.release_left_for_test();
        assert!(w.take_requests().is_empty());
        // A sideways move of 4 px or more inside the bar still starts it.
        let centre = crate::render::tabs::TabBarLayout::compute(800, 20, 2).tabs[0]
            .body
            .w as i32
            / 2;
        w.press_tab_for_test(0);
        w.move_cursor_for_test((centre + 6, 10));
        let report = w.drag_report().expect("started");
        assert_eq!(report.phase, DragPhase::InBar);
        assert_eq!(report.screen, None);
    }

    #[test]
    fn the_setters_store_their_value() {
        let mut w = drag_window(2);
        w.set_drop_marker(Some(1));
        assert_eq!(w.drop_marker(), Some(1));
        w.set_drag_leaving(true);
        assert!(w.drag_leaving());
        // Only the stored value is checked: with no OS window a repaint
        // cannot be seen, so "repaint only on change" is left to review.
    }

    #[test]
    fn an_invalidated_drag_has_no_report() {
        let mut w = drag_window(1);
        w.press_tab_for_test(0);
        w.move_cursor_for_test((40, 200));
        assert!(w.drag_report().is_some());
        w.app_mut()
            .new_tab(&["/bin/sh"])
            .expect("spawn /bin/sh for a test tab");
        assert!(w.drag_report().is_none());
    }

    #[test]
    fn adopting_at_an_index_inserts_there_and_activates() {
        let mut a = drag_window(1);
        let mut b = drag_window(2);
        let id = a.app().tabs()[0].id();
        let s = a.release_tab(id).expect("held");
        b.adopt_tab_at(s, Some(1));
        assert_eq!(b.app().index_of(id), Some(1));
        assert_eq!(b.app().active(), 1);
        assert_eq!(b.drop_marker(), None);
    }

    #[test]
    fn the_bar_band_is_the_window_origin_full_width_bar_height() {
        let w = drag_window(1);
        let h = crate::render::tabs::tab_bar_height_px(20) as i32;
        assert_eq!(
            w.bar_band_on_screen(),
            Some(ScreenRect {
                x: 1000,
                y: 500,
                w: 800,
                h
            })
        );
    }

    fn moved_tab() -> crate::session::PtySession {
        let mut source = super::WindowApp::new_for_test_with_tabs(2);
        let id = source.app().tabs()[0].id();
        source.release_tab(id).expect("tab exists")
    }

    #[test]
    fn an_arriving_tab_cancels_an_open_confirm_close_dialog() {
        let mut target = super::WindowApp::new_for_test_with_tabs(1);
        target.open_confirm_close_for_test(ConfirmCloseState::new(vec![], 1));
        target.adopt_tab(moved_tab());
        assert!(target.confirm_close.is_none());
        assert!(
            target.take_requests().is_empty(),
            "Cancel must not close the window"
        );
        assert_eq!(target.app().tabs().len(), 2);
    }

    #[test]
    fn an_arriving_tab_keeps_a_rename_in_progress() {
        let mut target = super::WindowApp::new_for_test_with_tabs(1);
        target.start_rename(0);
        target.rename_state.as_mut().unwrap().buffer = "kept".to_owned();
        target.adopt_tab(moved_tab());
        assert!(target.rename_state.is_none());
        assert_eq!(target.app().tabs()[0].label().title, "kept");
    }

    #[test]
    fn an_arriving_tab_dismisses_an_open_context_menu() {
        let mut target = super::WindowApp::new_for_test_with_tabs(1);
        target.open_context_menu((10.0, 10.0), Some(0));
        target.adopt_tab(moved_tab());
        assert!(target.context_menu.is_none());
    }

    #[test]
    fn a_released_tab_has_no_selection() {
        let mut source = super::WindowApp::new_for_test_with_tabs(2);
        let id = source.app().tabs()[0].id();
        {
            let (sel, term) = source.app_mut().tabs_mut()[0].split_borrow_mouse();
            sel.select_all(term);
        }
        let session = source.release_tab(id).expect("tab exists");
        assert!(session.selection.current().is_none());
    }

    #[test]
    fn releasing_a_tab_commits_a_rename_in_progress_first() {
        let mut source = super::WindowApp::new_for_test_with_tabs(3);
        source.start_rename(2);
        source.rename_state.as_mut().unwrap().buffer = "renamed".to_owned();
        let first = source.app().tabs()[0].id();
        source.release_tab(first).expect("tab exists");
        assert!(source.rename_state.is_none());
        assert_eq!(source.app().tabs()[1].label().title, "renamed");
    }

    #[test]
    fn releasing_an_unknown_tab_changes_nothing() {
        let mut source = super::WindowApp::new_for_test_with_tabs(2);
        source.open_context_menu((10.0, 10.0), Some(0));
        assert!(source
            .release_tab(crate::session::TabId(u64::MAX))
            .is_none());
        assert!(source.context_menu.is_some());
        assert_eq!(source.app().tabs().len(), 2);
    }

    #[test]
    fn window_title_for_names_the_active_tab() {
        assert_eq!(super::window_title_for("bash"), "bash — vibeflow");
        assert_eq!(super::window_title_for(""), "vibeflow");
        assert_eq!(super::window_title_for("   "), "vibeflow");
        let long = "é".repeat(300);
        assert_eq!(super::window_title_for(&long), format!("{long} — vibeflow"));
    }

    #[test]
    fn window_title_for_drops_control_characters() {
        assert_eq!(super::window_title_for("a\0b\x1bc"), "abc — vibeflow");
        assert_eq!(super::window_title_for("\0\x1b\x07"), "vibeflow");
    }

    #[test]
    fn the_window_title_follows_the_active_tab() {
        let mut w = super::WindowApp::new_for_test_with_tabs(2);
        w.app_mut().tabs_mut()[0].set_title("one".to_owned());
        w.app_mut().tabs_mut()[1].set_title("two".to_owned());
        w.app_mut().set_active(0);
        w.sync_window_title();
        assert_eq!(w.last_window_title, "one — vibeflow");
        w.app_mut().set_active(1);
        w.sync_window_title();
        assert_eq!(w.last_window_title, "two — vibeflow");
    }

    #[test]
    fn the_menu_move_actions_record_requests_by_tab_id() {
        use crate::render::context_menu::MenuAction;
        let mut app = super::WindowApp::new_for_test_with_tabs(2);
        let id = app.app().tabs()[1].id();
        let target = WindowId::from(5u64);
        app.dispatch_menu_action(MenuAction::MoveToNewWindow, Some(1));
        app.dispatch_menu_action(MenuAction::MoveToWindow(target), Some(1));
        app.dispatch_menu_action(MenuAction::MoveToNewWindow, Some(9));
        assert_eq!(
            app.take_requests(),
            vec![
                super::WindowRequest::MoveTabToNewWindow(id),
                super::WindowRequest::MoveTabToWindow { tab: id, target },
            ]
        );
    }

    #[test]
    fn a_detached_window_is_offset_per_open_window() {
        use winit::dpi::PhysicalPosition;
        let source = PhysicalPosition::new(100, 100);
        assert_eq!(
            super::detached_window_position(source, 1),
            PhysicalPosition::new(132, 132)
        );
        assert_eq!(
            super::detached_window_position(source, 2),
            PhysicalPosition::new(164, 164)
        );
    }

    /// Records the level and target of every event on this thread.
    struct Recorder(Arc<std::sync::Mutex<Vec<(tracing::Level, String)>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Recorder {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let meta = event.metadata();
            let seen = (*meta.level(), meta.target().to_owned());
            self.0.lock().unwrap().push(seen);
        }
    }

    #[test]
    fn state_changes_from_output_do_not_fill_the_log() {
        use tracing_subscriber::layer::SubscriberExt;

        const PAIRS: usize = 200;
        let script = format!(
            "i=0; while [ $i -lt {PAIRS} ]; do \
             printf '\\033]7501;state=working\\007\\033]7501;state=idle\\007'; \
             i=$((i+1)); done"
        );
        let mut window = WindowApp::new_for_test();
        window.app.new_tab(&["/bin/sh", "-c", &script]).unwrap();

        // With only one subscriber alive, `tracing` lets a thread that has
        // none switch a callsite off for every thread. A second one stops that.
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(Recorder(Arc::clone(&seen)));
        tracing::subscriber::with_default(subscriber, || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while window.app.tabs()[0].is_alive() {
                assert!(Instant::now() < deadline, "the shell did not finish");
                window.tick(Instant::now());
                std::thread::sleep(Duration::from_millis(5));
            }
        });

        let seen = seen.lock().unwrap();
        let changes = seen
            .iter()
            .filter(|(level, target)| {
                *level == tracing::Level::DEBUG && target.ends_with("::window")
            })
            .count();
        let loud = seen
            .iter()
            .filter(|(level, _)| *level <= tracing::Level::INFO)
            .count();
        // The one allowed is the warning that the shell has exited.
        assert!(loud <= 1, "{loud} events at info or above");
        assert!(changes >= 2 * PAIRS, "only {changes} state changes seen");
    }
}
