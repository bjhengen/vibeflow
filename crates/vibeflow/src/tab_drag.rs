//! Pure model of a two-phase tab drag: no windows, no GPU, no event loop.

use crate::render::tabs::TabBarLayout;
use crate::session::TabId;
use winit::dpi::PhysicalPosition;
use winit::window::WindowId;

/// Horizontal travel, in physical pixels, before a press becomes a drag.
/// Measured between the rounded cursor x at the press and now.
pub const TAB_DRAG_THRESHOLD_PX: i32 = 4;

/// How far, in physical pixels, a window opened by a drop puts the cursor
/// into its first tab from the tab's left edge.
const DROP_GRAB_OFFSET_X_PX: i32 = 40;

/// Where a drag is: not yet started, moving along the bar, or pulled off it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragPhase {
    /// Pressed on a tab but not moved far enough to count as a drag.
    Armed,
    /// Dragging inside the tab bar's band: the tab order follows the cursor.
    InBar,
    /// Pulled off the bar: the order is frozen and a release may move the tab.
    OffBar,
}

/// The source window's size as the drag needs it, in physical pixels.
#[derive(Debug, Clone, Copy)]
pub struct DragGeometry {
    /// Height of the tab bar.
    pub bar_h: i32,
    /// Width of the window.
    pub win_w: i32,
}

/// What one cursor event changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DragStep {
    /// The drag crossed from `Armed` to a started phase in this event.
    pub started_now: bool,
    /// The tab moved from the first slot to the second.
    pub moved: Option<(usize, usize)>,
    /// The phase differs from what it was before the event.
    pub phase_changed: bool,
}

/// One tab drag in progress. Names its tab by `TabId`, never by index.
#[derive(Debug, Clone, Copy)]
pub struct TabDrag {
    tab: TabId,
    press_x: i32,
    tabs_len: usize,
    phase: DragPhase,
    cross_window: bool,
}

impl TabDrag {
    /// Arms a drag on `tab`, pressed at window x `press_x`, with `tabs_len`
    /// tabs in the window. `cross_window` allows the `OffBar` phase.
    #[must_use]
    pub fn new(tab: TabId, press_x: i32, tabs_len: usize, cross_window: bool) -> Self {
        Self {
            tab,
            press_x,
            tabs_len,
            phase: DragPhase::Armed,
            cross_window,
        }
    }

    /// The tab being dragged.
    #[must_use]
    pub fn tab(&self) -> TabId {
        self.tab
    }

    /// The current phase.
    #[must_use]
    pub fn phase(&self) -> DragPhase {
        self.phase
    }

    /// True in `InBar` and `OffBar`.
    #[must_use]
    pub fn started(&self) -> bool {
        self.phase != DragPhase::Armed
    }

    /// True when the tab list changed under the drag. `current_idx` is
    /// `App::index_of(self.tab())`.
    #[must_use]
    pub fn invalidated_by(&self, current_idx: Option<usize>, current_len: usize) -> bool {
        current_idx.is_none() || current_len != self.tabs_len
    }

    /// Feeds one cursor position (window-local, may be negative). `current_idx`
    /// is the tab's slot now; `slot` is `TabBarLayout::slot_at_x` of the
    /// cursor x clamped to 0. `over_other_window` is true while the cursor is
    /// over another vibeflow window.
    ///
    /// The phase rules, all only with `cross_window`:
    /// - Off the bar is entered (from `Armed` too, which starts the drag)
    ///   when the cursor is more than one bar height above the bar, more
    ///   than one bar height below its bottom edge (`y >= 2 * bar_h`), or
    ///   more than one bar height past the window's left or right edge; or
    ///   at once, wherever it is, while it is over another window.
    /// - Off the bar is left when the cursor is back in the bar's band, but
    ///   never while it is over another window.
    pub fn on_cursor(
        &mut self,
        pos: (i32, i32),
        geom: DragGeometry,
        current_idx: usize,
        slot: Option<usize>,
        over_other_window: bool,
    ) -> DragStep {
        let (x, y) = pos;
        let before = self.phase;
        let over = self.cross_window && over_other_window;
        let off_enter = over
            || (self.cross_window
                && (y < -geom.bar_h
                    || y >= 2 * geom.bar_h
                    || x < -geom.bar_h
                    || x >= geom.win_w + geom.bar_h));
        let in_band = !over && (0..geom.bar_h).contains(&y) && (0..geom.win_w).contains(&x);

        match self.phase {
            DragPhase::Armed => {
                if off_enter {
                    self.phase = DragPhase::OffBar;
                } else if (x - self.press_x).abs() >= TAB_DRAG_THRESHOLD_PX {
                    self.phase = DragPhase::InBar;
                }
            }
            DragPhase::InBar => {
                if off_enter {
                    self.phase = DragPhase::OffBar;
                }
            }
            DragPhase::OffBar => {
                if in_band {
                    self.phase = DragPhase::InBar;
                }
            }
        }

        let moved = match (self.phase, slot) {
            (DragPhase::InBar, Some(to)) if to != current_idx => Some((current_idx, to)),
            _ => None,
        };
        DragStep {
            started_now: before == DragPhase::Armed && self.phase != DragPhase::Armed,
            moved,
            phase_changed: before != self.phase,
        }
    }
}

