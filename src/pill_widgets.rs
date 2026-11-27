use std::cell::Cell;
use std::f64::consts::PI;
use std::rc::Rc;
use std::time::Duration;

use chrono::Local;
use gtk4::cairo;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Align, Box as GtkBox, DrawingArea, Label, Orientation, Overlay, Stack, StackTransitionType,
    Widget,
};

use crate::sysstats::{Stats, StatsReader};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillWidget {
    Player,
    Clock,
    Stats,
}

impl PillWidget {
    fn stack_name(self) -> &'static str {
        match self {
            PillWidget::Player => "player",
            PillWidget::Clock => "clock",
            PillWidget::Stats => "stats",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "player" => Some(PillWidget::Player),
            "clock" => Some(PillWidget::Clock),
            "stats" | "system" | "sysstats" => Some(PillWidget::Stats),
            _ => None,
        }
    }
}

/// Closed-pill widget carousel. Owns a `gtk4::Stack` whose pages are the
/// individual slides; the user cycles between them with swipe or scroll.
/// MPRIS Active force-snaps to the Player slide via `snap_to`.
pub struct PillCarousel {
    stack: Stack,
    order: Vec<PillWidget>,
    current: Cell<usize>,
}

impl PillCarousel {
    pub fn new(
        player_slide: &Widget,
        mut enabled: Vec<PillWidget>,
        clock_24h: bool,
        pill_w: i32,
        pill_h: i32,
    ) -> Rc<Self> {
        if enabled.is_empty() {
            enabled = vec![PillWidget::Player, PillWidget::Clock, PillWidget::Stats];
        }
        // De-dup while preserving order so the user can't break cycle math
        // by listing the same widget twice.
        let mut order: Vec<PillWidget> = Vec::with_capacity(enabled.len());
        for w in enabled {
            if !order.contains(&w) {
                order.push(w);
            }
        }

        let stack = Stack::new();
        stack.add_css_class("pill-carousel");
        // Stack handles opacity (Crossfade). Slide + blur are layered on
        // top via CSS classes the carousel toggles in `animate_to()` —
        // see `.pill-slide-*` rules in style.css. Duration here matches
        // the CSS transition so the three effects finish together.
        stack.set_transition_type(StackTransitionType::Crossfade);
        stack.set_transition_duration(380);
        stack.set_size_request(pill_w, pill_h);
        stack.set_hhomogeneous(true);
        stack.set_vhomogeneous(true);

        for w in &order {
            match w {
                PillWidget::Player => {
                    stack.add_named(player_slide, Some(w.stack_name()));
                }
                PillWidget::Clock => {
                    let slide = build_clock_slide(clock_24h);
                    stack.add_named(&slide, Some(w.stack_name()));
                }
                PillWidget::Stats => {
                    let slide = build_stats_slide();
                    stack.add_named(&slide, Some(w.stack_name()));
                }
            }
        }

        let first = order.first().copied().unwrap_or(PillWidget::Player);
        stack.set_visible_child_name(first.stack_name());

        Rc::new(Self {
            stack,
            order,
            current: Cell::new(0),
        })
    }

    pub fn widget(&self) -> &Stack {
        &self.stack
    }

    /// Move `direction` steps through the enabled list. +1 = next, -1 = prev.
    /// Wraps at both ends. No-ops when fewer than two widgets are enabled.
    pub fn cycle(&self, direction: i32) {
        if self.order.len() < 2 {
            return;
        }
        let len = self.order.len() as i32;
        let cur = self.current.get() as i32;
        let next = (cur + direction).rem_euclid(len) as usize;
        self.animate_to(self.current.get(), next, direction);
    }

    /// Jump to a specific widget if it's in the enabled list. Used by the
    /// MPRIS Active handler to auto-surface the Player when a new track
    /// starts. Direction is chosen as the shortest path around the cycle
    /// so the slide feels natural rather than always coming from the same
    /// side.
    pub fn snap_to(&self, w: PillWidget) {
        let Some(idx) = self.order.iter().position(|x| *x == w) else {
            return;
        };
        let cur = self.current.get();
        if cur == idx {
            return;
        }
        let len = self.order.len();
        let forward = (idx + len - cur) % len;
        let direction = if forward <= len / 2 { 1 } else { -1 };
        self.animate_to(cur, idx, direction);
    }

