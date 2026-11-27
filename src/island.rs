use std::cell::{Cell, RefCell};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gtk4::cairo;
use gtk4::gdk;
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use gdk_pixbuf::Pixbuf;
use gtk4::{
    Align, ApplicationWindow, Box as GtkBox, Button, ContentFit, DrawingArea,
    EventControllerMotion, EventControllerScroll, EventControllerScrollFlags, GestureClick,
    GestureDrag, Image, Label, Orientation, Overflow, Overlay, Picture, Revealer,
    RevealerTransitionType,
};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use libadwaita as adw;
use libadwaita::prelude::*;

use crate::audio::AudioTracker;
use crate::config::Config;
use crate::hypr::WindowTracker;
use crate::launcher;
use crate::mpris::{Controls, MprisEvent, PlaybackStatus};
use crate::pill_widgets::{PillCarousel, PillWidget};

// Surface (outer transparent layer-shell window) — sized to the expanded
// panel + ears plus a touch of headroom for spring overshoot and the
// idle-pill hover-scale (1.20×).
const SURFACE_W: i32 = 620;
const SURFACE_H: i32 = 170;

// Pill (idle) and panel (expanded) sizes for the visible inner island.
// Pill height of 36 sits between the original 28 and the briefly-tried
// 40, with a 6px outer corner radius (no longer a stadium) so the
// cover can be a visibly rounded square rather than collapsing to a
// circle. Width preserves the original ~6.43:1 aspect ratio.
const PILL_W: i32 = 231;
const PILL_H: i32 = 36;
const PANEL_W: i32 = 530;
const PANEL_H: i32 = 138;

// Width/height of each top-corner inverse-curve "ear". Ears live as
// siblings of the morphing overlay so the rounded-corner overflow on
// the panel doesn't clip them. They paint the upper-right (left ear)
// or upper-left (right ear) quarter of their bounding box, leaving
// the diagonally-opposite corner transparent — the result is a
// concave shoulder transitioning the panel's straight sides into a
// wider flat top, the "inverted mountain" silhouette.
const EAR_SIZE: i32 = 14;

// When opened via IPC with the pointer not over the island, auto-dismiss
// after this many ms so the panel doesn't sit there forever.
const IPC_AUTOCLOSE_MS: u64 = 4000;

// Album art square edge length in pixels. Sized to fill the panel's
// inner content height exactly: PANEL_H minus the uniform 14px panel
// padding on top and bottom = 138 − 28 = 110. This keeps the cover
// flush with the inner padding boundary on all sides, which is what
// makes the "image radius + padding = outer radius" concentric-corner
// design read as one cohesive shape.
const ART_SIZE: i32 = 105;
// Pre-scale target for the loaded Pixbuf. We render at ART_SIZE but
// keep the in-memory texture at a higher resolution so GTK's render-
// time downsample (ContentFit::Cover) has enough detail to produce
// crisp output — pre-scaling all the way down to 60 visibly softens
// edges, especially text-heavy YouTube thumbnails.
const ART_PIXBUF_SIZE: i32 = 256;

// Idle-pill "now playing" cover + visualizer. Sized so the cover hugs
// the pill's left rounded edge with a 5px inset. Concentric corner
// math: 8px outer pill radius − 5px padding = 3px inner cover radius,
// applied uniformly to the 26×26 cover (PILL_H 36 − 2×5 padding).
const PILL_ART_SIZE: i32 = 26;
const PILL_INSET: i32 = 5;
// Visualizer geometry: 5 thin rounded bars driven by layered sin
// waves. Bars are drawn as thick lines with round caps — cheaper than
// path-based rounded rects and produces the same look at this scale.
// Pulled in tighter than the previous pass so it reads as an accent
// rather than fighting the cover for attention.
const VIZ_BARS: usize = 5;
const VIZ_BAR_W: f64 = 2.0;
const VIZ_BAR_GAP: f64 = 2.5;
const VIZ_W: i32 = 26;
const VIZ_H: i32 = 14;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Idle,
    Expanded,
}

// Drives the closed-pill visualizer. `playing` gates the tick-callback's
// queue_draw — when nothing is playing we stop redrawing so the bars
// freeze at rest. `start` is a stable monotonic origin: subtracting it
// in the draw fn gives each frame the same elapsed-seconds value the
// sin waves are sampled at, so per-bar phases don't reset whenever
// MPRIS pings us with a new snapshot.
struct VizState {
    playing: bool,
    has_media: bool,
    start: Instant,
}

// Frozen MPRIS playback state plus the instant we sampled it, so the
// pill's duration label can extrapolate the current position forward
// while `status == Playing` without re-querying D-Bus every UI tick
// (MPRIS Position isn't included in PropertiesChanged signals).
struct PlaybackState {
    position: Duration,
    length: Option<Duration>,
    status: PlaybackStatus,
    sample_time: Instant,
}

pub struct Island {
    window: ApplicationWindow,
    shape: GtkBox,
    panel: GtkBox,
    overlay: Overlay,
    ear_left: GtkBox,
    ear_right: GtkBox,
    state: Cell<State>,
    pointer_inside: Cell<bool>,
    collapse_source: RefCell<Option<glib::SourceId>>,
    hover_out_source: RefCell<Option<glib::SourceId>>,
    collapsing_source: RefCell<Option<glib::SourceId>>,
    anim: RefCell<Option<adw::Animation>>,
    mpris_title: Label,
    mpris_artist: Label,
    mpris_title_revealer: Revealer,
    mpris_artist_revealer: Revealer,
    mpris_album: Label,
    mpris_album_revealer: Revealer,
    art_picture: Picture,
    art_fallback: Image,
    mpris_play_pause: Button,
    mpris_prev: Button,
    mpris_next: Button,
    mpris_cycle: Button,
    current_art_url: RefCell<Option<String>>,
    art_tx: async_channel::Sender<(String, Option<PathBuf>)>,
    pill_content: GtkBox,
    pill_art_picture: Picture,
    pill_art_fallback: Image,
    pill_title: Label,
    pill_duration: Label,
    pill_viz_button: GtkBox,
    visualizer: DrawingArea,
    viz_state: Rc<RefCell<VizState>>,
    playback: Rc<RefCell<Option<PlaybackState>>>,
    carousel: Rc<PillCarousel>,
    // Connector name (e.g. "HDMI-A-1") of the monitor this island was
    // created for. Stable across re-plugs / session locks, unlike the
    // gdk::Monitor object pointer which can be invalidated when the
    // compositor cycles outputs (notably during hyprlock teardown).
    connector: RefCell<Option<String>>,
}

