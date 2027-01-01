//! Tab-bar rendering. Three pieces:
//!  * [`TabBarLayout`] — pure logic, computes per-tab rectangles + button hit zones.
//!  * `TabBarPipeline` — wgpu pipeline-state for solid-color rectangles
//!    (tab backgrounds, indicator stripes, separators, button bodies).
//!  * `TabBarRenderer` — glue that builds the per-frame instance lists from
//!    [`crate::app::App`] state + tracker states, including the Notice
//!    indicator pulse animation on `Waiting` tabs.

use std::time::Instant;

use anyhow::Result;
use bytemuck::{Pod, Zeroable};

use crate::app::App;
use crate::session::tracker::TabState;

/// Stage-6 default tab-bar height in pixels, expressed as (line_height × 2 + padding).
/// Computed at runtime from the atlas's cell pitch.
#[must_use]
pub fn tab_bar_height_px(cell_h_px: u32) -> u32 {
    cell_h_px * 2 + 8
}

/// Pixel width of the `+` (new tab) button at the right end of the bar.
pub const NEW_TAB_BUTTON_WIDTH_PX: u32 = 32;

/// Pixel width of the per-tab `×` close button.
pub const CLOSE_BUTTON_WIDTH_PX: u32 = 20;

/// Maximum pixel width any single tab is allowed to stretch to.
pub const MAX_TAB_WIDTH_PX: u32 = 250;

/// Minimum pixel width any tab is shown with (below this, the close button overlaps the title).
pub const MIN_TAB_WIDTH_PX: u32 = 80;

/// Layout result. Owns no GPU state — purely numeric.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabBarLayout {
    pub bar_height_px: u32,
    pub tabs: Vec<TabRect>,
    pub new_tab_button: Rect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    #[must_use]
    pub fn contains(&self, px: u32, py: u32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabRect {
    pub idx: usize,
    pub body: Rect,
    pub close_button: Rect,
}

/// What a click at a given (px, py) hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabBarHit {
    /// Click on the tab body (anywhere except the close button) — should focus.
    TabBody(usize),
    /// Click on a tab's `×` close button — should close that tab.
    TabClose(usize),
    /// Click on the `+` button — should spawn a new tab.
    NewTab,
    /// Click landed on a separator or empty space — no action.
    None,
}

/// State for an in-progress inline tab rename. Owned by `WindowApp`; passed
/// by reference into `push_text_glyphs` so the renamed tab renders the
/// editable buffer + caret instead of the static label title.
///
/// Defined in `render::tabs` (not `window`) to avoid a circular module
/// dependency: `window` already imports `render::tabs`, so `render::tabs`
/// cannot import from `window`.
#[derive(Debug, Clone)]
pub struct RenameInputState {
    /// Index in `app.tabs()` of the tab being renamed.
    pub tab_idx: usize,
    /// User's typed text so far.
    pub buffer: String,
    /// Byte index in `buffer` for cursor position.
    pub cursor_pos: usize,
    /// Original title before rename, for Esc-cancel restore.
    pub original: String,
    /// #8: true from rename entry until the first edit/navigation. While set, the
    /// whole buffer is shown selected (highlighted, no caret) and the first
    /// insert/Backspace replaces it. Cleared by any insert, Backspace/Delete, or
    /// cursor movement.
    pub select_all: bool,
}

impl TabBarLayout {
    /// Compute layout for `tab_count` tabs in a `window_width_px`-wide window.
    /// `cell_h_px` comes from the atlas — this is what bounds the bar height.
    #[must_use]
    pub fn compute(window_width_px: u32, cell_h_px: u32, tab_count: usize) -> Self {
        let bar_height_px = tab_bar_height_px(cell_h_px);
        let new_tab_button = Rect {
            x: window_width_px.saturating_sub(NEW_TAB_BUTTON_WIDTH_PX),
            y: 0,
            w: NEW_TAB_BUTTON_WIDTH_PX,
            h: bar_height_px,
        };

        if tab_count == 0 {
            return Self {
                bar_height_px,
                tabs: Vec::new(),
                new_tab_button,
            };
        }

        let avail_width = window_width_px.saturating_sub(NEW_TAB_BUTTON_WIDTH_PX);
        let raw_tab_w = avail_width / tab_count as u32;
        let tab_w = raw_tab_w.clamp(MIN_TAB_WIDTH_PX, MAX_TAB_WIDTH_PX);

        let mut tabs = Vec::with_capacity(tab_count);
        for idx in 0..tab_count {
            let x = (idx as u32) * tab_w;
            let body = Rect {
                x,
                y: 0,
                w: tab_w,
                h: bar_height_px,
            };
            // Close button at the right edge of the tab's body.
            let close_button = Rect {
                x: x + tab_w.saturating_sub(CLOSE_BUTTON_WIDTH_PX + 4),
                y: bar_height_px / 2 - CLOSE_BUTTON_WIDTH_PX / 2,
                w: CLOSE_BUTTON_WIDTH_PX,
                h: CLOSE_BUTTON_WIDTH_PX,
            };
            tabs.push(TabRect {
                idx,
                body,
                close_button,
            });
        }

        Self {
            bar_height_px,
            tabs,
            new_tab_button,
        }
    }

