//! Windows System Media Transport Controls (SMTC) live media metadata monitor.
//!
//! Reads the currently playing OS media session (Spotify, Chrome/YouTube, Edge, Groove,
//! VLC, etc.) via WinRT `GlobalSystemMediaTransportControlsSessionManager` on a low-frequency
//! background MTA thread (`~750 ms` cadence, `<0.01%` CPU) and exposes lock-free change
//! detection (`AtomicU64` revision) for Wallpaper Engine SceneScript and Web API listeners.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Foundation::{AsyncStatus, IAsyncOperation, TypedEventHandler};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession, GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionMediaProperties,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus,
};
use windows::Storage::Streams::DataReader;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

use crate::cover::MediaCover;
mod spotify;
mod vlc;
pub use crate::media_types::{
    MediaMetadataSnapshot, MediaPlaybackState, MediaSourceFilter, MediaTransportCommand,
};

/// Hard ceiling on SMTC thumbnail payloads (4 MiB) to bound memory usage.
const MAX_THUMBNAIL_BYTES: u64 = 4 * 1024 * 1024;
/// Number of extra poll ticks to retry reading artwork when an app updates its title before
/// publishing the matching cover thumbnail (or temporarily exposes its browser icon).
const MAX_THUMBNAIL_RETRIES: u8 = 8;
/// Minimum spacing between artwork retry polls so unrelated WinRT push events (e.g. timeline
/// ticks) do not exhaust `MAX_THUMBNAIL_RETRIES` in <150 ms.
const ARTWORK_RETRY_INTERVAL: Duration = Duration::from_millis(200);
/// Bounded timeout for WinRT async metadata/manager calls so a stalled player cannot hang exit.
const SMTC_OP_TIMEOUT: Duration = Duration::from_secs(3);
/// Bounded timeout for WinRT thumbnail stream operations.
const SMTC_THUMB_TIMEOUT: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone)]
struct SharedMediaState {
    snapshot: MediaMetadataSnapshot,
    sampled_at: Instant,
}

impl Default for SharedMediaState {
    fn default() -> Self {
        Self {
            snapshot: MediaMetadataSnapshot::default(),
            sampled_at: Instant::now(),
        }
    }
}

struct ComMtaGuard {
    should_uninit: bool,
}

impl ComMtaGuard {
    fn enter() -> Self {
        // SAFETY: Initializes COM in MTA mode on this dedicated background thread;
        // matched by `CoUninitialize` in `Drop` when initialization succeeds.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            should_uninit: hr.is_ok(),
        }
    }
}

impl Drop for ComMtaGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Matches the successful `CoInitializeEx` call on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

type WakeCallback = Arc<dyn Fn() + Send + Sync>;

/// Background Windows SMTC monitor with lock-free revision-gated snapshots and timeline tracking.
pub struct SmtcMediaMonitor {
    stop_flag: Arc<AtomicBool>,
    wake: Arc<(Mutex<bool>, Condvar)>,
    on_change: Arc<Mutex<Option<WakeCallback>>>,
    revision: Arc<AtomicU64>,
    timeline_revision: Arc<AtomicU64>,
    shared: Arc<Mutex<SharedMediaState>>,
    cmd_queue: Arc<Mutex<VecDeque<MediaTransportCommand>>>,
    thread: Option<JoinHandle<()>>,
}

impl SmtcMediaMonitor {
    /// Starts the low-overhead background SMTC polling thread tracking any active session
    /// without fetching album artwork bytes.
    #[must_use]
    pub fn start() -> Self {
        Self::start_with_options(MediaSourceFilter::All, false, false)
    }

    /// Starts the background SMTC polling thread with optional source filtering, browser
    /// exclusion, and on-change local album artwork extraction (zero network calls).
    #[must_use]
    pub fn start_with_options(
        source_filter: MediaSourceFilter,
        fetch_artwork: bool,
        exclude_browsers: bool,
    ) -> Self {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let wake = Arc::new((Mutex::new(false), Condvar::new()));
        let on_change: Arc<Mutex<Option<WakeCallback>>> = Arc::new(Mutex::new(None));
        let revision = Arc::new(AtomicU64::new(0));
        let timeline_revision = Arc::new(AtomicU64::new(0));
        let shared = Arc::new(Mutex::new(SharedMediaState::default()));
        let cmd_queue = Arc::new(Mutex::new(VecDeque::new()));

        let stop_bg = Arc::clone(&stop_flag);
        let wake_bg = Arc::clone(&wake);
        let on_change_bg = Arc::clone(&on_change);
        let rev_bg = Arc::clone(&revision);
        let tl_rev_bg = Arc::clone(&timeline_revision);
        let shared_bg = Arc::clone(&shared);
        let cmd_bg = Arc::clone(&cmd_queue);

        let thread = thread::Builder::new()
            .name("frame-smtc-media".to_string())
            .spawn(move || {
                smtc_worker_loop(
                    &stop_bg,
                    &wake_bg,
                    &on_change_bg,
                    &rev_bg,
                    &tl_rev_bg,
                    &shared_bg,
                    &cmd_bg,
                    source_filter,
                    fetch_artwork,
                    exclude_browsers,
                );
            })
            .ok();

        Self {
            stop_flag,
            wake,
            on_change,
            revision,
            timeline_revision,
            shared,
            cmd_queue,
            thread,
        }
    }