impl Island {
    pub fn new(
        app: &adw::Application,
        monitor: &gdk::Monitor,
        controls: Controls,
        config: Rc<Config>,
        window_tracker: Rc<WindowTracker>,
        audio_tracker: Rc<AudioTracker>,
    ) -> Rc<Self> {
        let window = ApplicationWindow::builder().application(app).build();
        window.add_css_class("island");
        window.set_default_size(SURFACE_W, SURFACE_H);

        window.init_layer_shell();
        window.set_layer(Layer::Overlay);
        // Distinct namespace so compositor rules can target this surface
        // without also matching other gtk4-layer-shell clients (e.g. our
        // sibling status-bar). Lets users put `layerrule = order N, cay`
        // in hyprland.conf to keep this above other overlay-layer surfaces.
        window.set_namespace(Some("cay"));
        window.set_monitor(Some(monitor));
        window.set_anchor(Edge::Top, true);
        window.set_keyboard_mode(KeyboardMode::None);
        window.set_exclusive_zone(-SURFACE_H);

        // Outer transparent shell sized to the surface.
        let outer = GtkBox::new(Orientation::Vertical, 0);
        outer.add_css_class("island-outer");
        outer.set_size_request(SURFACE_W, SURFACE_H);
        outer.set_halign(Align::Fill);
        outer.set_valign(Align::Fill);

        // Inverse-curve ears: a horizontal row holds [ear_left,
        // morphing_overlay, ear_right]. The ears live OUTSIDE the
        // overlay's overflow:Hidden so their concave corners aren't
        // clipped, and they automatically track the overlay's left/
        // right edges as it grows. Their fade-in is delayed via CSS
        // so they only appear after the panel has finished morphing
        // (otherwise they'd "snap" into place around the small pill).
        let ears_row = GtkBox::new(Orientation::Horizontal, 0);
        ears_row.set_halign(Align::Center);
        ears_row.set_valign(Align::Start);

        let ear_left = GtkBox::new(Orientation::Vertical, 0);
        ear_left.add_css_class("cay-ear");
        ear_left.add_css_class("ear-left");
        ear_left.set_size_request(EAR_SIZE, EAR_SIZE);
        ear_left.set_valign(Align::Start);

        let ear_right = GtkBox::new(Orientation::Vertical, 0);
        ear_right.add_css_class("cay-ear");
        ear_right.add_css_class("ear-right");
        ear_right.set_size_request(EAR_SIZE, EAR_SIZE);
        ear_right.set_valign(Align::Start);

        // The morphing dark rectangle. We use an Overlay so that the
        // panel content can stay always-visible (sized to its natural
        // 440×100) while the surrounding rectangle grows/shrinks via the
        // empty `shape` widget that drives the Overlay's allocation.
        // overflow=Hidden + the rounded border-radius on .island-root
        // clips the panel to the rectangle, so content reveals from the
        // center outward as the rectangle grows.
        let overlay = Overlay::new();
        overlay.add_css_class("island-root");
        overlay.set_halign(Align::Center);
        overlay.set_valign(Align::Start);
        overlay.set_overflow(Overflow::Hidden);

        // Empty main child whose set_size_request drives Overlay size.
        // It has no children pushing its natural so the size_request
        // actually controls allocation.
        let shape = GtkBox::new(Orientation::Vertical, 0);
        shape.set_size_request(PILL_W, PILL_H);
        overlay.set_child(Some(&shape));

        // Panel content as overlay child. It's always at its natural
        // 440×100, centered inside the Overlay; when the Overlay is
        // smaller than the panel, the panel is clipped via overflow.
        let panel = GtkBox::new(Orientation::Horizontal, 18);
        panel.add_css_class("island-panel");
        panel.set_size_request(PANEL_W, PANEL_H);
        panel.set_halign(Align::Center);
        panel.set_valign(Align::Center);
        // Panel children (launcher buttons, mpris controls) extend past
        // the pill's input region when collapsed, and the CSS pointer-
        // events:none doesn't reliably propagate through GtkButton's
        // gesture controllers. Disable targeting at the GTK level so no
        // events reach panel children until we actually expand.
        panel.set_can_target(false);

        let (mpris_card, mpris_title, mpris_title_revealer, mpris_artist, mpris_artist_revealer,
             mpris_album, mpris_album_revealer, art_picture, art_fallback, art_wrap,
             mpris_prev, mpris_play_pause, mpris_next, mpris_cycle) = build_mpris_row();

        let mpris_section = GtkBox::new(Orientation::Vertical, 0);
        mpris_section.add_css_class("mpris-section");
        mpris_section.set_hexpand(false);
        mpris_section.set_halign(Align::Start);
        mpris_section.set_valign(Align::Center);
        mpris_section.append(&mpris_card);
        panel.append(&mpris_section);

        // Transparent spacer that takes all the leftover space in the
        // middle. This is the region the pill-state clip lands on, so
        // when collapsed the user sees an empty rectangle, not a
        // fragment of mpris/calendar content.
        let spacer = GtkBox::new(Orientation::Vertical, 0);
        spacer.set_hexpand(true);
        panel.append(&spacer);

        let launcher_section =
            launcher::build(&config, window_tracker.clone(), audio_tracker.clone());
        launcher_section.set_halign(Align::End);
        launcher_section.set_valign(Align::Center);
        launcher_section.set_hexpand(false);
        panel.append(&launcher_section);

        overlay.add_overlay(&panel);

        // Idle-pill content: a horizontal carousel of slides (Player,
        // Clock, Stats). Lives as its own overlay child so it stacks
        // above the empty `shape` but is independent of the panel's
        // fade-in/blur transitions — it belongs to the closed state,
        // not the expanded one. The Player slide holds the existing
        // cover + title + duration + visualizer; other slides take over
        // when the user swipes/scrolls to them.
        let (pill_content, carousel, pill_art_picture, pill_art_fallback, visualizer,
             pill_title, pill_duration, viz_button, pill_art_wrap) =
            build_pill_content(&config.pill);
        overlay.add_overlay(&pill_content);

        // Clicking the small pill cover focuses the active player's
        // window (same behavior as the expanded card's big cover). The
        // gesture claims so the overlay's expand-on-click doesn't also
        // fire from the same press.
        pill_art_wrap.set_cursor_from_name(Some("pointer"));
        let pill_art_click = GestureClick::new();
        pill_art_click.set_button(1);
        pill_art_wrap.add_controller(pill_art_click.clone());
        let controls_for_pill_art = controls.clone();
        // Mirror the expanded cover's press feedback: scale-down on press,
        // spring back on release. Same .pressed class as .mpris-art so the
        // CSS rule covers both surfaces.
        let pill_art_press = pill_art_wrap.clone();
        let pill_art_release = pill_art_wrap.clone();
        let pill_art_cancel = pill_art_wrap.clone();
        pill_art_click.connect_pressed(move |g, _, _, _| {
            pill_art_press.add_css_class("pressed");
            controls_for_pill_art.focus_player();
            g.set_state(gtk4::EventSequenceState::Claimed);
        });
        pill_art_click.connect_released(move |_, _, _, _| {
            pill_art_release.remove_css_class("pressed");
        });
        pill_art_click.connect_cancel(move |_, _| {
            pill_art_cancel.remove_css_class("pressed");
        });

        // Visualizer slot is clickable: pointer hover swaps bars →
        // play/pause icon (handled in CSS via :hover so we don't have
        // to race with the overlay's own motion controller), click
        // toggles playback through the same Controls channel the
        // expanded panel uses, and the gesture is claimed so the
        // overlay's expand-on-click doesn't also fire from the same
        // press.
        viz_button.set_cursor_from_name(Some("pointer"));
        let viz_click = GestureClick::new();
        viz_click.set_button(1);
        viz_button.add_controller(viz_click.clone());
        let controls_for_viz = controls.clone();
        viz_click.connect_pressed(move |g, _, _, _| {
            controls_for_viz.play_pause();
            g.set_state(gtk4::EventSequenceState::Claimed);
        });

        // Carousel cycling — swipe horizontally OR scroll the wheel over
        // the pill to advance/back. Claims the sequence as soon as the
        // pointer crosses the 30px threshold, so the overlay's click-
        // released handler doesn't also fire expand() on the same
        // press/release. Taps that never cross the threshold pass
        // through to expand or to viz/cover clicks unchanged.
        let drag = GestureDrag::new();
        drag.set_button(1);
        pill_content.add_controller(drag.clone());
        let carousel_for_update = carousel.clone();
        let fired = Rc::new(Cell::new(false));
        let fired_update = fired.clone();
        drag.connect_drag_update(move |g, dx, _dy| {
            if !fired_update.get() && dx.abs() > 30.0 {
                fired_update.set(true);
                carousel_for_update.cycle(if dx > 0.0 { -1 } else { 1 });
                g.set_state(gtk4::EventSequenceState::Claimed);
            }
        });
        let fired_end = fired.clone();
        drag.connect_drag_end(move |_, _, _| {
            fired_end.set(false);
        });

        // Horizontal scroll-wheel cycle. DISCRETE flag means we get one
        // event per notch instead of pixel-deltas, so one tick = one
        // slide. Propagation::Stop keeps the wheel event from bubbling
        // up to any other controller on the overlay.
        let scroll = EventControllerScroll::new(
            EventControllerScrollFlags::HORIZONTAL
                | EventControllerScrollFlags::VERTICAL
                | EventControllerScrollFlags::DISCRETE,
        );
        pill_content.add_controller(scroll.clone());
        let carousel_for_scroll = carousel.clone();
        scroll.connect_scroll(move |_, dx, dy| {
            // Accept either axis: most mice only emit vertical, while
            // touchpad horizontal swipes come in on dx. The dominant axis
            // wins.
            let d = if dx.abs() >= dy.abs() { dx } else { dy };
            if d.abs() > 0.1 {
                carousel_for_scroll.cycle(if d < 0.0 { -1 } else { 1 });
            }
            glib::Propagation::Stop
        });

        ears_row.append(&ear_left);
        ears_row.append(&overlay);
        ears_row.append(&ear_right);
        outer.append(&ears_row);
        window.set_child(Some(&outer));

        // SpringAnimations are created fresh per transition (see run_anim)
        // so we never run into "play on a finished animation" state issues.
        let (art_tx, art_rx) =
            async_channel::unbounded::<(String, Option<PathBuf>)>();

        let viz_state = Rc::new(RefCell::new(VizState {
            playing: false,
            has_media: false,
            start: Instant::now(),
        }));
        install_visualizer(&visualizer, viz_state.clone());

        let playback: Rc<RefCell<Option<PlaybackState>>> = Rc::new(RefCell::new(None));

        let me = Rc::new(Self {
            window: window.clone(),
            shape: shape.clone(),
            panel: panel.clone(),
            overlay: overlay.clone(),
            ear_left: ear_left.clone(),
            ear_right: ear_right.clone(),
            state: Cell::new(State::Idle),
            pointer_inside: Cell::new(false),
            collapse_source: RefCell::new(None),
            hover_out_source: RefCell::new(None),
            collapsing_source: RefCell::new(None),
            anim: RefCell::new(None),
            mpris_title,
            mpris_artist,
            mpris_title_revealer,
            mpris_artist_revealer,
            mpris_album,
            mpris_album_revealer,
            art_picture,
            art_fallback,
            mpris_play_pause,
            mpris_prev,
            mpris_next,
            mpris_cycle,
            current_art_url: RefCell::new(None),
            art_tx,
            pill_content: pill_content.clone(),
            pill_art_picture: pill_art_picture.clone(),
            pill_art_fallback: pill_art_fallback.clone(),
            pill_title: pill_title.clone(),
            pill_duration: pill_duration.clone(),
            pill_viz_button: viz_button.clone(),
            visualizer: visualizer.clone(),
            viz_state: viz_state.clone(),
            playback: playback.clone(),
            carousel: carousel.clone(),
            connector: RefCell::new(monitor.connector().map(|s| s.to_string())),
        });

        // Click-to-expand. Hover does NOT expand (avoids accidental opens).
        // GestureClick attached to the visible morphing area (overlay);
        // transport buttons inside the panel consume their own clicks
        // before bubbling up here.
        //
        // Fires on `released` rather than `pressed` so a horizontal drag
        // across the closed pill (which cycles the carousel) doesn't
        // expand the panel as soon as the user clicks down. GestureClick
        // only emits `released` when the press-to-release distance stays
        // within its internal click threshold — a real drag is cancelled
        // and never invokes this handler.
        let click = GestureClick::new();
        click.set_button(1);
        overlay.add_controller(click.clone());
        let me_for_click = me.clone();
        click.connect_released(move |g, _, _, _| {
            if me_for_click.state.get() == State::Idle {
                me_for_click.expand();
                g.set_state(gtk4::EventSequenceState::Claimed);
            }
        });

        // Pointer motion: track whether the pointer is currently inside
        // the visible island. We auto-collapse on leave (always), and
        // expand() also schedules a collapse if the pointer isn't here
        // yet — so an IPC-driven open dismisses itself if the user never
        // moves toward it.
        let motion = EventControllerMotion::new();
        overlay.add_controller(motion.clone());
        let me_for_enter = me.clone();
        motion.connect_enter(move |_, _, _| {
            me_for_enter.pointer_inside.set(true);
            me_for_enter.cancel_collapse();
            me_for_enter.cancel_hover_out();
            if me_for_enter.state.get() == State::Idle {
                me_for_enter.overlay.add_css_class("hovered");
            }
        });
        let me_for_leave = me.clone();
        motion.connect_leave(move |_| {
            me_for_leave.pointer_inside.set(false);
            me_for_leave.overlay.remove_css_class("hovered");
            if me_for_leave.state.get() == State::Idle {
                me_for_leave.overlay.add_css_class("hover-out");
                let me_timeout = me_for_leave.clone();
                let id = glib::timeout_add_local(Duration::from_millis(300), move || {
                    me_timeout.overlay.remove_css_class("hover-out");
                    *me_timeout.hover_out_source.borrow_mut() = None;
                    glib::ControlFlow::Break
                });
                *me_for_leave.hover_out_source.borrow_mut() = Some(id);
            }
            // Cancel any pending IPC autoclose, then collapse immediately.
            // The closing animation still plays; only the trigger is instant.
            me_for_leave.cancel_collapse();
            if me_for_leave.state.get() == State::Expanded {
                me_for_leave.collapse();
            }
        });

        // Wire MPRIS button clicks.
        let c1 = controls.clone();
        me.mpris_play_pause
            .connect_clicked(move |_| c1.play_pause());
        // Skip buttons trigger a one-shot slide-out / slide-back-in keyframe
        // on the inner icon. We alternate between two equivalent CSS classes
        // (`bump-a` ↔ `bump-b`) so GTK restarts the animation on every
        // click even when fired in rapid succession — without the swap,
        // re-adding the same class wouldn't replay the animation.
        let c2 = controls.clone();
        me.mpris_next.connect_clicked(move |btn| {
            c2.next();
            bump_class(btn);
        });
        let c3 = controls.clone();
        me.mpris_prev.connect_clicked(move |btn| {
            c3.previous();
            bump_class(btn);
        });
        let c4 = controls.clone();
        // Spin the icon 360° on click so switching the active player feels
        // like a deliberate gesture rather than a silent state change. The
        // `.spinning` class drives a one-shot keyframe animation that ends
        // back at 0° (visually identical to 360°), so the class can be
        // pulled off afterward without a visible counter-rotation.
        me.mpris_cycle.connect_clicked(move |btn| {
            c4.cycle_player();
            btn.remove_css_class("spinning");
            btn.add_css_class("spinning");
            let btn_for_timeout = btn.clone();
            glib::timeout_add_local(Duration::from_millis(480), move || {
                btn_for_timeout.remove_css_class("spinning");
                glib::ControlFlow::Break
            });
        });

        // Click on the cover focuses the active player's window. The
        // gesture claims the click so it doesn't bubble up to the
        // overlay's expand-on-click handler — though that handler
        // already no-ops when expanded, claiming is cheap insurance
        // and keeps interactions feeling discrete.
        art_wrap.set_cursor_from_name(Some("pointer"));
        let art_click = GestureClick::new();
        art_click.set_button(1);
        art_wrap.add_controller(art_click.clone());
        let c5 = controls.clone();
        // GtkBox doesn't enter :active on its own, so we toggle a CSS class
        // around the gesture to drive the scale-down / spring-back. Also
        // cleared on cancel so a drag that leaves the surface doesn't leave
        // the cover stuck in its pressed state.
        let art_press = art_wrap.clone();
        let art_release = art_wrap.clone();
        let art_cancel = art_wrap.clone();
        art_click.connect_pressed(move |g, _, _, _| {
            art_press.add_css_class("pressed");
            c5.focus_player();
            g.set_state(gtk4::EventSequenceState::Claimed);
        });
        art_click.connect_released(move |_, _, _, _| {
            art_release.remove_css_class("pressed");
        });
        art_click.connect_cancel(move |_, _| {
            art_cancel.remove_css_class("pressed");
        });

        // Album-art download consumer. Background threads run `curl` to
        // pull HTTPS URLs into a tmp file, then signal here so we can swap
        // the Image source on the GTK thread.
        let me_for_art = me.clone();
        glib::spawn_future_local(async move {
            while let Ok((url, path)) = art_rx.recv().await {
                if me_for_art.current_art_url.borrow().as_deref() != Some(&url) {
                    continue;
                }
                if let Some(p) = path {
                    if let Some(pb) = load_square_art(&p) {
                        let texture = gdk::Texture::for_pixbuf(&pb);
                        me_for_art.art_picture.set_paintable(Some(&texture));
                        me_for_art.art_picture.set_visible(true);
                        me_for_art.art_fallback.set_visible(false);
                        if let Some(small_pb) = load_pill_square_art(&pb) {
                            let small_tex = gdk::Texture::for_pixbuf(&small_pb);
                            me_for_art.pill_art_picture.set_paintable(Some(&small_tex));
                            me_for_art.pill_art_picture.set_visible(true);
                            me_for_art.pill_art_fallback.set_visible(false);
                        }
                    }
                }
            }
        });

        // Set initial input region once realized.
        window.connect_realize(|w| {
            apply_input_region(w, PILL_W, PILL_H);
        });

        // Periodic refresh of the pill-duration label. Extrapolates the
        // position forward from the last MPRIS snapshot while playing,
        // stays put when paused, and clears the label when there's no
        // track. 500ms is a good compromise between visible second-by-
        // second updates and idle cost.
        let me_for_tick = me.clone();
        glib::timeout_add_local(Duration::from_millis(500), move || {
            me_for_tick.refresh_duration_label();
            glib::ControlFlow::Continue
        });

        // Default empty MPRIS state.
        me.apply_mpris(MprisEvent::Inactive);

        window.present();
        me
    }

