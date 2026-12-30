use std::sync::Arc;

use super::*;
use crate::model::{BatteryHistory, BatteryReading};

const AXIS_WIDTH: i32 = 44;

#[derive(Clone, Copy)]
enum Metric {
    Level,
    Draw,
}

impl Metric {
    fn samples(self, history: &BatteryHistory) -> &[BatteryReading] {
        match self {
            Self::Level => &history.level,
            Self::Draw => &history.draw_mw,
        }
    }

    fn max_gap(self) -> i64 {
        // UPower only logs level changes, whereas rates normally arrive every 30 s.
        match self {
            Self::Level => 600,
            Self::Draw => 90,
        }
    }

    fn format(self, value: u32) -> String {
        match self {
            Self::Level => format!("{value}%"),
            Self::Draw => format_watts(value),
        }
    }

    fn scale(self, min: u32, max: u32) -> (u32, u32) {
        match self {
            Self::Level => {
                let low = min.saturating_sub(1) / 10 * 10;
                (low, ((max / 10 + 1) * 10).min(100))
            }
            Self::Draw => (0, max.max(5000).div_ceil(5000).saturating_mul(5000)),
        }
    }
}

pub(super) struct HistoryView {
    pub(super) root: gtk::Box,
    graphs: [Graph; 2],
    history: RefCell<Arc<BatteryHistory>>,
    cursor: Cell<Option<i64>>,
}

struct Graph {
    root: gtk::Box,
    metric: Metric,
    summary: gtk::Label,
    high: gtk::Label,
    low: gtk::Label,
    area: gtk::DrawingArea,
    bounds: Cell<(u32, u32)>,
    overview: RefCell<String>,
}

impl HistoryView {
    pub(super) fn new() -> Rc<Self> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 4);
        root.add_css_class("battery-history");
        let view = Rc::new(Self {
            root,
            graphs: [
                Graph::new(Metric::Level, "Battery level"),
                Graph::new(Metric::Draw, "Battery draw"),
            ],
            history: RefCell::default(),
            cursor: Cell::new(None),
        });
        for (index, graph) in view.graphs.iter().enumerate() {
            view.root.append(&graph.root);
            let weak = Rc::downgrade(&view);
            graph.area.set_draw_func(move |area, cr, width, height| {
                if let Some(view) = weak.upgrade() {
                    let graph = &view.graphs[index];
                    let history = view.history.borrow();
                    graph.draw(
                        cr,
                        area.color(),
                        (width, height),
                        graph.metric.samples(&history),
                        view.cursor.get(),
                    );
                }
            });
            let motion = gtk::EventControllerMotion::new();
            let weak = Rc::downgrade(&view);
            let inspect = move |_: &gtk::EventControllerMotion, x: f64, _: f64| {
                if let Some(view) = weak.upgrade() {
                    let width = f64::from((view.graphs[index].area.width() - 6).max(1));
                    let age = ((1.0 - (x - 3.0) / width).clamp(0.0, 1.0)
                        * BatteryHistory::WINDOW as f64)
                        .round();
                    view.inspect(Some(age as i64));
                }
            };
            motion.connect_enter(inspect.clone());
            motion.connect_motion(inspect);
            let weak = Rc::downgrade(&view);
            motion.connect_leave(move |_| {
                if let Some(view) = weak.upgrade() {
                    view.inspect(None);
                }
            });
            graph.area.add_controller(motion);
        }
        let axis = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        axis.set_margin_start(AXIS_WIDTH);
        for (text, align) in [("1 h ago", 0.0), ("30 min ago", 0.5), ("Now", 1.0)] {
            let label = axis_label(text);
            label.set_xalign(align);
            label.set_hexpand(true);
            axis.append(&label);
        }
        axis.set_homogeneous(true);
        view.root.append(&axis);
        view
    }

    pub(super) fn update(&self, history: &Arc<BatteryHistory>) {
        self.history.replace(history.clone());
        for graph in &self.graphs {
            graph.update(graph.metric.samples(history));
        }
        self.root
            .set_visible(self.graphs.iter().any(|g| g.root.get_visible()));
        self.inspect(self.cursor.get());
    }

    fn inspect(&self, age: Option<i64>) {
        self.cursor.set(age);
        for graph in &self.graphs {
            if let Some(age) = age {
                let history = self.history.borrow();
                let samples = graph.metric.samples(&history);
                let value = reading_at(samples, age, graph.metric.max_gap())
                    .map(|v| graph.metric.format(v))
                    .unwrap_or_else(|| "—".into());
                graph.summary.set_label(&format!(
                    "{} min {:02} s ago   ·   {value}",
                    age / 60,
                    age % 60
                ));
            } else {
                graph.summary.set_label(&graph.overview.borrow());
            }
            graph.area.queue_draw();
        }
    }
}

