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
use crate::window::{NewWindowSpec, WindowApp, WindowRequest};

/// A "Move to New Window" that is waiting for its OS window.
struct PendingMove {
    tab: TabId,
    from: WindowId,
    spec: NewWindowSpec,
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
        }
    }

    /// Apply the latest config and errors to `window`, then keep it.
    fn add_window(&mut self, id: WindowId, mut window: WindowApp) {
        window.config_reloaded(&self.config, self.config_errors.clone());
        self.windows.push((id, window));
        self.started = true;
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
                    WindowRequest::TabDropped(_) => {
                        // Carried out in the next task.
                    }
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
        let pending = new_window_moves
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
        pending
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

    /// Move the live tab `tab` from window `from` to window `to`. Returns
    /// `false`, with nothing changed, when the windows are the same, either
    /// does not exist, or `from` does not hold the tab. Both windows are
    /// found before the tab leaves the source, and nothing after that can
    /// fail, so a move never drops a tab. A source left empty is closed later
    /// by `close_empty_windows`.
    fn transfer(&mut self, tab: TabId, from: WindowId, to: WindowId) -> bool {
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
        target.adopt_tab(session);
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
        self.dispatch_window_event(id, event);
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
}
