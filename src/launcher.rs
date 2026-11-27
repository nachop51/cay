use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::rc::Rc;

use gtk4::gio;
use gtk4::prelude::*;
use gtk4::{Align, Box as GtkBox, Button, Grid, Image, Orientation, Overlay};

use crate::audio::{AudioKind, AudioState, AudioTracker};
use crate::config::{parse_check, ActionKind, ButtonConfig, CheckKind, Config};
use crate::hypr::{self, WindowTracker};

/// Build the launcher widget — a `GtkBox` containing a `Grid` of icon
/// buttons populated from the user's config. Each button wires its
/// state to the appropriate tracker so its visual "active" indicator
/// updates without polling.
pub fn build(
    config: &Config,
    window_tracker: Rc<WindowTracker>,
    audio_tracker: Rc<AudioTracker>,
) -> GtkBox {
    let root = GtkBox::new(Orientation::Vertical, 0);
    root.add_css_class("launcher");
    root.set_halign(Align::End);
    root.set_valign(Align::Center);

    let grid = Grid::new();
    grid.add_css_class("launcher-grid");
    grid.set_row_spacing(6);
    grid.set_column_spacing(6);
    grid.set_halign(Align::End);
    grid.set_valign(Align::Center);

    let columns = config.columns.max(1) as i32;
    for (i, btn_cfg) in config.buttons.iter().enumerate() {
        let col = (i as i32) % columns;
        let row = (i as i32) / columns;
        let btn = build_button(
            btn_cfg.clone(),
            window_tracker.clone(),
            audio_tracker.clone(),
        );
        grid.attach(&btn, col, row, 1, 1);
    }

    root.append(&grid);
    root
}

fn build_button(
    cfg: ButtonConfig,
    window_tracker: Rc<WindowTracker>,
    audio_tracker: Rc<AudioTracker>,
) -> Button {
    let btn = Button::new();
    btn.add_css_class("launcher-btn");
    btn.set_tooltip_text(Some(&cfg.label));
    btn.set_can_focus(false);

    // Two stacked icons: the base is always visible by default; the
    // "active" overlay is invisible until the .active class on the button
    // flips the CSS opacity rules. When both icons are configured this
    // gives us a smooth crossfade between e.g. speaker and muted-speaker.
    let stack = Overlay::new();
    stack.set_halign(Align::Center);
    stack.set_valign(Align::Center);

    let img_base = Image::new();
    img_base.set_pixel_size(16);
    img_base.add_css_class("launcher-icon");
    img_base.add_css_class("launcher-icon-base");
    set_icon(&img_base, &cfg.icon);
    stack.set_child(Some(&img_base));

    let img_active = Image::new();
    img_active.set_pixel_size(16);
    img_active.add_css_class("launcher-icon");
    img_active.add_css_class("launcher-icon-active");
    // Fall back to the base icon if no `icon_active` is configured — the
    // CSS still keeps it hidden, so this is just to avoid an empty box if
    // someone later removes the .active class hiding rule.
    let active_spec = cfg.icon_active.as_deref().unwrap_or(&cfg.icon);
    set_icon(&img_active, active_spec);
    stack.add_overlay(&img_active);

    btn.set_child(Some(&stack));

    let check = cfg.check.as_ref().map(|s| parse_check(s));

    // Subscribe for state transitions. WeakRef keeps the tracker from
    // pinning widgets alive past the tree (even though everything here
    // lives for the program's lifetime in practice).
    match check {
        Some(CheckKind::Window(class)) => {
            let initial = window_tracker.is_open(&class);
            set_active(&btn, initial);
            let btn_weak = btn.downgrade();
            window_tracker.subscribe(move |c, open| {
                if c == class {
                    if let Some(b) = btn_weak.upgrade() {
                        set_active(&b, open);
                    }
                }
            });
        }
        Some(CheckKind::PipewireSourceMuted) => {
            wire_audio_button(&btn, &img_base, &img_active, AudioKind::Source, &audio_tracker);
        }
        Some(CheckKind::PipewireSinkMuted) => {
            wire_audio_button(&btn, &img_base, &img_active, AudioKind::Sink, &audio_tracker);
        }
        None => {}
    }

    let cfg_for_click = cfg.clone();
    let wt = window_tracker.clone();
    btn.connect_clicked(move |_| {
        execute_action(&cfg_for_click, &wt);
    });

    btn
}

