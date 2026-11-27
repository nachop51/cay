use std::collections::HashMap;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use futures_util::stream::StreamExt;
use tokio::sync::{mpsc, Notify};
use zbus::zvariant::{OwnedValue, Value};
use zbus::{Connection, Proxy};

const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";
const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaybackStatus {
    Playing,
    Paused,
    Stopped,
}

impl PlaybackStatus {
    fn parse(s: &str) -> Self {
        match s {
            "Playing" => Self::Playing,
            "Paused" => Self::Paused,
            _ => Self::Stopped,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PlayerSnapshot {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub art_url: Option<String>,
    pub status: PlaybackStatus,
    pub can_go_next: bool,
    pub can_go_previous: bool,
    /// Position reported by the player at the moment this snapshot was
    /// fetched. Consumers should treat it as a fix-point and extrapolate
    /// forward locally while `status == Playing` rather than re-fetching
    /// on every UI tick — MPRIS's Position property isn't included in
    /// PropertiesChanged signals and a 1s D-Bus roundtrip per second
    /// per active player would be wasteful.
    pub position: Duration,
    /// Track length from `mpris:length` in the metadata map. None when
    /// the player doesn't expose it (live streams, some browser tabs).
    pub length: Option<Duration>,
}

#[derive(Debug, Clone)]
pub enum MprisEvent {
    Active(PlayerSnapshot),
    Inactive,
}

#[derive(Debug, Clone, Copy)]
enum Cmd {
    PlayPause,
    Next,
    Previous,
    CyclePlayer,
    FocusPlayer,
}

#[derive(Clone)]
pub struct Controls {
    tx: mpsc::UnboundedSender<Cmd>,
}

impl Controls {
    pub fn play_pause(&self) {
        let _ = self.tx.send(Cmd::PlayPause);
    }
    pub fn next(&self) {
        let _ = self.tx.send(Cmd::Next);
    }
    pub fn previous(&self) {
        let _ = self.tx.send(Cmd::Previous);
    }
    pub fn cycle_player(&self) {
        let _ = self.tx.send(Cmd::CyclePlayer);
    }
    pub fn focus_player(&self) {
        if let Err(e) = self.tx.send(Cmd::FocusPlayer) {
            eprintln!("cay focus: send Cmd::FocusPlayer failed: {}", e);
        }
    }
}

pub fn spawn() -> (async_channel::Receiver<MprisEvent>, Controls) {
    let (event_tx, event_rx) = async_channel::unbounded::<MprisEvent>();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<Cmd>();

    thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(r) => r,
            Err(e) => {
                eprintln!("cay mpris: tokio runtime: {e}");
                return;
            }
        };
        rt.block_on(async move {
            if let Err(e) = run(event_tx, cmd_rx).await {
                eprintln!("cay mpris: fatal: {e}");
            }
        });
    });

    (event_rx, Controls { tx: cmd_tx })
}