    /// Hit-test a click at (px, py). Order: new-tab > close button > tab body > none.
    #[must_use]
    pub fn hit_test(&self, px: u32, py: u32) -> TabBarHit {
        if py >= self.bar_height_px {
            return TabBarHit::None; // click below the tab bar
        }
        if self.new_tab_button.contains(px, py) {
            return TabBarHit::NewTab;
        }
        for tab in &self.tabs {
            if tab.close_button.contains(px, py) {
                return TabBarHit::TabClose(tab.idx);
            }
            if tab.body.contains(px, py) {
                return TabBarHit::TabBody(tab.idx);
            }
        }
        TabBarHit::None
    }

    /// #9: which tab slot the horizontal position `px` falls in, for drag
    /// targeting. Unlike `hit_test`, the close-button region counts as its
    /// tab's slot and the y coordinate is ignored — a drag tracks x only,
    /// wherever the cursor is vertically. `None` in the right gutter and the
    /// `+`-button region (mirrors `hit_test`'s new-tab-first priority for
    /// the many-tabs overflow case, where min-width tabs can underlap it).
    #[must_use]
    pub fn slot_at_x(&self, px: u32) -> Option<usize> {
        // X-span check, not Rect::contains — y is ignored by this method's
        // contract, and a contains(px, 0) probe would silently stop
        // short-circuiting if the button ever gained a y offset.
        let btn = &self.new_tab_button;
        if px >= btn.x && px < btn.x + btn.w {
            return None;
        }
        self.tabs
            .iter()
            .find(|t| px >= t.body.x && px < t.body.x + t.body.w)
            .map(|t| t.idx)
    }
}