fn reading_at(samples: &[BatteryReading], age: i64, gap: i64) -> Option<u32> {
    let at = samples.last()?.at - age;
    let index = samples.partition_point(|s| s.at <= at);
    let left = samples.get(index.checked_sub(1)?)?;
    if left.at == at {
        return left.value;
    }
    let right = samples.get(index)?;
    if right.at - left.at > gap || left.value.is_none() || right.value.is_none() {
        return None;
    }
    if at - left.at <= right.at - at {
        left.value
    } else {
        right.value
    }
}

fn axis_label(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.add_css_class("battery-axis");
    label.set_xalign(0.0);
    label
}

impl Graph {
    fn new(metric: Metric, title: &str) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let title = section_eyebrow(title);
        title.set_hexpand(true);
        header.append(&title);
        let summary = gtk::Label::new(None);
        summary.add_css_class("battery-summary");
        header.append(&summary);
        root.append(&header);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        let scale = gtk::Box::new(gtk::Orientation::Vertical, 0);
        scale.set_width_request(AXIS_WIDTH);
        let high = axis_label("");
        let low = axis_label("");
        high.set_valign(gtk::Align::Start);
        high.set_vexpand(true);
        scale.append(&high);
        scale.append(&low);
        row.append(&scale);
        let area = gtk::DrawingArea::new();
        area.add_css_class("battery-plot");
        area.set_content_height(60);
        area.set_hexpand(true);
        row.append(&area);
        root.append(&row);
        Self {
            root,
            metric,
            summary,
            high,
            low,
            area,
            bounds: Cell::new((0, 1)),
            overview: RefCell::default(),
        }
    }

    fn update(&self, samples: &[BatteryReading]) {
        let mut values = samples.iter().filter_map(|s| s.value).peekable();
        let Some(first) = values.next() else {
            self.root.set_visible(false);
            return;
        };
        self.root.set_visible(true);
        let collecting = values.peek().is_none();
        let (mut min, mut max, mut last) = (first, first, first);
        for value in values {
            min = min.min(value);
            max = max.max(value);
            last = value;
        }
        let (low, high) = self.metric.scale(min, max);
        self.bounds.set((low, high));
        let tick = |v| match self.metric {
            Metric::Level => format!("{v}%"),
            Metric::Draw => format!("{} W", v / 1000),
        };
        self.low.set_label(&tick(low));
        self.high.set_label(&tick(high));
        self.overview.replace(if collecting {
            "Collecting readings…".into()
        } else {
            match self.metric {
                Metric::Level => format!("{first}% → {last}%"),
                Metric::Draw => format!("Peak {}", format_watts(max)),
            }
        });
    }

    fn draw(
        &self,
        cr: &gtk::cairo::Context,
        color: gtk::gdk::RGBA,
        size: (i32, i32),
        samples: &[BatteryReading],
        cursor: Option<i64>,
    ) {
        let Some(now) = samples.last().map(|s| s.at) else {
            return;
        };
        let (low, high) = self.bounds.get();
        let width = f64::from(size.0) - 6.0;
        let height = f64::from(size.1) - 12.0;
        let x = |age: i64| 3.0 + width * (1.0 - age as f64 / BatteryHistory::WINDOW as f64);
        let y = |v: u32| 6.0 + height * f64::from(high - v) / f64::from(high - low);
        let ink = |alpha| {
            cr.set_source_rgba(
                color.red().into(),
                color.green().into(),
                color.blue().into(),
                alpha,
            )
        };
        ink(0.18);
        for fraction in [0.0, 0.5, 1.0] {
            cr.move_to(3.0, 6.0 + height * fraction);
            cr.line_to(width + 3.0, 6.0 + height * fraction);
        }
        cr.set_line_width(1.0);
        let _ = cr.stroke();
        cr.set_line_width(2.0);
        cr.set_line_join(gtk::cairo::LineJoin::Round);
        cr.set_line_cap(gtk::cairo::LineCap::Round);
        for segment in samples.chunk_by(|a, b| {
            a.value.is_some() && b.value.is_some() && b.at - a.at <= self.metric.max_gap()
        }) {
            if segment[0].value.is_none() {
                continue;
            }
            let start = x(now - segment[0].at);
            let last = segment[segment.len() - 1];
            let end = x(now - last.at);
            for sample in segment {
                cr.line_to(x(now - sample.at), y(sample.value.unwrap()));
            }
            ink(1.0);
            let _ = cr.stroke_preserve();
            cr.line_to(end, y(low));
            cr.line_to(start, y(low));
            cr.close_path();
            ink(0.12);
            let _ = cr.fill();
            if segment.len() == 1 || last.at == now {
                ink(1.0);
                cr.arc(end, y(last.value.unwrap()), 2.8, 0.0, std::f64::consts::TAU);
                let _ = cr.fill();
            }
        }
        if let Some(age) = cursor {
            ink(0.8);
            cr.set_line_width(1.0);
            cr.move_to(x(age), 0.0);
            cr.line_to(x(age), height + 12.0);
            let _ = cr.stroke();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a GTK display; run separately with --ignored"]
    fn history_recovers_from_missing_sensors_and_shares_the_cursor() {
        gtk::init().unwrap();
        let view = HistoryView::new();
        let mut history = Arc::new(BatteryHistory::default());
        view.update(&history);
        assert!(!view.root.get_visible());

        Arc::make_mut(&mut history).record(100, Some(75), None);
        view.update(&history);
        assert!(view.root.get_visible() && view.graphs[0].root.get_visible());
        assert!(!view.graphs[1].root.get_visible());

        Arc::make_mut(&mut history).record(110, Some(74), Some(12000));
        Arc::make_mut(&mut history).record(120, Some(73), Some(6000));
        view.update(&history);
        assert!(view.graphs[1].root.get_visible());
        view.inspect(Some(10));
        assert!(view.graphs[0].summary.text().ends_with("74%"));
        assert!(view.graphs[1].summary.text().ends_with("12.0 W"));
        view.inspect(None);
        assert_eq!(view.graphs[0].summary.text(), "75% → 73%");
        assert_eq!(view.graphs[1].summary.text(), "Peak 12.0 W");
    }

    #[test]
    fn scale_handles_flat_batteries_and_rounds_up_the_peak() {
        assert_eq!(Metric::Level.scale(0, 0), (0, 10));
        assert_eq!(Metric::Level.scale(100, 100), (90, 100));
        assert_eq!(Metric::Level.scale(50, 50), (40, 60));
        assert_eq!(Metric::Draw.scale(0, 0), (0, 5000));
        assert_eq!(Metric::Draw.scale(0, 12_300), (0, 15_000));
    }

    #[test]
    fn cursor_uses_nearest_reading_without_bridging_breaks() {
        let samples = [
            (100, Some(4)),
            (130, Some(7)),
            (160, None),
            (180, Some(3)),
            (300, Some(9)),
        ]
        .map(|(at, value)| BatteryReading { at, value });
        let at = |t: i64| reading_at(&samples, 300 - t, Metric::Draw.max_gap());
        assert_eq!(at(99), None);
        assert_eq!(at(110), Some(4));
        assert_eq!(at(120), Some(7));
        assert_eq!(at(140), None);
        assert_eq!(at(170), None);
        assert_eq!(at(180), Some(3));
        assert_eq!(at(250), None);
        assert_eq!(at(300), Some(9));
    }
}