/// Where a tab dropped at `local_x` on a bar lands: left half of a tab is
/// "before it", right half "after it", past the last tab "at the end".
#[must_use]
pub fn insertion_index(layout: &TabBarLayout, local_x: i32) -> usize {
    for tab in &layout.tabs {
        let mid = tab.body.x as i32 + tab.body.w as i32 / 2;
        if local_x < mid {
            return tab.idx;
        }
        if local_x < (tab.body.x + tab.body.w) as i32 {
            return tab.idx + 1;
        }
    }
    layout.tabs.len()
}

/// A rectangle in screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenRect {
    /// Left edge.
    pub x: i32,
    /// Top edge.
    pub y: i32,
    /// Width.
    pub w: i32,
    /// Height.
    pub h: i32,
}

impl ScreenRect {
    /// Half-open containment: the left and top edges are inside, the right
    /// and bottom edges are not.
    #[must_use]
    pub fn contains(&self, p: (i32, i32)) -> bool {
        p.0 >= self.x && p.0 < self.x + self.w && p.1 >= self.y && p.1 < self.y + self.h
    }
}

/// True when a release now would take the tab out of its bar.
#[must_use]
pub fn would_leave(phase: DragPhase, has_target: bool, source_tabs: usize) -> bool {
    phase == DragPhase::OffBar && (has_target || source_tabs > 1)
}

/// What a release does with the dragged tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropOutcome {
    /// The tab stays in its window.
    Stay,
    /// The tab joins another window's bar at `index`.
    Join {
        /// The receiving window.
        window: WindowId,
        /// Slot in the receiving bar.
        index: usize,
    },
    /// The tab opens a window of its own.
    NewWindow,
}

/// Decides a release from the phase, the window under the cursor (if any,
/// with the insertion slot) and how many tabs the source window has.
#[must_use]
pub fn drop_outcome(
    phase: DragPhase,
    target: Option<(WindowId, usize)>,
    source_tabs: usize,
) -> DropOutcome {
    if phase != DragPhase::OffBar {
        return DropOutcome::Stay;
    }
    match target {
        Some((window, index)) => DropOutcome::Join { window, index },
        None if source_tabs > 1 => DropOutcome::NewWindow,
        None => DropOutcome::Stay,
    }
}