    /// Registers a lightweight callback fired when metadata, playback state, or a seek jump
    /// updates so the wallpaper render loop wakes immediately instead of waiting for a poll sleep.
    pub fn set_on_change(&self, cb: WakeCallback) {
        if let Ok(mut guard) = self.on_change.lock() {
            *guard = Some(cb);
        }
    }

    /// Queues a playback transport command (`Previous`, `PlayPause`, `Next`) on the background
    /// SMTC thread and wakes it immediately (zero UI/render thread blocking).
    pub fn send_transport(&self, cmd: MediaTransportCommand) {
        if let Ok(mut q) = self.cmd_queue.lock()
            && q.len() < 8
        {
            q.push_back(cmd);
        }
        notify_wake(&self.wake);
    }

    /// Returns a cloned snapshot ONLY when metadata or playback state has changed since `last_rev`.
    /// Fast path is a single relaxed atomic load (zero lock contention when unchanged).
    #[must_use]
    pub fn snapshot_if_changed(&self, last_rev: &mut u64) -> Option<MediaMetadataSnapshot> {
        let cur = self.revision.load(Ordering::Acquire);
        if cur == *last_rev {
            return None;
        }
        *last_rev = cur;
        Some(self.latest())
    }

    /// Returns extrapolated `(position_sec, duration_sec)` when the timeline updated since `last_rev`.
    #[must_use]
    pub fn timeline_if_changed(&self, last_rev: &mut u64) -> Option<(f64, f64)> {
        let cur = self.timeline_revision.load(Ordering::Acquire);
        if cur == *last_rev {
            return None;
        }
        *last_rev = cur;
        let snap = self.latest();
        Some((snap.position_sec, snap.duration_sec))
    }

    /// Returns the latest known snapshot unconditionally, with `position_sec` smoothly extrapolated
    /// forward while `state == Playing`.
    #[must_use]
    pub fn latest(&self) -> MediaMetadataSnapshot {
        let Ok(guard) = self.shared.lock() else {
            return MediaMetadataSnapshot::default();
        };
        let mut snap = guard.snapshot.clone();
        if snap.state == MediaPlaybackState::Playing {
            let extra = guard.sampled_at.elapsed().as_secs_f64();
            snap.position_sec = extrapolate_position(snap.position_sec, snap.duration_sec, extra);
        }
        snap
    }

    /// Stops the background SMTC monitor thread cleanly.
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        notify_wake(&self.wake);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SmtcMediaMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

fn extrapolate_position(base_pos: f64, duration: f64, elapsed_sec: f64) -> f64 {
    let pos = (base_pos + elapsed_sec.max(0.0)).max(0.0);
    if duration > 0.0 {
        pos.min(duration)
    } else {
        pos
    }
}

#[derive(Default)]
struct ArtworkCache {
    bytes: Option<Arc<[u8]>>,
    rev: u64,
    retries_left: u8,
    awaiting_new_art: bool,
    last_retry_at: Option<Instant>,
    last_rejected_icon: Option<(u64, String)>,
}

impl ArtworkCache {
    fn clear(&mut self) {
        if self.bytes.take().is_some() {
            self.rev = self.rev.wrapping_add(1);
        }
        self.retries_left = 0;
        self.awaiting_new_art = false;
        self.last_retry_at = None;
        self.last_rejected_icon = None;
    }

    fn is_rejected_icon(&mut self, bytes: &[u8], source_app_id: &str) -> bool {
        let hash = crate::cover::hash(bytes);
        if self
            .last_rejected_icon
            .as_ref()
            .is_some_and(|(h, src)| *h == hash && src == source_app_id)
        {
            return true;
        }
        if crate::cover::is_browser_app_icon(bytes, source_app_id) {
            self.last_rejected_icon = Some((hash, source_app_id.to_string()));
            return true;
        }
        false
    }