// The layout tests sit beside the layout code, above the renderer.
#[allow(clippy::items_after_test_module)]
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_height_is_double_cell_plus_padding() {
        assert_eq!(tab_bar_height_px(20), 48);
        assert_eq!(tab_bar_height_px(22), 52);
    }

    #[test]
    fn compute_with_zero_tabs_returns_empty_tabs_and_button_at_right() {
        let layout = TabBarLayout::compute(960, 22, 0);
        assert!(layout.tabs.is_empty());
        assert_eq!(layout.new_tab_button.x, 960 - NEW_TAB_BUTTON_WIDTH_PX);
        assert_eq!(layout.new_tab_button.w, NEW_TAB_BUTTON_WIDTH_PX);
    }

    #[test]
    fn compute_one_tab_takes_full_available_width_clamped_to_max() {
        // 960 - 32 (new tab btn) = 928, which exceeds MAX_TAB_WIDTH_PX = 250.
        let layout = TabBarLayout::compute(960, 22, 1);
        assert_eq!(layout.tabs.len(), 1);
        assert_eq!(layout.tabs[0].body.x, 0);
        assert_eq!(layout.tabs[0].body.w, MAX_TAB_WIDTH_PX);
    }

    #[test]
    fn compute_many_tabs_packs_to_min_width() {
        // 14 tabs in 960 px: 928 / 14 = 66 px per tab, below MIN = 80.
        let layout = TabBarLayout::compute(960, 22, 14);
        assert_eq!(layout.tabs.len(), 14);
        for (i, tab) in layout.tabs.iter().enumerate() {
            assert_eq!(tab.body.w, MIN_TAB_WIDTH_PX);
            assert_eq!(tab.body.x, (i as u32) * MIN_TAB_WIDTH_PX);
        }
    }

    #[test]
    fn hit_test_below_bar_returns_none() {
        let layout = TabBarLayout::compute(960, 22, 3);
        // y past the bar height
        assert_eq!(layout.hit_test(100, 100), TabBarHit::None);
    }

    #[test]
    fn hit_test_on_tab_body_returns_tab_body() {
        let layout = TabBarLayout::compute(960, 22, 3);
        // First tab spans x=0..250 (clamped to MAX). Click at (50, 10) is inside.
        assert_eq!(layout.hit_test(50, 10), TabBarHit::TabBody(0));
    }

    #[test]
    fn hit_test_on_close_button_returns_tab_close() {
        let layout = TabBarLayout::compute(960, 22, 3);
        // First tab's close button is near the right edge of the tab body.
        let close = layout.tabs[0].close_button;
        assert_eq!(
            layout.hit_test(close.x + 1, close.y + 1),
            TabBarHit::TabClose(0)
        );
    }

    #[test]
    fn hit_test_on_new_tab_button_returns_new_tab() {
        let layout = TabBarLayout::compute(960, 22, 3);
        // The + button is at x=960-32=928, y=0.
        assert_eq!(layout.hit_test(940, 10), TabBarHit::NewTab);
    }

    #[test]
    fn hit_test_in_gap_between_tabs_returns_none_or_body() {
        // Tabs are contiguous (no visual gap in Stage 6); every x within
        // [0, total_tabs_width) is some tab. Adding a separator is a Stage 9
        // visual polish item.
        let layout = TabBarLayout::compute(960, 22, 4);
        // 4 tabs, 928 / 4 = 232 px each (< MAX 250). x=232 is the start of tab 1.
        assert_eq!(layout.hit_test(232, 10), TabBarHit::TabBody(1));
    }

    #[test]
    fn slot_at_x_maps_each_tab_span_to_its_slot() {
        let layout = TabBarLayout::compute(960, 16, 3);
        assert_eq!(layout.slot_at_x(0), Some(0));
        assert_eq!(layout.slot_at_x(249), Some(0));
        assert_eq!(layout.slot_at_x(250), Some(1));
        assert_eq!(layout.slot_at_x(500), Some(2));
        assert_eq!(layout.slot_at_x(749), Some(2));
    }

    #[test]
    fn slot_at_x_close_button_region_counts_as_its_tab() {
        let layout = TabBarLayout::compute(960, 16, 3);
        // hit_test at the close button reports TabClose, but for drag
        // targeting that x still belongs to slot 0.
        let close_x = layout.tabs[0].close_button.x + 1;
        assert_eq!(
            layout.hit_test(close_x, layout.tabs[0].close_button.y + 1),
            TabBarHit::TabClose(0)
        );
        assert_eq!(layout.slot_at_x(close_x), Some(0));
    }

    #[test]
    fn slot_at_x_gutter_and_new_tab_button_are_none() {
        let layout = TabBarLayout::compute(960, 16, 3);
        assert_eq!(layout.slot_at_x(750), None); // gutter after last tab
        assert_eq!(layout.slot_at_x(930), None); // + button region
        assert_eq!(layout.slot_at_x(10_000), None); // far off-window
    }

    #[test]
    fn slot_at_x_single_tab() {
        let layout = TabBarLayout::compute(960, 16, 1);
        assert_eq!(layout.slot_at_x(10), Some(0));
        assert_eq!(layout.slot_at_x(251), None);
    }

    #[test]
    fn slot_at_x_overflow_min_width_tabs_underlap_new_tab_button() {
        // 10 tabs in a 300px window: avail = 268, raw = 26 → clamped to
        // MIN_TAB_WIDTH_PX (80), so tab spans run 0..800, far past the
        // window, and the `+` button [268, 300) is underlapped by tab 3's
        // body [240, 320). Button priority must win inside its span — this
        // is the scenario the priority check exists for.
        let layout = TabBarLayout::compute(300, 16, 10);
        assert_eq!(layout.slot_at_x(239), Some(2));
        assert_eq!(layout.slot_at_x(270), None, "+ button wins over tab 3");
        assert_eq!(layout.slot_at_x(299), None);
        // Past the button, the (visually clipped but laid-out) spans resume.
        assert_eq!(layout.slot_at_x(300), Some(3));
    }

    #[test]
    fn pulse_alpha_at_t_zero_is_in_range() {
        let a = pulse_alpha(0.0);
        assert!((0.4..=1.0).contains(&a), "got {}", a);
    }

    #[test]
    fn pulse_alpha_oscillates_over_a_full_period() {
        // Full period is 1.4 s. The alpha hits both ends across that span.
        let mut min = f32::INFINITY;
        let mut max = f32::NEG_INFINITY;
        for i in 0..100 {
            let t = (i as f32) * 0.014; // 100 samples across 1.4 s
            let a = pulse_alpha(t);
            min = min.min(a);
            max = max.max(a);
        }
        assert!(min < 0.5, "expected min near 0.4, got {}", min);
        assert!(max > 0.95, "expected max near 1.0, got {}", max);
    }

    fn default_palette() -> IndicatorPalette {
        [
            [
                0x5f as f32 / 255.0,
                0xff as f32 / 255.0,
                0x9f as f32 / 255.0,
                1.0,
            ],
            [
                0x5f as f32 / 255.0,
                0xb4 as f32 / 255.0,
                0xff as f32 / 255.0,
                1.0,
            ],
            [
                0xff as f32 / 255.0,
                0xbd as f32 / 255.0,
                0x2e as f32 / 255.0,
                1.0,
            ],
            [
                0x45 as f32 / 255.0,
                0x45 as f32 / 255.0,
                0x4f as f32 / 255.0,
                1.0,
            ],
            [1.0, 0.3, 0.3, 1.0],
        ]
    }

    #[test]
    fn error_has_its_own_steady_colour() {
        let p = default_palette();
        assert_eq!(indicator_color(TabState::Error, &p), p[4]);
        assert_eq!(subtitle_color(TabState::Error, [0.0; 4], &p), p[4]);
    }

    #[test]
    fn indicator_color_is_amber_for_waiting() {
        let palette = default_palette();
        let c = indicator_color(TabState::Waiting, &palette);
        // 0xff = 1.0, 0xbd ≈ 0.74, 0x2e ≈ 0.18.
        assert!((c[0] - 1.0).abs() < 0.01);
        assert!((c[1] - 0.74).abs() < 0.05);
        assert!((c[2] - 0.18).abs() < 0.05);
    }

    #[test]
    fn indicator_color_is_transparent_for_active() {
        let palette = default_palette();
        assert_eq!(
            indicator_color(TabState::Active, &palette),
            [0.0, 0.0, 0.0, 0.0]
        );
    }

    #[test]
    fn subtitle_color_returns_amber_for_waiting() {
        let palette = default_palette();
        let fallback = [0.0, 0.0, 0.0, 1.0];
        let c = subtitle_color(TabState::Waiting, fallback, &palette);
        // Same as indicator_color(Waiting) but alpha forced to 1.0.
        assert!((c[0] - 1.0).abs() < 0.01);
        assert!((c[1] - 0.74).abs() < 0.05);
        assert!((c[2] - 0.18).abs() < 0.05);
        assert_eq!(c[3], 1.0);
    }

    #[test]
    fn subtitle_color_falls_back_to_title_for_active() {
        let palette = default_palette();
        let fallback = [0.5, 0.6, 0.7, 1.0];
        let c = subtitle_color(TabState::Active, fallback, &palette);
        assert_eq!(c, fallback);
    }

    #[test]
    fn tab_bg_dragged_beats_active_beats_inactive() {
        // #9: the grabbed tab must read as "lifted" even while it is also
        // the active tab; all three states must be pairwise distinct.
        assert_ne!(tab_bg(false, true, false), tab_bg(true, false, false));
        assert_ne!(tab_bg(true, false, false), tab_bg(false, false, false));
        assert_ne!(tab_bg(false, true, false), tab_bg(false, false, false));
        assert_eq!(
            tab_bg(true, true, false),
            tab_bg(false, true, false),
            "dragged wins"
        );
    }

    #[test]
    fn a_leaving_tab_is_darker_than_a_dragged_one_by_a_vnc_visible_step() {
        let dragged = tab_bg(true, true, false);
        let leaving = tab_bg(true, true, true);
        for c in 0..3 {
            assert!(
                dragged[c] - leaving[c] >= 0x20 as f32 / 255.0,
                "channel {c}"
            );
        }
        assert_eq!(
            tab_bg(true, false, true),
            tab_bg(true, false, false),
            "leaving needs dragged"
        );
    }

    #[test]
    fn the_marker_sits_on_the_gap_and_stays_inside_the_bar() {
        let l = TabBarLayout::compute(800, 20, 3);
        let w = l.tabs[0].body.w;
        assert_eq!(drop_marker_rect(&l, 0).x, 0);
        assert_eq!(drop_marker_rect(&l, 1).x, w - DROP_MARKER_WIDTH_PX / 2);
        assert_eq!(drop_marker_rect(&l, 3).x, 3 * w - DROP_MARKER_WIDTH_PX / 2);
        let r = drop_marker_rect(&l, 1);
        assert_eq!((r.y, r.w, r.h), (0, DROP_MARKER_WIDTH_PX, l.bar_height_px));
        assert_eq!(drop_marker_rect(&TabBarLayout::compute(800, 20, 0), 0).x, 0);
        // Ten min-width tabs overflow a 100 px bar: the end gap is clamped.
        let narrow = TabBarLayout::compute(100, 20, 10);
        assert_eq!(drop_marker_rect(&narrow, 10).x, 96);
    }

    #[test]
    fn a_leaving_tab_has_dim_text_on_the_leaving_background() {
        let (fg, bg) = tab_glyph_colors(true, true, true);
        assert_eq!(fg, FG_INACTIVE);
        assert_eq!(bg, tab_bg(true, true, true));
        assert_eq!(tab_glyph_colors(true, false, false), (FG_ACTIVE, BG_ACTIVE));
        assert_eq!(
            tab_glyph_colors(false, false, false),
            (FG_INACTIVE, BG_INACTIVE)
        );
        assert_eq!(
            tab_glyph_colors(true, false, true),
            (FG_ACTIVE, BG_ACTIVE),
            "leaving needs dragged"
        );
    }

    #[test]
    fn a_dragged_tab_has_its_glyph_cells_on_the_dragged_background() {
        assert_eq!(
            tab_glyph_colors(true, true, false).1,
            tab_bg(true, true, false)
        );
        assert_eq!(tab_glyph_colors(false, true, false).1, BG_DRAGGED);
        assert_eq!(tab_glyph_colors(true, true, false).0, FG_ACTIVE);
        assert_eq!(tab_glyph_colors(false, true, false).0, FG_INACTIVE);
    }

    #[test]
    fn the_marker_instance_is_the_marker_rect_in_the_bright_text_colour() {
        let l = TabBarLayout::compute(800, 20, 3);
        let r = drop_marker_rect(&l, 1);
        assert_eq!(
            marker_instance(&l, 1),
            RectInstance::new(r.x as f32, r.y as f32, r.w as f32, r.h as f32, FG_ACTIVE)
        );
    }
}