    // Re-anchor this island's surface to the monitor with our remembered
    // connector. Called when display.monitors() changes — without this,
    // a session-lock that briefly drops outputs (e.g. hyprlock) can
    // invalidate the gdk::Monitor we set at construction, leaving the
    // compositor to pile every island onto the same default monitor on
    // resume. Looking up by connector instead of by pointer survives
    // that cycle.
    pub fn rebind_monitor(self: &Rc<Self>, monitors: &gio::ListModel) {
        let Some(want) = self.connector.borrow().clone() else {
            return;
        };
        for i in 0..monitors.n_items() {
            let Some(obj) = monitors.item(i) else { continue };
            let Ok(mon) = obj.downcast::<gdk::Monitor>() else { continue };
            if mon.connector().as_deref() == Some(want.as_str()) {
                self.window.set_monitor(Some(&mon));
                return;
            }
        }
    }

    pub fn connector_name(&self) -> Option<String> {
        self.connector.borrow().clone()
    }

    /// Map / unmap the layer-shell surface. Used to hide the island when the
    /// monitor it lives on has a fullscreen window — Hyprland renders Top
    /// (and even Overlay) layers above fullscreen content, so the surface
    /// must actually be unmapped to get out of the way.
    pub fn set_surface_visible(&self, visible: bool) {
        self.window.set_visible(visible);
    }