    fn is_actively_retrying(&self) -> bool {
        self.awaiting_new_art && self.retries_left > 0
    }

    fn next_poll_ms(&self, now: Instant) -> u64 {
        self.last_retry_at
            .map(|t| {
                ARTWORK_RETRY_INTERVAL
                    .saturating_sub(now.saturating_duration_since(t))
                    .as_millis()
                    .clamp(1, ARTWORK_RETRY_INTERVAL.as_millis()) as u64
            })
            .unwrap_or(ARTWORK_RETRY_INTERVAL.as_millis() as u64)
    }

    fn needs_fetch_at(
        &mut self,
        has_track: bool,
        same_track: bool,
        media_props_changed: bool,
        now: Instant,
    ) -> bool {
        if !has_track {
            self.clear();
            return false;
        }
        if !same_track || media_props_changed {
            self.retries_left = MAX_THUMBNAIL_RETRIES;
            self.awaiting_new_art = true;
            self.last_retry_at = Some(now);
            return true;
        }
        if self.is_actively_retrying()
            && self
                .last_retry_at
                .is_none_or(|t| now.saturating_duration_since(t) >= ARTWORK_RETRY_INTERVAL)
        {
            self.retries_left -= 1;
            self.last_retry_at = Some(now);
            return true;
        }
        false
    }

    fn apply_fetched(&mut self, next_bytes: Option<Arc<[u8]>>) {
        let changed = next_bytes.as_deref() != self.bytes.as_deref();
        if changed {
            let became_some = next_bytes.is_some();
            self.bytes = next_bytes;
            self.rev = self.rev.wrapping_add(1);
            if became_some {
                self.retries_left = 0;
                self.awaiting_new_art = false;
                self.last_retry_at = None;
            }
        }
        if self.retries_left == 0 {
            self.awaiting_new_art = false;
            self.last_retry_at = None;
        }
    }
}

fn await_async_op<T>(op: IAsyncOperation<T>, timeout: Duration, stop_flag: &AtomicBool) -> Option<T>
where
    T: windows::core::RuntimeType + 'static,
{
    let started = Instant::now();
    let deadline = started + timeout;
    loop {
        if stop_flag.load(Ordering::Acquire) {
            let _ = op.Cancel();
            return None;
        }
        match op.Status() {
            Ok(AsyncStatus::Completed) => return op.GetResults().ok(),
            Ok(AsyncStatus::Started) => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = op.Cancel();
                    return None;
                }
                let elapsed = now.saturating_duration_since(started);
                let sleep_for = if elapsed < Duration::from_millis(20) {
                    Duration::from_millis(1)
                } else if elapsed < Duration::from_millis(100) {
                    Duration::from_millis(3)
                } else {
                    Duration::from_millis(10)
                };
                thread::sleep(sleep_for);
            }
            _ => return None,
        }
    }
}

fn notify_wake(wake: &(Mutex<bool>, Condvar)) {
    let (lock, cvar) = wake;
    if let Ok(mut woken) = lock.lock() {
        *woken = true;
        cvar.notify_all();
    }
}

struct SessionEventSubscription {
    session: GlobalSystemMediaTransportControlsSession,
    playback_tok: Option<i64>,
    media_tok: Option<i64>,
    timeline_tok: Option<i64>,
}

impl SessionEventSubscription {
    fn attach(
        session: GlobalSystemMediaTransportControlsSession,
        wake: &Arc<(Mutex<bool>, Condvar)>,
        media_props_dirty: &Arc<AtomicBool>,
    ) -> Self {
        let w1 = Arc::clone(wake);
        let playback_tok = session
            .PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
                notify_wake(&w1);
                Ok(())
            }))
            .ok();
        let w2 = Arc::clone(wake);
        let props_dirty = Arc::clone(media_props_dirty);
        let media_tok = session
            .MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| {
                props_dirty.store(true, Ordering::Release);
                notify_wake(&w2);
                Ok(())
            }))
            .ok();
        let w3 = Arc::clone(wake);
        let timeline_tok = session
            .TimelinePropertiesChanged(&TypedEventHandler::new(move |_, _| {
                notify_wake(&w3);
                Ok(())
            }))
            .ok();
        Self {
            session,
            playback_tok,
            media_tok,
            timeline_tok,
        }
    }

    fn has_any(&self) -> bool {
        self.playback_tok.is_some() || self.media_tok.is_some()
    }
}