/// Per-instance data for [`TabBarPipeline`]. 32 bytes.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Pod, Zeroable)]
pub struct RectInstance {
    /// .xy = pos_px (top-left), .zw = size_px (width, height).
    pub pos_size: [f32; 4],
    pub color: [f32; 4],
}

impl RectInstance {
    #[must_use]
    pub fn new(x: f32, y: f32, w: f32, h: f32, color: [f32; 4]) -> Self {
        Self {
            pos_size: [x, y, w, h],
            color,
        }
    }
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
struct RectUniform {
    surface_size_px: [f32; 2],
    _pad: [f32; 2],
}

/// Solid-color-rectangle pipeline for the tab bar.
pub struct TabBarPipeline {
    pipeline: wgpu::RenderPipeline,
    bind_group: wgpu::BindGroup,
    uniform_buffer: wgpu::Buffer,
    instance_buffer: wgpu::Buffer,
    instance_capacity: u64,
}

const INITIAL_RECT_CAPACITY: u64 = 64;
const RECT_STRIDE: u64 = std::mem::size_of::<RectInstance>() as u64;

impl TabBarPipeline {
    /// Build the pipeline.
    ///
    /// # Errors
    /// Currently infallible.
    pub fn new(device: &wgpu::Device, surface_format: wgpu::TextureFormat) -> Result<Self> {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("vibeflow-tabs-shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("tabs.wgsl").into()),
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("vibeflow-tabs-bind-group-layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });

        let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("vibeflow-tabs-uniform"),
            size: std::mem::size_of::<RectUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("vibeflow-tabs-bind-group"),
            layout: &bind_group_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buffer.as_entire_binding(),
            }],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("vibeflow-tabs-pipeline-layout"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("vibeflow-tabs-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: "vs_main",
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: RECT_STRIDE,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &[
                        wgpu::VertexAttribute {
                            offset: 0,
                            shader_location: 0,
                            format: wgpu::VertexFormat::Float32x4,
                        },
                        wgpu::VertexAttribute {
                            offset: 16,
                            shader_location: 1,
                            format: wgpu::VertexFormat::Float32x4,
                        },
                    ],
                }],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: "fs_main",
                targets: &[Some(wgpu::ColorTargetState {
                    format: surface_format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                unclipped_depth: false,
                polygon_mode: wgpu::PolygonMode::Fill,
                conservative: false,
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
        });

        let instance_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("vibeflow-tabs-instances"),
            size: RECT_STRIDE * INITIAL_RECT_CAPACITY,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Ok(Self {
            pipeline,
            bind_group,
            uniform_buffer,
            instance_buffer,
            instance_capacity: INITIAL_RECT_CAPACITY,
        })
    }

    pub fn ensure_instance_capacity(&mut self, device: &wgpu::Device, needed: u64) {
        if needed <= self.instance_capacity {
            return;
        }
        let mut new_capacity = self.instance_capacity;
        while new_capacity < needed {
            new_capacity *= 2;
        }
        self.instance_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("vibeflow-tabs-instances"),
            size: RECT_STRIDE * new_capacity,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.instance_capacity = new_capacity;
    }

    /// Write the per-frame uniform + the full concatenated rect list. See
    /// `QuadPipeline::write_uniform_and_instances` for the full rationale —
    /// in short, multiple `queue.write_buffer` calls to the same offset
    /// within one render pass clobber each other, so the renderer must
    /// concatenate tab-rects + banner-rect + bell-rect into a single vec
    /// and write once before the pass.
    pub fn write_uniform_and_instances(
        &self,
        queue: &wgpu::Queue,
        surface_size_px: (u32, u32),
        rects: &[RectInstance],
    ) {
        let uniform = RectUniform {
            surface_size_px: [surface_size_px.0 as f32, surface_size_px.1 as f32],
            _pad: [0.0, 0.0],
        };
        queue.write_buffer(&self.uniform_buffer, 0, bytemuck::bytes_of(&uniform));
        if !rects.is_empty() {
            queue.write_buffer(&self.instance_buffer, 0, bytemuck::cast_slice(rects));
        }
    }

    /// Draw a sub-range of the concatenated rect buffer. The range is
    /// expressed in instance indices (not bytes); each rect expands to six
    /// vertices via the shared rect shader.
    pub fn draw_range<'a>(&'a self, pass: &mut wgpu::RenderPass<'a>, range: std::ops::Range<u32>) {
        if range.is_empty() {
            return;
        }
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &self.bind_group, &[]);
        pass.set_vertex_buffer(0, self.instance_buffer.slice(..));
        pass.draw(0..6, range);
    }
}