async fn run(
    events: async_channel::Sender<MprisEvent>,
    mut cmds: mpsc::UnboundedReceiver<Cmd>,
) -> zbus::Result<()> {
    let conn = Connection::session().await?;

    let dbus = zbus::fdo::DBusProxy::new(&conn).await?;
    let mut name_owner_changes = dbus.receive_name_owner_changed().await?;

    let active: Arc<tokio::sync::Mutex<Option<String>>> = Arc::new(tokio::sync::Mutex::new(None));

    // Notified whenever the active player changes (cycle, name-owner
    // change, etc.) — wakes the watch loop so it can resubscribe to the
    // new player's properties without waiting for the old one to emit.
    let resubscribe: Arc<Notify> = Arc::new(Notify::new());

    pick_and_emit(&conn, &active, &events).await;

    let conn_for_cmds = conn.clone();
    let active_for_cmds = active.clone();
    let events_for_cmds = events.clone();
    let resubscribe_for_cmds = resubscribe.clone();
    tokio::spawn(async move {
        while let Some(cmd) = cmds.recv().await {
            match cmd {
                Cmd::CyclePlayer => {
                    if let Err(e) = cycle_to_next(
                        &conn_for_cmds,
                        &active_for_cmds,
                        &events_for_cmds,
                    )
                    .await
                    {
                        eprintln!("cay mpris: cycle: {e}");
                    }
                    resubscribe_for_cmds.notify_one();
                }
                Cmd::FocusPlayer => {
                    let bus_name = match active_for_cmds.lock().await.clone() {
                        Some(n) => n,
                        None => continue,
                    };
                    focus_player(&conn_for_cmds, &bus_name).await;
                }
                _ => {
                    let bus_name = match active_for_cmds.lock().await.clone() {
                        Some(n) => n,
                        None => continue,
                    };
                    if let Err(e) = dispatch(&conn_for_cmds, &bus_name, cmd).await {
                        eprintln!("cay mpris: cmd {:?}: {e}", cmd);
                    }
                }
            }
        }
    });

    let conn_for_props = conn.clone();
    let active_for_props = active.clone();
    let events_for_props = events.clone();
    let resubscribe_for_watch = resubscribe.clone();
    tokio::spawn(async move {
        if let Err(e) = watch_active_player(
            conn_for_props,
            active_for_props,
            events_for_props,
            resubscribe_for_watch,
        )
        .await
        {
            eprintln!("cay mpris: watch loop: {e}");
        }
    });

    while let Some(signal) = name_owner_changes.next().await {
        let args = match signal.args() {
            Ok(a) => a,
            Err(_) => continue,
        };
        let name: &str = &args.name;
        if !name.starts_with(MPRIS_PREFIX) {
            continue;
        }
        pick_and_emit(&conn, &active, &events).await;
        resubscribe.notify_one();
    }
    Ok(())
}

async fn watch_active_player(
    conn: Connection,
    active: Arc<tokio::sync::Mutex<Option<String>>>,
    events: async_channel::Sender<MprisEvent>,
    resubscribe: Arc<Notify>,
) -> zbus::Result<()> {
    loop {
        let bus_name = active.lock().await.clone();
        match bus_name {
            None => {
                // Sleep a bit, but wake immediately if cycle/name-owner
                // change told us a new player is active.
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                    _ = resubscribe.notified() => {}
                }
            }
            Some(name) => {
                let props = match zbus::fdo::PropertiesProxy::builder(&conn)
                    .destination(name.clone())?
                    .path(MPRIS_PATH)?
                    .build()
                    .await
                {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!("cay mpris: properties proxy: {e}");
                        let mut g = active.lock().await;
                        if g.as_deref() == Some(name.as_str()) {
                            *g = None;
                        }
                        continue;
                    }
                };
                let mut stream = match props.receive_properties_changed().await {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("cay mpris: subscribe properties: {e}");
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        continue;
                    }
                };
                loop {
                    tokio::select! {
                        signal = stream.next() => {
                            match signal {
                                Some(_) => {
                                    let still = active.lock().await.clone();
                                    if still.as_deref() != Some(name.as_str()) {
                                        break;
                                    }
                                    if let Ok(snap) = fetch_snapshot(&conn, &name).await {
                                        let _ = events.send(MprisEvent::Active(snap)).await;
                                    }
                                }
                                None => break,
                            }
                        }
                        _ = resubscribe.notified() => break,
                    }
                }
            }
        }
    }
}

async fn pick_and_emit(
    conn: &Connection,
    active: &Arc<tokio::sync::Mutex<Option<String>>>,
    events: &async_channel::Sender<MprisEvent>,
) {
    // Keep a manual selection sticky: if the user cycled to a specific
    // player and that player is still on the bus, just refresh its
    // metadata. Only auto-pick when nobody is selected or the chosen
    // player vanished.
    let current = active.lock().await.clone();
    let still_alive = match current.as_deref() {
        Some(name) => player_exists(conn, name).await.unwrap_or(false),
        None => false,
    };

    let chosen = if still_alive {
        current
    } else {
        match pick_player(conn).await {
            Ok(n) => n,
            Err(_) => None,
        }
    };

    {
        let mut g = active.lock().await;
        *g = chosen.clone();
    }

    match chosen {
        Some(n) => {
            sync_playerctld(conn, &n).await;
            match fetch_snapshot(conn, &n).await {
                Ok(snap) => {
                    let _ = events.send(MprisEvent::Active(snap)).await;
                }
                Err(_) => {
                    let _ = events.send(MprisEvent::Inactive).await;
                }
            }
        }
        None => {
            let _ = events.send(MprisEvent::Inactive).await;
        }
    }
}