impl Drop for SessionEventSubscription {
    fn drop(&mut self) {
        if let Some(tok) = self.playback_tok.take() {
            let _ = self.session.RemovePlaybackInfoChanged(tok);
        }
        if let Some(tok) = self.media_tok.take() {
            let _ = self.session.RemoveMediaPropertiesChanged(tok);
        }
        if let Some(tok) = self.timeline_tok.take() {
            let _ = self.session.RemoveTimelinePropertiesChanged(tok);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn smtc_worker_loop(
    stop_flag: &AtomicBool,
    wake: &Arc<(Mutex<bool>, Condvar)>,
    on_change: &Mutex<Option<WakeCallback>>,
    revision: &AtomicU64,
    timeline_revision: &AtomicU64,
    shared: &Mutex<SharedMediaState>,
    cmd_queue: &Mutex<VecDeque<MediaTransportCommand>>,
    source_filter: MediaSourceFilter,
    fetch_artwork: bool,
    exclude_browsers: bool,
) {
    let _com = ComMtaGuard::enter();
    let mut manager = request_smtc_manager(stop_flag);
    let session_dirty = Arc::new(AtomicBool::new(true));
    let media_props_dirty = Arc::new(AtomicBool::new(false));
    let mut mgr_tok: Option<i64> = None;
    let mut mgr_sessions_tok: Option<i64> = None;
    let mut session_sub: Option<SessionEventSubscription> = None;
    let mut last_sent = MediaMetadataSnapshot::default();
    let mut vlc_target: Option<vlc::Target> = None;
    let mut spotify = spotify::TitleFallback::default();
    let mut art_cache = ArtworkCache::default();
    let mut cover: Option<Arc<MediaCover>> = None;
    let mut initialized = false;

    while !stop_flag.load(Ordering::Acquire) {
        // Clear any previous wake signal BEFORE querying SMTC so a WinRT push event firing
        // mid-query sets `woken = true` and prevents sleeping through the new state.
        if let Ok(mut woken) = wake.0.lock() {
            *woken = false;
        }
        if manager.is_none() {
            manager = request_smtc_manager(stop_flag);
            mgr_tok = None;
            mgr_sessions_tok = None;
            session_dirty.store(true, Ordering::Release);
        }
        if let Some(ref mgr) = manager {
            if mgr_tok.is_none() {
                let w_mgr = Arc::clone(wake);
                let dirty_mgr = Arc::clone(&session_dirty);
                mgr_tok = mgr
                    .CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
                        dirty_mgr.store(true, Ordering::Release);
                        notify_wake(&w_mgr);
                        Ok(())
                    }))
                    .ok();
            }
            if mgr_sessions_tok.is_none() {
                let w_mgr = Arc::clone(wake);
                let dirty_mgr = Arc::clone(&session_dirty);
                mgr_sessions_tok = mgr
                    .SessionsChanged(&TypedEventHandler::new(move |_, _| {
                        dirty_mgr.store(true, Ordering::Release);
                        notify_wake(&w_mgr);
                        Ok(())
                    }))
                    .ok();
            }
        }

        // Process any queued desktop transport button clicks immediately before polling state.
        while let Some(cmd) = cmd_queue.lock().ok().and_then(|mut q| q.pop_front()) {
            if let Some(target) = vlc_target {
                target.send(cmd);
            } else if let Some(ref mgr) = manager
                && let Some((session, _, _)) =
                    select_active_session(mgr, source_filter, exclude_browsers)
            {
                execute_transport(&session, cmd, stop_flag);
            }
        }

        // Clear dirty flags BEFORE querying SMTC so a push event arriving mid-query stays set
        // and triggers an immediate follow-up pass instead of being swallowed.
        let was_session_dirty = session_dirty.swap(false, Ordering::AcqRel);
        let media_props_changed = media_props_dirty.swap(false, Ordering::AcqRel);

        let now = Instant::now();
        let (mut snap, active_session) = manager
            .as_ref()
            .map(|m| {
                query_current_media(
                    m,
                    source_filter,
                    exclude_browsers,
                    fetch_artwork,
                    media_props_changed,
                    now,
                    &last_sent,
                    &mut art_cache,
                    stop_flag,
                )
            })
            .unwrap_or_else(|| {
                art_cache.clear();
                (
                    MediaMetadataSnapshot {
                        thumbnail_rev: art_cache.rev,
                        ..MediaMetadataSnapshot::default()
                    },
                    None,
                )
            });

        // Subscribe to WinRT push events on the active session for near-instant (<10ms) updates.
        // Compare COM session identity so switching between two sessions sharing the same app ID
        // (e.g. restarted player or second browser tab) re-attaches push handlers properly.
        let need_resub = was_session_dirty
            || match (&session_sub, &active_session) {
                (Some(sub), Some(sess)) => sub.session != *sess,
                (None, Some(_)) | (Some(_), None) => true,
                (None, None) => false,
            };
        if need_resub {
            session_sub = active_session
                .map(|sess| SessionEventSubscription::attach(sess, wake, &media_props_dirty));
        }
        if vlc::should_probe(source_filter, &snap)
            && let Some((target, title, state)) = vlc::find(vlc_target)
        {
            vlc_target = Some(target);
            art_cache.clear();
            snap = MediaMetadataSnapshot {
                title,
                source_app_id: "vlc.exe:caption".into(),
                state,
                thumbnail_rev: art_cache.rev,
                ..Default::default()
            };
        } else {
            vlc_target = None;
        }
        if snap.thumbnail_rev != last_sent.thumbnail_rev {
            let image = snap.thumbnail_bytes.as_deref();
            cover = image
                .and_then(|file| MediaCover::decode_from(file, &snap.source_app_id))
                .map(Arc::new);
        }
        snap.cover.clone_from(&cover);

        let title_changed = spotify.update(&last_sent, &snap, now, spotify::window_caption);
        let meta_changed =
            !initialized || title_changed || snap.metadata_or_state_differs(&last_sent);
        let pos_jumped = (snap.position_sec - last_sent.position_sec).abs() >= 0.75
            || (snap.duration_sec - last_sent.duration_sec).abs() >= 0.5;
        let timeline_changed = !initialized
            || (snap.position_sec - last_sent.position_sec).abs() >= 0.05
            || (snap.duration_sec - last_sent.duration_sec).abs() >= 0.05
            || snap.state == MediaPlaybackState::Playing;

        if meta_changed || timeline_changed {
            initialized = true;
            // Keep the raw SMTC key for artwork retries and the next poll.
            last_sent = snap.clone();
            spotify.apply(&mut snap);
            if let Ok(mut guard) = shared.lock() {
                guard.snapshot = snap;
                guard.sampled_at = now;
            }
            if meta_changed {
                revision.fetch_add(1, Ordering::Release);
            }
            if timeline_changed {
                timeline_revision.fetch_add(1, Ordering::Release);
            }
            if (meta_changed || pos_jumped)
                && let Some(cb) = on_change.lock().ok().and_then(|g| g.clone())
            {
                cb();
            }
        }

        let events_active = mgr_tok.is_some()
            && mgr_sessions_tok.is_some()
            && session_sub
                .as_ref()
                .is_some_and(SessionEventSubscription::has_any);
        let poll_ms = if art_cache.is_actively_retrying() {
            art_cache.next_poll_ms(Instant::now())
        } else if events_active {
            if last_sent.state == MediaPlaybackState::Playing {
                500
            } else {
                1000
            }
        } else if last_sent.state == MediaPlaybackState::Playing {
            100
        } else {
            250
        };
        let (lock, cvar) = &**wake;
        if let Ok(guard) = lock.lock() {
            let has_pending_cmd = cmd_queue.lock().is_ok_and(|q| !q.is_empty());
            if !*guard && !stop_flag.load(Ordering::Acquire) && !has_pending_cmd {
                let _ = cvar.wait_timeout(guard, Duration::from_millis(poll_ms));
            }
        }
    }

