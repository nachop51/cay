mod audio;
mod config;
mod hypr;
mod ipc;
mod island;
mod launcher;
mod mpris;
mod pill_widgets;
mod sysstats;

use std::process::ExitCode;
use std::rc::Rc;

use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{CssProvider, gdk};
use libadwaita as adw;

use crate::island::Island;

const APP_ID: &str = "dev.cay";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() > 1 {
        let cmd = args[1..].join(" ");
        return match ipc::send(&cmd) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("cay: failed to send '{}': {}", cmd, e);
                ExitCode::FAILURE
            }
        };
    }

    // Drop the one libadwaita warning about
    // `GtkSettings:gtk-application-prefer-dark-theme`. The property is
    // legitimately set in the user's gtk-4.0/settings.ini for legacy
    // GTK apps that don't link libadwaita; AdwStyleManager already
    // overrides the color scheme for our process via ForceDark below,
    // so the warning is noise. Filter only this exact message — every
    // other glib log goes through the default writer untouched.
    glib::log_set_writer_func(|level, fields| {
        for f in fields {
            if f.key() == "MESSAGE" {
                if let Some(s) = f.value_str() {
                    if s.contains("gtk-application-prefer-dark-theme") {
                        return glib::LogWriterOutput::Handled;
                    }
                }
            }
        }
        glib::log_writer_default(level, fields)
    });

    // adw::Application bootstraps libadwaita (no manual adw::init needed)
    // and wires up AdwStyleManager so the color scheme is managed the
    // way libadwaita expects — using gtk4::Application alongside adw::init
    // emits a runtime warning about gtk-application-prefer-dark-theme
    // being the unsupported way to do it.
    let app = adw::Application::builder().application_id(APP_ID).build();
    app.connect_startup(|_| {
        // Force the dark color scheme through AdwStyleManager so the
        // panel renders against its intended palette regardless of the
        // user's system preference.
        adw::StyleManager::default().set_color_scheme(adw::ColorScheme::ForceDark);
        load_css();
    });
    app.connect_activate(build);

    match app.run().value() {
        0 => ExitCode::SUCCESS,
        n => ExitCode::from(n as u8),
    }
}

fn load_css() {
    let provider = CssProvider::new();
    provider.load_from_string(include_str!("../style.css"));
    gtk4::style_context_add_provider_for_display(
        &gdk::Display::default().expect("no default display"),
        &provider,
        gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

fn build(app: &adw::Application) {
    let display = gdk::Display::default().expect("no default display");
    let monitors = display.monitors();

    let (mpris_rx, controls) = mpris::spawn();
    let cfg = config::load_or_default();
    let window_tracker = hypr::WindowTracker::new();
    let audio_tracker = audio::AudioTracker::new();
    let cfg = Rc::new(cfg);

    let mut islands: Vec<Rc<Island>> = Vec::new();
    for i in 0..monitors.n_items() {
        let Some(obj) = monitors.item(i) else { continue };
        let Ok(monitor) = obj.downcast::<gdk::Monitor>() else { continue };
        islands.push(Island::new(
            app,
            &monitor,
            controls.clone(),
            cfg.clone(),
            window_tracker.clone(),
            audio_tracker.clone(),
        ));
    }
    if islands.is_empty() {
        eprintln!("cay: no monitors found");
        return;
    }

    let islands = Rc::new(islands);

    // Re-anchor each island whenever the monitor list changes. Compositors
    // cycle outputs across session locks and DPMS resumes; without this
    // the layer-shell surfaces lose their per-monitor binding and pile
    // up on a single output (commonly seen after hyprlock unlocks).
    let islands_for_monitors = islands.clone();
    monitors.connect_items_changed(move |m, _, _, _| {
        for island in islands_for_monitors.iter() {
            island.rebind_monitor(m);
        }
    });

    // One shared MPRIS consumer broadcasts every snapshot to every island.
    let islands_for_mpris = islands.clone();
    glib::spawn_future_local(async move {
        while let Ok(evt) = mpris_rx.recv().await {
            for island in islands_for_mpris.iter() {
                island.apply_mpris(evt.clone());
            }
        }
    });

    // Hyprland fullscreen state → unmap islands on monitors whose active
    // workspace has a fullscreen window. Hyprland renders the Top layer
    // above fullscreen surfaces, so we have to hide the surface manually.
    let (fs_tx, fs_rx) = async_channel::unbounded::<()>();
    let fs_tx_kick = fs_tx.clone();
    hypr::subscribe_events(move |line| {
        let head = line.split_once(">>").map(|(h, _)| h).unwrap_or(&line);
        match head {
            "fullscreen" | "workspace" | "workspacev2" | "focusedmon"
            | "openwindow" | "closewindow" | "movewindow" | "movewindowv2" => {
                let _ = fs_tx.send_blocking(());
            }
            _ => {}
        }
    });
    // Initial sync — an island might start while a fullscreen window already exists.
    let _ = fs_tx_kick.send_blocking(());

    let islands_for_fs = islands.clone();
    glib::spawn_future_local(async move {
        while let Ok(()) = fs_rx.recv().await {
            let fs_mons = hypr::fullscreen_monitors();
            for island in islands_for_fs.iter() {
                let hide = island
                    .connector_name()
                    .map(|n| fs_mons.contains(&n))
                    .unwrap_or(false);
                island.set_surface_visible(!hide);
            }
        }
    });

    let (cmd_tx, cmd_rx) = async_channel::unbounded::<String>();
    if let Err(e) = ipc::serve(move |cmd| {
        let _ = cmd_tx.send_blocking(cmd);
    }) {
        eprintln!("cay: failed to bind IPC socket: {}", e);
    }

    let islands_for_ipc = islands.clone();
    glib::spawn_future_local(async move {
        while let Ok(cmd) = cmd_rx.recv().await {
            match cmd.as_str() {
                "toggle" => {
                    for island in islands_for_ipc.iter() {
                        island.toggle();
                    }
                }
                "show" => {
                    for island in islands_for_ipc.iter() {
                        island.show();
                    }
                }
                "hide" => {
                    for island in islands_for_ipc.iter() {
                        island.hide();
                    }
                }
                _ => eprintln!("cay: unknown command '{}'", cmd),
            }
        }
    });
}