/// Indicator colours, in the order
/// `[done, working, waiting, idle, error]`.
pub type IndicatorPalette = [[f32; 4]; 5];

/// Notice-indicator colors. Palette maps TabState to colors as follows:
/// - `TabState::Active` always returns transparent (hardcoded).
/// - `TabState::Done` → `palette[0]` (active/success — green by default).
/// - `TabState::Working` → `palette[1]` (blue by default).
/// - `TabState::Waiting` → `palette[2]` (amber by default).
/// - `TabState::Idle` → `palette[3]` (gray by default).
/// - `TabState::Error` → `palette[4]` (red by default).
fn indicator_color(state: TabState, palette: &IndicatorPalette) -> [f32; 4] {
    match state {
        TabState::Active => [0.0, 0.0, 0.0, 0.0],
        TabState::Done => palette[0],
        TabState::Working => palette[1],
        TabState::Waiting => palette[2],
        TabState::Idle => palette[3],
        TabState::Error => palette[4],
    }
}

/// Subtitle text color: tracker-state-tinted for non-`Active` states,
/// falls back to the title fg for `Active`.
fn subtitle_color(state: TabState, fallback_fg: [f32; 4], palette: &IndicatorPalette) -> [f32; 4] {
    let mut c = indicator_color(state, palette);
    if c[3] == 0.0 {
        return fallback_fg;
    }
    c[3] = 1.0; // ensure opaque even though indicator may pulse
    c
}

/// Compute the pulse alpha for a `Waiting` tab at time `t` (seconds since some epoch).
/// 1.4 s sine wave between 0.4 and 1.0.
#[must_use]
pub fn pulse_alpha(t_secs: f32) -> f32 {
    let omega = std::f32::consts::TAU / 1.4;
    let sin = (t_secs * omega).sin(); // -1 to 1
    0.7 + 0.3 * sin // 0.4 to 1.0
}

/// Width of the Notice indicator stripe in pixels. Spec: 6px.
pub const INDICATOR_STRIPE_WIDTH_PX: u32 = 6;