    drop(session_sub);
    if let Some(mgr) = manager {
        if let Some(tok) = mgr_tok {
            let _ = mgr.RemoveCurrentSessionChanged(tok);
        }
        if let Some(tok) = mgr_sessions_tok {
            let _ = mgr.RemoveSessionsChanged(tok);
        }
    }
}

fn request_smtc_manager(
    stop_flag: &AtomicBool,
) -> Option<GlobalSystemMediaTransportControlsSessionManager> {
    let op = GlobalSystemMediaTransportControlsSessionManager::RequestAsync().ok()?;
    await_async_op(op, SMTC_OP_TIMEOUT, stop_flag)
}

fn read_source_app_id(session: &GlobalSystemMediaTransportControlsSession) -> String {
    session
        .SourceAppUserModelId()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default()
}

fn read_playback_state(session: &GlobalSystemMediaTransportControlsSession) -> MediaPlaybackState {
    session
        .GetPlaybackInfo()
        .and_then(|info| info.PlaybackStatus())
        .map(|st| match st {
            GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing => {
                MediaPlaybackState::Playing
            }
            GlobalSystemMediaTransportControlsSessionPlaybackStatus::Paused => {
                MediaPlaybackState::Paused
            }
            _ => MediaPlaybackState::Stopped,
        })
        .unwrap_or(MediaPlaybackState::Stopped)
}

