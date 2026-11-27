use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::env;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::rc::Rc;
use std::thread;

use gtk4::glib;

fn socket_path(name: &str) -> Option<PathBuf> {
    let runtime = env::var("XDG_RUNTIME_DIR").ok()?;
    let sig = env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
    Some(PathBuf::from(runtime).join("hypr").join(sig).join(name))
}

pub fn subscribe_events<F>(handler: F)
where
    F: Fn(String) + Send + 'static,
{
    let path = match socket_path(".socket2.sock") {
        Some(p) => p,
        None => return,
    };
    thread::spawn(move || {
        let conn = match UnixStream::connect(&path) {
            Ok(c) => c,
            Err(_) => return,
        };
        let reader = BufReader::new(conn);
        for line in reader.lines().map_while(Result::ok) {
            handler(line);
        }
    });
}

fn hyprctl(cmd: &[u8]) -> Option<String> {
    let path = socket_path(".socket.sock")?;
    let mut conn = UnixStream::connect(&path).ok()?;
    conn.write_all(cmd).ok()?;
    let mut output = String::new();
    conn.read_to_string(&mut output).ok()?;
    Some(output)
}

/// Names of monitors whose **currently active** workspace has a fullscreen
/// window. We only want to hide on monitors where the workspace the user is
/// looking at is fullscreen — a fullscreen window on some other workspace
/// of the same monitor (i.e. not visible) shouldn't affect us.
///
/// Implemented in two passes: `monitors` gives monitor → active workspace ID,
/// and `workspaces` gives per-workspace `hasfullscreen` along with the
/// workspace's monitor. We mark the monitor only when both align.
pub fn fullscreen_monitors() -> HashSet<String> {
    let mut result = HashSet::new();

    let monitors_out = match hyprctl(b"monitors") {
        Some(s) => s,
        None => return result,
    };
    let mut active_ws: HashMap<String, i32> = HashMap::new();
    let mut current_monitor: Option<String> = None;
    for line in monitors_out.lines() {
        // "Monitor DP-1 (ID 0):"
        if let Some(rest) = line.strip_prefix("Monitor ") {
            current_monitor = rest.split_whitespace().next().map(|s| s.to_string());
        } else {
            let trimmed = line.trim_start();
            if let Some(rest) = trimmed.strip_prefix("active workspace: ") {
                if let Some(id_str) = rest.split_whitespace().next() {
                    if let (Ok(id), Some(m)) = (id_str.parse::<i32>(), &current_monitor) {
                        active_ws.insert(m.clone(), id);
                    }
                }
            }
        }
    }

    let workspaces_out = match hyprctl(b"workspaces") {
        Some(s) => s,
        None => return result,
    };
    let mut ws_id: Option<i32> = None;
    let mut ws_monitor: Option<String> = None;
    for line in workspaces_out.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("workspace ID ").or_else(|| trimmed.strip_prefix("workspace ")) {
            // "workspace ID 5 (5) on monitor DP-1:" (<=0.56) or "workspace 5 (5) on monitor DP-1:" (>=0.57)
            ws_id = rest.split_whitespace().next().and_then(|s| s.parse().ok());
            ws_monitor = rest
                .split(" on monitor ")
                .nth(1)
                .map(|s| s.trim_end_matches(':').to_string());
        } else if let Some(val) = trimmed.strip_prefix("hasfullscreen: ") {
            if val == "1" {
                if let (Some(id), Some(mon)) = (ws_id, &ws_monitor) {
                    if active_ws.get(mon) == Some(&id) {
                        result.insert(mon.clone());
                    }
                }
            }
        }
    }

    result
}

/// Tell Hyprland to focus the first window whose class matches `class`.
/// Used by launcher buttons whose action is "toggle": if the app is already
/// running we surface its window instead of spawning a duplicate process.
///
/// The payload is a **Lua dispatcher expression**. Since the config was
/// migrated to Lua (~/.config/hypr/hyprland.lua), Hyprland evaluates a
/// `dispatch` request as `return hl.dispatch(<payload>)`, so the legacy
/// `focuswindow class:foo` word form is a Lua syntax error ("')' expected
/// near 'class'"). Roll this back to the word form if the config ever
/// reverts to hyprland.conf.
pub fn focus_class(class: &str) {
    let cmd = format!(
        r#"/dispatch hl.dsp.focus({{ window = "class:{}" }})"#,
        lua_str(class)
    );
    let _ = hyprctl(cmd.as_bytes());
}