/// Tab background colors (active vs inactive). Spec: active is "slightly lighter".
const BG_ACTIVE: [f32; 4] = [
    0x1a as f32 / 255.0,
    0x1a as f32 / 255.0,
    0x22 as f32 / 255.0,
    1.0,
];
const BG_INACTIVE: [f32; 4] = [
    0x15 as f32 / 255.0,
    0x15 as f32 / 255.0,
    0x1c as f32 / 255.0,
    1.0,
];

/// #9: dragged-tab background — clearly lighter than `BG_ACTIVE` so the
/// grabbed tab reads as "lifted" while it snaps between slots. Deliberately
/// bright: a subtler step (originally 0x24242e) was invisible over VNC's
/// lossy encode, and the highlight only shows during an active drag.
const BG_DRAGGED: [f32; 4] = [
    0x3a as f32 / 255.0,
    0x3a as f32 / 255.0,
    0x4a as f32 / 255.0,
    1.0,
];

/// Background of a dragged tab whose release would take it out of this bar:
/// `0x30` per channel darker than `BG_DRAGGED`, so the step is plain over VNC.
const BG_LEAVING: [f32; 4] = [
    0x0a as f32 / 255.0,
    0x0a as f32 / 255.0,
    0x0e as f32 / 255.0,
    1.0,
];

/// Width of the insertion marker.
pub const DROP_MARKER_WIDTH_PX: u32 = 4;

/// Background for a tab. Pure so the drag/active precedence is testable
/// without GPU or App scaffolding. `is_leaving` only matters for a dragged tab.
#[must_use]
pub fn tab_bg(is_active: bool, is_dragged: bool, is_leaving: bool) -> [f32; 4] {
    if is_dragged && is_leaving {
        BG_LEAVING
    } else if is_dragged {
        BG_DRAGGED
    } else if is_active {
        BG_ACTIVE
    } else {
        BG_INACTIVE
    }
}

/// Title text color (slightly muted on inactive tabs).
const FG_ACTIVE: [f32; 4] = [
    0xe5 as f32 / 255.0,
    0xe5 as f32 / 255.0,
    0xe5 as f32 / 255.0,
    1.0,
];
const FG_INACTIVE: [f32; 4] = [
    0x7a as f32 / 255.0,
    0x7a as f32 / 255.0,
    0x82 as f32 / 255.0,
    1.0,
];

/// Title colour and glyph-cell background for a tab: (foreground, background).
/// The glyph cells always take the tab's own background (`tab_bg`), so no
/// lighter or darker boxes show behind the title of a dragged tab. A dragged
/// tab that is leaving also gets dim text; `is_leaving` only matters for a
/// dragged tab.
#[must_use]
pub fn tab_glyph_colors(
    is_active: bool,
    is_dragged: bool,
    is_leaving: bool,
) -> ([f32; 4], [f32; 4]) {
    let fg = if is_active && !(is_dragged && is_leaving) {
        FG_ACTIVE
    } else {
        FG_INACTIVE
    };
    (fg, tab_bg(is_active, is_dragged, is_leaving))
}

/// The insertion marker's rectangle for gap `at` (0..=tab count), centred on
/// the gap and kept inside the bar.
#[must_use]
pub fn drop_marker_rect(layout: &TabBarLayout, at: usize) -> Rect {
    let edge = match layout.tabs.get(at) {
        Some(tab) => tab.body.x,
        None => layout.tabs.last().map_or(0, |t| t.body.x + t.body.w),
    };
    let bar_width = layout.new_tab_button.x + layout.new_tab_button.w;
    let max_x = bar_width.saturating_sub(DROP_MARKER_WIDTH_PX);
    Rect {
        x: edge.saturating_sub(DROP_MARKER_WIDTH_PX / 2).min(max_x),
        y: 0,
        w: DROP_MARKER_WIDTH_PX,
        h: layout.bar_height_px,
    }
}

/// The marker as a drawable rectangle, in the bright text colour.
#[must_use]
pub fn marker_instance(layout: &TabBarLayout, at: usize) -> RectInstance {
    let r = drop_marker_rect(layout, at);
    RectInstance::new(r.x as f32, r.y as f32, r.w as f32, r.h as f32, FG_ACTIVE)
}

/// What the tab bar draws for a tab drag.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TabDragVisual {
    /// Slot of the tab being dragged in this window.
    pub dragged: Option<usize>,
    /// A release now would take it out of this bar.
    pub leaving: bool,
    /// Gap (0..=tab count) where a tab from another window would land.
    pub marker: Option<usize>,
}

/// Glue between `App` state, `TabBarLayout`, and the wgpu pipelines.
/// Stateless except for the pulse-time epoch.
pub struct TabBarRenderer {
    /// Wall-clock time at which the renderer was constructed; pulse alpha is
    /// computed as `(now - epoch).as_secs_f32()`.
    epoch: Instant,
}

