//! The top of the GUI: [`WindowSet`] is the winit `ApplicationHandler`. It
//! owns every [`WindowApp`], routes each event to the window it names, and
//! after every event carries out what the windows asked for
//! ([`WindowRequest`]), closes windows left with no tabs, and ends the
//! program when the last window is gone.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::Context;
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use winit::window::{Window, WindowId};

use crate::clipboard::ClipboardReader;
use crate::config::{AppUserEvent, Config, ConfigError};
use crate::render::Renderer;
use crate::session::TabId;
use crate::tab_drag::{self, DragPhase, DropOutcome};
use crate::window::{NewWindowSpec, WindowApp, WindowRequest};

/// A "Move to New Window" that is waiting for its OS window.
struct PendingMove {
    tab: TabId,
    from: WindowId,
    spec: NewWindowSpec,
}

/// The cross-window part of a tab drag.
#[derive(Debug, Clone, Copy)]
struct CrossDrag {
    tab: TabId,
    source: WindowId,
    /// Screen position from the latest report.
    screen: Option<(i32, i32)>,
    phase: DragPhase,
    source_tabs: usize,
    /// The window and gap a release now would join.
    target: Option<(WindowId, usize)>,
}

/// Every open window, plus what is shared between them: the config, the
/// clipboard reader thread, and (until it starts) the config watcher's proxy.
pub struct WindowSet {
    /// Creation order.
    windows: Vec<(WindowId, WindowApp)>,
    /// Windows that asked to close and have not been dropped yet.
    closing: Vec<WindowId>,
    /// True once the first window was added.
    started: bool,
    config_path: PathBuf,
    /// The latest loaded config.
    config: Config,
    /// The latest config errors.
    config_errors: Vec<ConfigError>,
    clipboard_reader: Option<ClipboardReader>,
    /// Taken when the config watcher starts.
    watcher_proxy: Option<EventLoopProxy<AppUserEvent>>,
    /// The window the cursor is inside, from its `CursorEntered` and
    /// `CursorLeft` events. The pointer is in one window at a time, so an
    /// enter replaces whatever was there and a missed leave heals at the next
    /// enter.
    hovered: Option<WindowId>,
    /// A tab drag that has started in some window, as the top layer sees it.
    drag: Option<CrossDrag>,
}

impl WindowSet {
    /// Load the config once and start the clipboard reader thread. No window
    /// yet: the first one opens in `resumed`.
    #[must_use]
    pub fn new(proxy: EventLoopProxy<AppUserEvent>) -> Self {
        let config_path = crate::config::default_path()
            .unwrap_or_else(|| PathBuf::from("./vibeflow-config.toml"));
        let (config, config_errors) = Config::load(&config_path);
        let clipboard_reader = match ClipboardReader::spawn(proxy.clone()) {
            Ok(r) => Some(r),
            Err(e) => {
                tracing::warn!("could not start the clipboard reader thread: {e}");
                None
            }
        };
        Self {
            windows: Vec::new(),
            closing: Vec::new(),
            started: false,
            config_path,
            config,
            config_errors,
            clipboard_reader,
            watcher_proxy: Some(proxy),
            hovered: None,
            drag: None,
        }
    }

    /// Default config, no reader thread, no proxy.
    #[cfg(test)]
    fn new_for_test() -> Self {
        Self {
            windows: Vec::new(),
            closing: Vec::new(),
            started: false,
            config_path: PathBuf::new(),
            config: Config::default_values(),
            config_errors: Vec::new(),
            clipboard_reader: None,
            watcher_proxy: None,
            hovered: None,
            drag: None,
        }
    }

    /// Apply the latest config and errors to `window`, then keep it.
    fn add_window(&mut self, id: WindowId, mut window: WindowApp) {
        window.config_reloaded(&self.config, self.config_errors.clone());
        self.windows.push((id, window));
        self.started = true;
    }

    fn window(&self, id: WindowId) -> Option<&WindowApp> {
        self.windows
            .iter()
            .find(|(window_id, _)| *window_id == id)
            .map(|(_, window)| window)
    }

    fn window_mut(&mut self, id: WindowId) -> Option<&mut WindowApp> {
        self.windows
            .iter_mut()
            .find(|(window_id, _)| *window_id == id)
            .map(|(_, window)| window)
    }

    #[cfg(test)]
    fn window_ids(&self) -> Vec<WindowId> {
        self.windows.iter().map(|(id, _)| *id).collect()
    }

    /// Hand `event` to the window `id`. An event for a window that is gone is
    /// ignored.
    fn dispatch_window_event(&mut self, id: WindowId, event: WindowEvent) {
        if let Some(window) = self.window_mut(id) {
            window.handle_window_event(event);
        }
    }

    /// Everything `window_event` does before `finish`, with no event loop:
    /// note where the cursor is, hand the event to its window, then update
    /// the cross-window drag.
    fn handle_event(&mut self, id: WindowId, event: WindowEvent) {
        self.note_cursor_presence(id, &event);
        self.dispatch_window_event(id, event);
        self.update_drag(id);
    }

    /// Keep `hovered` in step with the cursor entering and leaving windows.
    /// Tracked at all times, not only during a drag. When it changes, every
    /// window learns whether the cursor is over another one.
    fn note_cursor_presence(&mut self, id: WindowId, event: &WindowEvent) {
        let before = self.hovered;
        match event {
            WindowEvent::CursorEntered { .. } => self.hovered = Some(id),
            // A leave for any window but the hovered one changes nothing.
            WindowEvent::CursorLeft { .. } if self.hovered == Some(id) => self.hovered = None,
            _ => {}
        }
        if self.hovered != before {
            self.refresh_over_other_window();
        }
    }

    /// Tell every window whether the cursor is over another vibeflow window,
    /// which puts a drag from it off its bar. With one window, always false.
    fn refresh_over_other_window(&mut self) {
        let over: Vec<bool> = self
            .windows
            .iter()
            .map(|(id, _)| self.window_under_cursor(*id).is_some())
            .collect();
        for ((_, window), over) in self.windows.iter_mut().zip(over) {
            window.set_over_other_window(over);
        }
    }

    /// The one place that answers "which other window is the cursor over":
    /// the hovered window, when it is not `source`, is still open and is not
    /// about to close.
    fn window_under_cursor(&self, source: WindowId) -> Option<WindowId> {
        self.hovered.filter(|id| {
            *id != source && self.position_of(*id).is_some() && !self.closing.contains(id)
        })
    }

