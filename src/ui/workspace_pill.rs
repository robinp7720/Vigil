//! The sliding active-workspace pill behind a workspace strip.
//!
//! While a trackpad swipe is in flight the pill sits wherever the compositor's
//! swipe progress puts it, frame by frame. Otherwise it springs to the active
//! workspace.
//!
//! The pill can run past the strip's end: toward a workspace the compositor has
//! not created yet, or off a button that just vanished. The strip then reserves
//! room up to the pill's edge, so whatever follows it slides along with the
//! pill instead of being painted over.
//!
//! When the strip reflows under a resting pill (a neighbouring button
//! collapsing away), the pill moves rigidly with its button rather than
//! springing after it.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;

use crate::swipe::{SwipeFeed, WorkspaceSwipe};

use super::morph::{MorphRect, Spring, SpringParams};
use super::morph_bin::animations_enabled;

/// Critically damped regardless of motion style: the pill glides into place
/// and never overshoots or wobbles.
const PILL_SPRING: SpringParams = SpringParams {
    damping_ratio: 1.0,
    angular_frequency: 22.0,
};

thread_local! {
    static PILLS: RefCell<Vec<Weak<PillState>>> = const { RefCell::new(Vec::new()) };
}

/// Resumes every idle pill; called on the main thread when a swipe starts.
pub fn wake_all() {
    PILLS.with(|pills| {
        pills.borrow_mut().retain(|pill| match pill.upgrade() {
            Some(pill) => {
                pill.ensure_ticking();
                true
            }
            None => false,
        });
    });
}

pub struct WorkspacePill {
    root: gtk::Overlay,
    state: Rc<PillState>,
}

/// Keeps the pill ticking while the strip animates its own layout.
pub struct PillHold(Rc<PillState>);

impl Drop for PillHold {
    fn drop(&mut self) {
        self.0.holds.set(self.0.holds.get().saturating_sub(1));
    }
}

struct PillState {
    output_name: String,
    root: gtk::Overlay,
    strip: gtk::Box,
    /// Distance between neighbouring buttons.
    gap: f32,
    layer: gtk::Fixed,
    pill: gtk::Box,
    buttons: RefCell<Vec<(String, gtk::Button)>>,
    active: RefCell<Option<String>>,
    motion: RefCell<Option<PillMotion>>,
    tick: RefCell<Option<gtk::TickCallbackId>>,
    last_frame_us: Cell<Option<i64>>,
    holds: Cell<usize>,
}

struct PillMotion {
    x: Spring,
    width: Spring,
    tracking: bool,
    /// The workspace and rect the pill was last heading to while at rest.
    anchor: Option<(String, MorphRect)>,
}

impl WorkspacePill {
    /// Wraps `strip` so the pill renders beneath its buttons, which sit `gap`
    /// pixels apart.
    pub fn new(strip: &gtk::Box, output_name: String, gap: f32) -> Self {
        let layer = gtk::Fixed::new();
        layer.set_can_target(false);
        let pill = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        pill.add_css_class("workspace-pill");
        pill.set_can_target(false);
        pill.set_visible(false);
        layer.put(&pill, 0.0, 0.0);

        // Both are overlays so only the strip is measured: the pill copies the
        // buttons' allocated height, and measuring it would feed any spare
        // height back into the strip and grow the bar on every frame. Overlays
        // draw in insertion order, so the pill stays beneath the buttons.
        let root = gtk::Overlay::new();
        root.add_overlay(&layer);
        root.add_overlay(strip);
        root.set_measure_overlay(strip, true);
        // Reserved room past the pill stays empty rather than stretching the strip.
        strip.set_halign(gtk::Align::Start);
        update_class(strip, "has-pill", animations_enabled());

        let state = Rc::new(PillState {
            output_name,
            root: root.clone(),
            strip: strip.clone(),
            gap,
            layer,
            pill,
            buttons: RefCell::new(Vec::new()),
            active: RefCell::new(None),
            motion: RefCell::new(None),
            tick: RefCell::new(None),
            last_frame_us: Cell::new(None),
            holds: Cell::new(0),
        });
        PILLS.with(|pills| pills.borrow_mut().push(Rc::downgrade(&state)));
        Self { root, state }
    }