async fn player_exists(conn: &Connection, name: &str) -> zbus::Result<bool> {
    let dbus = zbus::fdo::DBusProxy::new(conn).await?;
    let names = dbus.list_names().await?;
    Ok(names.iter().any(|n| n.as_str() == name))
}

async fn cycle_to_next(
    conn: &Connection,
    active: &Arc<tokio::sync::Mutex<Option<String>>>,
    events: &async_channel::Sender<MprisEvent>,
) -> zbus::Result<()> {
    let dbus = zbus::fdo::DBusProxy::new(conn).await?;
    let names = dbus.list_names().await?;
    let mut candidates: Vec<String> = names
        .into_iter()
        .map(|n| n.as_str().to_string())
        .filter(|n| n.starts_with(MPRIS_PREFIX))
        // playerctld registers as an MPRIS player itself (so media keys
        // can target it transparently). Don't include it in our cycle —
        // it would otherwise show up as a duplicate entry pointing at
        // whatever player it's currently proxying.
        .filter(|n| n != "org.mpris.MediaPlayer2.playerctld")
        .collect();
    candidates.sort();

    if candidates.is_empty() {
        let mut g = active.lock().await;
        *g = None;
        let _ = events.send(MprisEvent::Inactive).await;
        return Ok(());
    }

    let next = {
        let current = active.lock().await.clone();
        match current {
            Some(c) => match candidates.iter().position(|x| x == &c) {
                Some(i) => candidates[(i + 1) % candidates.len()].clone(),
                None => candidates[0].clone(),
            },
            None => candidates[0].clone(),
        }
    };

    {
        let mut g = active.lock().await;
        *g = Some(next.clone());
    }

    // Best-effort: keep playerctld in sync so the system media keys
    // and any `playerctl` CLI usage target the same player we just
    // switched to. Silent no-op when playerctld isn't running.
    sync_playerctld(conn, &next).await;

    if let Ok(snap) = fetch_snapshot(conn, &next).await {
        let _ = events.send(MprisEvent::Active(snap)).await;
    }
    Ok(())
}

/// Walk playerctld's most-recent-active stack and call `Shift` until
/// `target` sits at the top. playerctld doesn't expose a "set the
/// active player to X" method directly, but its `Shift` rotates the
/// stack one step, so a bounded loop converges on the target as long
/// as playerctld also knows about it. We cap iterations to the actual
/// stack length plus a small slack so a missing target doesn't spin
/// forever.
async fn sync_playerctld(conn: &Connection, target: &str) {
    let proxy = match Proxy::new(
        conn,
        "org.mpris.MediaPlayer2.playerctld",
        "/org/mpris/MediaPlayer2",
        "com.github.altdesktop.playerctld",
    )
    .await
    {
        Ok(p) => p,
        Err(_) => return, // playerctld not on the bus — nothing to sync
    };
    // Probe once to get the stack size; bail if the property isn't
    // exposed (older playerctld builds, etc.).
    let initial: Vec<String> = match proxy.get_property("PlayerNames").await {
        Ok(v) => v,
        Err(_) => return,
    };
    let max_iters = initial.len() + 2;
    for _ in 0..max_iters {
        let names: Vec<String> = match proxy.get_property("PlayerNames").await {
            Ok(v) => v,
            Err(_) => return,
        };
        match names.first() {
            Some(first) if first == target => return, // already on top
            Some(_) => {
                if proxy.call_method("Shift", &()).await.is_err() {
                    return;
                }
            }
            None => return,
        }
    }
}

async fn pick_player(conn: &Connection) -> zbus::Result<Option<String>> {
    let dbus = zbus::fdo::DBusProxy::new(conn).await?;
    let names = dbus.list_names().await?;

    let mut candidates: Vec<String> = names
        .into_iter()
        .map(|n| n.as_str().to_string())
        .filter(|n| n.starts_with(MPRIS_PREFIX))
        .filter(|n| n != "org.mpris.MediaPlayer2.playerctld")
        .collect();
    candidates.sort();

    let mut first_paused: Option<String> = None;
    let mut first_any: Option<String> = None;

    for name in &candidates {
        if first_any.is_none() {
            first_any = Some(name.clone());
        }
        let proxy = match Proxy::new(conn, name.as_str(), MPRIS_PATH, PLAYER_IFACE).await {
            Ok(p) => p,
            Err(_) => continue,
        };
        let status: String = match proxy.get_property("PlaybackStatus").await {
            Ok(s) => s,
            Err(_) => continue,
        };
        match PlaybackStatus::parse(&status) {
            PlaybackStatus::Playing => return Ok(Some(name.clone())),
            PlaybackStatus::Paused if first_paused.is_none() => {
                first_paused = Some(name.clone());
            }
            _ => {}
        }
    }
    Ok(first_paused.or(first_any))
}