    /// Bring the cross-window drag up to date after an event for window
    /// `id`. The source's report creates or refreshes the drag; no report
    /// from the source means the drag ended, unless its release left a drop
    /// for `carry_out_requests` to carry out, which needs the stored target.
    /// Whichever window the event was for, a live drag's target is then
    /// worked out again from the stored screen position, since the target's
    /// own enter and leave events can come between the source's moves.
    fn update_drag(&mut self, id: WindowId) {
        if self.drag.map_or(true, |drag| drag.source == id) {
            let report = self.window(id).and_then(WindowApp::drag_report);
            match (report, self.drag) {
                (Some(report), _) => {
                    // The target is worked out again just below.
                    self.drag = Some(CrossDrag {
                        tab: report.tab,
                        source: id,
                        screen: report.screen,
                        phase: report.phase,
                        source_tabs: report.source_tabs,
                        target: None,
                    });
                }
                (None, Some(drag)) => {
                    let drop_pending = self
                        .window(id)
                        .is_some_and(|window| window.has_pending_drop(drag.tab));
                    if !drop_pending {
                        self.clear_drag();
                    }
                    return;
                }
                (None, None) => return,
            }
        }
        let Some(drag) = self.drag else {
            return;
        };
        let target = self.find_target(&drag);
        self.apply_target(target);
    }

    /// The window and gap a release of `drag` now would join: only off the
    /// bar, with a known screen position, over another window's tab bar.
    fn find_target(&self, drag: &CrossDrag) -> Option<(WindowId, usize)> {
        if drag.phase != DragPhase::OffBar {
            return None;
        }
        let screen = drag.screen?;
        let candidate = self.window_under_cursor(drag.source)?;
        let window = self.window(candidate)?;
        // A round trip to the X server: asked only for a hovered candidate.
        let band = window.bar_band_on_screen()?;
        if !band.contains(screen) {
            return None;
        }
        Some((candidate, window.drop_index_at(screen.0 - band.x)))
    }

    /// Store `target` in the drag, show its marker in the target window and
    /// in no other, and tell the source whether a release now takes the tab
    /// out of its bar. The window setters repaint only on change.
    fn apply_target(&mut self, target: Option<(WindowId, usize)>) {
        let Some(drag) = self.drag.as_mut() else {
            return;
        };
        drag.target = target;
        let drag = *drag;
        for (id, window) in &mut self.windows {
            let gap = target
                .filter(|(window, _)| window == id)
                .map(|(_, gap)| gap);
            window.set_drop_marker(gap);
        }
        if let Some(source) = self.window_mut(drag.source) {
            source.set_drag_leaving(tab_drag::would_leave(
                drag.phase,
                target.is_some(),
                drag.source_tabs,
            ));
        }
    }

    /// Forget the cross-window drag: no marker in any window and no leaving
    /// flag in its source.
    fn clear_drag(&mut self) {
        let drag = self.drag.take();
        for (_, window) in &mut self.windows {
            window.set_drop_marker(None);
        }
        if let Some(source) = drag.and_then(|drag| self.window_mut(drag.source)) {
            source.set_drag_leaving(false);
        }
    }

    /// After windows were dropped: forget them as hovered (telling the rest
    /// whether the cursor is still over another window), and settle a drag
    /// that named one. A drag whose source is gone ends; a drag whose target
    /// is gone loses only the target.
    fn forget_closed_windows(&mut self) {
        let open: Vec<WindowId> = self.windows.iter().map(|(id, _)| *id).collect();
        if self.hovered.is_some_and(|id| !open.contains(&id)) {
            self.hovered = None;
            self.refresh_over_other_window();
        }
        let Some(drag) = self.drag else {
            return;
        };
        if !open.contains(&drag.source) {
            self.clear_drag();
            return;
        }
        if drag
            .target
            .is_some_and(|(target, _)| !open.contains(&target))
        {
            self.apply_target(None);
        }
    }

    /// Tick every window. Returns the earliest wake deadline, or `None` when
    /// there are no windows.
    fn tick_all(&mut self, now: Instant) -> Option<Instant> {
        self.windows
            .iter_mut()
            .map(|(_, window)| window.tick(now))
            .min()
    }

    /// Let every window retitle itself after its active tab, then tell each
    /// window about its siblings (creation order; none when alone).
    fn sync_titles(&mut self) {
        for (_, window) in &mut self.windows {
            window.sync_window_title();
        }
        let titles: Vec<(WindowId, String)> = self
            .windows
            .iter()
            .map(|(id, window)| (*id, window.active_tab_title().to_owned()))
            .collect();
        for (id, window) in &mut self.windows {
            let others = titles
                .iter()
                .filter(|(other, _)| other != id)
                .cloned()
                .collect();
            window.set_other_windows(others);
        }
    }

    /// Give clipboard text to the window holding `tab`. Returns `false` when
    /// no window holds it (the tab closed during the read); the text is
    /// dropped.
    fn deliver_paste(&mut self, tab: TabId, text: &str) -> bool {
        let delivered = self
            .windows
            .iter_mut()
            .any(|(_, window)| window.deliver_paste(tab, text));
        if !delivered {
            tracing::debug!("clipboard text arrived for a tab that has closed; dropping it");
        }
        delivered
    }

    /// Keep `config` and `errors` as the latest, then apply them to every
    /// window.
    fn config_reloaded(&mut self, config: Config, errors: Vec<ConfigError>) {
        self.config = config;
        self.config_errors = errors;
        for (_, window) in &mut self.windows {
            window.config_reloaded(&self.config, self.config_errors.clone());
        }
    }

    /// Keep `err` as the latest errors, then show it in every window.
    fn config_error(&mut self, err: ConfigError) {
        self.config_errors = vec![err.clone()];
        for (_, window) in &mut self.windows {
            window.config_error(err.clone());
        }
    }

    /// Carry out every window's requests, in window order. A "Move to New
    /// Window" cannot finish without the event loop, so it comes back as a
    /// [`PendingMove`] with the tab still in its window.
    fn carry_out_requests(&mut self) -> Vec<PendingMove> {
        let mut moves = Vec::new();
        let mut new_window_moves = Vec::new();
        let mut drops = Vec::new();
        for (id, window) in &mut self.windows {
            for request in window.take_requests() {
                match request {
                    WindowRequest::CloseWindow => self.closing.push(*id),
                    WindowRequest::MoveTabToWindow { tab, target } => {
                        moves.push((tab, *id, target));
                    }
                    WindowRequest::MoveTabToNewWindow(tab) => {
                        new_window_moves.push((tab, *id));
                    }
                    // Carried out once every window's requests are in, so a
                    // target that asked to close in this pass is known.
                    WindowRequest::TabDropped(tab) => drops.push((tab, *id)),
                }
            }
        }
        for (tab, from, to) in moves {
            // A tab moved into a window that is about to close would end with it.
            if self.closing.contains(&to) {
                continue;
            }
            self.transfer(tab, from, to);
        }
        let open_windows = self.windows.len();
        let mut pending: Vec<PendingMove> = new_window_moves
            .into_iter()
            .filter_map(|(tab, from)| {
                let source = self.window_mut(from)?;
                source.can_detach(tab).then(|| PendingMove {
                    tab,
                    from,
                    spec: source.new_window_spec(open_windows),
                })
            })
            .collect();
        for (tab, from) in drops {
            pending.extend(self.carry_out_drop(tab, from, open_windows));
        }
        pending
    }

