//! Hyprland workspace-aware window reports from its read-only IPC queries.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::signals::{AppIdentity, FocusedWindow, MonitorWindows, ShellState};
use super::threads::join_bounded;

const IO_TIMEOUT: Duration = Duration::from_millis(250);
const SNAPSHOT_INTERVAL: Duration = Duration::from_millis(200);
const RESYNC_INTERVAL: Duration = Duration::from_secs(2);
const RETRY_INTERVAL: Duration = Duration::from_secs(1);
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const SNAPSHOT_REQUEST: &[u8] = b"[[BATCH]]j/monitors;j/clients;j/activewindow";

/// Up to 0.56 the key of a workspace is `id`, and an `id` of 0 means none. Since 0.57 the key is
/// `address`, empty for none, and only numbered workspaces still have an `id`.
#[derive(Deserialize, Default, PartialEq)]
#[serde(default)]
struct Workspace {
    id: i64,
    address: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Monitor {
    id: i64,
    name: String,
    active_workspace: Workspace,
    #[serde(default)]
    special_workspace: Workspace,
    #[serde(default)]
    disabled: bool,
}

#[derive(Deserialize)]
struct Client {
    address: String,
    class: String,
    mapped: bool,
    hidden: bool,
    monitor: i64,
    workspace: Workspace,
    fullscreen: u8,
    #[serde(default)]
    pinned: bool,
}

impl Client {
    fn visible_on(&self, monitor: &Monitor) -> bool {
        self.mapped
            && !self.hidden
            && self.monitor == monitor.id
            && (self.pinned
                || self.workspace == monitor.active_workspace
                || (monitor.special_workspace != Workspace::default()
                    && self.workspace == monitor.special_workspace))
    }

    // Compositor-internal fullscreen mode: 1 = maximized, 2 = fullscreen, 3 = both.
    fn fullscreen(&self) -> bool {
        self.fullscreen & 2 != 0
    }

    fn maximized(&self) -> bool {
        self.fullscreen & 1 != 0
    }
}

#[derive(Deserialize)]
struct ActiveWindow {
    #[serde(default)]
    address: String,
}

/// One batch avoids mixing workspace, client and focus results across separate IPC requests.
fn parse_snapshot(raw: &[u8]) -> Option<ShellState> {
    let mut json = serde_json::Deserializer::from_slice(raw);
    let monitors = Vec::<Monitor>::deserialize(&mut json).ok()?;
    let clients = Vec::<Client>::deserialize(&mut json).ok()?;
    let active = ActiveWindow::deserialize(&mut json).ok()?;
    json.end().ok()?;

    let mut shell = ShellState::default();
    for monitor in monitors.into_iter().filter(|monitor| !monitor.disabled) {
        let mut coverage = MonitorWindows {
            connector: monitor.name.clone(),
            ..MonitorWindows::default()
        };
        for client in clients.iter().filter(|client| client.visible_on(&monitor)) {
            coverage.fullscreen |= client.fullscreen();
            coverage.maximized |= client.maximized();
            if !active.address.is_empty() && client.address == active.address {
                shell.focus = Some(FocusedWindow {
                    connector: monitor.name.clone(),
                    fullscreen: client.fullscreen(),
                    maximized: client.maximized(),
                    covers: client.fullscreen(),
                    app: AppIdentity::AppId(client.class.clone()),
                });
            }
        }
        shell.monitors.push(coverage);
    }
    Some(shell)
}

pub(crate) fn socket_directory() -> Option<PathBuf> {
    if let Ok(desktop) = std::env::var("XDG_CURRENT_DESKTOP")
        && !desktop
            .split(':')
            .any(|name| name.eq_ignore_ascii_case("Hyprland"))
    {
        return None;
    }
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    let signature = PathBuf::from(std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?);
    let mut components = signature.components();
    if !runtime.is_absolute()
        || !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
    {
        return None;
    }
    Some(runtime.join("hypr").join(signature))
}

fn query(path: &Path) -> Option<ShellState> {
    parse_snapshot(&query_bytes(path, SNAPSHOT_REQUEST, MAX_RESPONSE_BYTES)?)
}

/// The language of the settings Hyprland runs with; `None` without an answer.
pub(crate) fn query_config_language(path: &Path) -> Option<&'static str> {
    query_bytes(path, b"j/status", 4096).map(|report| parse_config_language(&report))
}