async fn fetch_snapshot(conn: &Connection, bus_name: &str) -> zbus::Result<PlayerSnapshot> {
    let proxy = Proxy::new(conn, bus_name, MPRIS_PATH, PLAYER_IFACE).await?;
    let metadata: HashMap<String, OwnedValue> = proxy
        .get_property("Metadata")
        .await
        .unwrap_or_default();
    let status: String = proxy
        .get_property("PlaybackStatus")
        .await
        .unwrap_or_else(|_| "Stopped".to_string());
    let can_next: bool = proxy.get_property("CanGoNext").await.unwrap_or(false);
    let can_prev: bool = proxy.get_property("CanGoPrevious").await.unwrap_or(false);

    let title = metadata
        .get("xesam:title")
        .and_then(extract_string)
        .unwrap_or_default();
    let artist = metadata
        .get("xesam:artist")
        .and_then(extract_string_list)
        .map(|v| v.join(", "))
        .unwrap_or_default();
    let album = metadata
        .get("xesam:album")
        .and_then(extract_string)
        .unwrap_or_default();
    let art_url = metadata
        .get("mpris:artUrl")
        .and_then(extract_string)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            // Browsers (Firefox, Chrome) don't expose mpris:artUrl for
            // YouTube — only xesam:url to the video page. Derive the
            // thumbnail directly from the video ID so the card isn't
            // stuck on the generic icon while music is clearly playing.
            metadata
                .get("xesam:url")
                .and_then(extract_string)
                .as_deref()
                .and_then(youtube_thumbnail_url)
        });

    let length = metadata
        .get("mpris:length")
        .and_then(extract_i64)
        .filter(|&v| v > 0)
        .map(|us| Duration::from_micros(us as u64));
    let position_us: i64 = proxy.get_property("Position").await.unwrap_or(0);
    let position = Duration::from_micros(position_us.max(0) as u64);

    Ok(PlayerSnapshot {
        title,
        artist,
        album,
        art_url,
        status: PlaybackStatus::parse(&status),
        can_go_next: can_next,
        can_go_previous: can_prev,
        position,
        length,
    })
}

fn extract_i64(v: &OwnedValue) -> Option<i64> {
    match std::ops::Deref::deref(v) {
        Value::I64(n) => Some(*n),
        Value::U64(n) => Some(*n as i64),
        Value::I32(n) => Some(*n as i64),
        Value::U32(n) => Some(*n as i64),
        _ => None,
    }
}

fn extract_string(v: &OwnedValue) -> Option<String> {
    match std::ops::Deref::deref(v) {
        Value::Str(s) => Some(s.as_str().to_string()),
        _ => None,
    }
}