    /// Drive the layered slide+blur+fade transition between two slides.
    /// Stack's Crossfade handles opacity; CSS classes handle translate
    /// and blur. The `enter` class is applied before the visibility swap
    /// so the incoming widget sits at its off-position from the moment
    /// it's first mapped, then removed on the next idle to trigger the
    /// CSS transition back to identity. The `exit` class drives the
    /// outgoing widget the other way and is scrubbed after the
    /// animation completes so the widget returns to identity for next
    /// time it's shown.
    fn animate_to(&self, from_idx: usize, to_idx: usize, direction: i32) {
        let from_name = self.order[from_idx].stack_name();
        let to_name = self.order[to_idx].stack_name();
        let from_widget = self.stack.child_by_name(from_name);
        let to_widget = self.stack.child_by_name(to_name);
        self.current.set(to_idx);

        // direction +1 = "next" → current exits to the left, new enters
        // from the right. Inverse for -1.
        let (exit_cls, enter_cls) = if direction > 0 {
            ("pill-slide-exit-left", "pill-slide-enter-right")
        } else {
            ("pill-slide-exit-right", "pill-slide-enter-left")
        };

        if let Some(w) = &to_widget {
            w.add_css_class(enter_cls);
        }
        if let Some(w) = &from_widget {
            w.add_css_class(exit_cls);
        }

        self.stack
            .set_transition_type(StackTransitionType::Crossfade);
        self.stack.set_visible_child_name(to_name);

        // Next idle: remove the enter class so the default transition
        // animates the incoming widget from off-position back to identity.
        let to_widget_idle = to_widget.clone();
        let enter_cls_owned = enter_cls.to_string();
        glib::idle_add_local_once(move || {
            if let Some(w) = to_widget_idle {
                w.remove_css_class(&enter_cls_owned);
            }
        });

        // After the full animation completes, strip the exit class so the
        // outgoing widget is at identity again the next time it surfaces.
        let from_widget_cleanup = from_widget.clone();
        let exit_cls_owned = exit_cls.to_string();
        glib::timeout_add_local(Duration::from_millis(450), move || {
            if let Some(w) = &from_widget_cleanup {
                w.remove_css_class(&exit_cls_owned);
            }
            glib::ControlFlow::Break
        });
    }
}

fn build_clock_slide(use_24h: bool) -> Widget {
    // Two stacked rows: heavy wide time on top, tracking-spaced date
    // below. Time uses Pango markup so the colon (or " " in 12h mode)
    // can carry an accent color without splitting into multiple Labels.
    let root = GtkBox::new(Orientation::Vertical, 0);
    root.add_css_class("pill-clock-slide");
    root.set_halign(Align::Center);
    root.set_valign(Align::Center);

    let time_label = Label::new(None);
    time_label.add_css_class("pill-clock-time");
    time_label.set_use_markup(true);
    time_label.set_halign(Align::Center);
    time_label.set_valign(Align::Center);

    let date_label = Label::new(None);
    date_label.add_css_class("pill-clock-date");
    date_label.set_halign(Align::Center);
    date_label.set_valign(Align::Center);

    root.append(&time_label);
    root.append(&date_label);

    let render = move || {
        let now = Local::now();
        let (time_markup, date_text) = if use_24h {
            (
                format!(
                    "{:02}<span foreground=\"#7dd3fc\">:</span>{:02}",
                    now.format("%H").to_string().parse::<u32>().unwrap_or(0),
                    now.format("%M").to_string().parse::<u32>().unwrap_or(0),
                ),
                now.format("%a %d %b").to_string().to_uppercase(),
            )
        } else {
            (
                format!(
                    "{}<span foreground=\"#7dd3fc\">:</span>{:02} <span size=\"x-small\" foreground=\"#9aa0a6\">{}</span>",
                    now.format("%-I"),
                    now.format("%M").to_string().parse::<u32>().unwrap_or(0),
                    now.format("%p"),
                ),
                now.format("%a %d %b").to_string().to_uppercase(),
            )
        };
        (time_markup, date_text)
    };

    let (m, d) = render();
    time_label.set_markup(&m);
    date_label.set_text(&d);

    let time_for_tick = time_label.clone();
    let date_for_tick = date_label.clone();
    // 1s cadence — the format only shows minutes, but ticking every second
    // means the clock recovers within a second of becoming visible after
    // a long suspend, instead of waiting up to 60s.
    glib::timeout_add_seconds_local(1, move || {
        let (m, d) = render();
        time_for_tick.set_markup(&m);
        date_for_tick.set_text(&d);
        glib::ControlFlow::Continue
    });

    root.upcast()
}