    pub fn show(self: &Rc<Self>) {
        if self.state.get() == State::Idle {
            self.expand();
        }
    }

    pub fn hide(self: &Rc<Self>) {
        self.cancel_collapse();
        if self.state.get() == State::Expanded {
            self.collapse();
        }
    }

    pub fn toggle(self: &Rc<Self>) {
        match self.state.get() {
            State::Idle => self.show(),
            State::Expanded => self.hide(),
        }
    }

    fn expand(self: &Rc<Self>) {
        self.cancel_collapse();
        self.cancel_hover_out();
        if let Some(id) = self.collapsing_source.borrow_mut().take() {
            id.remove();
        }
        self.overlay.remove_css_class("collapsing");
        self.state.set(State::Expanded);
        // Drop the hover scale before morphing — combining the two
        // transforms produces a small visual jolt at the start.
        self.overlay.remove_css_class("hovered");
        // Allow panel children to receive events now that we're opening.
        // Also disable pill_content targeting so panel widgets in the
        // pill's overlap region (top of overlay) aren't shadowed by the
        // invisible viz hover-button sitting in front of them.
        self.panel.set_can_target(true);
        self.pill_content.set_can_target(false);
        // Panel content fades in via the .shown CSS class transition,
        // synchronized with the size morph below.
        self.panel.add_css_class("shown");
        self.ear_left.add_css_class("expanded");
        self.ear_right.add_css_class("expanded");
        // Drives the .island-root border-radius transition (smaller
        // radius when collapsed, larger when expanded) — keeps the
        // closed pill from looking over-rounded relative to its
        // height, and gives the expanded panel a more pronounced
        // hanging-tongue silhouette.
        self.overlay.add_css_class("expanded");
        // Fade the idle-pill cover/visualizer out before the panel
        // content fades in, so the two layers don't overlap visually
        // mid-morph.
        self.pill_content.add_css_class("expanded");
        self.run_anim(0.0, 1.0);
        // If the pointer is already over the island (typical for a
        // click-driven open), enter has fired and we leave the timer
        // alone. For an IPC-driven open with the cursor elsewhere, queue
        // an auto-dismiss so the panel doesn't sit there forever.
        if !self.pointer_inside.get() {
            self.schedule_collapse(IPC_AUTOCLOSE_MS);
        }
    }

    fn collapse(self: &Rc<Self>) {
        self.state.set(State::Idle);
        // Block events to panel children immediately — the collapse
        // animation continues to render them for a few hundred ms but
        // we don't want any of those frames to be clickable. Re-enable
        // pill_content targeting in the same beat so the viz hover-
        // button works again the moment the pill comes back.
        self.panel.set_can_target(false);
        self.pill_content.set_can_target(true);
        self.panel.remove_css_class("shown");
        self.ear_left.remove_css_class("expanded");
        self.ear_right.remove_css_class("expanded");
        self.overlay.remove_css_class("expanded");
        self.pill_content.remove_css_class("expanded");
        self.overlay.add_css_class("collapsing");
        let me_timeout = self.clone();
        let id = glib::timeout_add_local(Duration::from_millis(500), move || {
            me_timeout.overlay.remove_css_class("collapsing");
            *me_timeout.collapsing_source.borrow_mut() = None;
            glib::ControlFlow::Break
        });
        *self.collapsing_source.borrow_mut() = Some(id);
        self.run_anim(1.0, 0.0);
    }

    fn run_anim(self: &Rc<Self>, from: f64, to: f64) {
        // Drop the previous animation (if any) to stop its callback before
        // starting a fresh one. Reusing one Animation across cycles is
        // fragile: once it reaches `Finished`, set_value_from/to + play()
        // doesn't reliably restart it on every libadwaita version.
        if let Some(prev) = self.anim.borrow_mut().take() {
            prev.pause();
        }
        let shape = self.shape.clone();
        let window = self.window.clone();
        let target = adw::CallbackAnimationTarget::new(move |t| {
            let t = t.clamp(-0.04, 1.06);
            let w = lerp(PILL_W as f64, PANEL_W as f64, t).max(PILL_W as f64 * 0.85);
            let h = lerp(PILL_H as f64, PANEL_H as f64, t).max(PILL_H as f64 * 0.85);
            shape.set_size_request(w.round() as i32, h.round() as i32);
            apply_input_region(&window, w.round() as i32, h.round() as i32);
        });

        let anim: adw::Animation = if to > from {
            // Opening: clean ease-out size morph — no overshoot in size so
            // the overflow:hidden clip doesn't oscillate and make content
            // tremble. The bounce lives in the CSS transform keyframe on
            // .island-root.expanded instead, which scales everything as a
            // unit so nothing gets clipped differently mid-bounce.
            let timed = adw::TimedAnimation::new(&self.shape, from, to, 340, target);
            timed.set_easing(adw::Easing::EaseOutCubic);
            timed.upcast()
        } else {
            // Closing: monotonic ease-out, slower than the open. The
            // previous spring overshoot caused the clipping mask to
            // oscillate while the panel content was mid-fade, so any
            // still-visible pixels visibly trembled inside the moving
            // clip. A timed animation collapses the mask monotonically
            // and the longer duration (480ms) lets the content's CSS
            // fade-out finish well before the size finishes settling.
            let timed = adw::TimedAnimation::new(&self.shape, from, to, 480, target);
            timed.set_easing(adw::Easing::EaseOutCubic);
            timed.upcast()
        };
        anim.play();
        *self.anim.borrow_mut() = Some(anim);
    }

    fn schedule_collapse(self: &Rc<Self>, delay_ms: u64) {
        if self.state.get() != State::Expanded {
            return;
        }
        if let Some(id) = self.collapse_source.borrow_mut().take() {
            id.remove();
        }
        let me = self.clone();
        let id = glib::timeout_add_local(Duration::from_millis(delay_ms), move || {
            *me.collapse_source.borrow_mut() = None;
            if me.state.get() == State::Expanded && !me.pointer_inside.get() {
                me.collapse();
            }
            glib::ControlFlow::Break
        });
        *self.collapse_source.borrow_mut() = Some(id);
    }

    fn cancel_collapse(self: &Rc<Self>) {
        if let Some(id) = self.collapse_source.borrow_mut().take() {
            id.remove();
        }
    }

    fn cancel_hover_out(self: &Rc<Self>) {
        if let Some(id) = self.hover_out_source.borrow_mut().take() {
            id.remove();
        }
        self.overlay.remove_css_class("hover-out");
    }