    /// Carry out the release of a tab dragged off the bar of window `from`:
    /// join the bar it was dropped on, ask for a window under the cursor, or
    /// do nothing. A request that does not name the live drag's tab and
    /// source is ignored and leaves that drag alone; otherwise the drag ends
    /// in every case.
    fn carry_out_drop(
        &mut self,
        tab: TabId,
        from: WindowId,
        open_windows: usize,
    ) -> Option<PendingMove> {
        let Some(drag) = self
            .drag
            .filter(|drag| drag.tab == tab && drag.source == from)
        else {
            tracing::debug!(
                ?tab,
                ?from,
                "a tab drop with no drag behind it; ignoring it"
            );
            return None;
        };
        self.clear_drag();
        match tab_drag::drop_outcome(drag.phase, drag.target, drag.source_tabs) {
            DropOutcome::Join { window, index } => {
                // A tab moved into a window that is about to close would end with it.
                if self.closing.contains(&window) {
                    tracing::debug!(
                        ?tab,
                        ?from,
                        to = ?window,
                        "a tab dropped on a closing window stays where it is"
                    );
                    return None;
                }
                // `transfer_at` logs the move itself at info.
                if self.transfer_at(tab, from, window, Some(index)) {
                    tracing::debug!(?tab, ?from, to = ?window, index, "dropped a tab on another window's bar");
                } else {
                    tracing::debug!(?tab, ?from, to = ?window, "a dropped tab could not move; it stays");
                }
                None
            }
            DropOutcome::NewWindow => {
                let source = self.window(from)?;
                if !source.can_detach(tab) {
                    tracing::debug!(?tab, ?from, "a dropped tab cannot leave its window");
                    return None;
                }
                let position = match (drag.screen, source.frame_offset()) {
                    (Some(screen), Some(frame_offset)) => source.bar_height().map(|bar_h| {
                        tab_drag::dropped_window_position(screen, frame_offset, bar_h)
                    }),
                    _ => None,
                };
                let spec = match position {
                    Some(position) => NewWindowSpec {
                        inner_size: source.inner_size_for_new_window(),
                        position: Some(position),
                    },
                    None => source.new_window_spec(open_windows),
                };
                tracing::info!(
                    ?tab,
                    ?from,
                    "dropped a tab off its bar; opening a window for it"
                );
                Some(PendingMove { tab, from, spec })
            }
            DropOutcome::Stay => {
                tracing::debug!(?tab, ?from, "a dropped tab has nowhere to go; it stays");
                None
            }
        }
    }

    /// Drop every window that asked to close. A separate step from
    /// `carry_out_requests` because a tab on its way to a new window must
    /// leave before its old window closes; dropping a window ends its tabs
    /// and closes the OS window.
    fn close_requested_windows(&mut self) {
        let closing = std::mem::take(&mut self.closing);
        self.windows.retain(|(id, _)| {
            let close = closing.contains(id);
            if close {
                tracing::info!(window = ?id, "closing a window that asked to close");
            }
            !close
        });
        self.forget_closed_windows();
    }

    /// Finish a "Move to New Window" once its OS window was (or was not)
    /// opened. On failure the tab stays where it is.
    fn complete_move(
        &mut self,
        pending: PendingMove,
        opened: anyhow::Result<(WindowId, WindowApp)>,
    ) {
        match opened {
            Ok((id, window)) => {
                self.add_window(id, window);
                self.transfer(pending.tab, pending.from, id);
            }
            Err(e) => {
                tracing::warn!(error = ?e, "could not open a new window; the tab stays where it is");
            }
        }
    }

    /// Move the live tab `tab` from window `from` to the end of window `to`'s
    /// bar; see `transfer_at`.
    fn transfer(&mut self, tab: TabId, from: WindowId, to: WindowId) -> bool {
        self.transfer_at(tab, from, to, None)
    }

    /// Move the live tab `tab` from window `from` to window `to`, at slot
    /// `at` of its bar (the end when `None`), and make it active there.
    /// Returns `false`, with nothing changed, when the windows are the same,
    /// either does not exist, or `from` does not hold the tab. Both windows
    /// are found before the tab leaves the source, and nothing after that can
    /// fail, so a move never drops a tab. A source left empty is closed later
    /// by `close_empty_windows`.
    fn transfer_at(&mut self, tab: TabId, from: WindowId, to: WindowId, at: Option<usize>) -> bool {
        let (Some(from_at), Some(to_at)) = (self.position_of(from), self.position_of(to)) else {
            return false;
        };
        if from_at == to_at {
            return false;
        }
        let Some(session) = self.windows[from_at].1.release_tab(tab) else {
            return false;
        };
        let target = &mut self.windows[to_at].1;
        target.adopt_tab_at(session, at);
        target.focus_window();
        tracing::info!(?tab, ?from, ?to, "moved a tab to another window");
        true
    }

    /// Where the window `id` is in `windows`, or `None` when it is gone.
    fn position_of(&self, id: WindowId) -> Option<usize> {
        self.windows
            .iter()
            .position(|(window_id, _)| *window_id == id)
    }

    /// Drop every window that has no tabs left.
    fn close_empty_windows(&mut self) {
        self.windows.retain(|(id, window)| {
            let empty = window.is_empty();
            if empty {
                tracing::info!(window = ?id, "no tabs remaining; closing the window");
            }
            !empty
        });
        self.forget_closed_windows();
    }

    /// True once a window was opened and none is left.
    fn should_exit(&self) -> bool {
        self.started && self.windows.is_empty()
    }

    /// The one drain point, run after every event: carry out requests, close
    /// empty windows, and exit when none is left.
    fn finish(&mut self, event_loop: &ActiveEventLoop) {
        for pending in self.carry_out_requests() {
            let opened = build_window(
                event_loop,
                &self.config_path,
                self.clipboard_reader.clone(),
                &pending.spec,
            );
            self.complete_move(pending, opened);
        }
        self.close_requested_windows();
        self.close_empty_windows();
        if self.should_exit() {
            event_loop.exit();
        }
    }
}

