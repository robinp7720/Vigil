//! Geometry for transparent overlay "stages" that host morphing surfaces.
//!
//! Stage windows ignore exclusive zones and sit at the configured surface margin from the top edge, so
//! a morph can start over a bar item without resizing the layer surface every frame.

use gtk4::{self as gtk, cairo, prelude::*};

use super::morph::MorphRect;

pub const BAR_HEIGHT: i32 = 44;
pub const NOTIFICATION_GAP: i32 = 10;
/// Shared clearance around the notification cards, including fullscreen edge insets.
pub const TOAST_STAGE_PAD: i32 = 16;

thread_local! {
    static STYLE: std::cell::Cell<crate::config::StyleConfig> = std::cell::Cell::new(crate::config::StyleConfig::default());
}

pub fn configure(style: crate::config::StyleConfig) {
    STYLE.set(style);
}

pub fn style() -> crate::config::StyleConfig {
    STYLE.get()
}

const FALLBACK_TOAST_ORIGIN_WIDTH: f32 = 160.0;
const FALLBACK_TOAST_ORIGIN_HEIGHT: f32 = 36.0;

/// The bar window is anchored top/left/right at the configured surface margin.
pub fn bar_to_monitor(rect: MorphRect) -> MorphRect {
    rect.translated(style().surface_margin as f32, style().surface_margin as f32)
}

pub fn panel_top_in_stage() -> i32 {
    BAR_HEIGHT + style().surface_margin
}

pub fn toast_top_in_stage(fullscreen: bool) -> i32 {
    if fullscreen {
        TOAST_STAGE_PAD
    } else {
        BAR_HEIGHT + NOTIFICATION_GAP
    }
}

pub fn control_center_stage_width(panel_width: i32, monitor_width: i32) -> i32 {
    let available = (monitor_width - style().surface_margin * 2).max(1);
    panel_width.clamp(1, available)
}

/// The stage's size request: it may shrink only while hidden, and grows whenever more
/// width is needed (growing a right-anchored stage never moves the visible panel).
pub fn stage_width_request(current_request: i32, needed: i32, visible: bool) -> i32 {
    if visible {
        current_request.max(needed)
    } else {
        needed
    }
}

/// The width to map origins with: the allocated width when known, unless a just-grown
/// request has not been allocated yet.
#[cfg(test)]
pub fn origin_stage_width(requested: i32, allocated: Option<i32>) -> i32 {
    allocated
        .filter(|width| *width > 0)
        .map_or(requested, |width| width.max(requested))
}

/// Clips a toast's input shape to the stage area below the bar, so the stage never takes
/// input over the island while a toast morphs out of or back into it. In fullscreen,
/// the bar is covered and the whole card must accept input, including its top edge.
pub fn toast_input_shape(shape: MorphRect, fullscreen: bool) -> Option<MorphRect> {
    let top = toast_top_in_stage(fullscreen) as f32;
    let bottom = shape.y + shape.height;
    shape.intersection(MorphRect::new(
        shape.x,
        top,
        shape.width,
        (bottom - top).max(0.0),
    ))
}

/// A stage anchored top-right with the configured surface margin margins.
#[cfg(test)]
pub fn monitor_to_top_right_stage(
    rect: MorphRect,
    monitor_width: i32,
    stage_width: i32,
) -> MorphRect {
    let left = monitor_width - style().surface_margin - stage_width;
    rect.translated(-left as f32, -style().surface_margin as f32)
}

/// A horizontally centered stage with a the configured surface margin top margin.
pub fn toast_origin(
    island_on_monitor: Option<MorphRect>,
    monitor_width: i32,
    stage_width: i32,
) -> MorphRect {
    let island = island_on_monitor.unwrap_or_else(|| {
        MorphRect::new(
            (monitor_width as f32 - FALLBACK_TOAST_ORIGIN_WIDTH) / 2.0,
            style().surface_margin as f32 + 4.0,
            FALLBACK_TOAST_ORIGIN_WIDTH,
            FALLBACK_TOAST_ORIGIN_HEIGHT,
        )
    });
    let left = (monitor_width - stage_width) / 2;
    island.translated(-left as f32, -style().surface_margin as f32)
}