fn shuffle_state(session: &GlobalSystemMediaTransportControlsSession) -> Option<bool> {
    let info = session.GetPlaybackInfo().ok()?;
    if !info.Controls().ok()?.IsShuffleEnabled().ok()? {
        return None;
    }
    info.IsShuffleActive().ok()?.Value().ok()
}

fn execute_transport(
    session: &GlobalSystemMediaTransportControlsSession,
    cmd: MediaTransportCommand,
    stop_flag: &AtomicBool,
) {
    let op = match cmd {
        MediaTransportCommand::Previous => session.TrySkipPreviousAsync().ok(),
        MediaTransportCommand::PlayPause => session.TryTogglePlayPauseAsync().ok(),
        MediaTransportCommand::Next => session.TrySkipNextAsync().ok(),
        MediaTransportCommand::CycleVlcRepeat => return,
        MediaTransportCommand::ToggleShuffle => shuffle_state(session)
            .and_then(|active| session.TryChangeShuffleActiveAsync(!active).ok()),
        MediaTransportCommand::SetRepeat(enabled) => {
            let mode = if enabled {
                windows::Media::MediaPlaybackAutoRepeatMode::Track
            } else {
                windows::Media::MediaPlaybackAutoRepeatMode::None
            };
            session.TryChangeAutoRepeatModeAsync(mode).ok()
        }
        MediaTransportCommand::SeekToStart => session.TryChangePlaybackPositionAsync(0).ok(),
    };
    if let Some(op) = op {
        let _ = await_async_op(op, SMTC_THUMB_TIMEOUT, stop_flag);
    }
}

/// Selects the best active SMTC session matching `source_filter`: prefers an actively `Playing`
/// session even if Windows' `GetCurrentSession()` currently points to a paused browser tab.
fn select_active_session(
    manager: &GlobalSystemMediaTransportControlsSessionManager,
    source_filter: MediaSourceFilter,
    exclude_browsers: bool,
) -> Option<(
    GlobalSystemMediaTransportControlsSession,
    MediaPlaybackState,
    String,
)> {
    let current = manager.GetCurrentSession().ok().and_then(|cur| {
        let app_id = read_source_app_id(&cur);
        source_filter
            .matches_with_options(&app_id, exclude_browsers)
            .then_some((cur, app_id))
    });
    if let Some((ref cur, ref app_id)) = current {
        let st = read_playback_state(cur);
        if st == MediaPlaybackState::Playing {
            return Some((cur.clone(), st, app_id.clone()));
        }
    }

    if let Ok(sessions) = manager.GetSessions() {
        let count = sessions.Size().unwrap_or(0);
        let mut paused_fallback: Option<(GlobalSystemMediaTransportControlsSession, String)> = None;
        for idx in 0..count {
            let Ok(sess) = sessions.GetAt(idx) else {
                continue;
            };
            let app_id = read_source_app_id(&sess);
            if !source_filter.matches_with_options(&app_id, exclude_browsers) {
                continue;
            }
            let st = read_playback_state(&sess);
            if st == MediaPlaybackState::Playing {
                return Some((sess, st, app_id));
            }
            if st == MediaPlaybackState::Paused && paused_fallback.is_none() {
                paused_fallback = Some((sess, app_id));
            }
        }
        if let Some((cur, app_id)) = current {
            let st = read_playback_state(&cur);
            return Some((cur, st, app_id));
        }
        if let Some((paused, app_id)) = paused_fallback {
            return Some((paused, MediaPlaybackState::Paused, app_id));
        }
    }

    current.map(|(cur, app_id)| {
        let st = read_playback_state(&cur);
        (cur, st, app_id)
    })
}

fn read_thumbnail_bytes(
    props: &GlobalSystemMediaTransportControlsSessionMediaProperties,
    stop_flag: &AtomicBool,
) -> Option<Arc<[u8]>> {
    let thumb_ref = props.Thumbnail().ok()?;
    let op = thumb_ref.OpenReadAsync().ok()?;
    let stream = await_async_op(op, SMTC_THUMB_TIMEOUT, stop_flag)?;
    let size = stream.Size().ok()?;
    if size == 0 || size > MAX_THUMBNAIL_BYTES {
        return None;
    }
    let len = size as u32;
    let input = stream.GetInputStreamAt(0).ok()?;
    let reader = DataReader::CreateDataReader(&input).ok()?;
    let load_op = reader.LoadAsync(len).ok()?;
    let loaded = await_async_op(load_op, SMTC_THUMB_TIMEOUT, stop_flag)?;
    if loaded < len {
        return None;
    }
    let mut buf = vec![0u8; loaded as usize];
    if reader.ReadBytes(&mut buf).is_err() {
        return None;
    }
    Some(Arc::from(buf))
}