impl ApplicationHandler<AppUserEvent> for WindowSet {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.started {
            // resumed can fire more than once on some platforms (e.g. when the
            // app comes back from suspended). We only construct the first
            // window the first time.
            return;
        }
        let spec = NewWindowSpec {
            inner_size: winit::dpi::LogicalSize::new(960, 600).into(),
            position: None,
        };
        let (id, window) = match build_window(
            event_loop,
            &self.config_path,
            self.clipboard_reader.clone(),
            &spec,
        ) {
            Ok(built) => built,
            Err(e) => {
                tracing::error!(error = ?e, "failed to open the first window");
                event_loop.exit();
                return;
            }
        };
        // Applies the config before the first tab spawns, so the tab
        // inherits the configured defaults.
        self.add_window(id, window);

        // Start the file watcher.
        if let Some(proxy) = self.watcher_proxy.take() {
            let path = self.config_path.clone();
            if let Err(e) = crate::config::watcher::spawn(path, proxy) {
                tracing::warn!(error = %e, "config watcher failed to start");
            }
        }

        let Some(window) = self.window_mut(id) else {
            return;
        };
        if let Err(e) = window.spawn_first_tab() {
            tracing::error!(error = ?e, "failed to spawn first tab");
            event_loop.exit();
            return;
        }

        // Resize the freshly-spawned PTY to match the actual window size.
        // `spawn` defaults to 80×24, which is wrong if the user opened a larger
        // window. Some compositors don't fire `WindowEvent::Resized` on initial
        // show, so we don't rely on that to correct the size.
        window.resize_all_to_window();
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        self.handle_event(id, event);
        self.finish(event_loop);
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let wake = self.tick_all(Instant::now());
        self.sync_titles();
        self.finish(event_loop);
        if let Some(wake) = wake {
            event_loop.set_control_flow(ControlFlow::WaitUntil(wake));
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: AppUserEvent) {
        match event {
            AppUserEvent::ClipboardText { tab, text } => {
                self.deliver_paste(tab, &text);
            }
            AppUserEvent::ConfigReloaded { config, errors } => {
                tracing::info!(error_count = errors.len(), "config reloaded");
                self.config_reloaded(*config, errors);
            }
            AppUserEvent::ConfigError(err) => {
                tracing::warn!(?err, "config error");
                self.config_error(err);
            }
        }
        self.finish(event_loop);
    }
}