    pub fn widget(&self) -> &gtk::Overlay {
        &self.root
    }

    /// Records the strip's buttons in display order and the active workspace.
    pub fn sync(&self, buttons: Vec<(String, gtk::Button)>, active: Option<String>) {
        *self.state.buttons.borrow_mut() = buttons;
        *self.state.active.borrow_mut() = active;
        self.state.ensure_ticking();
    }

    /// Follows the buttons every frame until the returned hold drops.
    pub fn hold(&self) -> PillHold {
        self.state.holds.set(self.state.holds.get() + 1);
        self.state.ensure_ticking();
        PillHold(self.state.clone())
    }
}

impl PillState {
    /// The active button already paints its own background without the
    /// has-pill class. Use that static rendering for reduced motion.
    fn show_static(&self) {
        if !self.strip.has_css_class("has-pill") {
            return;
        }
        self.pill.set_visible(false);
        self.motion.take();
        self.reserve_width(None);
        self.strip.remove_css_class("has-pill");
        self.strip.remove_css_class("pill-moving");
        for (_, button) in self.buttons.borrow().iter() {
            button.remove_css_class("under-pill");
        }
    }

    fn ensure_ticking(self: &Rc<Self>) {
        if !animations_enabled() {
            if let Some(tick) = self.tick.take() {
                tick.remove();
            }
            self.show_static();
            return;
        }
        update_class(&self.strip, "has-pill", true);
        if self.tick.borrow().is_some() {
            return;
        }
        self.last_frame_us.set(None);
        let weak = Rc::downgrade(self);
        let id = self.layer.add_tick_callback(move |_, clock| {
            let Some(state) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if !animations_enabled() {
                state.show_static();
                state.tick.take();
                return glib::ControlFlow::Break;
            }
            let now = clock.frame_time();
            let seconds = state
                .last_frame_us
                .replace(Some(now))
                .map_or(0.0, |last| (now - last) as f64 / 1_000_000.0);
            if state.frame(seconds) {
                glib::ControlFlow::Continue
            } else {
                state.tick.take();
                glib::ControlFlow::Break
            }
        });
        *self.tick.borrow_mut() = Some(id);
    }

    /// Advances one frame; returns whether the pill needs another.
    fn frame(&self, seconds: f64) -> bool {
        let Some(strip_origin) = self
            .strip
            .compute_point(&self.layer, &gtk::graphene::Point::zero())
        else {
            return true;
        };
        let rects = self
            .buttons
            .borrow()
            .iter()
            .filter_map(|(id, button)| {
                // Allocated size and the transformed center: CSS hover and arrival
                // transforms scale about the center, so the pill ignores them.
                let (width, height) = (button.width() as f32, button.height() as f32);
                if width <= 0.0 || height <= 0.0 {
                    return None;
                }
                let bounds = button.compute_bounds(&self.layer)?;
                let center_x = bounds.x() + bounds.width() * 0.5;
                let rect = MorphRect::new(center_x - width * 0.5, strip_origin.y(), width, height);
                Some((id.clone(), rect))
            })
            .collect::<Vec<_>>();
        if rects.len() < self.buttons.borrow().len() {
            // Not laid out yet; try again next frame.
            return true;
        }

        let swipe = SwipeFeed::global().sample(&self.output_name);
        let Some(target) = pill_target(
            &rects,
            self.active.borrow().as_deref(),
            swipe.as_ref(),
            self.gap,
        ) else {
            self.pill.set_visible(false);
            self.motion.take();
            self.reserve_width(None);
            update_class(&self.strip, "pill-moving", false);
            return swipe.is_some() || self.holds.get() > 0;
        };

        let params = PILL_SPRING;
        let mut motion = self.motion.borrow_mut();
        let motion = motion.get_or_insert_with(|| PillMotion {
            x: Spring::pixels(params, f64::from(target.rect.x)),
            width: Spring::pixels(params, f64::from(target.rect.width)),
            tracking: false,
            anchor: None,
        });

        let x = f64::from(target.rect.x);
        let width = f64::from(target.rect.width);
        if target.tracking {
            // Follow the fingers exactly. The release starts at rest: carried
            // momentum would overshoot the target.
            motion.x.snap(x);
            motion.width.snap(width);
        } else {
            // Same workspace, new place: the strip reflowed, so carry the pill
            // along instead of letting it trail its button.
            let active = self.active.borrow();
            if !motion.tracking
                && let Some((anchor_id, anchor)) = motion.anchor.as_ref()
                && active.as_deref() == Some(anchor_id.as_str())
            {
                motion.x.offset(f64::from(target.rect.x - anchor.x));
                motion
                    .width
                    .offset(f64::from(target.rect.width - anchor.width));
            }
            motion.x.retarget(x);
            motion.width.retarget(width);
            motion.x.advance(seconds);
            motion.width.advance(seconds);
        }
        motion.tracking = target.tracking;
        motion.anchor = if target.tracking {
            None
        } else {
            self.active.borrow().clone().map(|id| (id, target.rect))
        };

        let rect = MorphRect::new(
            motion.x.value() as f32,
            target.rect.y,
            motion.width.value().max(0.0) as f32,
            target.rect.height,
        );
        self.layer
            .move_(&self.pill, f64::from(rect.x), f64::from(rect.y));
        self.pill
            .set_size_request(rect.width.round() as i32, rect.height.round() as i32);
        self.pill.set_visible(true);
        self.reserve_width(reserved_width(
            strip_origin.x() + self.strip.width() as f32,
            rect.x + rect.width,
        ));

        let moving = motion.tracking || !motion.x.is_settled() || !motion.width.is_settled();
        update_class(&self.strip, "pill-moving", moving);
        let under = moving
            .then(|| nearest_button(&rects, rect.center_x()))
            .flatten();
        for (id, button) in self.buttons.borrow().iter() {
            update_class(button, "under-pill", under == Some(id.as_str()));
        }
        moving || self.holds.get() > 0
    }
}