/// Keeps the window's input region equal to the given window-coordinate shapes.
///
/// Update after allocation and before GDK paints. A stage shown without animation
/// may paint only once, so its first buffer must already carry the clickable region.
pub fn track_input(window: &gtk::ApplicationWindow, shapes: impl Fn() -> Vec<MorphRect> + 'static) {
    let shapes = std::rc::Rc::new(shapes);
    // A monitor or scale transition can realize a stage several times.
    let handlers = std::rc::Rc::new(std::cell::RefCell::new(None));
    let detach = handlers.clone();
    window.connect_unrealize(move |_| {
        if let Some((clock, before, layout)) = detach.borrow_mut().take() {
            let clock: gtk::gdk::FrameClock = clock;
            clock.disconnect(before);
            clock.disconnect(layout);
        }
    });
    window.connect_realize(move |window| {
        // Start empty so the first commit never grabs pointer focus from the bar below.
        if let Some(surface) = window.surface() {
            surface.set_input_region(&cairo::Region::create());
        }
        let Some(clock) = window.frame_clock() else {
            return;
        };
        let window = window.downgrade();
        let shapes = shapes.clone();
        // A transform can move a shape on a draw-only frame without resizing its widget.
        let before = clock
            .connect_before_paint(|clock| clock.request_phase(gtk::gdk::FrameClockPhase::LAYOUT));
        // Run after GTK's layout handlers have allocated the children.
        let layout = clock.connect_local("layout", true, move |_| {
            let window = window.upgrade()?;
            let surface = window.surface()?;
            let region = cairo::Region::create();
            for shape in shapes() {
                let rectangle = cairo::RectangleInt::new(
                    shape.x.floor() as i32,
                    shape.y.floor() as i32,
                    shape.width.ceil() as i32 + 1,
                    shape.height.ceil() as i32 + 1,
                );
                let _ = region.union_rectangle(&rectangle);
            }
            surface.set_input_region(&region);
            None
        });
        handlers.replace(Some((clock, before, layout)));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a GTK display; run separately with --ignored"]
    fn static_stage_sets_its_input_region_before_the_first_draw() {
        use std::{
            cell::Cell,
            rc::Rc,
            time::{Duration, Instant},
        };

        gtk::init().expect("GTK display");
        let window = gtk::ApplicationWindow::builder().decorated(false).build();
        let card = gtk::DrawingArea::new();
        card.set_size_request(120, 60);
        window.set_child(Some(&card));

        let input_size = Rc::new(Cell::new((0, 0)));
        track_input(&window, {
            let card = card.clone();
            let input_size = input_size.clone();
            move || {
                let (w, h) = (card.width(), card.height());
                input_size.set((w, h));
                vec![MorphRect::new(0.0, 0.0, w as f32, h as f32)]
            }
        });
        let first_draw = Rc::new(Cell::new(None));
        card.set_draw_func({
            let first_draw = first_draw.clone();
            move |_, _, width, height| {
                if first_draw.get().is_none() {
                    first_draw.set(Some((input_size.get(), (width, height))));
                }
            }
        });
        window.present();
        let deadline = Instant::now() + Duration::from_secs(3);
        while first_draw.get().is_none() && Instant::now() < deadline {
            gtk::glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(1));
        }
        window.close();

        let (input, drawn) = first_draw.get().expect("stage rendered a frame");
        assert!(drawn.0 > 0 && drawn.1 > 0);
        assert_eq!(input, drawn);
    }

    #[test]
    fn attached_panel_starts_directly_below_the_bar() {
        let defaults = style();
        let mut attached = defaults;
        attached.surface_margin = 0;
        attached.panel_margin = 0;
        attached.panel_bottom_margin = 0;
        configure(attached);
        assert_eq!(
            bar_to_monitor(MorphRect::new(100.0, 4.0, 30.0, 28.0)),
            MorphRect::new(100.0, 4.0, 30.0, 28.0)
        );
        assert_eq!(panel_top_in_stage(), BAR_HEIGHT);
        configure(defaults);
    }

    #[test]
    fn bar_rects_are_offset_by_the_layer_margins() {
        assert_eq!(
            bar_to_monitor(MorphRect::new(100.0, 4.0, 30.0, 28.0)),
            MorphRect::new(105.0, 9.0, 30.0, 28.0)
        );
    }

    #[test]
    fn stage_offsets_keep_previous_absolute_positions() {
        assert_eq!(style().surface_margin + panel_top_in_stage(), 54);
        assert_eq!(style().surface_margin + toast_top_in_stage(false), 59);
    }

    #[test]
    fn control_center_stage_fits_the_panel_and_monitor() {
        assert_eq!(control_center_stage_width(512, 2560), 512);
        assert_eq!(control_center_stage_width(512, 400), 390);
        assert_eq!(control_center_stage_width(512, 0), 1);
    }

    #[test]
    fn stage_requests_shrink_only_while_hidden() {
        assert_eq!(stage_width_request(800, 512, false), 512);
        assert_eq!(stage_width_request(512, 800, false), 800);
        assert_eq!(stage_width_request(800, 512, true), 800);
        assert_eq!(stage_width_request(512, 800, true), 800);
    }

    #[test]
    fn origins_map_with_the_real_stage_width_when_known() {
        assert_eq!(origin_stage_width(800, None), 800);
        assert_eq!(origin_stage_width(800, Some(0)), 800);
        assert_eq!(origin_stage_width(512, Some(640)), 640);
        // A just-grown request wins over the stale, narrower allocation.
        assert_eq!(origin_stage_width(800, Some(512)), 800);
    }

    #[test]
    fn toast_input_stays_below_the_bar() {
        let top = toast_top_in_stage(false) as f32;
        let arriving = MorphRect::new(0.0, 4.0, 400.0, 80.0);
        assert_eq!(
            toast_input_shape(arriving, false),
            Some(MorphRect::new(0.0, top, 400.0, 84.0 - top))
        );
        assert_eq!(
            toast_input_shape(MorphRect::new(0.0, 4.0, 160.0, 36.0), false),
            None
        );
        let settled = MorphRect::new(0.0, top, 400.0, 90.0);
        assert_eq!(toast_input_shape(settled, false), Some(settled));
    }

    #[test]
    fn fullscreen_toasts_share_edge_padding_and_remain_clickable_above_bar_height() {
        assert_eq!(toast_top_in_stage(true), TOAST_STAGE_PAD);
        let pad = TOAST_STAGE_PAD as f32;
        let card = MorphRect::new(pad, pad, 400.0, 90.0);
        assert_eq!(toast_input_shape(card, true), Some(card));
    }

    #[test]
    fn monitor_rects_map_into_a_top_right_stage() {
        let rect = MorphRect::new(2300.0, 9.0, 30.0, 28.0);
        assert_eq!(
            monitor_to_top_right_stage(rect, 2560, 512),
            MorphRect::new(257.0, 4.0, 30.0, 28.0)
        );
    }

    #[test]
    fn toasts_grow_from_the_island_or_a_top_center_pill() {
        let island = MorphRect::new(1080.0, 9.0, 400.0, 36.0);
        assert_eq!(
            toast_origin(Some(island), 2560, 400),
            MorphRect::new(0.0, 4.0, 400.0, 36.0)
        );
        assert_eq!(
            toast_origin(None, 1920, 400),
            MorphRect::new(120.0, 4.0, 160.0, 36.0)
        );
    }
}