/// `"lua"`, `"conf"`, or `"unknown"` for a version that does not know the request. Lua came with
/// 0.55, and 0.57 reads nothing else.
fn parse_config_language(report: &[u8]) -> &'static str {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Status {
        config_provider: String,
    }
    match serde_json::from_slice::<Status>(report) {
        Ok(status) if status.config_provider.eq_ignore_ascii_case("lua") => "lua",
        Ok(_) => "conf",
        Err(_) => "unknown",
    }
}

#[derive(Deserialize)]
struct CursorPosition {
    x: i32,
    y: i32,
}

pub(crate) fn query_cursor(path: &Path) -> Option<(i32, i32)> {
    let report: CursorPosition =
        serde_json::from_slice(&query_bytes(path, b"j/cursorpos", 4096)?).ok()?;
    Some((report.x, report.y))
}

fn query_bytes(path: &Path, request: &[u8], max_size: usize) -> Option<Vec<u8>> {
    let mut socket = super::connect_unix(path).ok()?;
    socket.set_write_timeout(Some(IO_TIMEOUT)).ok()?;
    socket.write_all(request).ok()?;
    let deadline = Instant::now() + IO_TIMEOUT;
    let mut raw = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        socket.set_read_timeout(Some(remaining)).ok()?;
        let count = socket.read(&mut buffer).ok()?;
        if count == 0 {
            return Some(raw);
        }
        if raw.len() + count > max_size {
            return None;
        }
        raw.extend_from_slice(&buffer[..count]);
    }
}

#[derive(Default)]
struct Cache {
    state: Mutex<Option<ShellState>>,
    changed: AtomicBool,
}

impl Cache {
    fn store(&self, snapshot: Option<ShellState>) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if *state != snapshot {
            *state = snapshot;
            self.changed.store(true, Ordering::Release);
        }
    }
}

/// A watcher on Hyprland's event socket. A read-only snapshot is requested after events, at
/// most five times a second, and periodically to recover any missed events. All IPC is off the
/// renderer thread. A failed query or disconnected socket clears the old report so the host can
/// fall back to foreign-toplevel until IPC is available again.
pub(crate) struct HyprlandWatch {
    cache: Arc<Cache>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl HyprlandWatch {
    pub(crate) fn start() -> Option<Self> {
        let directory = socket_directory()?;
        let cache = Arc::new(Cache::default());
        let stop = Arc::new(AtomicBool::new(false));
        let worker = thread::Builder::new()
            .name("frame-hyprland-watch".into())
            .spawn({
                let cache = Arc::clone(&cache);
                let stop = Arc::clone(&stop);
                move || watch(&directory, &cache, &stop)
            })
            .ok()?;
        Some(Self {
            cache,
            stop,
            worker: Some(worker),
        })
    }

    pub(crate) fn state(&self) -> Option<ShellState> {
        self.cache
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn pending(&self) -> bool {
        self.cache.changed.load(Ordering::Acquire)
    }

    pub(crate) fn take_changed(&self) -> bool {
        self.cache.changed.swap(false, Ordering::AcqRel)
    }
}

impl Drop for HyprlandWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            join_bounded(worker, "hyprland-window-state");
        }
    }
}

fn watch(directory: &Path, cache: &Cache, stop: &AtomicBool) {
    let command_path = directory.join(".socket.sock");
    let event_path = directory.join(".socket2.sock");
    while !stop.load(Ordering::Acquire) {
        if let Ok(mut events) = super::connect_unix(&event_path)
            && events.set_read_timeout(Some(IO_TIMEOUT)).is_ok()
        {
            watch_connected(&command_path, &mut events, cache, stop);
        }
        cache.store(None);
        thread::park_timeout(RETRY_INTERVAL);
    }
}