impl TabBarRenderer {
    #[must_use]
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
        }
    }

    /// Build the RectInstance list (tab backgrounds + indicator stripes + close
    /// buttons + new-tab button) for the current `App` state.
    #[allow(clippy::too_many_arguments)]
    pub fn build_rects(
        &self,
        app: &App,
        layout: &TabBarLayout,
        palette: &IndicatorPalette,
        rename_state: Option<&RenameInputState>,
        cell_metrics: (u32, u32),
        cursor_blink: &crate::render::cursor::CursorBlink,
        now: Instant,
        pulse_enabled: bool,
        drag: TabDragVisual,
    ) -> Vec<RectInstance> {
        let mut rects = Vec::new();
        let bar_height = layout.bar_height_px as f32;
        let active_idx = app.active();
        // Continuous monotonic time — pulse_alpha cycles every 1.4 s naturally.
        // (Do NOT use `t.fract()` here — that resets phase every integer second
        // and produces a visible jump.)
        let pulse = pulse_alpha(self.epoch.elapsed().as_secs_f32());

        // Tab backgrounds first (so stripes draw on top).
        for tab in &layout.tabs {
            let is_active = tab.idx == active_idx && tab.idx < app.tabs().len();
            let is_dragged = drag.dragged == Some(tab.idx);
            let bg = tab_bg(is_active, is_dragged, is_dragged && drag.leaving);
            rects.push(RectInstance::new(
                tab.body.x as f32,
                tab.body.y as f32,
                tab.body.w as f32,
                tab.body.h as f32,
                bg,
            ));

            // Notice indicator stripe (6px on the left edge).
            let session = match app.tabs().get(tab.idx) {
                Some(s) => s,
                None => continue,
            };
            let state = session.state();
            let mut color = indicator_color(state, palette);
            // #19: pulse only when enabled; otherwise leave the indicator at
            // its palette alpha (steady amber). A continuously-pulsing
            // indicator changes content every frame, forcing a full-surface
            // present that a software X server (VNC/remote) re-encodes as
            // full-screen damage — perceived as flicker.
            if state == TabState::Waiting && pulse_enabled {
                color[3] = pulse; // sine-modulated alpha
            }
            // Skip if the color is fully transparent (active state).
            if color[3] > 0.0 {
                rects.push(RectInstance::new(
                    tab.body.x as f32,
                    tab.body.y as f32,
                    INDICATOR_STRIPE_WIDTH_PX as f32,
                    bar_height,
                    color,
                ));
            }

            // Per-tab close button background (subtle).
            rects.push(RectInstance::new(
                tab.close_button.x as f32,
                tab.close_button.y as f32,
                tab.close_button.w as f32,
                tab.close_button.h as f32,
                [0.0, 0.0, 0.0, 0.3],
            ));

            // Stage 9: rename overlay — subtle white tint + caret on the
            // tab being edited.
            if let Some(rs) = rename_state {
                if rs.tab_idx == tab.idx {
                    rects.push(RectInstance::new(
                        tab.body.x as f32,
                        tab.body.y as f32,
                        tab.body.w as f32,
                        tab.body.h as f32,
                        [1.0, 1.0, 1.0, 0.10],
                    ));
                    let (cell_w, cell_h) = cell_metrics;
                    let title_x_start =
                        tab.body.x as f32 + (INDICATOR_STRIPE_WIDTH_PX as f32) + 6.0;
                    let title_y = tab.body.y as f32 + 2.0;
                    if rs.select_all && !rs.buffer.is_empty() {
                        // #8: whole-buffer selection — highlight the title (clipped
                        // to the same text area the glyphs use) and SUPPRESS the
                        // caret, so a name wider than the tab never renders its
                        // caret off-tab on rename entry.
                        let text_w = rs.buffer.chars().count() as f32 * cell_w as f32;
                        let clip_right =
                            tab.body.x as f32 + tab.body.w as f32 - tab.close_button.w as f32 - 4.0;
                        let max_w = (clip_right - title_x_start).max(0.0);
                        let hl_w = text_w.min(max_w);
                        if hl_w > 0.0 {
                            rects.push(RectInstance::new(
                                title_x_start,
                                title_y,
                                hl_w,
                                cell_h as f32,
                                [0.25, 0.50, 0.95, 0.45],
                            ));
                        }
                    } else {
                        let chars_before = rs.buffer[..rs.cursor_pos].chars().count() as f32;
                        let caret_x = title_x_start + chars_before * cell_w as f32;
                        // Gate caret visibility on the active tab's blink phase.
                        if cursor_blink.visible(now) {
                            rects.push(RectInstance::new(
                                caret_x,
                                title_y,
                                2.0,
                                cell_h as f32,
                                [1.0, 1.0, 1.0, 0.85],
                            ));
                        }
                    }
                }
            }
        }

        // New-tab button background.
        rects.push(RectInstance::new(
            layout.new_tab_button.x as f32,
            layout.new_tab_button.y as f32,
            layout.new_tab_button.w as f32,
            layout.new_tab_button.h as f32,
            [0.0, 0.0, 0.0, 0.3],
        ));

        // Insertion marker last, so it draws on top of everything else.
        if let Some(at) = drag.marker {
            rects.push(marker_instance(layout, at));
        }

        rects
    }

    /// Build the QuadInstance list for tab titles + subtitles + `+` / `×`
    /// button glyphs. `rename_state` is `Some` while an inline rename is in
    /// progress — the renamed tab renders its editable buffer instead of the
    /// static label title.
    pub fn build_glyphs(
        &self,
        app: &App,
        layout: &TabBarLayout,
        text_engine: &mut crate::render::text_engine::TextEngine,
        palette: &IndicatorPalette,
        rename_state: Option<&RenameInputState>,
        visual: TabDragVisual,
    ) -> Vec<crate::render::quad::QuadInstance> {
        let mut glyphs = Vec::new();
        let active_idx = app.active();
        let (cell_w, cell_h) = text_engine.cell_metrics();
        let cell_w_f = cell_w as f32;
        let cell_h_f = cell_h as f32;

        for tab in &layout.tabs {
            let is_active = tab.idx == active_idx && tab.idx < app.tabs().len();
            let is_dragged = visual.dragged == Some(tab.idx);
            let (fg, bg) = tab_glyph_colors(is_active, is_dragged, visual.leaving);

            let session = match app.tabs().get(tab.idx) {
                Some(s) => s,
                None => continue,
            };
            let label = session.label();

            // Title on line 1 (top of tab body). While renaming, substitute the
            // editable buffer for the renamed tab's title.
            let title_to_render: &str = if let Some(rs) = rename_state {
                if rs.tab_idx == tab.idx {
                    &rs.buffer
                } else {
                    &label.title
                }
            } else {
                &label.title
            };
            let title_x_start = tab.body.x as f32 + (INDICATOR_STRIPE_WIDTH_PX as f32) + 6.0;
            let title_y = tab.body.y as f32 + 2.0;
            push_text_glyphs(
                &mut glyphs,
                text_engine,
                title_to_render,
                (title_x_start, title_y),
                cell_w_f,
                fg,
                bg,
                tab.body.x + tab.body.w - tab.close_button.w - 4,
            );

            // Subtitle on line 2 (below title).
            let subtitle_x_start = title_x_start;
            let subtitle_y = title_y + cell_h_f;
            push_text_glyphs(
                &mut glyphs,
                text_engine,
                &label.subtitle,
                (subtitle_x_start, subtitle_y),
                cell_w_f,
                subtitle_color(session.state(), fg, palette),
                bg,
                tab.body.x + tab.body.w - tab.close_button.w - 4,
            );

            // `×` glyph centered in the close button. Using `bg` here makes
            // the close button visually defined by the × glyph alone.
            let close_glyph_x =
                tab.close_button.x as f32 + (tab.close_button.w as f32 - cell_w_f) / 2.0;
            let close_glyph_y =
                tab.close_button.y as f32 + (tab.close_button.h as f32 - cell_h_f) / 2.0;
            push_text_glyphs(
                &mut glyphs,
                text_engine,
                "×",
                (close_glyph_x, close_glyph_y),
                cell_w_f,
                fg,
                bg,
                tab.close_button.x + tab.close_button.w,
            );
        }

        // `+` glyph centered in the new-tab button. Use BG_INACTIVE so the
        // glyph's bg rectangle blends into the tab-bar strip; the visible mark
        // is just the `+` character itself.
        let nb = layout.new_tab_button;
        let plus_glyph_x = nb.x as f32 + (nb.w as f32 - cell_w_f) / 2.0;
        let plus_glyph_y = nb.y as f32 + (nb.h as f32 - cell_h_f) / 2.0;
        push_text_glyphs(
            &mut glyphs,
            text_engine,
            "+",
            (plus_glyph_x, plus_glyph_y),
            cell_w_f,
            FG_ACTIVE,
            BG_INACTIVE,
            nb.x + nb.w,
        );

        glyphs
    }

    /// Helper for the smoke checklist + tests: time since this renderer was
    /// constructed, in seconds. Used to drive the pulse animation.
    #[must_use]
    pub fn elapsed_secs(&self) -> f32 {
        self.epoch.elapsed().as_secs_f32()
    }
}