/// Outer position for a window opened by a drop, so the tab sits under the
/// cursor. `frame_offset` is the source's inner position minus its outer.
#[must_use]
pub fn dropped_window_position(
    cursor: (i32, i32),
    frame_offset: (i32, i32),
    bar_h: i32,
) -> PhysicalPosition<i32> {
    PhysicalPosition::new(
        cursor.0 - frame_offset.0 - DROP_GRAB_OFFSET_X_PX,
        cursor.1 - frame_offset.1 - bar_h / 2,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(n: u64) -> TabId {
        TabId(n)
    }

    const G: DragGeometry = DragGeometry {
        bar_h: 30,
        win_w: 800,
    };

    #[test]
    fn below_the_threshold_nothing_starts() {
        let mut d = TabDrag::new(tab(1), 100, 3, true);
        let s = d.on_cursor((103, 10), G, 1, Some(1), false);
        assert_eq!(
            s,
            DragStep {
                started_now: false,
                moved: None,
                phase_changed: false
            }
        );
        assert_eq!(d.phase(), DragPhase::Armed);
    }
    #[test]
    fn a_small_vertical_wobble_does_not_start_a_drag() {
        let mut d = TabDrag::new(tab(1), 100, 3, true);
        d.on_cursor((101, 59), G, 1, Some(1), false); // 29 px below the bar bottom
        assert!(!d.started());
    }
    #[test]
    fn four_pixels_sideways_starts_in_the_bar_and_moves_by_slot() {
        let mut d = TabDrag::new(tab(1), 100, 3, true);
        let s = d.on_cursor((104, 10), G, 1, Some(1), false);
        assert!(s.started_now && s.moved.is_none());
        assert_eq!(
            d.on_cursor((300, 10), G, 1, Some(2), false).moved,
            Some((1, 2))
        );
        assert_eq!(d.on_cursor((310, 10), G, 2, Some(2), false).moved, None);
    }
    #[test]
    fn a_straight_pull_down_starts_off_the_bar() {
        let mut d = TabDrag::new(tab(1), 100, 3, true);
        let s = d.on_cursor((100, 60), G, 1, Some(1), false);
        assert!(s.started_now && s.phase_changed);
        assert_eq!(d.phase(), DragPhase::OffBar);
    }
    #[test]
    fn a_cursor_above_the_window_is_off_the_bar() {
        let mut d = TabDrag::new(tab(1), 100, 3, true);
        d.on_cursor((100, -31), G, 1, Some(1), false);
        assert_eq!(d.phase(), DragPhase::OffBar);
    }
    #[test]
    fn past_the_left_and_right_edges_is_off_the_bar() {
        for x in [-31, 830] {
            let mut d = TabDrag::new(tab(1), 100, 3, true);
            d.on_cursor((x, 10), G, 1, None, false);
            assert_eq!(d.phase(), DragPhase::OffBar, "x = {x}");
        }
    }
    #[test]
    fn the_off_bar_thresholds_are_exact() {
        // Whole pixels past each edge: more than one bar height (30) above
        // the bar, below its bottom row, or past the left or right edge.
        let phase_at = |pos: (i32, i32)| {
            let mut d = TabDrag::new(tab(1), 100, 3, true);
            d.on_cursor(pos, G, 1, None, false);
            d.phase()
        };
        assert_eq!(phase_at((100, -30)), DragPhase::Armed);
        assert_eq!(phase_at((100, -31)), DragPhase::OffBar);
        assert_eq!(phase_at((100, 59)), DragPhase::Armed);
        assert_eq!(phase_at((100, 60)), DragPhase::OffBar);
        // Sideways the 4 px rule starts the drag in the bar first.
        assert_ne!(phase_at((-30, 10)), DragPhase::OffBar);
        assert_eq!(phase_at((-31, 10)), DragPhase::OffBar);
        assert_ne!(phase_at((829, 10)), DragPhase::OffBar);
        assert_eq!(phase_at((830, 10)), DragPhase::OffBar);
    }
    #[test]
    fn off_the_bar_freezes_the_order_until_back_in_the_band() {
        let mut d = TabDrag::new(tab(1), 100, 3, true);
        d.on_cursor((100, 60), G, 1, Some(1), false);
        assert_eq!(d.on_cursor((700, 60), G, 1, Some(2), false).moved, None);
        assert_eq!(d.on_cursor((700, 45), G, 1, Some(2), false).moved, None); // between the thresholds
        assert_eq!(d.phase(), DragPhase::OffBar);
        let back = d.on_cursor((700, 29), G, 1, Some(2), false);
        assert!(back.phase_changed);
        assert_eq!(back.moved, Some((1, 2)));
        assert_eq!(d.phase(), DragPhase::InBar);
    }
    #[test]
    fn in_the_bar_does_not_flicker_at_the_band_edge() {
        let mut d = TabDrag::new(tab(1), 100, 3, true);
        d.on_cursor((104, 10), G, 1, Some(1), false);
        d.on_cursor((104, 45), G, 1, Some(1), false);
        assert_eq!(d.phase(), DragPhase::InBar);
    }
    #[test]
    fn without_positions_the_drag_never_leaves_the_bar() {
        let mut d = TabDrag::new(tab(1), 100, 3, false);
        d.on_cursor((100, 500), G, 1, Some(1), false);
        assert_eq!(d.phase(), DragPhase::Armed);
        d.on_cursor((104, 500), G, 1, Some(1), false);
        assert_eq!(d.phase(), DragPhase::InBar);
    }
    #[test]
    fn over_another_window_an_armed_press_starts_off_the_bar() {
        let mut d = TabDrag::new(tab(1), 100, 3, true);
        let s = d.on_cursor((100, 40), G, 1, Some(1), true); // inside the hysteresis zone
        assert!(s.started_now);
        assert_eq!(d.phase(), DragPhase::OffBar);
    }
    #[test]
    fn over_another_window_the_drag_cannot_re_enter_the_bar() {
        let mut d = TabDrag::new(tab(1), 100, 3, true);
        d.on_cursor((100, 60), G, 1, Some(1), false);
        assert_eq!(d.phase(), DragPhase::OffBar);
        let over = d.on_cursor((700, 29), G, 1, Some(2), true);
        assert_eq!(over.moved, None);
        assert_eq!(d.phase(), DragPhase::OffBar);
        d.on_cursor((700, 29), G, 1, Some(2), false);
        assert_eq!(d.phase(), DragPhase::InBar);
    }
    #[test]
    fn the_flag_is_ignored_without_positions() {
        let mut d = TabDrag::new(tab(1), 100, 3, false);
        d.on_cursor((100, 40), G, 1, Some(1), true);
        assert_eq!(d.phase(), DragPhase::Armed);
    }
    #[test]
    fn a_changed_tab_list_invalidates_the_drag() {
        let d = TabDrag::new(tab(1), 100, 3, true);
        assert!(!d.invalidated_by(Some(1), 3));
        assert!(d.invalidated_by(Some(1), 2));
        assert!(d.invalidated_by(Some(1), 4));
        assert!(d.invalidated_by(None, 3));
    }
    #[test]
    fn insertion_index_uses_tab_halves() {
        let l = TabBarLayout::compute(800, 20, 3); // read tab width from l.tabs[0].body.w
        let w = l.tabs[0].body.w as i32;
        assert_eq!(insertion_index(&l, -5), 0);
        assert_eq!(insertion_index(&l, w / 2 - 1), 0);
        assert_eq!(insertion_index(&l, w / 2), 1);
        assert_eq!(insertion_index(&l, w + w / 2), 2);
        assert_eq!(insertion_index(&l, 3 * w + 10), 3);
        assert_eq!(insertion_index(&TabBarLayout::compute(800, 20, 0), 100), 0);
    }
    #[test]
    fn screen_rect_contains_is_half_open() {
        let r = ScreenRect {
            x: 100,
            y: 50,
            w: 800,
            h: 30,
        };
        assert!(r.contains((100, 50)) && r.contains((899, 79)));
        assert!(!r.contains((900, 60)) && !r.contains((500, 80)) && !r.contains((99, 60)));
    }
    #[test]
    fn would_leave_needs_off_bar_and_somewhere_to_go() {
        assert!(!would_leave(DragPhase::InBar, true, 3));
        assert!(would_leave(DragPhase::OffBar, false, 2));
        assert!(would_leave(DragPhase::OffBar, true, 1));
        assert!(!would_leave(DragPhase::OffBar, false, 1));
    }
    #[test]
    fn a_lone_tab_dropped_on_nothing_stays() {
        assert_eq!(drop_outcome(DragPhase::OffBar, None, 1), DropOutcome::Stay);
    }
    #[test]
    fn the_release_table() {
        let w = WindowId::from(7u64);
        assert_eq!(
            drop_outcome(DragPhase::InBar, Some((w, 1)), 3),
            DropOutcome::Stay
        );
        assert_eq!(
            drop_outcome(DragPhase::OffBar, Some((w, 1)), 1),
            DropOutcome::Join {
                window: w,
                index: 1
            }
        );
        assert_eq!(
            drop_outcome(DragPhase::OffBar, None, 2),
            DropOutcome::NewWindow
        );
    }
    #[test]
    fn a_dropped_window_puts_the_tab_under_the_cursor() {
        let p = dropped_window_position((500, 400), (5, 29), 30);
        assert_eq!((p.x, p.y), (455, 356));
    }
}