    pub fn apply_mpris(self: &Rc<Self>, evt: MprisEvent) {
        // Card stays visible across all states so the layout doesn't
        // shift between "playing", "paused", and "no media". Only the
        // text, sensitivity, and icon change.
        match evt {
            MprisEvent::Inactive => {
                // Collapse the whole text column when nothing is playing so
                // the rows slide out in unison. We deliberately don't write
                // a "Nothing playing" placeholder — the empty cover slot
                // with its fallback icon is signal enough, and keeping a
                // placeholder in place would short-circuit the slide-out.
                self.mpris_title_revealer.set_reveal_child(false);
                self.mpris_artist_revealer.set_reveal_child(false);
                self.mpris_album_revealer.set_reveal_child(false);
                self.mpris_title.set_text("");
                self.mpris_artist.set_text("");
                self.mpris_album.set_text("");
                self.set_art(None);
                self.mpris_prev.set_sensitive(false);
                self.mpris_next.set_sensitive(false);
                self.mpris_play_pause.set_sensitive(false);
                self.mpris_play_pause.remove_css_class("is-playing");
                self.pill_viz_button.remove_css_class("playing");
                self.set_pill_media(false, false);
                self.pill_title.set_text("");
                self.pill_duration.set_text("");
                *self.playback.borrow_mut() = None;
            }
            MprisEvent::Active(snap) => {
                let title = if snap.title.is_empty() {
                    "Unknown title".to_string()
                } else {
                    snap.title.clone()
                };
                self.mpris_title.set_text(&title);
                self.mpris_artist.set_text(&snap.artist);
                self.mpris_album.set_text(&snap.album);
                // Reveal each row only when it has content. The Revealers
                // animate the height changes so the controls row glides
                // into its new vertical position instead of teleporting,
                // and the whole text column slides in together when a
                // track starts from the inactive state.
                self.mpris_title_revealer.set_reveal_child(true);
                self.mpris_artist_revealer
                    .set_reveal_child(!snap.artist.is_empty());
                self.mpris_album_revealer
                    .set_reveal_child(!snap.album.is_empty());
                self.set_art(snap.art_url.as_deref());
                self.mpris_prev.set_sensitive(snap.can_go_previous);
                self.mpris_next.set_sensitive(snap.can_go_next);
                self.mpris_play_pause.set_sensitive(true);
                let playing = snap.status == PlaybackStatus::Playing;
                if playing {
                    self.mpris_play_pause.add_css_class("is-playing");
                    self.pill_viz_button.add_css_class("playing");
                } else {
                    self.mpris_play_pause.remove_css_class("is-playing");
                    self.pill_viz_button.remove_css_class("playing");
                }
                self.set_pill_media(true, playing);
                self.pill_title.set_text(&title);
                // Auto-surface the Player slide whenever a new track loads
                // so the user always sees what just started — even if they
                // were viewing Clock or Stats. No-op if Player isn't in the
                // configured carousel list.
                self.carousel.snap_to(PillWidget::Player);
                *self.playback.borrow_mut() = Some(PlaybackState {
                    position: snap.position,
                    length: snap.length,
                    status: snap.status.clone(),
                    sample_time: Instant::now(),
                });
                self.refresh_duration_label();
            }
        }
    }

    /// Update the pill's duration label from the cached playback state,
    /// extrapolating position forward when playing. Called every 500ms
    /// by a glib timer plus once per `apply_mpris(Active)` so the label
    /// updates immediately on metadata change instead of waiting for
    /// the next tick.
    fn refresh_duration_label(self: &Rc<Self>) {
        let pb = self.playback.borrow();
        let Some(state) = pb.as_ref() else {
            self.pill_duration.set_text("");
            return;
        };
        let pos = match state.status {
            PlaybackStatus::Playing => state.position + state.sample_time.elapsed(),
            _ => state.position,
        };
        let pos = match state.length {
            // Don't let a stale extrapolation run past the end of the
            // track — keeps "3:25 / 3:24" from briefly flashing before
            // the next snapshot arrives.
            Some(len) if pos > len => len,
            _ => pos,
        };
        let text = match state.length {
            Some(len) => format!("{} / {}", fmt_duration(pos), fmt_duration(len)),
            None => fmt_duration(pos),
        };
        self.pill_duration.set_text(&text);
    }

    fn set_pill_media(self: &Rc<Self>, has_media: bool, playing: bool) {
        {
            let mut s = self.viz_state.borrow_mut();
            s.has_media = has_media;
            s.playing = playing;
        }
        if has_media {
            self.pill_content.add_css_class("has-media");
        } else {
            self.pill_content.remove_css_class("has-media");
        }
        // Force one redraw on state change so the bars settle to their
        // rest position when transitioning to paused — the tick callback
        // stops queueing draws as soon as `playing` flips false.
        self.visualizer.queue_draw();
    }

    fn set_art(self: &Rc<Self>, art_url: Option<&str>) {
        let show_fallback = || {
            self.art_picture.set_visible(false);
            self.art_picture.set_paintable(gdk::Paintable::NONE);
            self.art_fallback.set_visible(true);
            self.pill_art_picture.set_visible(false);
            self.pill_art_picture.set_paintable(gdk::Paintable::NONE);
            self.pill_art_fallback.set_visible(true);
        };
        let show_picture = |path: &std::path::Path| -> bool {
            let Some(pb) = load_square_art(path) else {
                return false;
            };
            let texture = gdk::Texture::for_pixbuf(&pb);
            self.art_picture.set_paintable(Some(&texture));
            self.art_picture.set_visible(true);
            self.art_fallback.set_visible(false);
            if let Some(small_pb) = load_pill_square_art(&pb) {
                let small_tex = gdk::Texture::for_pixbuf(&small_pb);
                self.pill_art_picture.set_paintable(Some(&small_tex));
                self.pill_art_picture.set_visible(true);
                self.pill_art_fallback.set_visible(false);
            }
            true
        };
        let Some(url) = art_url else {
            show_fallback();
            *self.current_art_url.borrow_mut() = None;
            return;
        };
        let already = self
            .current_art_url
            .borrow()
            .as_deref()
            .map(|u| u == url)
            .unwrap_or(false);
        let parsed = match url::Url::parse(url) {
            Ok(p) => p,
            Err(_) => {
                show_fallback();
                *self.current_art_url.borrow_mut() = None;
                return;
            }
        };
        match parsed.scheme() {
            "file" => {
                if let Ok(path) = parsed.to_file_path() {
                    if path.exists() && show_picture(&path) {
                        *self.current_art_url.borrow_mut() = Some(url.to_string());
                        return;
                    }
                }
                show_fallback();
                *self.current_art_url.borrow_mut() = None;
            }
            "http" | "https" => {
                if !already {
                    *self.current_art_url.borrow_mut() = Some(url.to_string());
                    show_fallback(); // placeholder until the download lands
                    fetch_art_async(url.to_string(), self.art_tx.clone());
                }
            }
            _ => {
                show_fallback();
                *self.current_art_url.borrow_mut() = None;
            }
        }
    }
}

/// Toggle a button between two equivalent "bump" classes to restart the
/// CSS keyframe animation on each call. Both `.bump-a` and `.bump-b` map
/// to the same `@keyframes` in style.css; the swap is what forces GTK to
/// re-evaluate the animation property and replay the slide.
fn bump_class(btn: &Button) {
    if btn.has_css_class("bump-a") {
        btn.remove_css_class("bump-a");
        btn.add_css_class("bump-b");
    } else {
        btn.remove_css_class("bump-b");
        btn.add_css_class("bump-a");
    }
}

