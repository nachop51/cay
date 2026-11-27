use std::cell::{Cell, RefCell};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::thread;

use gtk4::glib;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum AudioKind {
    Source,
    Sink,
}

/// Snapshot of a default source or sink. `volume` is 0.0 at minimum and
/// can exceed 1.0 if PipeWire's amplification is in use; consumers should
/// treat anything above 1.0 as "high".
#[derive(Copy, Clone, Debug)]
pub struct AudioState {
    pub kind: AudioKind,
    pub muted: bool,
    pub volume: f32,
}

type Listener = Box<dyn Fn(AudioState)>;

/// Tracks the default source and sink mute + volume. Event-driven via
/// `pactl subscribe` — each "change on source/sink" line re-queries the
/// current state via `wpctl get-volume` (which reports volume and mute
/// in a single line, e.g. "Volume: 0.50 [MUTED]"). No CPU when nothing
/// changes; queries happen only when the kernel tells us something did.
pub struct AudioTracker {
    source: Cell<AudioState>,
    sink: Cell<AudioState>,
    listeners: RefCell<Vec<Listener>>,
}

impl AudioTracker {
    pub fn new() -> Rc<Self> {
        let me = Rc::new(Self {
            source: Cell::new(query_state(AudioKind::Source)),
            sink: Cell::new(query_state(AudioKind::Sink)),
            listeners: RefCell::new(Vec::new()),
        });

        let (tx, rx) = async_channel::unbounded::<AudioState>();

        // Background reader of `pactl subscribe`. The child is held in
        // scope for the thread's lifetime; we exit (and drop it) only if
        // pactl itself dies.
        thread::spawn(move || {
            let mut child = match Command::new("pactl")
                .arg("subscribe")
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(c) => c,
                Err(_) => {
                    eprintln!("cay: failed to spawn `pactl subscribe`");
                    return;
                }
            };
            let Some(stdout) = child.stdout.take() else {
                return;
            };
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                // Lines look like: "Event 'change' on source #42"
                let kind = if line.contains(" on source") {
                    AudioKind::Source
                } else if line.contains(" on sink") {
                    AudioKind::Sink
                } else {
                    continue;
                };
                let state = query_state(kind);
                let _ = tx.send_blocking(state);
            }
            let _ = child.wait();
        });

        let me_clone = me.clone();
        glib::spawn_future_local(async move {
            while let Ok(state) = rx.recv().await {
                let prev = match state.kind {
                    AudioKind::Source => me_clone.source.replace(state),
                    AudioKind::Sink => me_clone.sink.replace(state),
                };
                // Notify only when something meaningful changed —
                // pactl emits a lot of "change" events for properties
                // we don't care about (e.g. peak level callbacks).
                if prev.muted != state.muted
                    || (prev.volume - state.volume).abs() > 0.001
                {
                    for cb in me_clone.listeners.borrow().iter() {
                        cb(state);
                    }
                }
            }
        });

        me
    }

    pub fn state(&self, kind: AudioKind) -> AudioState {
        match kind {
            AudioKind::Source => self.source.get(),
            AudioKind::Sink => self.sink.get(),
        }
    }

    pub fn subscribe<F>(&self, f: F)
    where
        F: Fn(AudioState) + 'static,
    {
        self.listeners.borrow_mut().push(Box::new(f));
    }
}

fn query_state(kind: AudioKind) -> AudioState {
    let target = match kind {
        AudioKind::Source => "@DEFAULT_AUDIO_SOURCE@",
        AudioKind::Sink => "@DEFAULT_AUDIO_SINK@",
    };
    let out = Command::new("wpctl")
        .arg("get-volume")
        .arg(target)
        .stderr(Stdio::null())
        .output();
    match out {
        Ok(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout);
            // "Volume: 0.50" or "Volume: 0.50 [MUTED]"
            let muted = s.contains("[MUTED]");
            let volume = s
                .split_whitespace()
                .nth(1)
                .and_then(|t| t.parse::<f32>().ok())
                .unwrap_or(0.0);
            AudioState {
                kind,
                muted,
                volume,
            }
        }
        _ => AudioState {
            kind,
            muted: false,
            volume: 0.0,
        },
    }
}