fn build_stats_slide() -> Widget {
    let reader = Rc::new(StatsReader::new());
    let has_gpu = reader.has_gpu();

    // Horizontal row of donut-ring cells. Each cell is an overlay
    // (DrawingArea ring + percentage label centered) above a tracking-
    // spaced metric name.
    let root = GtkBox::new(Orientation::Horizontal, 10);
    root.add_css_class("pill-stats-slide");
    root.set_halign(Align::Center);
    root.set_valign(Align::Center);

    let state = Rc::new(Cell::new(Stats::default()));

    let cpu_cell = make_stats_cell("CPU", state.clone(), |s| s.cpu);
    let ram_cell = make_stats_cell("RAM", state.clone(), |s| s.ram);
    root.append(&cpu_cell.column);
    root.append(&ram_cell.column);
    let gpu_cell = if has_gpu {
        let cell = make_stats_cell("GPU", state.clone(), |s| s.gpu.unwrap_or(0.0));
        root.append(&cell.column);
        Some(cell)
    } else {
        None
    };

    // Prime CPU baseline so the very first visible sample has a delta to
    // diff against, otherwise the ring would sit empty for ~1.5s.
    let _ = reader.sample();

    let state_t = state.clone();
    let reader_t = reader.clone();
    let cpu_cell_t = cpu_cell.clone();
    let ram_cell_t = ram_cell.clone();
    let gpu_cell_t = gpu_cell.clone();
    glib::timeout_add_local(Duration::from_millis(1500), move || {
        let snap = reader_t.sample();
        state_t.set(snap);
        cpu_cell_t.refresh(snap.cpu);
        ram_cell_t.refresh(snap.ram);
        if let Some(c) = &gpu_cell_t {
            c.refresh(snap.gpu.unwrap_or(0.0));
        }
        glib::ControlFlow::Continue
    });

    root.upcast()
}

#[derive(Clone)]
struct StatsCell {
    column: GtkBox,
    ring: DrawingArea,
    value: Label,
}

impl StatsCell {
    fn refresh(&self, v: f32) {
        let pct = (v.clamp(0.0, 1.0) * 100.0).round() as u32;
        self.value.set_text(&format!("{}", pct));
        self.ring.queue_draw();
    }
}

fn make_stats_cell(
    label: &str,
    state: Rc<Cell<Stats>>,
    selector: impl Fn(&Stats) -> f32 + 'static,
) -> StatsCell {
    let column = GtkBox::new(Orientation::Vertical, 0);
    column.add_css_class("pill-stats-col");
    column.set_halign(Align::Center);
    column.set_valign(Align::Center);

    // Donut ring + centered percentage as a stacked overlay so the
    // text renders via Pango (proper subpixel hinting) instead of
    // cairo's show_text which looks chunky at small sizes.
    let stack_overlay = Overlay::new();
    stack_overlay.add_css_class("pill-stats-ring-wrap");
    stack_overlay.set_halign(Align::Center);
    stack_overlay.set_valign(Align::Center);

    let ring = DrawingArea::new();
    ring.add_css_class("pill-stats-ring");
    ring.set_size_request(24, 24);
    ring.set_halign(Align::Center);
    ring.set_valign(Align::Center);
    ring.set_can_target(false);
    stack_overlay.set_child(Some(&ring));

    let value = Label::new(Some("0"));
    value.add_css_class("pill-stats-value");
    value.set_halign(Align::Center);
    value.set_valign(Align::Center);
    value.set_can_target(false);
    stack_overlay.add_overlay(&value);

    column.append(&stack_overlay);

    let name = Label::new(Some(label));
    name.add_css_class("pill-stats-label");
    name.set_halign(Align::Center);
    column.append(&name);

    let state_for_draw = state.clone();
    ring.set_draw_func(move |_, cr, w, h| {
        let snap = state_for_draw.get();
        let v = selector(&snap).clamp(0.0, 1.0) as f64;
        let w = w as f64;
        let h = h as f64;
        let cx = w / 2.0;
        let cy = h / 2.0;
        let stroke = 2.5;
        let radius = (w.min(h) / 2.0 - stroke / 2.0 - 0.5).max(2.0);

        cr.set_line_cap(cairo::LineCap::Round);
        cr.set_line_width(stroke);

        // Dim track.
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.12);
        cr.arc(cx, cy, radius, 0.0, 2.0 * PI);
        let _ = cr.stroke();

        // Filled arc — sweeps clockwise from 12 o'clock.
        if v > 0.005 {
            let (rr, gg, bb) = stats_color(v);
            cr.set_source_rgba(rr, gg, bb, 0.97);
            let start = -PI / 2.0;
            let end = start + 2.0 * PI * v;
            cr.arc(cx, cy, radius, start, end);
            let _ = cr.stroke();
        }
    });

    StatsCell { column, ring, value }
}

fn stats_color(v: f64) -> (f64, f64, f64) {
    if v < 0.5 {
        let t = v / 0.5;
        (
            lerp(0.30, 0.95, t),
            lerp(0.78, 0.65, t),
            lerp(0.45, 0.20, t),
        )
    } else {
        let t = ((v - 0.5) / 0.5).clamp(0.0, 1.0);
        (
            lerp(0.95, 0.92, t),
            lerp(0.65, 0.30, t),
            lerp(0.20, 0.30, t),
        )
    }
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}