fn build_mpris_row() -> (
    GtkBox,   // card root
    Label,    // title
    Revealer, // title_revealer (slides the title row in/out)
    Label,    // artist
    Revealer, // artist_revealer (slides the artist row in/out)
    Label,    // album
    Revealer, // album_revealer (slides the album row in/out)
    Picture,  // art_picture (file/cover)
    Image,    // art_fallback (icon shown when no cover)
    Overlay,  // art_wrap (clickable surface for the cover area)
    Button,   // prev
    Button,   // play_pause
    Button,   // next
    Button,   // cycle (switch active MPRIS player)
) {
    let card = GtkBox::new(Orientation::Horizontal, 10);
    card.add_css_class("mpris-row");
    card.set_halign(Align::Fill);
    card.set_valign(Align::Center);

    // Fixed-size square wrapper. We use Overlay rather than a vertical
    // Box because the loaded album-art Pixbuf is ART_PIXBUF_SIZE (256px)
    // — GtkPicture reports the texture's intrinsic size as its natural
    // request, which a Box would propagate up through the wrap and let
    // the column grow past ART_SIZE when an image loaded. Overlay lets
    // us mark the picture child as non-measuring, so only the fallback
    // (pinned to ART_SIZE × ART_SIZE below) drives the wrap's natural
    // size — the slot stays exactly ART_SIZE square regardless of
    // whether the placeholder or the loaded cover is currently showing.
    let art_wrap = Overlay::new();
    art_wrap.add_css_class("mpris-art");
    art_wrap.set_size_request(ART_SIZE, ART_SIZE);
    art_wrap.set_halign(Align::Start);
    art_wrap.set_valign(Align::Center);
    art_wrap.set_hexpand(false);
    art_wrap.set_vexpand(false);
    art_wrap.set_overflow(Overflow::Hidden);

    // Fallback is the main (always-present) overlay child — it owns the
    // wrap's natural size via its own size_request, so even when the
    // picture has no paintable yet the slot still measures as ART_SIZE.
    let art_fallback = Image::from_icon_name("audio-x-generic-symbolic");
    art_fallback.add_css_class("mpris-art-fallback");
    art_fallback.set_pixel_size(26);
    art_fallback.set_halign(Align::Center);
    art_fallback.set_valign(Align::Center);
    art_fallback.set_hexpand(true);
    art_fallback.set_vexpand(true);
    art_fallback.set_size_request(ART_SIZE, ART_SIZE);
    art_wrap.set_child(Some(&art_fallback));

    let art_picture = Picture::new();
    art_picture.set_can_shrink(true);
    art_picture.set_content_fit(ContentFit::Cover);
    art_picture.set_size_request(ART_SIZE, ART_SIZE);
    art_picture.set_halign(Align::Fill);
    art_picture.set_valign(Align::Fill);
    art_picture.set_hexpand(true);
    art_picture.set_vexpand(true);
    art_picture.set_visible(false);
    art_wrap.add_overlay(&art_picture);
    // Critical: don't let the texture's intrinsic 256-px request grow
    // the wrap. With this off, the picture is *allocated* the wrap's
    // size (ART_SIZE) but does not influence what that size is.
    art_wrap.set_measure_overlay(&art_picture, false);

    card.append(&art_wrap);

    let text_col = GtkBox::new(Orientation::Vertical, 1);
    text_col.set_hexpand(true);
    text_col.set_valign(Align::Center);

    let title = Label::new(None);
    title.add_css_class("mpris-title");
    title.set_halign(Align::Start);
    title.set_xalign(0.0);
    title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    title.set_max_width_chars(18);

    // Same SlideDown treatment as the album row so title/artist animate
    // in when a track starts and animate out when it ends, instead of
    // popping into/out of existence. Duration matches the album revealer
    // so the three rows collapse and expand in lockstep.
    let title_revealer = Revealer::new();
    title_revealer.set_transition_type(RevealerTransitionType::SlideDown);
    title_revealer.set_transition_duration(220);
    title_revealer.set_child(Some(&title));

    let artist = Label::new(None);
    artist.add_css_class("mpris-artist");
    artist.set_halign(Align::Start);
    artist.set_xalign(0.0);
    artist.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    artist.set_max_width_chars(18);

    let artist_revealer = Revealer::new();
    artist_revealer.set_transition_type(RevealerTransitionType::SlideDown);
    artist_revealer.set_transition_duration(220);
    artist_revealer.set_child(Some(&artist));

    let album = Label::new(None);
    album.add_css_class("mpris-album");
    album.set_halign(Align::Start);
    album.set_xalign(0.0);
    album.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    album.set_max_width_chars(18);

    // Wrap the album in a Revealer so the controls row glides into its new
    // position instead of teleporting when the track flips between
    // has-album and no-album. Without this, swapping a track whose album
    // is set for one whose album is empty (or vice versa) causes a hard
    // single-frame jump as set_visible(false) collapses the row's height.
    let album_revealer = Revealer::new();
    album_revealer.set_transition_type(RevealerTransitionType::SlideDown);
    album_revealer.set_transition_duration(220);
    album_revealer.set_child(Some(&album));

    let controls = GtkBox::new(Orientation::Horizontal, 4);
    controls.add_css_class("mpris-controls");
    controls.set_halign(Align::Start);
    controls.set_margin_top(2);

    let prev = Button::from_icon_name("media-skip-backward-symbolic");
    prev.add_css_class("mpris-btn");
    prev.add_css_class("mpris-btn-prev");

    // Play/pause is a stack of two icons (play + pause) rather than a
    // single auto-managed icon, so the swap between states can be a
    // proper crossfade-with-scale rather than an instant change. Same
    // pattern as the launcher's mute/unmute toggle. The `.is-playing`
    // class on the button drives which icon is visible via CSS.
    let play_pause = Button::new();
    play_pause.add_css_class("mpris-btn");
    play_pause.add_css_class("mpris-btn-primary");
    let pp_stack = Overlay::new();
    pp_stack.set_halign(Align::Center);
    pp_stack.set_valign(Align::Center);
    let pp_icon_play = Image::from_icon_name("media-playback-start-symbolic");
    pp_icon_play.set_pixel_size(16);
    pp_icon_play.add_css_class("mpris-pp-icon");
    pp_icon_play.add_css_class("mpris-pp-icon-play");
    pp_stack.set_child(Some(&pp_icon_play));
    let pp_icon_pause = Image::from_icon_name("media-playback-pause-symbolic");
    pp_icon_pause.set_pixel_size(16);
    pp_icon_pause.add_css_class("mpris-pp-icon");
    pp_icon_pause.add_css_class("mpris-pp-icon-pause");
    pp_stack.add_overlay(&pp_icon_pause);
    play_pause.set_child(Some(&pp_stack));

    let next = Button::from_icon_name("media-skip-forward-symbolic");
    next.add_css_class("mpris-btn");
    next.add_css_class("mpris-btn-next");

    // "Switch player" button — cycles to the next MPRIS bus name when
    // multiple players are active (e.g., Spotify + a YouTube tab).
    let cycle = Button::from_icon_name("media-playlist-repeat-symbolic");
    cycle.add_css_class("mpris-btn");
    cycle.add_css_class("mpris-btn-cycle");
    cycle.set_tooltip_text(Some("Switch active player"));

    controls.append(&prev);
    controls.append(&play_pause);
    controls.append(&next);
    controls.append(&cycle);

    text_col.append(&title_revealer);
    text_col.append(&artist_revealer);
    text_col.append(&album_revealer);
    text_col.append(&controls);

    card.append(&text_col);

    (
        card, title, title_revealer, artist, artist_revealer, album, album_revealer,
        art_picture, art_fallback, art_wrap, prev, play_pause, next, cycle,
    )
}

// Top-level builder for the closed-pill content. Wraps the Player slide
// (cover + title + duration + visualizer — the original "now playing"
// content) into a horizontal carousel that the user cycles through with
// swipe or scroll, alongside Clock and Stats slides. Pill visibility is
// no longer gated on having media — the carousel is always present when
// the panel is collapsed.
fn build_pill_content(
    pill_cfg: &crate::config::PillConfig,
) -> (
    GtkBox,             // pill_content wrapper (carries .pill-content class)
    Rc<PillCarousel>,
    Picture,            // pill_art_picture
    Image,              // pill_art_fallback
    DrawingArea,        // visualizer
    Label,              // pill_title
    Label,              // pill_duration
    GtkBox,             // viz_button
    GtkBox,             // pill_art_wrap
) {
    let pill_content = GtkBox::new(Orientation::Vertical, 0);
    pill_content.add_css_class("pill-content");
    pill_content.set_halign(Align::Center);
    pill_content.set_valign(Align::Start);
    pill_content.set_size_request(PILL_W, PILL_H);
    // Pill needs can_target=true so the viz hover-button (and any other
    // interactive child) can be picked at all — GTK4's gtk_widget_pick
    // returns NULL immediately when a parent has can_target=false, it
    // does NOT recurse into children. The toggle to false while the
    // panel is expanded happens in expand()/collapse() so the panel's
    // buttons remain clickable in the area where pill_content overlaps.
    pill_content.set_can_target(true);

    let (player_slide, pill_art_picture, pill_art_fallback, visualizer,
         pill_title, pill_duration, viz_button, pill_art_wrap) = build_player_slide();

    let enabled = pill_cfg
        .enabled
        .iter()
        .filter_map(|s| PillWidget::parse(s))
        .collect();
    let carousel = PillCarousel::new(
        player_slide.upcast_ref::<gtk4::Widget>(),
        enabled,
        pill_cfg.is_24h(),
        PILL_W,
        PILL_H,
    );
    pill_content.append(carousel.widget());

    (
        pill_content,
        carousel,
        pill_art_picture,
        pill_art_fallback,
        visualizer,
        pill_title,
        pill_duration,
        viz_button,
        pill_art_wrap,
    )
}