impl PillState {
    /// Holds the strip's slot open to `width`, or releases it with `None`.
    ///
    /// A width request rather than an end margin: when the awaited workspace
    /// button appears, the strip grows into the reserved room during layout,
    /// before the next tick can recompute anything, so neighbours never jump.
    fn reserve_width(&self, width: Option<i32>) {
        let width = width.unwrap_or(-1);
        if self.root.width_request() != width {
            self.root.set_size_request(width, -1);
        }
    }
}

/// The width the strip's slot must span so the pill's trailing edge stays
/// inside it, or `None` while the pill fits within the strip. Both edges are in
/// the slot's coordinates.
fn reserved_width(strip_end: f32, pill_end: f32) -> Option<i32> {
    (pill_end - strip_end > 0.5).then(|| pill_end.ceil() as i32)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PillTarget {
    rect: MorphRect,
    tracking: bool,
}

/// Where the pill belongs this frame. During a swipe it interpolates from the
/// starting workspace toward its neighbour; a neighbour the strip does not show
/// yet (a workspace about to be created) is assumed one button pitch away.
fn pill_target(
    rects: &[(String, MorphRect)],
    active: Option<&str>,
    swipe: Option<&WorkspaceSwipe>,
    spacing: f32,
) -> Option<PillTarget> {
    let rect_of = |id: &str| {
        rects
            .iter()
            .find(|(candidate, _)| candidate == id)
            .map(|(_, rect)| *rect)
    };

    if let Some(swipe) = swipe
        && let Some(from) = rect_of(&swipe.from)
    {
        let progress = swipe.progress as f32;
        let to = swipe.to.as_deref().and_then(rect_of).unwrap_or_else(|| {
            let pitch = from.width + spacing;
            from.translated(pitch * progress.signum(), 0.0)
        });
        return Some(PillTarget {
            rect: from.lerp(to, progress.abs()),
            tracking: true,
        });
    }

    active.and_then(rect_of).map(|rect| PillTarget {
        rect,
        tracking: false,
    })
}

fn nearest_button(rects: &[(String, MorphRect)], center_x: f32) -> Option<&str> {
    rects
        .iter()
        .min_by(|(_, a), (_, b)| {
            (a.center_x() - center_x)
                .abs()
                .total_cmp(&(b.center_x() - center_x).abs())
        })
        .map(|(id, _)| id.as_str())
}

fn update_class(widget: &impl IsA<gtk::Widget>, class_name: &str, present: bool) {
    if widget.has_css_class(class_name) != present {
        if present {
            widget.add_css_class(class_name);
        } else {
            widget.remove_css_class(class_name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strip() -> Vec<(String, MorphRect)> {
        vec![
            ("1".to_string(), MorphRect::new(0.0, 0.0, 32.0, 28.0)),
            ("2".to_string(), MorphRect::new(34.0, 0.0, 32.0, 28.0)),
            ("3".to_string(), MorphRect::new(68.0, 0.0, 40.0, 28.0)),
        ]
    }

    fn swipe(from: &str, to: Option<&str>, progress: f64) -> WorkspaceSwipe {
        WorkspaceSwipe {
            from: from.to_string(),
            to: to.map(str::to_string),
            progress,
        }
    }

    #[test]
    #[ignore = "requires a GTK display; run separately with --ignored"]
    fn reduced_motion_uses_the_active_button_without_a_tick() {
        gtk::init().unwrap();
        let settings = gtk::Settings::default().unwrap();
        let initial = settings.is_gtk_enable_animations();
        settings.set_gtk_enable_animations(true);
        let strip = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        let button = gtk::Button::new();
        button.add_css_class("active");
        strip.append(&button);
        let pill = WorkspacePill::new(&strip, "test".into(), 2.);
        pill.sync(vec![("one".into(), button.clone())], Some("one".into()));
        assert!(pill.state.tick.borrow().is_some());

        settings.set_gtk_enable_animations(false);
        let _hold = pill.hold();
        wake_all();
        assert!(pill.state.tick.borrow().is_none());
        assert!(!strip.has_css_class("has-pill"));
        assert!(!pill.state.pill.is_visible());
        assert!(button.has_css_class("active"));
        settings.set_gtk_enable_animations(initial);
    }

    #[test]
    fn rests_on_the_active_workspace_without_a_swipe() {
        let target = pill_target(&strip(), Some("2"), None, 2.0).expect("target");
        assert_eq!(target.rect, MorphRect::new(34.0, 0.0, 32.0, 28.0));
        assert!(!target.tracking);
        assert_eq!(pill_target(&strip(), None, None, 2.0), None);
    }

    #[test]
    fn interpolates_toward_the_neighbour_during_a_swipe() {
        let forward = pill_target(&strip(), Some("2"), Some(&swipe("2", Some("3"), 0.5)), 2.0)
            .expect("target");
        assert_eq!(forward.rect, MorphRect::new(51.0, 0.0, 36.0, 28.0));
        assert!(forward.tracking);

        let back = pill_target(
            &strip(),
            Some("2"),
            Some(&swipe("2", Some("1"), -0.25)),
            2.0,
        )
        .expect("target");
        assert_eq!(back.rect, MorphRect::new(25.5, 0.0, 32.0, 28.0));
    }

    #[test]
    fn extrapolates_toward_a_workspace_the_strip_does_not_show() {
        let target = pill_target(&strip(), Some("3"), Some(&swipe("3", Some("4"), 0.5)), 2.0)
            .expect("target");
        assert_eq!(target.rect, MorphRect::new(89.0, 0.0, 40.0, 28.0));
    }

    #[test]
    fn ignores_swipes_from_workspaces_on_other_strips() {
        let target = pill_target(&strip(), Some("1"), Some(&swipe("9", Some("10"), 0.5)), 2.0)
            .expect("target");
        assert_eq!(target.rect, MorphRect::new(0.0, 0.0, 32.0, 28.0));
        assert!(!target.tracking);
    }

    #[test]
    fn reserves_room_only_while_the_pill_runs_past_the_strip() {
        assert_eq!(reserved_width(108.0, 108.0), None);
        assert_eq!(reserved_width(108.0, 66.0), None);
        assert_eq!(reserved_width(108.0, 108.4), None);
        assert_eq!(reserved_width(108.0, 129.2), Some(130));
    }

    #[test]
    fn nearest_button_follows_the_pill_center() {
        assert_eq!(nearest_button(&strip(), 40.0), Some("2"));
        assert_eq!(nearest_button(&strip(), 100.0), Some("3"));
    }
}