// Map a YouTube watch / shorts / youtu.be page URL to its thumbnail.
// Returns None for anything we don't recognise so the card simply falls
// back to the generic icon. We ask for maxresdefault (1280x720, 16:9,
// no letterboxing) for crisp pixels — at our 60x60 cover-fit display
// the lower variants visibly artifact. fetch_art_async knows how to
// fall back to mqdefault for older uploads that don't have a maxres.
fn youtube_thumbnail_url(page_url: &str) -> Option<String> {
    let parsed = url::Url::parse(page_url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let id = if host == "youtu.be" {
        parsed.path_segments()?.next()?.to_string()
    } else if host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host.ends_with(".youtube-nocookie.com")
    {
        if parsed.path() == "/watch" {
            parsed
                .query_pairs()
                .find(|(k, _)| k == "v")
                .map(|(_, v)| v.into_owned())?
        } else {
            let mut segs = parsed.path_segments()?;
            let first = segs.next()?;
            if first == "shorts" || first == "embed" || first == "live" {
                segs.next()?.to_string()
            } else {
                return None;
            }
        }
    } else {
        return None;
    };
    if id.is_empty() {
        return None;
    }
    Some(format!("https://i.ytimg.com/vi/{}/maxresdefault.jpg", id))
}

fn extract_string_list(v: &OwnedValue) -> Option<Vec<String>> {
    match std::ops::Deref::deref(v) {
        Value::Array(arr) => {
            let mut out = Vec::new();
            for item in arr.iter() {
                if let Value::Str(s) = item {
                    out.push(s.as_str().to_string());
                }
            }
            Some(out)
        }
        _ => None,
    }
}

async fn dispatch(conn: &Connection, bus_name: &str, cmd: Cmd) -> zbus::Result<()> {
    let method = match cmd {
        Cmd::PlayPause => "PlayPause",
        Cmd::Next => "Next",
        Cmd::Previous => "Previous",
        // CyclePlayer / FocusPlayer are handled by the caller in
        // run() and never get here.
        Cmd::CyclePlayer | Cmd::FocusPlayer => return Ok(()),
    };
    let proxy = Proxy::new(conn, bus_name, MPRIS_PATH, PLAYER_IFACE).await?;
    proxy.call_method(method, &()).await?;
    Ok(())
}

/// Bring the active player's window to the foreground.
///
/// Belt-and-suspenders: ask the player to `Raise()` itself (when it
/// advertises `CanRaise`) AND always also drive hyprctl by PID. Real-
/// world `Raise` is unreliable — Spotify advertises `CanRaise=true`
/// but its implementation is frequently a no-op, and browsers either
/// don't implement Raise or ignore it. For typical single-window
/// players the hyprctl call is idempotent (same window Raise targets);
/// for buggy players it's the actual focus. Browser tabs aren't
/// addressable — we focus the browser process, not the tab playing
/// audio. Each step prints a diagnostic line so failures are visible
/// in the launcher's stderr.
async fn focus_player(conn: &Connection, bus_name: &str) {
    match Proxy::new(conn, bus_name, MPRIS_PATH, "org.mpris.MediaPlayer2").await {
        Ok(proxy) => {
            let can_raise: bool = proxy.get_property("CanRaise").await.unwrap_or(false);
            if can_raise {
                if let Err(e) = proxy.call_method("Raise", &()).await {
                    eprintln!("cay focus: Raise on {}: {}", bus_name, e);
                }
            }
        }
        Err(e) => eprintln!("cay focus: root proxy on {}: {}", bus_name, e),
    }
    let dbus = match zbus::fdo::DBusProxy::new(conn).await {
        Ok(d) => d,
        Err(e) => {
            eprintln!("cay focus: dbus proxy error: {}", e);
            return;
        }
    };
    let name = match zbus::names::BusName::try_from(bus_name) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("cay focus: bus name parse error: {}", e);
            return;
        }
    };
    let pid = match dbus.get_connection_unix_process_id(name).await {
        Ok(p) => p,
        Err(e) => {
            eprintln!("cay focus: get pid error: {}", e);
            return;
        }
    };
    // Lua dispatcher expression — the config is Lua (~/.config/hypr/hyprland.lua),
    // so Hyprland evaluates the dispatch payload as `return hl.dispatch(<payload>)`
    // and the legacy `focuswindow pid:N` word form is a Lua syntax error.
    let pid_arg = format!("pid:{}", pid);
    let dispatch_expr = format!(r#"hl.dsp.focus({{ window = "{}" }})"#, pid_arg);
    match tokio::process::Command::new("hyprctl")
        .args(["dispatch", &dispatch_expr])
        .output()
        .await
    {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            // Hyprland prints "ok" on success and an error blurb otherwise,
            // even when the exit code is 0. Surface anything that isn't ok
            // so a future "no window matched pid" regression is visible.
            if !stdout.contains("ok") {
                eprintln!("cay focus: hyprctl {}: {}", pid_arg, stdout.trim());
            }
        }
        Ok(out) => eprintln!(
            "cay focus: hyprctl {} exit {}: {}",
            pid_arg,
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        Err(e) => eprintln!("cay focus: hyprctl {}: {}", pid_arg, e),
    }
}