// The "now playing" slide: cover hugging the left rounded edge, track
// info in the middle, animated bar visualizer / play-pause hover icon
// on the right. Sized to fill the pill exactly so the content sits
// inside the rounded silhouette without bleeding past the corner
// radius. Visibility of the *internal* visualizer animation is still
// gated by the `has-media` CSS class (added/removed in `set_pill_media`),
// so when no MPRIS player is active this slide renders the fallback
// icon and the bars stay at rest.
fn build_player_slide() -> (
    GtkBox,      // row
    Picture,     // pill_art_picture
    Image,       // pill_art_fallback
    DrawingArea, // visualizer
    Label,       // pill_title
    Label,       // pill_duration
    GtkBox,      // viz_button (interactive wrapper; .playing class drives icon swap)
    GtkBox,      // pill_art_wrap (clickable cover surface)
) {
    let row = GtkBox::new(Orientation::Horizontal, 0);
    row.add_css_class("pill-player-slide");
    row.set_halign(Align::Center);
    row.set_valign(Align::Start);
    row.set_size_request(PILL_W, PILL_H);
    row.set_can_target(true);

    let art_wrap = GtkBox::new(Orientation::Vertical, 0);
    art_wrap.add_css_class("pill-art");
    art_wrap.set_size_request(PILL_ART_SIZE, PILL_ART_SIZE);
    art_wrap.set_halign(Align::Start);
    art_wrap.set_valign(Align::Center);
    // Explicitly pin expand=false on both axes. GTK4's hexpand/vexpand
    // cascade upward by default: any descendant with expand=true marks
    // its ancestors as expanding too. Without this pin, hexpand=true on
    // the Picture below would make `art_wrap` claim a share of the
    // leftover pill width, stretching the 22×22 slot into a 60-90×22
    // horizontal pill that Picture::Cover then upscales the texture
    // into — the "stretched cover" bug.
    art_wrap.set_hexpand(false);
    art_wrap.set_vexpand(false);
    art_wrap.set_overflow(Overflow::Hidden);
    art_wrap.set_margin_start(PILL_INSET);
    art_wrap.set_margin_top(PILL_INSET);
    art_wrap.set_margin_bottom(PILL_INSET);

    let art_picture = Picture::new();
    art_picture.set_can_shrink(true);
    art_picture.set_content_fit(ContentFit::Cover);
    art_picture.set_size_request(PILL_ART_SIZE, PILL_ART_SIZE);
    // Deliberately NOT setting hexpand/vexpand — the 22-px texture's
    // natural size already matches the wrap, so we don't need expand
    // flags to fill, and not setting them keeps the wrap's hexpand=false
    // pin above effective.
    art_picture.set_visible(false);
    art_wrap.append(&art_picture);

    let art_fallback = Image::from_icon_name("audio-x-generic-symbolic");
    art_fallback.add_css_class("pill-art-fallback");
    art_fallback.set_pixel_size(16);
    art_fallback.set_halign(Align::Center);
    art_fallback.set_valign(Align::Center);
    // Mirror the expanded-card fix: claim the full art-slot footprint so
    // the pill cover doesn't reflow when set_art swaps picture↔fallback.
    art_fallback.set_size_request(PILL_ART_SIZE, PILL_ART_SIZE);
    art_wrap.append(&art_fallback);

    row.append(&art_wrap);

    // Track-info middle column: title on top, elapsed/total duration
    // below. Takes the leftover horizontal space between the cover and
    // the visualizer. Ellipsize-end on the title for long names.
    let track_info = GtkBox::new(Orientation::Vertical, 0);
    track_info.add_css_class("pill-track-info");
    track_info.set_hexpand(true);
    track_info.set_halign(Align::Fill);
    track_info.set_valign(Align::Center);
    track_info.set_margin_start(8);
    track_info.set_margin_end(8);

    let title = Label::new(None);
    title.add_css_class("pill-track-title");
    title.set_halign(Align::Center);
    title.set_xalign(0.5);
    title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    title.set_single_line_mode(true);
    // Cap at ~22 chars before ellipsizing — long enough to read most
    // titles, short enough that the label's natural width fits in the
    // pill's middle column without pushing the cover/viz around.
    title.set_max_width_chars(22);

    let duration = Label::new(None);
    duration.add_css_class("pill-track-duration");
    duration.set_halign(Align::Center);
    duration.set_xalign(0.5);
    duration.set_single_line_mode(true);

    track_info.append(&title);
    track_info.append(&duration);
    row.append(&track_info);

    // Visualizer slot is an interactive wrapper: bars are the resting
    // visual, but on hover the bars fade out and a play/pause icon
    // fades in, letting the user toggle playback without expanding
    // the panel. The wrapper itself receives the pointer events; its
    // children are can_target=false so clicks land on the wrapper's
    // controllers regardless of where in the slot the pointer is.
    let viz_button = GtkBox::new(Orientation::Vertical, 0);
    viz_button.add_css_class("pill-viz-button");
    viz_button.set_can_target(true);
    viz_button.set_halign(Align::End);
    viz_button.set_valign(Align::Center);
    viz_button.set_margin_end(PILL_INSET + 4);

    let viz_stack = Overlay::new();
    viz_stack.set_size_request(VIZ_W, VIZ_H);
    viz_stack.set_can_target(false);

    let viz = DrawingArea::new();
    viz.add_css_class("pill-viz");
    viz.set_size_request(VIZ_W, VIZ_H);
    viz.set_can_target(false);
    viz_stack.set_child(Some(&viz));

    // Two stacked icons rather than one whose icon-name we swap on the
    // fly — Image's icon-name change is instant and ignores CSS
    // transitions. Keeping both around and toggling a `.playing` class
    // on viz_button lets us cross-fade them with rotate+scale, which
    // reads as a unified "spin" between play and pause states.
    let viz_icon_pause = Image::from_icon_name("media-playback-pause-symbolic");
    viz_icon_pause.add_css_class("pill-viz-icon");
    viz_icon_pause.add_css_class("pill-viz-icon-pause");
    viz_icon_pause.set_pixel_size(14);
    viz_icon_pause.set_halign(Align::Center);
    viz_icon_pause.set_valign(Align::Center);
    viz_icon_pause.set_can_target(false);
    viz_stack.add_overlay(&viz_icon_pause);

    let viz_icon_play = Image::from_icon_name("media-playback-start-symbolic");
    viz_icon_play.add_css_class("pill-viz-icon");
    viz_icon_play.add_css_class("pill-viz-icon-play");
    viz_icon_play.set_pixel_size(14);
    viz_icon_play.set_halign(Align::Center);
    viz_icon_play.set_valign(Align::Center);
    viz_icon_play.set_can_target(false);
    viz_stack.add_overlay(&viz_icon_play);

    viz_button.append(&viz_stack);
    row.append(&viz_button);

    (row, art_picture, art_fallback, viz, title, duration, viz_button, art_wrap)
}