impl Default for TabBarRenderer {
    fn default() -> Self {
        Self::new()
    }
}

/// Convert a string to a sequence of `QuadInstance`s laid out at integer
/// pixel positions, clipped to a max-x boundary so titles/subtitles don't
/// spill onto the close button.
///
/// Made `pub(crate)` in Stage 10 so `render::context_menu::build_glyphs` can
/// reuse the exact same glyph-placement logic without duplication.
#[allow(clippy::too_many_arguments)]
pub(crate) fn push_text_glyphs(
    out: &mut Vec<crate::render::quad::QuadInstance>,
    text_engine: &mut crate::render::text_engine::TextEngine,
    s: &str,
    pos: (f32, f32),
    cell_w: f32,
    fg: [f32; 4],
    bg: [f32; 4],
    max_x_px: u32,
) {
    let (x_start, y) = pos;
    let baseline_y = text_engine.baseline_y() as f32;
    let mut x = x_start;
    for c in s.chars() {
        if x + cell_w > max_x_px as f32 {
            break;
        }
        if let Some(g) =
            text_engine.glyph_for(c, cosmic_text::Weight::NORMAL, cosmic_text::Style::Normal)
        {
            if g.atlas_w > 0 && g.atlas_h > 0 {
                let kind: u32 = match g.kind {
                    crate::render::text_engine::GlyphKind::Mono => crate::render::quad::KIND_MONO,
                    crate::render::text_engine::GlyphKind::Color => crate::render::quad::KIND_COLOR,
                };
                out.push(crate::render::quad::QuadInstance::new(
                    x + g.bearing_x as f32,
                    y + baseline_y - g.bearing_y as f32,
                    g.atlas_w as f32,
                    g.atlas_h as f32,
                    g.atlas_x as f32,
                    g.atlas_y as f32,
                    g.atlas_w as f32,
                    g.atlas_h as f32,
                    fg,
                    bg,
                    kind,
                ));
            }
        }
        x += cell_w;
    }
}