fn query_timeline_sec(
    session: &GlobalSystemMediaTransportControlsSession,
    state: MediaPlaybackState,
) -> (f64, f64) {
    let Ok(tl) = session.GetTimelineProperties() else {
        return (0.0, 0.0);
    };
    const TICKS_PER_SEC: f64 = 10_000_000.0;
    let start_ticks = tl.StartTime().map(|t| t.duration).unwrap_or(0);
    let end_ticks = tl.EndTime().map(|t| t.duration).unwrap_or(0);
    let pos_ticks = tl.Position().map(|t| t.duration).unwrap_or(0);

    let duration_sec = (end_ticks.saturating_sub(start_ticks).max(0) as f64) / TICKS_PER_SEC;
    let mut position_sec = (pos_ticks.saturating_sub(start_ticks).max(0) as f64) / TICKS_PER_SEC;

    // SMTC updates `Position()` lazily (often only on track change / seek / pause). Extrapolate
    // using `LastUpdatedTime()` while `Playing` so timeline progress stays smooth and accurate.
    if state == MediaPlaybackState::Playing
        && let Ok(updated) = tl.LastUpdatedTime()
    {
        let updated_ms = updated.unix_millis();
        if updated_ms > 0
            && let Ok(now_dur) = SystemTime::now().duration_since(UNIX_EPOCH)
        {
            let now_ms = now_dur.as_millis() as i64;
            let delta_sec = (now_ms.saturating_sub(updated_ms) as f64 / 1000.0).clamp(0.0, 3600.0);
            position_sec = extrapolate_position(position_sec, duration_sec, delta_sec);
        }
    } else if duration_sec > 0.0 {
        position_sec = position_sec.min(duration_sec);
    }

    (position_sec, duration_sec)
}