// Wire the DrawingArea's draw_func + tick callback. The draw fn samples
// layered sin waves to give each bar its own pseudo-rhythm, then draws
// each bar as a thick line with round caps (cheaper than a path-based
// rounded rect and identical at this scale). The tick callback only
// queues redraws while `playing` is true; pause/inactive freezes the
// last frame at zero CPU.
fn install_visualizer(viz: &DrawingArea, state: Rc<RefCell<VizState>>) {
    let draw_state = state.clone();
    viz.set_draw_func(move |_, cr, w, h| {
        let (playing, has_media, elapsed) = {
            let s = draw_state.borrow();
            (s.playing, s.has_media, s.start.elapsed().as_secs_f64())
        };
        if !has_media {
            return;
        }
        let w = w as f64;
        let h = h as f64;
        let total = VIZ_BARS as f64 * VIZ_BAR_W + (VIZ_BARS as f64 - 1.0) * VIZ_BAR_GAP;
        let x0 = (w - total) / 2.0;
        let mid = h / 2.0;
        // Bars at rest hold a thin sliver so the visualizer reads as
        // present even while paused — fully collapsing them to zero
        // makes the pill look empty when MPRIS is sitting on a track.
        let rest_h = VIZ_BAR_W;
        let max_h = h - VIZ_BAR_W;

        cr.set_source_rgba(0.95, 0.95, 0.98, 0.88);
        cr.set_line_cap(cairo::LineCap::Round);
        cr.set_line_width(VIZ_BAR_W);
        for i in 0..VIZ_BARS {
            let phase = i as f64 * 1.07;
            // Two layered sin waves at incommensurate frequencies — the
            // beat between them keeps the bars from visibly looping.
            let f1 = 2.4 + (i as f64) * 0.21;
            let f2 = 5.1 + (i as f64) * 0.13;
            let env = if playing {
                let a = 0.5 + 0.5 * (elapsed * f1 + phase).sin();
                let b = 0.5 + 0.5 * (elapsed * f2 - phase * 0.7).sin();
                (0.62 * a + 0.38 * b).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let bar_h = rest_h + env * (max_h - rest_h);
            let cx = x0 + (i as f64) * (VIZ_BAR_W + VIZ_BAR_GAP) + VIZ_BAR_W / 2.0;
            let half = bar_h / 2.0;
            let y_top = mid - half + VIZ_BAR_W / 2.0;
            let y_bot = mid + half - VIZ_BAR_W / 2.0;
            cr.move_to(cx, y_top);
            // line_to back to the same point for a paused bar still
            // strokes a round-cap dot, which is the rest visual we want.
            cr.line_to(cx, y_bot.max(y_top));
        }
        let _ = cr.stroke();
    });

    let tick_state = state;
    viz.add_tick_callback(move |area, _| {
        let s = tick_state.borrow();
        if s.playing && s.has_media {
            area.queue_draw();
        }
        glib::ControlFlow::Continue
    });
}

fn fetch_art_async(
    url: String,
    tx: async_channel::Sender<(String, Option<PathBuf>)>,
) {
    let mut h = DefaultHasher::new();
    url.hash(&mut h);
    let suffix = url
        .rsplit('/')
        .next()
        .and_then(|s| s.split('?').next())
        .unwrap_or("");
    let ext = std::path::Path::new(suffix)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("img")
        .to_string();
    let hash = h.finish();
    let path: PathBuf = std::env::temp_dir().join(format!("notch-art-{:x}.{}", hash, ext));
    let url_thread = url.clone();
    std::thread::spawn(move || {
        // Try the requested URL first; if that fails AND it's a YouTube
        // maxresdefault (which doesn't exist for some older uploads),
        // retry with mqdefault. The on-disk path is keyed off the
        // canonical URL either way, so a future request hits the cache
        // without re-attempting the dead maxres URL.
        if !path.exists() {
            // Download to a unique .part file and rename to the final
            // cache path only on success. Writing curl's output directly
            // to `path` meant that a killed mid-flight download (app
            // crash, network drop) left a truncated JPEG behind, which
            // Pixbuf would then partially decode into a green/garbled
            // thumbnail. The per-process counter keeps two threads
            // racing on the same URL from clobbering each other's
            // .part files.
            static PART_COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = PART_COUNTER.fetch_add(1, Ordering::Relaxed);
            let part: PathBuf = std::env::temp_dir().join(format!(
                "notch-art-{:x}.{}.{}-{}.part",
                hash,
                ext,
                std::process::id(),
                n,
            ));
            let mut candidates = vec![url_thread.clone()];
            if let Some(fallback) = youtube_thumbnail_fallback(&url_thread) {
                candidates.push(fallback);
            }
            for cand in &candidates {
                let res = std::process::Command::new("curl")
                    // -f makes curl exit non-zero on 4xx instead of
                    // writing the error body to disk; without it the
                    // size check below can pass for HTML 404 pages.
                    .args(["-fsSL", "--max-time", "10", "-o"])
                    .arg(&part)
                    .arg(cand)
                    .status();
                let ok = res.map(|s| s.success()).unwrap_or(false)
                    && part.metadata().map(|m| m.len() > 100).unwrap_or(false);
                if ok {
                    // rename is atomic on the same filesystem (both
                    // paths live in temp_dir). If another thread won
                    // the race and already created `path`, just drop
                    // ours — both downloads have equivalent content.
                    if path.exists() {
                        let _ = std::fs::remove_file(&part);
                    } else {
                        let _ = std::fs::rename(&part, &path);
                    }
                    break;
                }
                let _ = std::fs::remove_file(&part);
            }
            // Belt-and-suspenders: if every candidate failed, the .part
            // file should already be gone, but make sure.
            let _ = std::fs::remove_file(&part);
        }
        let result = if path.exists() { Some(path) } else { None };
        let _ = tx.send_blocking((url, result));
    });
}

// Downsample an already-square pixbuf to the small pill-cover size.
// Critical detail: GtkPicture's natural width equals the paintable's
// intrinsic pixel width, and a horizontal box shrinks children from
// their natural toward their minimum proportionally. With the big
// 256-pixel texture in the small pill slot, the cover's natural width
// (256) plus the visualizer's (24) overshot the 180px pill, and the
// proportional shrink stopped at ~156px before reaching the 22px
// minimum — rendering the cover as a horizontal pill. Feeding Picture
// a 22-px pixbuf makes its natural width 22, so the slot ends up
// exactly square in layout.
fn load_pill_square_art(big_pb: &Pixbuf) -> Option<Pixbuf> {
    big_pb.scale_simple(
        PILL_ART_SIZE,
        PILL_ART_SIZE,
        gdk_pixbuf::InterpType::Bilinear,
    )
}

// Center-crop the source to a square and downsample to ART_PIXBUF_SIZE.
// Doing the crop in CPU (rather than relying on Picture's ContentFit
// at render time) keeps the texture's intrinsic dimensions square, so
// Picture's natural size doesn't leak the source's 16:9 aspect into
// the panel layout. Loaded at 4× ART_PIXBUF_SIZE on the long edge so
// the post-crop scale_simple still has detail to throw away.
fn load_square_art(path: &std::path::Path) -> Option<Pixbuf> {
    let pb = Pixbuf::from_file_at_scale(
        path,
        ART_PIXBUF_SIZE * 4,
        ART_PIXBUF_SIZE * 4,
        true,
    )
    .ok()?;
    let w = pb.width();
    let h = pb.height();
    let edge = w.min(h);
    let x = (w - edge) / 2;
    let y = (h - edge) / 2;
    let square = pb.new_subpixbuf(x, y, edge, edge);
    square.scale_simple(
        ART_PIXBUF_SIZE,
        ART_PIXBUF_SIZE,
        gdk_pixbuf::InterpType::Bilinear,
    )
}

// If the URL is a YouTube maxres thumbnail, return the mqdefault URL
// for the same video — that variant is universal (older videos that
// lack maxres still have it) and 16:9 (no letterboxing in our square
// crop). Returns None for anything else so we don't accidentally
// double-fetch unrelated URLs.
fn youtube_thumbnail_fallback(url: &str) -> Option<String> {
    if url.starts_with("https://i.ytimg.com/vi/") && url.ends_with("/maxresdefault.jpg") {
        Some(url.replace("/maxresdefault.jpg", "/mqdefault.jpg"))
    } else {
        None
    }
}

fn apply_input_region(window: &ApplicationWindow, inner_w: i32, inner_h: i32) {
    let Some(surface) = window.surface() else {
        return;
    };
    // The visible inner box is centered horizontally at the top.
    let x = (SURFACE_W - inner_w).max(0) / 2;
    let y = 0;
    let rect = cairo::RectangleInt::new(x, y, inner_w.max(1), inner_h.max(1));
    let region = cairo::Region::create_rectangle(&rect);
    surface.set_input_region(&region);
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

fn fmt_duration(d: Duration) -> String {
    let total = d.as_secs();
    let m = total / 60;
    let s = total % 60;
    format!("{}:{:02}", m, s)
}