fn execute_action(cfg: &ButtonConfig, window_tracker: &WindowTracker) {
    match cfg.action {
        ActionKind::Launch => spawn(&cfg.command),
        ActionKind::Toggle => {
            // If the check resolves to a window class and that class is
            // currently open, focus the existing window via Hyprland
            // instead of launching a duplicate process.
            let class = cfg.check.as_ref().and_then(|s| match parse_check(s) {
                CheckKind::Window(c) => Some(c),
                _ => None,
            });
            if let Some(class) = class {
                if window_tracker.is_open(&class) {
                    hypr::focus_class(&class);
                    return;
                }
            }
            spawn(&cfg.command);
        }
        ActionKind::Command => spawn(&cfg.command),
    }
}

fn spawn(cmd: &str) {
    // sh -c so shell features (variables, pipes, @DEFAULT_AUDIO_SOURCE@
    // expansion by wpctl, etc.) work as the user would expect in a terminal.
    let _ = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// For pipewire-source/sink buttons the icons are derived from live
/// state, not the config — the user's `icon`/`icon_active` fields are
/// ignored in favor of the standard freedesktop volume icons. This way
/// the speaker icon climbs from low → medium → high as the user turns
/// the volume up, and crossfades to muted when toggled.
fn wire_audio_button(
    btn: &Button,
    img_base: &Image,
    img_active: &Image,
    kind: AudioKind,
    audio_tracker: &Rc<AudioTracker>,
) {
    let initial = audio_tracker.state(kind);
    apply_audio_state(btn, img_base, img_active, kind, initial);

    let btn_weak = btn.downgrade();
    let img_base_weak = img_base.downgrade();
    let img_active_weak = img_active.downgrade();
    audio_tracker.subscribe(move |state| {
        if state.kind != kind {
            return;
        }
        let (Some(btn), Some(ib), Some(ia)) = (
            btn_weak.upgrade(),
            img_base_weak.upgrade(),
            img_active_weak.upgrade(),
        ) else {
            return;
        };
        apply_audio_state(&btn, &ib, &ia, kind, state);
    });
}

fn apply_audio_state(
    btn: &Button,
    img_base: &Image,
    img_active: &Image,
    kind: AudioKind,
    state: AudioState,
) {
    set_icon(img_base, volume_level_icon(kind, state.volume));
    set_icon(img_active, muted_icon(kind));
    set_active(btn, state.muted);
}

/// Pick a level-appropriate icon name. PipeWire volumes can exceed 1.0
/// when amplification is on, so the high bucket is open-ended.
fn volume_level_icon(kind: AudioKind, volume: f32) -> &'static str {
    let level = if volume < 0.34 {
        Level::Low
    } else if volume < 0.67 {
        Level::Medium
    } else {
        Level::High
    };
    match (kind, level) {
        (AudioKind::Sink, Level::Low) => "audio-volume-low-symbolic",
        (AudioKind::Sink, Level::Medium) => "audio-volume-medium-symbolic",
        (AudioKind::Sink, Level::High) => "audio-volume-high-symbolic",
        (AudioKind::Source, Level::Low) => "microphone-sensitivity-low-symbolic",
        (AudioKind::Source, Level::Medium) => "microphone-sensitivity-medium-symbolic",
        (AudioKind::Source, Level::High) => "microphone-sensitivity-high-symbolic",
    }
}

fn muted_icon(kind: AudioKind) -> &'static str {
    match kind {
        AudioKind::Sink => "audio-volume-muted-symbolic",
        AudioKind::Source => "microphone-sensitivity-muted-symbolic",
    }
}

#[derive(Copy, Clone)]
enum Level {
    Low,
    Medium,
    High,
}

fn set_active(btn: &Button, active: bool) {
    if active {
        btn.add_css_class("active");
    } else {
        btn.remove_css_class("active");
    }
}

/// Three-tier icon resolution:
///   1. Absolute or `~/`-prefixed path → load file directly.
///   2. Desktop app id (`firefox` → firefox.desktop) → pull the icon the
///      system already associates with that app, so it matches your
///      launcher and dock.
///   3. Anything else is treated as a GTK named icon from the current
///      icon theme (e.g. `audio-input-microphone-symbolic`).
fn set_icon(img: &Image, spec: &str) {
    if spec.starts_with('/') || spec.starts_with("~/") {
        let path: PathBuf = if let Some(rest) = spec.strip_prefix("~/") {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|h| h.join(rest))
                .unwrap_or_else(|| PathBuf::from(spec))
        } else {
            PathBuf::from(spec)
        };
        img.set_from_file(Some(&path));
        return;
    }

    if let Some(info) = lookup_desktop_app(spec) {
        if let Some(icon) = info.icon() {
            img.set_from_gicon(&icon);
            return;
        }
    }

    img.set_icon_name(Some(spec));
}

fn lookup_desktop_app(id: &str) -> Option<gio::DesktopAppInfo> {
    gio::DesktopAppInfo::new(&format!("{}.desktop", id))
        .or_else(|| gio::DesktopAppInfo::new(id))
}