/// Open an OS window (title "vibeflow", the embedded icon, `spec`'s size and
/// position), build its renderer, and return a [`WindowApp`] attached to both.
fn build_window(
    event_loop: &ActiveEventLoop,
    config_path: &Path,
    clipboard_reader: Option<ClipboardReader>,
    spec: &NewWindowSpec,
) -> anyhow::Result<(WindowId, WindowApp)> {
    let icon = crate::icon::load_icon();
    if icon.is_none() {
        tracing::warn!("embedded window icon failed to decode; falling back to OS default");
    }
    let mut window_attrs = Window::default_attributes()
        .with_title("vibeflow")
        .with_inner_size(spec.inner_size)
        .with_window_icon(icon);
    if let Some(position) = spec.position {
        window_attrs = window_attrs.with_position(position);
    }
    let window = Arc::new(
        event_loop
            .create_window(window_attrs)
            .context("failed to create window")?,
    );
    let renderer = Renderer::new(window.clone()).context("failed to initialise renderer")?;
    let mut app = WindowApp::new(config_path.to_path_buf(), clipboard_reader);
    app.attach(window.clone(), renderer);
    Ok((window.id(), app))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(n: u64) -> WindowId {
        WindowId::from(n)
    }

    /// One window per `(id, tab count)`.
    fn set_with(spec: &[(u64, usize)]) -> WindowSet {
        let mut set = WindowSet::new_for_test();
        for &(id, tabs) in spec {
            set.add_window(win(id), WindowApp::new_for_test_with_tabs(tabs));
        }
        set
    }

    /// The event-loop-free part of `finish`.
    fn settle(set: &mut WindowSet) -> bool {
        set.carry_out_requests();
        set.close_requested_windows();
        set.close_empty_windows();
        set.should_exit()
    }

    #[test]
    fn an_event_for_an_unknown_window_is_ignored() {
        let mut set = set_with(&[(1, 1)]);
        set.dispatch_window_event(win(9), WindowEvent::CloseRequested);
        assert!(!settle(&mut set));
        assert_eq!(set.window_ids(), vec![win(1)]);
    }

    #[test]
    fn closing_one_of_two_windows_keeps_the_other() {
        let mut set = set_with(&[(1, 1), (2, 1)]);
        set.window_mut(win(1))
            .unwrap()
            .request(WindowRequest::CloseWindow);
        assert!(!settle(&mut set));
        assert_eq!(set.window_ids(), vec![win(2)]);
    }

    #[test]
    fn closing_the_last_window_means_exit() {
        let mut set = set_with(&[(1, 1)]);
        set.window_mut(win(1))
            .unwrap()
            .request(WindowRequest::CloseWindow);
        assert!(settle(&mut set));
    }

    #[test]
    fn an_empty_set_before_the_first_window_does_not_exit() {
        let mut set = WindowSet::new_for_test();
        assert!(!settle(&mut set));
    }

    #[test]
    fn a_window_with_no_tabs_is_closed() {
        let mut set = set_with(&[(1, 0), (2, 1)]);
        assert!(!settle(&mut set));
        assert_eq!(set.window_ids(), vec![win(2)]);
    }

    #[test]
    fn a_paste_goes_to_the_window_holding_the_tab() {
        let mut set = set_with(&[(1, 1), (2, 1)]);
        let tab = set.window_mut(win(2)).unwrap().app().tabs()[0].id();
        assert!(set.deliver_paste(tab, "x"));
        assert!(
            !set.deliver_paste(TabId(u64::MAX), "x"),
            "no window holds it: dropped"
        );
    }

    #[test]
    fn config_error_reaches_every_window_and_later_ones() {
        let mut set = set_with(&[(1, 1), (2, 1)]);
        set.config_error(ConfigError::IoError("boom".to_owned()));
        assert!(set.window_mut(win(1)).unwrap().error_banner_visible());
        assert!(set.window_mut(win(2)).unwrap().error_banner_visible());
        set.add_window(win(3), WindowApp::new_for_test_with_tabs(1));
        assert!(set.window_mut(win(3)).unwrap().error_banner_visible());
    }

    #[test]
    fn a_clean_reload_clears_the_banner_everywhere() {
        let mut set = set_with(&[(1, 1), (2, 1)]);
        set.config_error(ConfigError::IoError("boom".to_owned()));
        set.config_reloaded(Config::default_values(), vec![]);
        assert!(!set.window_mut(win(1)).unwrap().error_banner_visible());
        assert!(!set.window_mut(win(2)).unwrap().error_banner_visible());
    }

    #[test]
    fn tick_all_on_an_empty_set_is_none() {
        assert!(WindowSet::new_for_test().tick_all(Instant::now()).is_none());
    }

    #[test]
    fn tick_all_returns_the_earlier_of_two_deadlines() {
        use std::time::Duration;
        // No tabs and no OS window, so each deadline is the last paint
        // request + 500 ms and ticking changes nothing. The earlier deadline
        // belongs to the second window, so "the first window's" would fail.
        let now = Instant::now();
        let mut set = set_with(&[(1, 0), (2, 0)]);
        set.window_mut(win(1))
            .unwrap()
            .set_last_redraw_request_for_test(now + Duration::from_millis(200));
        set.window_mut(win(2))
            .unwrap()
            .set_last_redraw_request_for_test(now);
        assert_eq!(
            set.window_mut(win(1)).unwrap().tick(now),
            now + Duration::from_millis(700)
        );
        assert_eq!(
            set.window_mut(win(2)).unwrap().tick(now),
            now + Duration::from_millis(500)
        );
        assert_eq!(set.tick_all(now), Some(now + Duration::from_millis(500)));
    }

    #[test]
    fn the_loaded_config_reaches_a_window_added_later() {
        let mut set = WindowSet::new_for_test();
        let mut config = Config::default_values();
        config.ui.confirm_on_close = false;
        set.config_reloaded(config, vec![]);
        set.add_window(win(1), WindowApp::new_for_test_with_tabs(2));
        set.dispatch_window_event(win(1), WindowEvent::CloseRequested);
        let window = set.window_mut(win(1)).unwrap();
        assert!(window.confirm_close().is_none(), "no dialog");
        assert_eq!(window.take_requests(), vec![WindowRequest::CloseWindow]);
    }

    fn first_tab(set: &mut WindowSet, id: u64) -> TabId {
        set.window_mut(win(id)).unwrap().app().tabs()[0].id()
    }

    fn tab_count(set: &mut WindowSet, id: u64) -> usize {
        set.window_mut(win(id)).unwrap().app().tabs().len()
    }

    #[test]
    fn transfer_moves_the_tab_keeps_its_id_and_activates_it() {
        let mut set = set_with(&[(1, 2), (2, 1)]);
        let tab = first_tab(&mut set, 1);
        assert!(set.transfer(tab, win(1), win(2)));
        assert_eq!(tab_count(&mut set, 1), 1);
        let target = set.window_mut(win(2)).unwrap().app();
        assert_eq!(target.tabs().len(), 2);
        assert_eq!(target.tabs()[1].id(), tab, "appended at the end");
        assert_eq!(target.active(), 1);
    }

    #[test]
    fn transfer_to_a_missing_window_leaves_the_tab_in_place() {
        let mut set = set_with(&[(1, 2)]);
        let tab = first_tab(&mut set, 1);
        assert!(!set.transfer(tab, win(1), win(7)));
        assert_eq!(set.window_mut(win(1)).unwrap().app().index_of(tab), Some(0));
    }

    #[test]
    fn transfer_of_an_unknown_tab_is_a_no_op() {
        let mut set = set_with(&[(1, 2), (2, 1)]);
        assert!(!set.transfer(TabId(u64::MAX), win(1), win(2)));
        assert_eq!((tab_count(&mut set, 1), tab_count(&mut set, 2)), (2, 1));
    }

    #[test]
    fn transfer_to_the_same_window_is_a_no_op() {
        let mut set = set_with(&[(1, 2)]);
        let tab = first_tab(&mut set, 1);
        assert!(!set.transfer(tab, win(1), win(1)));
        assert_eq!(tab_count(&mut set, 1), 2);
    }

    #[test]
    fn moving_the_last_tab_out_closes_the_source_but_not_the_process() {
        let mut set = set_with(&[(1, 1), (2, 1)]);
        let tab = first_tab(&mut set, 1);
        set.window_mut(win(1))
            .unwrap()
            .request(WindowRequest::MoveTabToWindow {
                tab,
                target: win(2),
            });
        assert!(!settle(&mut set));
        assert_eq!(set.window_ids(), vec![win(2)]);
        assert_eq!(tab_count(&mut set, 2), 2);
    }

    #[test]
    fn a_paste_follows_a_moved_tab() {
        let mut set = set_with(&[(1, 2), (2, 1)]);
        let tab = first_tab(&mut set, 1);
        assert!(set.transfer(tab, win(1), win(2)));
        assert!(set.deliver_paste(tab, "x"));
        assert!(!set.window_mut(win(1)).unwrap().deliver_paste(tab, "x"));
    }

    #[test]
    fn a_move_into_a_closing_window_leaves_the_tab_in_its_source() {
        let mut set = set_with(&[(1, 2), (2, 1)]);
        let tab = first_tab(&mut set, 1);
        set.window_mut(win(1))
            .unwrap()
            .request(WindowRequest::MoveTabToWindow {
                tab,
                target: win(2),
            });
        set.window_mut(win(2))
            .unwrap()
            .request(WindowRequest::CloseWindow);
        assert!(!settle(&mut set));
        assert_eq!(set.window_ids(), vec![win(1)]);
        assert_eq!(set.window_mut(win(1)).unwrap().app().index_of(tab), Some(0));
        assert_eq!(tab_count(&mut set, 1), 2);
    }

    #[test]
    fn a_move_out_of_a_closing_window_still_happens() {
        let mut set = set_with(&[(1, 2), (2, 1)]);
        let tab = first_tab(&mut set, 1);
        let source = set.window_mut(win(1)).unwrap();
        source.request(WindowRequest::MoveTabToWindow {
            tab,
            target: win(2),
        });
        source.request(WindowRequest::CloseWindow);
        assert!(!settle(&mut set));
        assert_eq!(set.window_ids(), vec![win(2)]);
        assert_eq!(tab_count(&mut set, 2), 2);
        assert!(set
            .window_mut(win(2))
            .unwrap()
            .app()
            .index_of(tab)
            .is_some());
    }

    fn name(set: &mut WindowSet, id: u64, title: &str) {
        set.window_mut(win(id)).unwrap().app_mut().tabs_mut()[0].set_title(title.to_owned());
    }

    #[test]
    fn each_window_learns_the_others_in_creation_order() {
        let mut set = set_with(&[(1, 1), (2, 1), (3, 1)]);
        name(&mut set, 1, "a");
        name(&mut set, 2, "b");
        name(&mut set, 3, "c");
        set.sync_titles();
        assert_eq!(
            set.window_mut(win(2)).unwrap().other_windows(),
            &[(win(1), "a".to_owned()), (win(3), "c".to_owned())]
        );
    }

    #[test]
    fn a_single_window_has_no_others() {
        let mut set = set_with(&[(1, 1)]);
        set.sync_titles();
        assert!(set.window_mut(win(1)).unwrap().other_windows().is_empty());
    }

    fn pending_move(set: &mut WindowSet, id: u64) -> (TabId, Vec<PendingMove>) {
        let tab = first_tab(set, id);
        set.window_mut(win(id))
            .unwrap()
            .request(WindowRequest::MoveTabToNewWindow(tab));
        (tab, set.carry_out_requests())
    }

    #[test]
    fn move_to_new_window_waits_for_the_window_before_taking_the_tab() {
        let mut set = set_with(&[(1, 2)]);
        let (tab, pending) = pending_move(&mut set, 1);
        assert_eq!(pending.len(), 1);
        assert_eq!((pending[0].tab, pending[0].from), (tab, win(1)));
        assert_eq!(tab_count(&mut set, 1), 2, "not taken yet");
    }

    #[test]
    fn moving_the_only_tab_to_a_new_window_is_dropped() {
        let mut set = set_with(&[(1, 1)]);
        let (_, pending) = pending_move(&mut set, 1);
        assert!(pending.is_empty());
    }

    #[test]
    fn a_completed_move_puts_the_tab_in_the_new_window() {
        let mut set = set_with(&[(1, 2)]);
        let (tab, mut pending) = pending_move(&mut set, 1);
        set.complete_move(pending.remove(0), Ok((win(2), WindowApp::new_for_test())));
        assert!(!settle(&mut set));
        assert_eq!(set.window_ids(), vec![win(1), win(2)]);
        assert_eq!(set.window_mut(win(2)).unwrap().app().index_of(tab), Some(0));
        assert_eq!(tab_count(&mut set, 1), 1);
    }

    #[test]
    fn a_failed_window_build_leaves_the_tab_in_place() {
        let mut set = set_with(&[(1, 2)]);
        let (tab, mut pending) = pending_move(&mut set, 1);
        set.complete_move(pending.remove(0), Err(anyhow::anyhow!("no gpu")));
        assert!(!settle(&mut set));
        assert_eq!(set.window_ids(), vec![win(1)]);
        assert_eq!(set.window_mut(win(1)).unwrap().app().index_of(tab), Some(0));
    }

    #[test]
    fn a_move_to_a_new_window_out_of_a_closing_window_still_happens() {
        let mut set = set_with(&[(1, 2)]);
        let tab = first_tab(&mut set, 1);
        let source = set.window_mut(win(1)).unwrap();
        source.request(WindowRequest::MoveTabToNewWindow(tab));
        source.request(WindowRequest::CloseWindow);
        let mut pending = set.carry_out_requests();
        assert_eq!(pending.len(), 1);
        assert_eq!(set.window_ids(), vec![win(1)], "not closed yet");
        set.complete_move(pending.remove(0), Ok((win(2), WindowApp::new_for_test())));
        set.close_requested_windows();
        set.close_empty_windows();
        assert_eq!(set.window_ids(), vec![win(2)]);
        assert_eq!(set.window_mut(win(2)).unwrap().app().index_of(tab), Some(0));
        assert!(!set.should_exit());
    }

    #[test]
    fn a_closing_window_whose_new_window_fails_to_open_still_closes() {
        let mut set = set_with(&[(1, 2)]);
        let tab = first_tab(&mut set, 1);
        let source = set.window_mut(win(1)).unwrap();
        source.request(WindowRequest::MoveTabToNewWindow(tab));
        source.request(WindowRequest::CloseWindow);
        let mut pending = set.carry_out_requests();
        set.complete_move(pending.remove(0), Err(anyhow::anyhow!("no gpu")));
        set.close_requested_windows();
        set.close_empty_windows();
        assert!(set.window_ids().is_empty());
        assert!(set.should_exit());
    }

    // ---- stage 2: a tab dragged between windows ----

    use crate::render::tabs::tab_bar_height_px;
    use crate::tab_drag::dropped_window_position;
    use winit::event::DeviceId;

    /// The tab bar's height at the test cell height of 20 px.
    fn h() -> i32 {
        tab_bar_height_px(20) as i32
    }

    /// Give window `id` test geometry: inner top-left at `origin`, 800 px
    /// wide, 20 px cells, and a (5, 29) frame offset.
    fn place(set: &mut WindowSet, id: u64, origin: (i32, i32)) {
        let window = set.window_mut(win(id)).unwrap();
        window.set_geometry_for_test(origin, 800, 20);
        window.set_frame_offset_for_test((5, 29));
    }

    /// Press tab 0 of window `id`, move the cursor to window position
    /// `local`, and let the top layer read the drag.
    fn drag_off(set: &mut WindowSet, id: u64, local: (i32, i32)) {
        let window = set.window_mut(win(id)).unwrap();
        window.press_tab_for_test(0);
        window.move_cursor_for_test(local);
        set.update_drag(win(id));
    }

    /// Move window `id`'s cursor (already dragging) to `local`, then let the
    /// top layer read the drag.
    fn drag_to(set: &mut WindowSet, id: u64, local: (i32, i32)) {
        set.window_mut(win(id)).unwrap().move_cursor_for_test(local);
        set.update_drag(win(id));
    }

    fn enter(set: &mut WindowSet, id: u64) {
        set.handle_event(
            win(id),
            WindowEvent::CursorEntered {
                device_id: DeviceId::dummy(),
            },
        );
    }

    fn leave(set: &mut WindowSet, id: u64) {
        set.handle_event(
            win(id),
            WindowEvent::CursorLeft {
                device_id: DeviceId::dummy(),
            },
        );
    }

    /// Windows 1 and 2 with the given tab counts, placed at (0, 0) and
    /// (1000, 0).
    fn two_placed(tabs_1: usize, tabs_2: usize) -> WindowSet {
        let mut set = set_with(&[(1, tabs_1), (2, tabs_2)]);
        place(&mut set, 1, (0, 0));
        place(&mut set, 2, (1000, 0));
        set
    }

    fn marker(set: &mut WindowSet, id: u64) -> Option<usize> {
        set.window_mut(win(id)).unwrap().drop_marker()
    }

    fn leaving(set: &mut WindowSet, id: u64) -> bool {
        set.window_mut(win(id)).unwrap().drag_leaving()
    }

    fn release(set: &mut WindowSet, id: u64) {
        set.window_mut(win(id)).unwrap().release_left_for_test();
    }

    #[test]
    fn hovering_is_tracked_by_enter_and_leave() {
        let mut set = set_with(&[(1, 1), (2, 1)]);
        enter(&mut set, 2);
        assert_eq!(set.window_under_cursor(win(1)), Some(win(2)));
        assert_eq!(
            set.window_under_cursor(win(2)),
            None,
            "a window is never under itself"
        );
        leave(&mut set, 2);
        assert_eq!(set.window_under_cursor(win(1)), None);
    }

    #[test]
    fn entering_a_window_replaces_the_hovered_one() {
        let mut set = set_with(&[(1, 1), (2, 1)]);
        enter(&mut set, 2);
        assert!(set.window_mut(win(1)).unwrap().over_other_window());
        enter(&mut set, 1); // no leave from window 2 ever arrives
        assert_eq!(set.window_under_cursor(win(1)), None);
        assert!(!set.window_mut(win(1)).unwrap().over_other_window());
    }

    #[test]
    fn a_stale_hover_does_not_turn_a_click_into_a_detach() {
        let mut set = two_placed(2, 1);
        enter(&mut set, 2); // and never its leave
        enter(&mut set, 1);
        // `press_tab_for_test` presses the centre of tab 0's body; one pixel
        // to the right of it.
        let body = crate::render::tabs::TabBarLayout::compute(800, 20, 2).tabs[0].body;
        let centre = ((body.x + body.w / 2) as i32, (body.y + body.h / 2) as i32);
        drag_off(&mut set, 1, (centre.0 + 1, centre.1));
        assert!(set.window_mut(win(1)).unwrap().drag_report().is_none());
        assert!(set.drag.is_none(), "the drag never started");
        release(&mut set, 1);
        assert!(set.carry_out_requests().is_empty(), "no PendingMove");
        assert!(!settle(&mut set));
        assert_eq!((tab_count(&mut set, 1), tab_count(&mut set, 2)), (2, 1));
    }

    #[test]
    fn a_leave_from_another_window_does_not_clear_the_hover() {
        let mut set = set_with(&[(1, 1), (2, 1)]);
        enter(&mut set, 2);
        leave(&mut set, 1);
        assert_eq!(set.window_under_cursor(win(1)), Some(win(2)));
    }

    #[test]
    fn a_drag_over_another_bar_sets_its_marker_and_dims_the_source() {
        let mut set = two_placed(2, 1);
        enter(&mut set, 2);
        drag_off(&mut set, 1, (1010, 10));
        assert_eq!(marker(&mut set, 2), Some(0));
        assert!(leaving(&mut set, 1));
    }

    #[test]
    fn geometry_alone_is_not_enough() {
        let mut set = two_placed(2, 1);
        drag_off(&mut set, 1, (1010, 10));
        assert_eq!(marker(&mut set, 1), None);
        assert_eq!(marker(&mut set, 2), None);
        assert!(leaving(&mut set, 1), "two tabs: a release opens a window");
    }

    #[test]
    fn hover_alone_is_not_enough() {
        let mut set = two_placed(2, 1);
        enter(&mut set, 2);
        drag_off(&mut set, 1, (1010, 300));
        assert_eq!(marker(&mut set, 1), None);
        assert_eq!(marker(&mut set, 2), None);
    }

    #[test]
    fn the_marker_is_cleared_when_the_cursor_leaves_the_bar() {
        let mut set = two_placed(2, 1);
        enter(&mut set, 2);
        drag_off(&mut set, 1, (1010, 10));
        assert_eq!(marker(&mut set, 2), Some(0));
        leave(&mut set, 2);
        assert_eq!(marker(&mut set, 2), None);
    }

    #[test]
    fn the_marker_follows_the_gap() {
        let mut set = two_placed(2, 3);
        enter(&mut set, 2);
        drag_off(&mut set, 1, (1010, 10));
        assert_eq!(marker(&mut set, 2), Some(0));
        drag_to(&mut set, 1, (1450, 10));
        assert_eq!(marker(&mut set, 2), Some(2));
        drag_to(&mut set, 1, (1760, 10));
        assert_eq!(marker(&mut set, 2), Some(3), "past the last tab");
    }

    #[test]
    fn a_drop_on_a_bar_joins_at_the_marker_and_activates() {
        let mut set = two_placed(2, 2);
        let tab = first_tab(&mut set, 1);
        enter(&mut set, 2);
        drag_off(&mut set, 1, (1200, 10));
        assert_eq!(marker(&mut set, 2), Some(1));
        release(&mut set, 1);
        assert!(!settle(&mut set));
        assert_eq!((tab_count(&mut set, 1), tab_count(&mut set, 2)), (1, 3));
        let target = set.window_mut(win(2)).unwrap().app();
        assert_eq!(target.index_of(tab), Some(1));
        assert_eq!(target.active(), 1);
        assert_eq!(marker(&mut set, 2), None);
        assert!(!leaving(&mut set, 1));
        assert!(set.drag.is_none());
    }

    #[test]
    fn dropping_a_windows_only_tab_on_a_bar_closes_the_emptied_window() {
        let mut set = two_placed(1, 1);
        enter(&mut set, 2);
        drag_off(&mut set, 1, (1010, 10));
        assert_eq!(marker(&mut set, 2), Some(0));
        release(&mut set, 1);
        assert!(!settle(&mut set));
        assert_eq!(set.window_ids(), vec![win(2)]);
        assert!(!set.should_exit());
    }

    #[test]
    fn a_drop_on_nothing_asks_for_a_window_under_the_cursor() {
        let mut set = set_with(&[(1, 2)]);
        place(&mut set, 1, (0, 0));
        let tab = first_tab(&mut set, 1);
        drag_off(&mut set, 1, (300, 400));
        release(&mut set, 1);
        let pending = set.carry_out_requests();
        assert_eq!(pending.len(), 1);
        assert_eq!((pending[0].tab, pending[0].from), (tab, win(1)));
        assert_eq!(
            pending[0].spec.position,
            Some(dropped_window_position((300, 400), (5, 29), h()))
        );
        assert_eq!(tab_count(&mut set, 1), 2);
        assert_eq!(set.window_mut(win(1)).unwrap().app().index_of(tab), Some(0));
    }

    #[test]
    fn a_lone_tab_dropped_on_nothing_changes_nothing() {
        let mut set = set_with(&[(1, 1)]);
        place(&mut set, 1, (0, 0));
        drag_off(&mut set, 1, (300, 400));
        release(&mut set, 1);
        assert!(set.carry_out_requests().is_empty(), "no PendingMove");
        assert!(!settle(&mut set));
        assert_eq!(set.window_ids(), vec![win(1)]);
        assert_eq!(tab_count(&mut set, 1), 1);
    }

    #[test]
    fn a_target_that_closes_mid_drag_clears_the_drag() {
        let mut set = two_placed(2, 2);
        let tab = first_tab(&mut set, 1);
        enter(&mut set, 2);
        drag_off(&mut set, 1, (1200, 10));
        assert_eq!(marker(&mut set, 2), Some(1));
        set.window_mut(win(2))
            .unwrap()
            .request(WindowRequest::CloseWindow);
        assert!(!settle(&mut set));
        assert_eq!(set.window_ids(), vec![win(1)]);
        assert!(set.drag.is_some_and(|drag| drag.target.is_none()));
        release(&mut set, 1);
        let pending = set.carry_out_requests();
        assert_eq!(pending.len(), 1, "a new window, not a join");
        assert_eq!(pending[0].tab, tab);
    }

    #[test]
    fn a_source_that_closes_mid_drag_clears_everything() {
        let mut set = two_placed(2, 2);
        enter(&mut set, 2);
        drag_off(&mut set, 1, (1200, 10));
        assert_eq!(marker(&mut set, 2), Some(1));
        set.window_mut(win(1))
            .unwrap()
            .request(WindowRequest::CloseWindow);
        assert!(!settle(&mut set));
        assert_eq!(marker(&mut set, 2), None);
        assert!(set.drag.is_none());
    }

    #[test]
    fn ending_the_drag_clears_marker_and_dim() {
        let mut set = two_placed(2, 2);
        enter(&mut set, 2);
        drag_off(&mut set, 1, (1200, 10));
        assert_eq!(marker(&mut set, 2), Some(1));
        assert!(set.window_mut(win(1)).unwrap().press_escape_for_test());
        set.update_drag(win(1));
        assert_eq!(marker(&mut set, 2), None);
        assert!(!leaving(&mut set, 1));
        assert!(set.drag.is_none());
    }

    #[test]
    fn a_drop_into_a_closing_window_leaves_the_tab_in_its_source() {
        let mut set = two_placed(2, 1);
        let tab = first_tab(&mut set, 1);
        enter(&mut set, 2);
        drag_off(&mut set, 1, (1010, 10));
        assert_eq!(marker(&mut set, 2), Some(0));
        set.window_mut(win(2))
            .unwrap()
            .request(WindowRequest::CloseWindow);
        release(&mut set, 1);
        assert!(!settle(&mut set));
        assert_eq!(set.window_ids(), vec![win(1)]);
        assert_eq!(tab_count(&mut set, 1), 2);
        assert!(set
            .window_mut(win(1))
            .unwrap()
            .app()
            .index_of(tab)
            .is_some());
    }

    #[test]
    fn the_release_keeps_the_target_until_the_drop_is_carried_out() {
        let mut set = two_placed(2, 2);
        let tab = first_tab(&mut set, 1);
        enter(&mut set, 2);
        drag_off(&mut set, 1, (1200, 10));
        assert_eq!(marker(&mut set, 2), Some(1));
        release(&mut set, 1);
        set.update_drag(win(1));
        assert!(set
            .drag
            .is_some_and(|drag| drag.target == Some((win(2), 1))));
        assert!(!settle(&mut set));
        assert_eq!(set.window_mut(win(2)).unwrap().app().index_of(tab), Some(1));
    }

    #[test]
    fn a_closing_window_is_never_a_target() {
        let mut set = two_placed(2, 1);
        enter(&mut set, 2);
        set.closing.push(win(2));
        drag_off(&mut set, 1, (1010, 10));
        assert_eq!(marker(&mut set, 2), None);
    }

    fn phase(set: &mut WindowSet, id: u64) -> Option<DragPhase> {
        set.window_mut(win(id))
            .unwrap()
            .drag_report()
            .map(|report| report.phase)
    }

    /// Window 1 at (0, 0) with two tabs; window 2 one tab, at (32, 32) as a
    /// "Move to New Window" places it, so its bar (screen y 32..80) lies
    /// inside window 1's hysteresis zone. The cursor is over window 2.
    fn cascaded() -> WindowSet {
        let mut set = set_with(&[(1, 2), (2, 1)]);
        place(&mut set, 1, (0, 0));
        place(&mut set, 2, (32, 32));
        enter(&mut set, 2);
        set
    }

    #[test]
    fn a_bar_inside_the_sources_hysteresis_zone_is_a_target() {
        let mut set = cascaded();
        let tab = first_tab(&mut set, 1);
        drag_off(&mut set, 1, (100, 50));
        assert_eq!(phase(&mut set, 1), Some(DragPhase::OffBar));
        assert_eq!(marker(&mut set, 2), Some(0));
        release(&mut set, 1);
        assert!(!settle(&mut set));
        assert_eq!(set.window_mut(win(2)).unwrap().app().index_of(tab), Some(0));
        assert_eq!((tab_count(&mut set, 1), tab_count(&mut set, 2)), (1, 2));
    }

    #[test]
    fn leaving_the_other_window_restores_the_geometry_rule() {
        let mut set = cascaded();
        drag_off(&mut set, 1, (100, 50));
        assert_eq!(phase(&mut set, 1), Some(DragPhase::OffBar));
        leave(&mut set, 2);
        drag_to(&mut set, 1, (100, 40));
        assert_eq!(phase(&mut set, 1), Some(DragPhase::InBar));
    }

    #[test]
    fn a_closed_window_no_longer_holds_a_drag_off_the_bar() {
        let mut set = cascaded();
        drag_off(&mut set, 1, (100, 50));
        assert_eq!(phase(&mut set, 1), Some(DragPhase::OffBar));
        set.window_mut(win(2))
            .unwrap()
            .request(WindowRequest::CloseWindow);
        assert!(!settle(&mut set));
        drag_to(&mut set, 1, (100, 40));
        assert_eq!(phase(&mut set, 1), Some(DragPhase::InBar));
    }

    #[test]
    fn a_drop_request_for_another_tab_leaves_the_live_drag() {
        let mut set = two_placed(2, 2);
        let other = set.window_mut(win(1)).unwrap().app().tabs()[1].id();
        enter(&mut set, 2);
        drag_off(&mut set, 1, (1200, 10));
        assert_eq!(marker(&mut set, 2), Some(1));
        set.window_mut(win(1))
            .unwrap()
            .request(WindowRequest::TabDropped(other));
        assert!(set.carry_out_requests().is_empty());
        assert!(set.drag.is_some());
        assert_eq!(marker(&mut set, 2), Some(1));
        assert!(leaving(&mut set, 1));
        assert_eq!((tab_count(&mut set, 1), tab_count(&mut set, 2)), (2, 2));
    }

    #[test]
    fn a_stray_drop_request_does_nothing() {
        let mut set = set_with(&[(1, 2), (2, 1)]);
        let tab = first_tab(&mut set, 1);
        set.window_mut(win(1))
            .unwrap()
            .request(WindowRequest::TabDropped(tab));
        assert!(set.carry_out_requests().is_empty());
        assert_eq!((tab_count(&mut set, 1), tab_count(&mut set, 2)), (2, 1));
        assert_eq!(set.window_mut(win(1)).unwrap().app().index_of(tab), Some(0));
    }
}