#[allow(clippy::too_many_arguments)]
fn query_current_media(
    manager: &GlobalSystemMediaTransportControlsSessionManager,
    source_filter: MediaSourceFilter,
    exclude_browsers: bool,
    fetch_artwork: bool,
    media_props_changed: bool,
    now: Instant,
    prev: &MediaMetadataSnapshot,
    art_cache: &mut ArtworkCache,
    stop_flag: &AtomicBool,
) -> (
    MediaMetadataSnapshot,
    Option<GlobalSystemMediaTransportControlsSession>,
) {
    let Some((session, state, source_app_id)) =
        select_active_session(manager, source_filter, exclude_browsers)
    else {
        art_cache.clear();
        return (
            MediaMetadataSnapshot {
                thumbnail_rev: art_cache.rev,
                ..MediaMetadataSnapshot::default()
            },
            None,
        );
    };

    let (position_sec, duration_sec) = query_timeline_sec(&session, state);
    let mut snap = MediaMetadataSnapshot {
        source_app_id,
        state,
        shuffle: shuffle_state(&session),
        position_sec,
        duration_sec,
        ..MediaMetadataSnapshot::default()
    };

    let props = session
        .TryGetMediaPropertiesAsync()
        .ok()
        .and_then(|op| await_async_op(op, SMTC_OP_TIMEOUT, stop_flag));
    if let Some(ref props) = props {
        snap.title = props
            .Title()
            .map(|s| s.to_string_lossy())
            .unwrap_or_default();
        snap.artist = props
            .Artist()
            .map(|s| s.to_string_lossy())
            .unwrap_or_default();
        snap.sub_title = props
            .Subtitle()
            .map(|s| s.to_string_lossy())
            .unwrap_or_default();
        snap.album_title = props
            .AlbumTitle()
            .map(|s| s.to_string_lossy())
            .unwrap_or_default();
        snap.album_artist = props
            .AlbumArtist()
            .map(|s| s.to_string_lossy())
            .unwrap_or_default();
    }

    if fetch_artwork {
        let same_track = snap.has_same_track_key(prev);
        if art_cache.needs_fetch_at(snap.has_track_info(), same_track, media_props_changed, now) {
            let next_bytes = props
                .as_ref()
                .and_then(|p| read_thumbnail_bytes(p, stop_flag))
                .filter(|bytes| !art_cache.is_rejected_icon(bytes, &snap.source_app_id));
            art_cache.apply_fetched(next_bytes);
        }
        snap.thumbnail_bytes = art_cache.bytes.clone();
        snap.thumbnail_rev = art_cache.rev;
    }

    (snap, Some(session))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smtc_media_monitor_starts_polls_and_shuts_down_cleanly() {
        let mut monitor = SmtcMediaMonitor::start();
        thread::sleep(Duration::from_millis(120));
        let snap = monitor.latest();
        assert!(matches!(
            snap.state,
            MediaPlaybackState::Stopped | MediaPlaybackState::Playing | MediaPlaybackState::Paused
        ));
        assert!(snap.position_sec >= 0.0 && snap.duration_sec >= 0.0);
        monitor.stop();
    }

    #[test]
    fn extrapolate_position_clamps_to_duration_when_known() {
        assert!((extrapolate_position(10.0, 200.0, 2.5) - 12.5).abs() < 1e-6);
        assert!((extrapolate_position(199.0, 200.0, 5.0) - 200.0).abs() < 1e-6);
        assert!((extrapolate_position(10.0, 0.0, 3.0) - 13.0).abs() < 1e-6);
    }

    #[test]
    fn artwork_cache_retries_when_player_returns_stale_previous_cover() {
        let mut cache = ArtworkCache::default();
        let cover_a: Arc<[u8]> = Arc::from([1u8, 2, 3]);
        let cover_b: Arc<[u8]> = Arc::from([4u8, 5, 6]);
        let t0 = Instant::now();

        // Track A arrives with cover A.
        assert!(cache.needs_fetch_at(true, false, false, t0));
        cache.apply_fetched(Some(Arc::clone(&cover_a)));
        assert_eq!(cache.rev, 1);
        assert!(!cache.is_actively_retrying());
        assert!(!cache.needs_fetch_at(true, true, false, t0 + ARTWORK_RETRY_INTERVAL));

        // Track B starts, player momentarily still exposes cover A -> keeps retrying on cadence.
        let t1 = t0 + Duration::from_secs(1);
        assert!(cache.needs_fetch_at(true, false, false, t1));
        cache.apply_fetched(Some(Arc::clone(&cover_a)));
        assert_eq!(cache.rev, 1);
        assert!(cache.is_actively_retrying());
        // Push event firing <200 ms later must not burn a retry slot.
        assert!(!cache.needs_fetch_at(true, true, false, t1 + Duration::from_millis(50)));
        assert_eq!(cache.retries_left, MAX_THUMBNAIL_RETRIES);
        assert!(cache.needs_fetch_at(true, true, false, t1 + ARTWORK_RETRY_INTERVAL));

        // Next tick exposes cover B -> updates and stops retrying.
        cache.apply_fetched(Some(Arc::clone(&cover_b)));
        assert_eq!(cache.rev, 2);
        assert_eq!(cache.bytes.as_deref(), Some(&[4u8, 5, 6][..]));
        assert!(!cache.is_actively_retrying());
        assert!(!cache.needs_fetch_at(true, true, false, t1 + Duration::from_secs(1)));
    }

    #[test]
    fn artwork_cache_stops_retrying_on_exhaustion_and_rearms_on_media_props_change() {
        let mut cache = ArtworkCache::default();
        let cover_c: Arc<[u8]> = Arc::from([7u8, 8, 9]);
        let mut now = Instant::now();

        // Initial fetch returns no artwork; retries remain armed until exhausted.
        assert!(cache.needs_fetch_at(true, false, false, now));
        cache.apply_fetched(None);
        assert!(cache.is_actively_retrying());

        for _ in 0..MAX_THUMBNAIL_RETRIES {
            now += Duration::from_millis(50);
            assert!(!cache.needs_fetch_at(true, true, false, now));
            now += ARTWORK_RETRY_INTERVAL;
            assert!(cache.needs_fetch_at(true, true, false, now));
            cache.apply_fetched(None);
        }

        // After exhausting retries, spin flag must clear cleanly.
        assert!(!cache.awaiting_new_art);
        assert!(!cache.is_actively_retrying());
        now += Duration::from_secs(5);
        assert!(!cache.needs_fetch_at(true, true, false, now));

        // A later MediaPropertiesChanged push event re-arms thumbnail fetch immediately.
        assert!(cache.needs_fetch_at(true, true, true, now));
        assert!(cache.is_actively_retrying());
        cache.apply_fetched(Some(Arc::clone(&cover_c)));
        assert_eq!(cache.rev, 1);
        assert_eq!(cache.bytes.as_deref(), Some(&[7u8, 8, 9][..]));
        assert!(!cache.awaiting_new_art);
        assert!(!cache.is_actively_retrying());
    }
}