fn watch_connected(command_path: &Path, events: &mut UnixStream, cache: &Cache, stop: &AtomicBool) {
    let mut last_query = Instant::now();
    cache.store(query(command_path));
    let mut dirty = false;
    let mut buffer = [0; 8192];
    while !stop.load(Ordering::Acquire) {
        match events.read(&mut buffer) {
            Ok(0) => return,
            Ok(_) => dirty = true,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
        if (dirty && last_query.elapsed() >= SNAPSHOT_INTERVAL)
            || last_query.elapsed() >= RESYNC_INTERVAL
        {
            last_query = Instant::now();
            cache.store(query(command_path));
            dirty = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::signals::{AppIdentity, MonitorWindows};
    use super::*;

    const MONITORS: &str = r#"[
      {"id": 0, "name": "eDP-1", "activeWorkspace": {"id": 1}, "specialWorkspace": {"id": 0}},
      {"id": 1, "name": "DP-2", "activeWorkspace": {"id": 2}, "specialWorkspace": {"id": -98}}
    ]"#;

    fn snapshot(clients: &str, focus: &str) -> Option<ShellState> {
        parse_snapshot(format!("{MONITORS}\n\n{clients}\n\n{focus}").as_bytes())
    }

    #[test]
    fn the_language_of_the_settings() {
        for (report, language) in [
            (r#"{"configProvider": "lua", "backend": "drm"}"#, "lua"),
            (
                r#"{"configProvider": "hyprlang", "backend": "drm"}"#,
                "conf",
            ),
            ("unknown request", "unknown"),
        ] {
            assert_eq!(parse_config_language(report.as_bytes()), language);
        }
        assert_eq!(query_config_language(Path::new("/nonexistent")), None);
    }

    #[test]
    fn visible_fullscreen_and_maximized_windows_are_independent_of_focus() {
        let clients = r#"[
          {"address":"a", "class":"player", "mapped":true,"hidden":false,"monitor":0,"workspace":{"id":1},"fullscreen":2},
          {"address":"b", "class":"editor", "mapped":true,"hidden":false,"monitor":1,"workspace":{"id":-98},"fullscreen":1},
          {"address":"c", "class":"terminal", "mapped":true,"hidden":false,"monitor":1,"workspace":{"id":2},"fullscreen":0}
        ]"#;
        let state = snapshot(clients, r#"{"address":"c"}"#).expect("valid IPC report");
        assert_eq!(
            state.monitors,
            [
                MonitorWindows {
                    connector: "eDP-1".into(),
                    fullscreen: true,
                    maximized: false
                },
                MonitorWindows {
                    connector: "DP-2".into(),
                    fullscreen: false,
                    maximized: true
                },
            ]
        );
        let focus = state.focus.expect("focused terminal");
        assert_eq!(focus.app, AppIdentity::AppId("terminal".into()));
        assert_eq!(focus.connector, "DP-2");
        assert!(!focus.fullscreen && !focus.maximized && !focus.covers);
    }

    #[test]
    fn hidden_or_inactive_workspace_windows_do_not_pause() {
        let clients = r#"[
          {"address":"a", "class":"player", "mapped":true,"hidden":false,"monitor":0,"workspace":{"id":3},"fullscreen":2},
          {"address":"b", "class":"editor", "mapped":true,"hidden":true,"monitor":1,"workspace":{"id":2},"fullscreen":1},
          {"address":"c", "class":"terminal", "mapped":false,"hidden":false,"monitor":1,"workspace":{"id":2},"fullscreen":2}
        ]"#;
        let state = snapshot(clients, "{}").expect("valid IPC report");
        assert!(
            state
                .monitors
                .iter()
                .all(|monitor| !monitor.fullscreen && !monitor.maximized)
        );
        assert!(state.focus.is_none());
    }

    #[test]
    fn workspaces_without_an_id_are_told_apart_by_address() {
        // Hyprland 0.57: a numbered and a named workspace, the second under a special one.
        let monitors = r#"[
          {"id":0, "name":"eDP-1", "activeWorkspace":{"address":"1","id":1,"type":"normal","name":"1"},
           "specialWorkspace":{"address":"","type":"","name":""}},
          {"id":1, "name":"DP-2", "activeWorkspace":{"address":"work","type":"normal","name":"work"},
           "specialWorkspace":{"address":"special:magic","type":"special","name":"special:magic"}}
        ]"#;
        let covered = |monitor: u8, workspace: &str| {
            let clients = format!(
                r#"[{{"address":"a","class":"editor","mapped":true,"hidden":false,"monitor":{monitor},"workspace":{workspace},"fullscreen":1}}]"#
            );
            let raw = format!("{monitors}\n\n{clients}\n\n{{\"address\":\"a\"}}");
            let state = parse_snapshot(raw.as_bytes()).expect("valid IPC report");
            assert_eq!(state.monitors.len(), 2);
            let maximized = state.monitors[usize::from(monitor)].maximized;
            assert_eq!(state.focus.is_some(), maximized);
            maximized
        };
        assert!(covered(
            0,
            r#"{"address":"1","id":1,"type":"normal","name":"1"}"#
        ));
        assert!(!covered(
            0,
            r#"{"address":"2","id":2,"type":"normal","name":"2"}"#
        ));
        assert!(!covered(
            0,
            r#"{"address":"mail","type":"normal","name":"mail"}"#
        ));
        assert!(!covered(
            0,
            r#"{"address":"special:magic","type":"special","name":"special:magic"}"#
        ));
        assert!(covered(
            1,
            r#"{"address":"work","type":"normal","name":"work"}"#
        ));
        assert!(!covered(
            1,
            r#"{"address":"mail","type":"normal","name":"mail"}"#
        ));
        assert!(covered(
            1,
            r#"{"address":"special:magic","type":"special","name":"special:magic"}"#
        ));
        assert!(!covered(
            1,
            r#"{"address":"special:notes","type":"special","name":"special:notes"}"#
        ));
    }

    #[test]
    fn watcher_clears_stale_report_and_reconnects() {
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;

        let directory =
            std::env::temp_dir().join(format!("frame-hypr-watch-{}", std::process::id()));
        std::fs::create_dir(&directory).expect("temporary IPC directory");
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(directory.clone());
        let command = UnixListener::bind(directory.join(".socket.sock")).unwrap();
        let events = UnixListener::bind(directory.join(".socket2.sock")).unwrap();
        let cache = Arc::new(Cache::default());
        let stop = Arc::new(AtomicBool::new(false));
        let (ready, server_ready) = mpsc::channel();
        let server = thread::spawn(move || {
            let fullscreen = r#"[{"address":"a","class":"player","mapped":true,"hidden":false,"monitor":0,"workspace":{"id":1},"fullscreen":2}]"#;
            for clients in [fullscreen, "[]"] {
                let event_socket = events.accept().unwrap().0;
                let mut command_socket = command.accept().unwrap().0;
                let mut request = [0; SNAPSHOT_REQUEST.len()];
                command_socket.read_exact(&mut request).unwrap();
                assert_eq!(&request, SNAPSHOT_REQUEST);
                let response = format!("{MONITORS}\n{clients}\n{{}}");
                command_socket.write_all(response.as_bytes()).unwrap();
                drop(command_socket);
                ready.send(event_socket).unwrap();
            }
        });
        let worker = thread::spawn({
            let cache = Arc::clone(&cache);
            let stop = Arc::clone(&stop);
            move || watch(&directory, &cache, &stop)
        });
        let watcher = HyprlandWatch {
            cache,
            stop,
            worker: Some(worker),
        };
        let wait_for = |condition: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(4);
            while !condition() {
                assert!(Instant::now() < deadline, "Hyprland watcher did not update");
                thread::sleep(Duration::from_millis(5));
            }
        };
        let first_events = server_ready.recv_timeout(Duration::from_secs(4)).unwrap();
        wait_for(&|| watcher.state().is_some_and(|s| s.monitors[0].fullscreen));
        assert!(watcher.take_changed());
        assert!(!watcher.take_changed());
        drop(first_events);
        wait_for(&|| watcher.state().is_none());
        assert!(watcher.take_changed());
        let second_events = server_ready.recv_timeout(Duration::from_secs(4)).unwrap();
        wait_for(&|| watcher.state().is_some_and(|s| !s.monitors[0].fullscreen));
        assert!(watcher.take_changed());
        drop(watcher);
        drop(second_events);
        server.join().unwrap();
    }

    #[test]
    fn a_slow_peer_cannot_extend_the_request_deadline() {
        use std::os::unix::net::UnixListener;
        let path = std::env::temp_dir().join(format!("frame-hypr-slow-{}", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        let server = thread::spawn(move || {
            let mut stream = listener.accept().unwrap().0;
            let mut request = [0; SNAPSHOT_REQUEST.len()];
            stream.read_exact(&mut request).unwrap();
            for _ in 0..10 {
                if stream.write_all(b" ").is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
        let started = Instant::now();
        let reply = query(&path);
        let elapsed = started.elapsed();
        server.join().unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(reply.is_none());
        assert!(
            elapsed < Duration::from_millis(600),
            "request took {elapsed:?}"
        );
    }

    #[test]
    fn invalid_or_incomplete_report_is_unavailable() {
        assert!(snapshot("not JSON", "{}").is_none());
        assert!(parse_snapshot(MONITORS.as_bytes()).is_none());
        assert!(snapshot(r#"[{"address":"a"}]"#, "{}").is_none());
    }
}