/// Escape a value for interpolation into a Lua double-quoted string.
fn lua_str(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Parse `hyprctl clients` into (address, class) pairs. Used to seed
/// WindowTracker so the initial UI state matches reality before any
/// open/close events fire.
fn list_clients() -> Vec<(String, String)> {
    let Some(out) = hyprctl(b"clients") else {
        return Vec::new();
    };
    let mut result = Vec::new();
    let mut current_addr: Option<String> = None;
    for line in out.lines() {
        if let Some(rest) = line.strip_prefix("Window ") {
            // "Window 0xdeadbeef -> Title:"
            current_addr = rest
                .split_whitespace()
                .next()
                .map(|s| normalize_addr(s));
        } else {
            let trimmed = line.trim_start();
            if let Some(rest) = trimmed.strip_prefix("class: ") {
                if let Some(addr) = current_addr.take() {
                    result.push((addr, rest.to_string()));
                }
            }
        }
    }
    result
}

/// Hyprland reports addresses with `0x` prefix in `hyprctl clients` but
/// without the prefix in `openwindow`/`closewindow` events. Normalize to
/// no-prefix so the two sources agree on map keys.
fn normalize_addr(s: &str) -> String {
    s.strip_prefix("0x").unwrap_or(s).to_string()
}

type Listener = Box<dyn Fn(&str, bool)>;

/// Tracks which window classes are currently open. Event-driven via the
/// Hyprland event socket — zero CPU when nothing changes. Lives on the
/// main thread; UI code can synchronously query `is_open(class)` and
/// register `subscribe(...)` for transition callbacks.
///
/// We track both addresses (so closewindow can find the class) and a
/// per-class refcount (so closing one of several Firefox windows doesn't
/// flip the indicator off prematurely).
pub struct WindowTracker {
    addresses: RefCell<HashMap<String, String>>,
    classes: RefCell<HashMap<String, u32>>,
    listeners: RefCell<Vec<Listener>>,
}

impl WindowTracker {
    pub fn new() -> Rc<Self> {
        let me = Rc::new(Self {
            addresses: RefCell::new(HashMap::new()),
            classes: RefCell::new(HashMap::new()),
            listeners: RefCell::new(Vec::new()),
        });

        // Seed from the current window list so buttons start in the right
        // state even if no open/close event fires before the user looks.
        for (addr, class) in list_clients() {
            me.addresses.borrow_mut().insert(addr, class.clone());
            *me.classes.borrow_mut().entry(class).or_insert(0) += 1;
        }

        // Spawn an event subscriber on a background thread, forward each
        // line to the main thread via async-channel so all mutation stays
        // single-threaded.
        let (tx, rx) = async_channel::unbounded::<String>();
        subscribe_events(move |line| {
            let _ = tx.send_blocking(line);
        });

        let me_clone = me.clone();
        glib::spawn_future_local(async move {
            while let Ok(line) = rx.recv().await {
                me_clone.apply_event(&line);
            }
        });

        me
    }

    pub fn is_open(&self, class: &str) -> bool {
        self.classes
            .borrow()
            .get(class)
            .copied()
            .unwrap_or(0)
            > 0
    }

    /// Register a callback fired whenever a class transitions between
    /// "no windows" and "at least one window". The callback receives the
    /// class name and the new `is_open` state.
    pub fn subscribe<F>(&self, f: F)
    where
        F: Fn(&str, bool) + 'static,
    {
        self.listeners.borrow_mut().push(Box::new(f));
    }

    fn apply_event(&self, line: &str) {
        let Some((head, payload)) = line.split_once(">>") else {
            return;
        };
        match head {
            "openwindow" => {
                // "ADDR,WORKSPACE,CLASS,TITLE"  — title may itself contain commas.
                let mut parts = payload.splitn(4, ',');
                let (Some(addr), Some(_ws), Some(class)) =
                    (parts.next(), parts.next(), parts.next())
                else {
                    return;
                };
                let addr = normalize_addr(addr);
                let class = class.to_string();
                self.addresses.borrow_mut().insert(addr, class.clone());
                let mut classes = self.classes.borrow_mut();
                let entry = classes.entry(class.clone()).or_insert(0);
                let was = *entry;
                *entry += 1;
                drop(classes);
                if was == 0 {
                    self.notify(&class, true);
                }
            }
            "closewindow" => {
                let addr = normalize_addr(payload.trim());
                let Some(class) = self.addresses.borrow_mut().remove(&addr) else {
                    return;
                };
                let mut classes = self.classes.borrow_mut();
                let became_zero = if let Some(count) = classes.get_mut(&class) {
                    if *count > 0 {
                        *count -= 1;
                    }
                    *count == 0
                } else {
                    false
                };
                if became_zero {
                    classes.remove(&class);
                }
                drop(classes);
                if became_zero {
                    self.notify(&class, false);
                }
            }
            _ => {}
        }
    }

    fn notify(&self, class: &str, open: bool) {
        for cb in self.listeners.borrow().iter() {
            cb(class, open);
        }
    }
}
