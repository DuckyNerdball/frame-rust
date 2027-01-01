//! Native low-power Now Playing / Music wallpaper CLI runner (`run-music`).
//!
//! Follows Spotify, Apple Music, or any active media session (Windows SMTC, MPRIS on Linux) with
//! its album art and an optional loopback FFT. Only the visualizer or an audio-reactive
//! background scene needs audio capture. On Linux album art may be
//! downloaded from the `https` URL the player names, and the on-desktop buttons are not shown,
//! as wallpaper windows get no clicks there.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use frame_audio::{
    MediaSourceFilter, MediaTransportCommand, SmtcMediaMonitor, WasapiLoopbackCapture,
};
use frame_desktop_host::{
    DesktopHost, DesktopHostConfig, FullscreenPauseScope, PausePolicy, SurfaceCompositionHint,
    SystemTrayIcon, TrayCommand, enable_per_monitor_dpi_awareness, trim_process_working_set,
};
use frame_render::{
    GpuContext, GpuContextConfig, GpuPowerProfile, GraphicsBackendPreference, MusicBackdropStyle,
    MusicControlButton, MusicRenderConfig, MusicRenderer, MusicVisualizerStyle, RenderError,
    SceneMonitorSurface, SceneRenderer, SurfaceAcquireFailure,
};
use frame_scene::{AppSettings, MusicWallpaperConfig, WallpaperProject, WallpaperType};

use crate::present_stall::PresentStalls;
use crate::{has_flag, install_ctrlc_flag, parse_opt_u64_flag, parse_str_flag};

/// Displays that did not get the newest frame, because they were paused or could not take it.
/// Without a visualizer nothing else would draw them once the change is over, and they would
/// keep showing the previous track.
#[derive(Debug, Default)]
struct OutdatedDisplays(HashSet<String>);

impl OutdatedDisplays {
    /// Records whether the display `name` got the current frame.
    fn record(&mut self, name: &str, drawn: bool) {
        if drawn {
            self.0.remove(name);
        } else {
            self.0.insert(name.to_string());
        }
    }

    /// Whether one of the `displays` that is not paused has to be drawn.
    fn due<'a>(
        &self,
        mut displays: impl Iterator<Item = &'a str>,
        is_paused: impl Fn(&str) -> bool,
    ) -> bool {
        displays.any(|name| self.0.contains(name) && !is_paused(name))
    }
}

struct MusicRenderBundle {
    // Drop surfaces and renderers before gpu!
    surfaces: HashMap<String, SceneMonitorSurface>,
    renderer: MusicRenderer,
    /// Optional Wallpaper Engine scene rendered before the transparent Music layer.
    scene: Option<SceneRenderer>,
    gpu: GpuContext,
}

fn resolve_background(dir: &Path) -> Result<&Path, String> {
    let project = WallpaperProject::load_from_dir(dir).map_err(|e| e.to_string())?;
    if project.wallpaper_type() != WallpaperType::Scene {
        return Err("expected a Wallpaper Engine scene project".into());
    }
    // Validate the relative path, but the entry itself may be packed inside scene.pkg.
    project.resolve_entry_path(dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

impl MusicRenderBundle {
    fn build(
        host: &DesktopHost,
        gpu_cfg: GpuContextConfig,
        render_cfg: MusicRenderConfig,
        settings: &AppSettings,
        background_wallpaper: Option<&Path>,
        we_assets: Option<&Path>,
    ) -> Result<Self, String> {
        if let Some(path) = background_wallpaper {
            let scene = resolve_background(path).and_then(|dir| {
                crate::phase4b::SceneRenderBundle::build_with_settings(
                    host,
                    gpu_cfg,
                    dir,
                    we_assets,
                    None,
                    Some(settings),
                )
            });
            match scene {
                Ok(bundle) => {
                    let mut scene = bundle.renderer;
                    let renderer =
                        MusicRenderer::new(&bundle.gpu, scene.target_format(), render_cfg);
                    // Music never starts a sound player for the background.
                    let _ = scene.take_sound_specs();
                    let _ = scene.take_sound_ops();
                    println!("Background   : Wallpaper Engine scene {}", path.display());
                    trim_process_working_set();
                    return Ok(Self {
                        surfaces: bundle.surfaces,
                        renderer,
                        scene: Some(scene),
                        gpu: bundle.gpu,
                    });
                }
                Err(err) => eprintln!(
                    "Could not load Music background scene `{}`: {err}; using the built-in background",
                    path.display()
                ),
            }
        }

        let instance = GpuContext::create_instance(gpu_cfg);
        let first_win = host
            .windows()
            .first()
            .ok_or_else(|| "no monitor windows created by DesktopHost".to_string())?;

        // SAFETY: `surfaces` are always dropped before `DesktopHost` drops windows.
        let first_surface =
            unsafe { crate::wallpaper_target(&instance, first_win) }.map_err(|e| e.to_string())?;
        let gpu = GpuContext::new(instance, first_surface.compatible_surface(), gpu_cfg)
            .map_err(|e| e.to_string())?;

        let mut surfaces = HashMap::new();
        let first_dev = first_win.monitor().device_name.clone();
        let first_ms = SceneMonitorSurface::new(
            &gpu,
            first_surface,
            first_win.monitor().bounds.width(),
            first_win.monitor().bounds.height(),
        )
        .map_err(|e| e.to_string())?;
        let target_format = first_ms.format();
        surfaces.insert(first_dev, first_ms);

        for win in host.windows().iter().skip(1) {
            let dev = win.monitor().device_name.clone();
            let mw = win.monitor().bounds.width().max(1);
            let mh = win.monitor().bounds.height().max(1);
            // SAFETY: `surfaces` are always dropped before `DesktopHost` drops windows.
            let surf = unsafe { crate::wallpaper_target(gpu.instance(), win) }
                .map_err(|e| e.to_string())?;
            let ms = SceneMonitorSurface::new(&gpu, surf, mw, mh).map_err(|e| e.to_string())?;
            surfaces.insert(dev, ms);
        }

        let mut renderer = MusicRenderer::new(&gpu, target_format, render_cfg);
        let screen_side = host
            .windows()
            .iter()
            .map(|w| w.monitor().bounds.width().max(w.monitor().bounds.height()))
            .max()
            .unwrap_or(1920);
        if background_wallpaper.is_none()
            && let Err(err) = renderer.load_background(&gpu, &settings.music, screen_side)
        {
            tracing::warn!("Falling back to the built-in Music background: {err}");
        }
        trim_process_working_set();

        Ok(Self {
            surfaces,
            renderer,
            scene: None,
            gpu,
        })
    }

    fn sync_with_host(&mut self, host: &DesktopHost) -> Result<(), String> {
        let active: HashMap<&str, (u32, u32)> = host
            .windows()
            .iter()
            .map(|w| {
                (
                    w.monitor().device_name.as_str(),
                    (
                        w.monitor().bounds.width().max(1),
                        w.monitor().bounds.height().max(1),
                    ),
                )
            })
            .collect();
        self.surfaces.retain(|k, _| active.contains_key(k.as_str()));
        for win in host.windows() {
            let dev = &win.monitor().device_name;
            let mw = win.monitor().bounds.width().max(1);
            let mh = win.monitor().bounds.height().max(1);
            if let Some(ms) = self.surfaces.get_mut(dev) {
                ms.resize(&self.gpu, mw, mh).map_err(|e| e.to_string())?;
            } else {
                // SAFETY: `surfaces` are dropped before `host`.
                let surf = unsafe { crate::wallpaper_target(self.gpu.instance(), win) }
                    .map_err(|e| e.to_string())?;
                let mut ms =
                    SceneMonitorSurface::new(&self.gpu, surf, mw, mh).map_err(|e| e.to_string())?;
                if let Some(scene) = &self.scene {
                    ms.match_format(&self.gpu, scene.target_format())
                        .map_err(|e| e.to_string())?;
                }
                self.surfaces.insert(dev.clone(), ms);
            }
        }
        Ok(())
    }

    fn update_media(&mut self, snapshot: frame_audio::MediaMetadataSnapshot) {
        if let Some(scene) = self.scene.as_mut() {
            scene.dispatch_media(&self.gpu, &snapshot);
        }
        self.renderer.update_media(&self.gpu, snapshot);
    }

    fn drain_scene_sound_ops(&mut self) {
        if let Some(scene) = &self.scene {
            let _ = scene.take_sound_ops();
        }
    }

    fn scene_is_continuous(&self) -> bool {
        self.scene
            .as_ref()
            .is_some_and(|scene| !scene.is_strictly_static())
    }
}

fn resolve_music_config(
    args: &[String],
    saved: &MusicWallpaperConfig,
) -> (MediaSourceFilter, bool, MusicRenderConfig) {
    let source_filter = parse_str_flag(args, "--source")
        .map(MediaSourceFilter::parse)
        .unwrap_or_else(|| MediaSourceFilter::parse(&saved.source_filter));

    let exclude_browsers = if has_flag(args, "--exclude-browsers") {
        true
    } else if has_flag(args, "--include-browsers") {
        false
    } else {
        saved.exclude_browsers
    };

    let visualizer_enabled = if has_flag(args, "--no-visualizer") {
        false
    } else if has_flag(args, "--visualizer") {
        true
    } else {
        saved.visualizer_enabled
    };

    let visualizer_style = parse_str_flag(args, "--viz-style")
        .map(MusicVisualizerStyle::parse)
        .unwrap_or_else(|| MusicVisualizerStyle::parse(&saved.visualizer_style));

    let backdrop = parse_str_flag(args, "--backdrop")
        .map(MusicBackdropStyle::parse)
        .unwrap_or_else(|| MusicBackdropStyle::parse(&saved.backdrop_style));

    let show_album_art = if has_flag(args, "--no-art") {
        false
    } else if has_flag(args, "--art") {
        true
    } else {
        saved.show_album_art
    };

    let show_track_info = if has_flag(args, "--no-info") {
        false
    } else if has_flag(args, "--info") {
        true
    } else {
        saved.show_track_info
    };

    let show_progress = if has_flag(args, "--no-progress") {
        false
    } else if has_flag(args, "--progress") {
        true
    } else {
        saved.show_progress
    };

    // Buttons that cannot be clicked are not drawn.
    let show_controls = if cfg!(target_os = "linux") || has_flag(args, "--no-controls") {
        false
    } else if has_flag(args, "--controls") {
        true
    } else {
        saved.show_controls
    };

    (
        source_filter,
        exclude_browsers,
        MusicRenderConfig {
            backdrop,
            visualizer_enabled,
            visualizer_style,
            show_album_art,
            show_track_info,
            show_progress,
            show_controls,
        },
    )
}

const EMPTY_TRACK_GRACE: Duration = Duration::from_millis(600);
const ARTLESS_HOLD_GRACE: Duration = Duration::from_millis(800);
#[cfg(windows)]
const HD_FALLBACK_TIMEOUT: Duration = Duration::from_millis(4000);

fn make_track_key(snap: &frame_audio::MediaMetadataSnapshot) -> String {
    format!(
        "{}|{}|{}",
        snap.title.trim().to_lowercase(),
        snap.artist.trim().to_lowercase(),
        snap.album_title.trim().to_lowercase()
    )
}

#[cfg(windows)]
struct PendingHd {
    track_key: String,
    smtc_bytes: Option<std::sync::Arc<[u8]>>,
    smtc_cover: Option<std::sync::Arc<frame_audio::MediaCover>>,
    started_at: Instant,
    timed_out: bool,
}

#[cfg(windows)]
struct OverrideArt {
    track_key: String,
    bytes: std::sync::Arc<[u8]>,
    cover: Option<std::sync::Arc<frame_audio::MediaCover>>,
}

/// Unified cover pipeline combining empty-track glitch suppression (600 ms), opt-in Windows HD
/// cover lookup via Apple iTunes Search (4000 ms fallback, instant wake), and artless-switch hold
/// (800 ms, active only when HD lookup is disabled or misses) under a single `effective_thumb_rev`
/// and `last_delivered` snapshot.
struct MediaCoverPipeline {
    #[cfg(windows)]
    resolver: Option<crate::hd_cover::HdCoverResolver>,
    #[cfg(windows)]
    scene_needs_media: bool,
    #[cfg(windows)]
    override_art: Option<OverrideArt>,
    #[cfg(windows)]
    pending_hd: Option<PendingHd>,
    track_key: String,
    empty_track_since: Option<Instant>,
    artless_since: Option<Instant>,
    has_shown_art: bool,
    prev_bytes: Option<std::sync::Arc<[u8]>>,
    prev_cover: Option<std::sync::Arc<frame_audio::MediaCover>>,
    last_delivered: Option<frame_audio::MediaMetadataSnapshot>,
    effective_thumb_rev: u64,
    last_smtc_thumb_rev: u64,
}

impl MediaCoverPipeline {
    #[cfg(windows)]
    fn new(
        hd_enabled: bool,
        scene_needs_media: bool,
        on_ready: Option<crate::hd_cover::WakeCallback>,
    ) -> Self {
        Self {
            resolver: hd_enabled.then(|| crate::hd_cover::HdCoverResolver::new_with_wake(on_ready)),
            scene_needs_media,
            override_art: None,
            pending_hd: None,
            track_key: String::new(),
            empty_track_since: None,
            artless_since: None,
            has_shown_art: false,
            prev_bytes: None,
            prev_cover: None,
            last_delivered: None,
            effective_thumb_rev: 0,
            last_smtc_thumb_rev: 0,
        }
    }

    #[cfg(not(windows))]
    fn new() -> Self {
        Self {
            track_key: String::new(),
            empty_track_since: None,
            artless_since: None,
            has_shown_art: false,
            prev_bytes: None,
            prev_cover: None,
            last_delivered: None,
            effective_thumb_rev: 0,
            last_smtc_thumb_rev: 0,
        }
    }

    #[cfg(test)]
    fn new_offline() -> Self {
        #[cfg(windows)]
        {
            Self::new(false, false, None)
        }
        #[cfg(not(windows))]
        {
            Self::new()
        }
    }

    #[cfg(windows)]
    fn decode_cover_if_needed(
        &self,
        bytes: &[u8],
        source_app_id: &str,
    ) -> Option<std::sync::Arc<frame_audio::MediaCover>> {
        self.scene_needs_media
            .then(|| {
                frame_audio::MediaCover::decode_from(bytes, source_app_id).map(std::sync::Arc::new)
            })
            .flatten()
    }

    fn record_shown_art(
        &mut self,
        bytes: std::sync::Arc<[u8]>,
        cover: Option<std::sync::Arc<frame_audio::MediaCover>>,
    ) {
        self.artless_since = None;
        self.has_shown_art = true;
        self.prev_bytes = Some(bytes);
        self.prev_cover = cover;
    }

    fn clear_shown_art(&mut self) {
        self.artless_since = None;
        self.has_shown_art = false;
        self.prev_bytes = None;
        self.prev_cover = None;
    }

    fn filter(
        &mut self,
        mut snap: frame_audio::MediaMetadataSnapshot,
        now: Instant,
    ) -> Option<frame_audio::MediaMetadataSnapshot> {
        let smtc_thumb_changed = snap.thumbnail_rev != self.last_smtc_thumb_rev;
        if smtc_thumb_changed {
            self.last_smtc_thumb_rev = snap.thumbnail_rev;
        }

        if !snap.has_track_info() {
            if self.has_shown_art {
                let since = self.empty_track_since.get_or_insert(now);
                if now.saturating_duration_since(*since) < EMPTY_TRACK_GRACE {
                    return None;
                }
            }
            let was_showing_art = self.has_shown_art;
            #[cfg(windows)]
            let had_override = self.override_art.take().is_some();
            #[cfg(not(windows))]
            let had_override = false;
            #[cfg(windows)]
            {
                self.pending_hd = None;
            }
            self.empty_track_since = None;
            self.track_key.clear();
            self.clear_shown_art();
            if smtc_thumb_changed || was_showing_art || had_override {
                self.effective_thumb_rev = self.effective_thumb_rev.wrapping_add(1);
            }
            snap.thumbnail_rev = self.effective_thumb_rev;
            self.last_delivered = Some(snap.clone());
            return Some(snap);
        }
        self.empty_track_since = None;

        let key = make_track_key(&snap);
        let track_changed = key != self.track_key;
        if track_changed {
            self.track_key = key.clone();
            #[cfg(windows)]
            {
                self.override_art = None;
                self.pending_hd = None;
            }
        }

        #[cfg(windows)]
        if self.resolver.is_some() {
            if let Some((ov_bytes, ov_cover)) = self
                .override_art
                .as_ref()
                .filter(|ov| ov.track_key == key)
                .map(|ov| (std::sync::Arc::clone(&ov.bytes), ov.cover.clone()))
            {
                self.record_shown_art(std::sync::Arc::clone(&ov_bytes), ov_cover.clone());
                snap.thumbnail_bytes = Some(ov_bytes);
                if self.scene_needs_media && ov_cover.is_some() {
                    snap.cover = ov_cover;
                }
                snap.thumbnail_rev = self.effective_thumb_rev;
                self.last_delivered = Some(snap.clone());
                return Some(snap);
            }

            let short_side = snap
                .thumbnail_bytes
                .as_deref()
                .and_then(crate::hd_cover::image_short_side)
                .unwrap_or(0);
            if short_side < 480 && !snap.title.trim().is_empty() {
                let req = crate::hd_cover::HdCoverRequest {
                    track_key: key.clone(),
                    source_app_id: snap.source_app_id.clone(),
                    title: snap.title.clone(),
                    artist: snap.artist.clone(),
                    album: snap.album_title.clone(),
                    duration_sec: snap.duration_sec,
                };
                let outcome = self
                    .resolver
                    .as_mut()
                    .map(|r| r.request_or_cached(req))
                    .unwrap_or(crate::hd_cover::LookupOutcome::Miss);
                match outcome {
                    crate::hd_cover::LookupOutcome::Hit(hd_bytes) => {
                        self.pending_hd = None;
                        let hd_cover = self.decode_cover_if_needed(&hd_bytes, &snap.source_app_id);
                        self.override_art = Some(OverrideArt {
                            track_key: key,
                            bytes: std::sync::Arc::clone(&hd_bytes),
                            cover: hd_cover.clone(),
                        });
                        self.record_shown_art(std::sync::Arc::clone(&hd_bytes), hd_cover.clone());
                        self.effective_thumb_rev = self.effective_thumb_rev.wrapping_add(1);
                        snap.thumbnail_bytes = Some(hd_bytes);
                        if self.scene_needs_media {
                            snap.cover = hd_cover;
                        }
                        snap.thumbnail_rev = self.effective_thumb_rev;
                        self.last_delivered = Some(snap.clone());
                        return Some(snap);
                    }
                    crate::hd_cover::LookupOutcome::Pending => {
                        // Do not run ARTLESS_HOLD_GRACE while HD lookup is actively in flight.
                        self.artless_since = None;
                        if let Some(ref mut pending) = self.pending_hd
                            && pending.track_key == key
                        {
                            if smtc_thumb_changed {
                                pending.smtc_bytes = snap.thumbnail_bytes.clone();
                                pending.smtc_cover = snap.cover.clone();
                                if pending.timed_out
                                    && let Some(ref bytes) = snap.thumbnail_bytes
                                {
                                    let cover = snap.cover.clone();
                                    self.override_art = Some(OverrideArt {
                                        track_key: key,
                                        bytes: std::sync::Arc::clone(bytes),
                                        cover: cover.clone(),
                                    });
                                    self.record_shown_art(std::sync::Arc::clone(bytes), cover);
                                    self.effective_thumb_rev =
                                        self.effective_thumb_rev.wrapping_add(1);
                                    snap.thumbnail_rev = self.effective_thumb_rev;
                                    self.last_delivered = Some(snap.clone());
                                    return Some(snap);
                                }
                            }
                        } else {
                            let (fresh_smtc, fresh_cover) = if !track_changed || smtc_thumb_changed
                            {
                                (snap.thumbnail_bytes.clone(), snap.cover.clone())
                            } else {
                                (None, None)
                            };
                            self.pending_hd = Some(PendingHd {
                                track_key: key,
                                smtc_bytes: fresh_smtc,
                                smtc_cover: fresh_cover,
                                started_at: now,
                                timed_out: false,
                            });
                        }
                        // Preserve `effective_thumb_rev` and previous WE scene cover while waiting.
                        snap.thumbnail_bytes = None;
                        snap.cover = self.prev_cover.clone();
                        snap.thumbnail_rev = self.effective_thumb_rev;
                        self.last_delivered = Some(snap.clone());
                        return Some(snap);
                    }
                    crate::hd_cover::LookupOutcome::Miss => {
                        self.pending_hd = None;
                    }
                }
            } else {
                self.pending_hd = None;
                if let Some(ref bytes) = snap.thumbnail_bytes {
                    self.override_art = Some(OverrideArt {
                        track_key: key,
                        bytes: std::sync::Arc::clone(bytes),
                        cover: snap.cover.clone(),
                    });
                }
            }
        }

        // Standard SMTC path (HD disabled, high-res SMTC cover, or HD lookup missed).
        if let Some(ref bytes) = snap.thumbnail_bytes {
            let was_showing_art = self.has_shown_art;
            self.record_shown_art(std::sync::Arc::clone(bytes), snap.cover.clone());
            #[cfg(windows)]
            if self.resolver.is_some() && self.override_art.is_none() {
                self.override_art = Some(OverrideArt {
                    track_key: self.track_key.clone(),
                    bytes: std::sync::Arc::clone(bytes),
                    cover: snap.cover.clone(),
                });
            }
            if smtc_thumb_changed || !was_showing_art {
                self.effective_thumb_rev = self.effective_thumb_rev.wrapping_add(1);
            }
        } else if self.has_shown_art {
            // Keep the previous cover briefly while SMTC retries missing or filtered artwork.
            // Do not reset `artless_since` across rapid artless skips so hold stays bounded.
            let since = self.artless_since.get_or_insert(now);
            if now.saturating_duration_since(*since) >= ARTLESS_HOLD_GRACE {
                self.clear_shown_art();
                self.effective_thumb_rev = self.effective_thumb_rev.wrapping_add(1);
            } else {
                snap.cover = self.prev_cover.clone();
            }
        } else {
            self.artless_since = None;
            if smtc_thumb_changed {
                self.effective_thumb_rev = self.effective_thumb_rev.wrapping_add(1);
            }
        }
        snap.thumbnail_rev = self.effective_thumb_rev;
        self.last_delivered = Some(snap.clone());
        Some(snap)
    }

    fn apply_to(
        &mut self,
        bundle: &mut MusicRenderBundle,
        snap: frame_audio::MediaMetadataSnapshot,
        now: Instant,
    ) {
        if let Some(filtered) = self.filter(snap, now) {
            bundle.update_media(filtered);
        }
    }

    fn has_pending_timer(&self) -> bool {
        let pending_hd_active = {
            #[cfg(windows)]
            {
                self.pending_hd.as_ref().is_some_and(|p| !p.timed_out)
                    || self
                        .resolver
                        .as_ref()
                        .is_some_and(crate::hd_cover::HdCoverResolver::has_inflight)
            }
            #[cfg(not(windows))]
            {
                false
            }
        };
        self.empty_track_since.is_some() || self.artless_since.is_some() || pending_hd_active
    }

    fn has_pending_flush(&self, now: Instant) -> bool {
        let empty_due = self
            .empty_track_since
            .is_some_and(|s| now.saturating_duration_since(s) >= EMPTY_TRACK_GRACE);
        let artless_due = {
            #[cfg(windows)]
            let hd_idle = self.pending_hd.is_none();
            #[cfg(not(windows))]
            let hd_idle = true;
            hd_idle
                && self
                    .artless_since
                    .is_some_and(|s| now.saturating_duration_since(s) >= ARTLESS_HOLD_GRACE)
        };
        let hd_due = {
            #[cfg(windows)]
            {
                self.pending_hd.as_ref().is_some_and(|p| {
                    !p.timed_out
                        && now.saturating_duration_since(p.started_at) >= HD_FALLBACK_TIMEOUT
                }) || self
                    .resolver
                    .as_ref()
                    .is_some_and(crate::hd_cover::HdCoverResolver::has_inflight)
            }
            #[cfg(not(windows))]
            {
                false
            }
        };
        empty_due || artless_due || hd_due
    }

    fn poll_and_apply(
        &mut self,
        bundle: &mut MusicRenderBundle,
        smtc_monitor: &SmtcMediaMonitor,
        now: Instant,
    ) {
        if !self.has_pending_flush(now) {
            return;
        }

        if let Some(since) = self.empty_track_since
            && now.saturating_duration_since(since) >= EMPTY_TRACK_GRACE
        {
            let latest = smtc_monitor.latest();
            if !latest.has_track_info() {
                self.apply_to(bundle, latest, now);
            }
        }

        #[cfg(windows)]
        {
            let ready = self
                .resolver
                .as_mut()
                .map(crate::hd_cover::HdCoverResolver::poll_ready)
                .unwrap_or_default();
            for hd_res in ready {
                if hd_res.cancelled || hd_res.track_key != self.track_key {
                    continue;
                }
                if let Some(bytes) = hd_res.bytes {
                    let mut snap = smtc_monitor.latest();
                    if !snap.has_track_info() || make_track_key(&snap) != hd_res.track_key {
                        continue;
                    }
                    self.pending_hd = None;
                    let hd_cover = self.decode_cover_if_needed(&bytes, &snap.source_app_id);
                    self.override_art = Some(OverrideArt {
                        track_key: hd_res.track_key,
                        bytes: std::sync::Arc::clone(&bytes),
                        cover: hd_cover.clone(),
                    });
                    self.record_shown_art(std::sync::Arc::clone(&bytes), hd_cover.clone());
                    self.effective_thumb_rev = self.effective_thumb_rev.wrapping_add(1);
                    snap.thumbnail_bytes = Some(bytes);
                    if self.scene_needs_media {
                        snap.cover = hd_cover;
                    }
                    snap.thumbnail_rev = self.effective_thumb_rev;
                    self.last_delivered = Some(snap.clone());
                    bundle.update_media(snap);
                } else if let Some(pending) = self.pending_hd.take()
                    && !pending.timed_out
                {
                    let mut snap = smtc_monitor.latest();
                    if !snap.has_track_info() || make_track_key(&snap) != pending.track_key {
                        continue;
                    }
                    let fallback = snap.thumbnail_bytes.clone().or(pending.smtc_bytes);
                    if let Some(ref bytes) = fallback {
                        let cover =
                            snap.cover.clone().or(pending.smtc_cover).or_else(|| {
                                self.decode_cover_if_needed(bytes, &snap.source_app_id)
                            });
                        self.override_art = Some(OverrideArt {
                            track_key: pending.track_key,
                            bytes: std::sync::Arc::clone(bytes),
                            cover: cover.clone(),
                        });
                        self.record_shown_art(std::sync::Arc::clone(bytes), cover.clone());
                        if self.scene_needs_media {
                            snap.cover = cover;
                        }
                        self.effective_thumb_rev = self.effective_thumb_rev.wrapping_add(1);
                        snap.thumbnail_bytes = fallback;
                        snap.thumbnail_rev = self.effective_thumb_rev;
                        self.last_delivered = Some(snap.clone());
                        bundle.update_media(snap);
                    } else if self.has_shown_art {
                        // HD missed and SMTC has no real art yet: hand off to the 800 ms hold.
                        let since = self.artless_since.get_or_insert(now);
                        if now.saturating_duration_since(*since) >= ARTLESS_HOLD_GRACE {
                            self.clear_shown_art();
                            self.effective_thumb_rev = self.effective_thumb_rev.wrapping_add(1);
                            snap.thumbnail_bytes = None;
                            snap.thumbnail_rev = self.effective_thumb_rev;
                            self.last_delivered = Some(snap.clone());
                            bundle.update_media(snap);
                        }
                    } else {
                        self.effective_thumb_rev = self.effective_thumb_rev.wrapping_add(1);
                        snap.thumbnail_bytes = None;
                        snap.thumbnail_rev = self.effective_thumb_rev;
                        self.last_delivered = Some(snap.clone());
                        bundle.update_media(snap);
                    }
                }
            }

            let timed_out_fallback = if let Some(ref mut pending) = self.pending_hd
                && !pending.timed_out
                && pending.track_key == self.track_key
                && now.saturating_duration_since(pending.started_at) >= HD_FALLBACK_TIMEOUT
            {
                pending.timed_out = true;
                Some((
                    pending.track_key.clone(),
                    pending.smtc_bytes.clone(),
                    pending.smtc_cover.clone(),
                ))
            } else {
                None
            };
            if let Some((pending_key, pending_smtc, pending_cover)) = timed_out_fallback {
                let mut snap = smtc_monitor.latest();
                if snap.has_track_info() && make_track_key(&snap) == pending_key {
                    let fallback = snap.thumbnail_bytes.clone().or(pending_smtc);
                    if let Some(ref bytes) = fallback {
                        let cover =
                            snap.cover.clone().or(pending_cover).or_else(|| {
                                self.decode_cover_if_needed(bytes, &snap.source_app_id)
                            });
                        self.override_art = Some(OverrideArt {
                            track_key: pending_key,
                            bytes: std::sync::Arc::clone(bytes),
                            cover: cover.clone(),
                        });
                        self.record_shown_art(std::sync::Arc::clone(bytes), cover.clone());
                        if self.scene_needs_media {
                            snap.cover = cover;
                        }
                    } else {
                        self.clear_shown_art();
                    }
                    self.effective_thumb_rev = self.effective_thumb_rev.wrapping_add(1);
                    snap.thumbnail_bytes = fallback;
                    snap.thumbnail_rev = self.effective_thumb_rev;
                    self.last_delivered = Some(snap.clone());
                    bundle.update_media(snap);
                }
            }
        }

        if let Some(since) = self.artless_since
            && {
                #[cfg(windows)]
                {
                    self.pending_hd.is_none()
                }
                #[cfg(not(windows))]
                {
                    true
                }
            }
            && now.saturating_duration_since(since) >= ARTLESS_HOLD_GRACE
        {
            let latest = smtc_monitor.latest();
            self.apply_to(bundle, latest, now);
        }
    }

    #[cfg(test)]
    fn flush_if_due(
        &mut self,
        latest: frame_audio::MediaMetadataSnapshot,
        now: Instant,
    ) -> Option<frame_audio::MediaMetadataSnapshot> {
        let empty_due = self
            .empty_track_since
            .is_some_and(|s| now.saturating_duration_since(s) >= EMPTY_TRACK_GRACE)
            && !latest.has_track_info();
        let artless_due = {
            #[cfg(windows)]
            let hd_idle = self.pending_hd.is_none();
            #[cfg(not(windows))]
            let hd_idle = true;
            hd_idle
                && self
                    .artless_since
                    .is_some_and(|s| now.saturating_duration_since(s) >= ARTLESS_HOLD_GRACE)
        };
        if empty_due || artless_due {
            self.filter(latest, now)
        } else {
            None
        }
    }

    fn delivered_or(
        &self,
        fallback: frame_audio::MediaMetadataSnapshot,
    ) -> frame_audio::MediaMetadataSnapshot {
        if !fallback.has_track_info()
            && self.empty_track_since.is_some()
            && let Some(ref held) = self.last_delivered
        {
            return held.clone();
        }
        fallback
    }

    fn prepare_reapply(
        &mut self,
        raw_latest: frame_audio::MediaMetadataSnapshot,
        now: Instant,
    ) -> frame_audio::MediaMetadataSnapshot {
        let mut snap = self
            .filter(raw_latest, now)
            .or_else(|| self.last_delivered.clone())
            .unwrap_or_default();
        if snap.thumbnail_bytes.is_none() && self.has_shown_art {
            snap.thumbnail_bytes = self.prev_bytes.clone();
            snap.cover = self.prev_cover.clone();
        }
        // A fresh MusicRenderer initializes `last_thumbnail_rev` to 0; keep effective_thumb_rev
        // non-zero when artwork is active so the initial reapply never skips the upload.
        if self.effective_thumb_rev == 0 && (snap.thumbnail_bytes.is_some() || self.has_shown_art) {
            self.effective_thumb_rev = 1;
        }
        snap.thumbnail_rev = self.effective_thumb_rev;
        self.last_delivered = Some(snap.clone());
        snap
    }

    fn reapply_to(
        &mut self,
        bundle: &mut MusicRenderBundle,
        raw_latest: frame_audio::MediaMetadataSnapshot,
        now: Instant,
    ) {
        let snap = self.prepare_reapply(raw_latest, now);
        bundle.update_media(snap);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepeatAction {
    None,
    SendSetRepeat(bool),
    SeekToStart,
    RescuePreviousAndSeek,
}

#[derive(Debug, Default)]
struct RepeatController {
    enabled: bool,
    track_key: Option<String>,
    last_remaining: f64,
    last_seen_at: Option<Instant>,
    last_loop_at: Option<Instant>,
    rescue_deadline: Option<Instant>,
}

impl RepeatController {
    fn is_enabled(&self) -> bool {
        self.enabled
    }

    fn reset(&mut self) {
        self.enabled = false;
        self.track_key = None;
        self.last_remaining = f64::INFINITY;
        self.last_seen_at = None;
        self.last_loop_at = None;
        self.rescue_deadline = None;
    }

    fn track_key_of(snap: &frame_audio::MediaMetadataSnapshot) -> String {
        format!(
            "{}|{}",
            snap.title.trim().to_lowercase(),
            snap.artist.trim().to_lowercase()
        )
    }

    fn is_browser_source(source_app_id: &str) -> bool {
        let low = source_app_id.to_ascii_lowercase();
        low.contains("chrome")
            || low.contains("msedge")
            || low.contains("firefox")
            || low.contains("brave")
            || low.contains("opera")
            || low.contains("vivaldi")
            || low.contains("chromium")
            || low.contains("zen")
    }

    /// Toggles Repeat for the currently playing track only. Returns the new enabled state.
    fn toggle(&mut self, snap: &frame_audio::MediaMetadataSnapshot, now: Instant) -> bool {
        if self.enabled {
            self.reset();
            return false;
        }
        if !snap.has_track_info() || snap.title.trim().is_empty() {
            self.reset();
            return false;
        }
        self.enabled = true;
        self.track_key = Some(Self::track_key_of(snap));
        self.last_remaining = if snap.duration_sec >= 8.0 {
            (snap.duration_sec - snap.position_sec).max(0.0)
        } else {
            f64::INFINITY
        };
        self.last_seen_at = Some(now);
        self.last_loop_at = None;
        self.rescue_deadline = None;
        true
    }

    /// Disables Repeat immediately on manual Previous/Next. Returns `true` if it was active.
    fn cancel_on_manual_skip(&mut self) -> bool {
        if self.enabled {
            self.reset();
            true
        } else {
            false
        }
    }

    fn tick(&mut self, snap: &frame_audio::MediaMetadataSnapshot, now: Instant) -> RepeatAction {
        if !self.enabled {
            return RepeatAction::None;
        }
        if !snap.has_track_info() || snap.title.trim().is_empty() {
            self.reset();
            return RepeatAction::SendSetRepeat(false);
        }

        let is_browser = Self::is_browser_source(&snap.source_app_id);
        let key = Self::track_key_of(snap);
        let loop_ready = self
            .last_loop_at
            .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(3));

        if self.track_key.as_deref() != Some(key.as_str()) {
            // If we already tried rescuing an auto-advance, wait briefly then turn Repeat off.
            if let Some(deadline) = self.rescue_deadline {
                if now >= deadline {
                    self.reset();
                    return RepeatAction::SendSetRepeat(false);
                }
                return RepeatAction::None;
            }
            // Rescue once only when a browser track ends naturally (<= 1.5s left, seen <= 2.5s ago).
            let ended_naturally = is_browser
                && loop_ready
                && self.last_remaining <= 1.5
                && self
                    .last_seen_at
                    .is_some_and(|t| now.duration_since(t) <= Duration::from_millis(2500));
            if ended_naturally {
                self.last_loop_at = Some(now);
                self.rescue_deadline = Some(now + Duration::from_secs(2));
                return RepeatAction::RescuePreviousAndSeek;
            }
            // Track changed intentionally (user clicked another song, closed tab, or woke from pause).
            self.reset();
            return RepeatAction::SendSetRepeat(false);
        }

        // Same track: clear any pending rescue and keep end-of-track telemetry fresh.
        self.rescue_deadline = None;
        if snap.state == frame_audio::MediaPlaybackState::Playing && snap.duration_sec >= 8.0 {
            let remaining = (snap.duration_sec - snap.position_sec).max(0.0);
            self.last_remaining = remaining;
            self.last_seen_at = Some(now);
            if is_browser && loop_ready && remaining <= 1.0 {
                self.last_loop_at = Some(now);
                return RepeatAction::SeekToStart;
            }
        }
        RepeatAction::None
    }
}

/// Runs the native low-power Now Playing / Music wallpaper behind desktop icons.
pub(crate) fn cmd_run_music(args: &[String]) -> Result<(), String> {
    let dpi_status = enable_per_monitor_dpi_awareness();
    let config_path = parse_str_flag(args, "--config")
        .map(PathBuf::from)
        .unwrap_or_else(AppSettings::default_path);
    let settings = AppSettings::load_or_default(&config_path).unwrap_or_default();
    let (source_filter, exclude_browsers, render_cfg) = resolve_music_config(args, &settings.music);
    let background_wallpaper = parse_str_flag(args, "--music-background-wallpaper")
        .or(settings.music.background_wallpaper_path.as_deref())
        .map(Path::new);
    let we_assets = parse_str_flag(args, "--we-assets")
        .map(Path::new)
        .or(settings.we_assets_override.as_deref());

    let fps = parse_opt_u64_flag(args, "--fps")
        .map(|v| v.clamp(1, 240) as u32)
        .unwrap_or(settings.target_fps)
        .clamp(1, 120);
    let max_seconds = parse_opt_u64_flag(args, "--seconds");
    let synthetic = has_flag(args, "--synthetic");
    let no_tray = has_flag(args, "--no-tray") || synthetic;
    let no_pause = has_flag(args, "--no-pause") || synthetic;
    let high_perf = has_flag(args, "--high-perf") || settings.high_perf_gpu;
    let stop_flag = install_ctrlc_flag()?;
    // SAFETY: a worker runs one command and has started no thread yet (the handler above waits).
    #[cfg(target_os = "linux")]
    unsafe {
        crate::linux::leave_nvidia_asleep(high_perf);
    }

    let pause_policy = if no_pause {
        PausePolicy::disabled()
    } else {
        let scope = match parse_str_flag(args, "--pause-mode").unwrap_or("per-monitor") {
            "all" => FullscreenPauseScope::AllMonitors,
            _ => FullscreenPauseScope::PerMonitor,
        };
        crate::build_pause_policy(&settings, scope)
    };

    let presentation_flag = parse_str_flag(args, "--presentation");
    let backend_flag = parse_str_flag(args, "--backend");
    let backend = crate::phase4b::resolve_graphics_backend(backend_flag)?;
    let explicit_hwnd_or_vulkan = matches!(
        presentation_flag.map(str::to_ascii_lowercase).as_deref(),
        Some("hwnd")
    ) || backend == GraphicsBackendPreference::Vulkan;
    let composition_hint = if explicit_hwnd_or_vulkan {
        SurfaceCompositionHint::LayeredChild
    } else {
        SurfaceCompositionHint::DirectCompositionChild
    };

    let mut host = DesktopHost::new(DesktopHostConfig {
        composition_hint,
        pause_policy,
        enable_raw_mouse_input: render_cfg.show_controls && !synthetic,
        synthetic_host: synthetic,
        target_monitor: parse_str_flag(args, "--monitor").map(str::to_string),
        span_all_monitors: has_flag(args, "--span"),
        start_hidden: true,
    })
    .map_err(|e| crate::host_error(e, parse_str_flag(args, "--monitor")))?;
    let mut transition = crate::transition::Transition::show(args, &host);
    let dx12_presentation =
        crate::phase4b::resolve_dx12_presentation(presentation_flag, host.embed_target().mode)?;

    let gpu_cfg = GpuContextConfig {
        backend,
        power_profile: if high_perf {
            GpuPowerProfile::HighPerformance
        } else {
            GpuPowerProfile::LowPower
        },
        dx12_presentation,
        allow_software_fallback: cfg!(target_os = "linux"),
    };

    let mut bundle_opt = Some(MusicRenderBundle::build(
        &host,
        gpu_cfg,
        render_cfg,
        &settings,
        background_wallpaper,
        we_assets,
    )?);
    let scene_needs_media = bundle_opt
        .as_ref()
        .and_then(|bundle| bundle.scene.as_ref())
        .is_some_and(SceneRenderer::uses_media);
    let mut smtc_monitor = SmtcMediaMonitor::start_with_options(
        source_filter,
        render_cfg.show_album_art
            || scene_needs_media
            || matches!(
                render_cfg.backdrop,
                MusicBackdropStyle::Blur | MusicBackdropStyle::Gradient
            ),
        exclude_browsers,
    );
    #[cfg(windows)]
    let wake_cb = host.wake_callback();
    #[cfg(windows)]
    smtc_monitor.set_on_change(std::sync::Arc::clone(&wake_cb));
    // Audio capture is also needed when the selected background scene reads audio uniforms.
    let scene_needs_audio = !settings.sound_reaction_off
        && bundle_opt
            .as_ref()
            .and_then(|bundle| bundle.scene.as_ref())
            .is_some_and(SceneRenderer::uses_audio);
    let mut audio_capture =
        (render_cfg.visualizer_enabled || scene_needs_audio).then(WasapiLoopbackCapture::start);
    let mut audio_is_paused = false;
    let mut media_rev = 0u64;
    let mut timeline_rev = 0u64;
    let fetch_hd_covers = if has_flag(args, "--fetch-hd-covers") {
        true
    } else if has_flag(args, "--no-hd-covers") {
        false
    } else {
        settings.music.fetch_hd_covers
    };
    let uses_cover = render_cfg.show_album_art
        || scene_needs_media
        || (bundle_opt.as_ref().is_some_and(|b| b.scene.is_none())
            && matches!(
                render_cfg.backdrop,
                MusicBackdropStyle::Blur | MusicBackdropStyle::Gradient
            ));
    #[cfg(windows)]
    let mut cover_pipeline = MediaCoverPipeline::new(
        fetch_hd_covers && uses_cover,
        scene_needs_media,
        Some(wake_cb),
    );
    #[cfg(not(windows))]
    let mut cover_pipeline = {
        let _ = (fetch_hd_covers, uses_cover);
        MediaCoverPipeline::new()
    };

    let mut tray = if !no_tray {
        SystemTrayIcon::new("frame-rust — Now Playing").ok()
    } else {
        None
    };

    println!("=== frame-rust Native Music Wallpaper Runner ===");
    println!("Source       : {}", source_filter.label());
    println!(
        "Options      : visualizer={} ({:?}), backdrop={:?}, art={}, info={}, progress={}, controls={}",
        render_cfg.visualizer_enabled,
        render_cfg.visualizer_style,
        render_cfg.backdrop,
        render_cfg.show_album_art,
        render_cfg.show_track_info,
        render_cfg.show_progress,
        render_cfg.show_controls
    );
    println!("DPI          : {dpi_status:?}");
    println!("Host Mode    : {:?}", host.embed_target().mode);
    if let Some(ref bundle) = bundle_opt {
        println!(
            "GPU          : {} ({:?})",
            bundle.gpu.summary().name,
            bundle.gpu.summary().backend
        );
    }
    println!("Target FPS   : {fps} | Monitors: {}", host.windows().len());

    // Sync initial snapshot before revealing so frame 1 already displays current track/artwork.
    if let Some(ref mut bundle) = bundle_opt {
        let initial_snap = smtc_monitor
            .snapshot_if_changed(&mut media_rev)
            .unwrap_or_else(|| smtc_monitor.latest());
        cover_pipeline.apply_to(bundle, initial_snap, Instant::now());
        bundle.drain_scene_sound_ops();
    }

    let ready_event = parse_str_flag(args, "--ready-event");
    let mut ready_signaled = false;
    frame_desktop_host::lower_process_priority_below_normal();

    let active_frame_period = Duration::from_secs_f64(1.0 / f64::from(fps));
    let progress_idle_period = Duration::from_secs(1);
    let pause_poll_interval = Duration::from_millis(500);
    let mut last_pause_check = Instant::now() - pause_poll_interval;
    let mut last_draw = Instant::now() - Duration::from_secs(10);
    let mut next_frame = Instant::now();
    let start = Instant::now();
    let scene_speed = background_wallpaper.map_or(1.0, |path| {
        settings.display_override_for_path(path).playback_speed
    });
    let mut scene_time = 0.0;
    let mut last_scene_tick: Option<Instant> = None;
    let mut manual_paused = false;
    let mut repeat = RepeatController::default();
    let mut was_all_paused = false;
    let mut windows_revealed = false;
    let mut rendered_frames: u64 = 0;
    // Linux: monitors owed a frame even while paused, and recovery of stalled windows.
    let mut unpainted = crate::unpainted_monitors(&host);
    let mut stalls = PresentStalls::default();
    let mut outdated = OutdatedDisplays::default();
    let mut previous_scene_cursor: Option<(String, (i32, i32))> = None;
    if !synthetic
        && !render_cfg.show_controls
        && bundle_opt
            .as_ref()
            .and_then(|bundle| bundle.scene.as_ref())
            .is_some_and(SceneRenderer::needs_pointer_buttons)
    {
        let _ = host.enable_raw_mouse_input_now();
    }
    // Drain any pre-existing latched mouse clicks before entering the event loop.
    let _ = host.take_raw_left_button_events();
    let (mut prev_lbutton_down, _) = host.poll_left_mouse_button();
    // There is no volume to change here, but unread changes would fill the manager's pipe.
    let _live_sound = crate::live_sound::LiveSound::start(args);

    while !stop_flag.load(Ordering::Acquire) {
        transition.tick();
        let ev = loop {
            if stop_flag.load(Ordering::Acquire) {
                break None;
            }
            if let Some(limit) = max_seconds
                && start.elapsed() >= Duration::from_secs(limit)
            {
                break None;
            }

            if let Some(ref mut t) = tray {
                for cmd in t.poll_commands() {
                    match cmd {
                        #[cfg(target_os = "linux")]
                        TrayCommand::PreviousWallpaper | TrayCommand::OpenRecent(_) => {}
                        TrayCommand::OpenUi
                        | TrayCommand::NextWallpaper
                        | TrayCommand::NextPlaylist
                        | TrayCommand::ToggleMute => {}
                        TrayCommand::TogglePause => {
                            manual_paused = !manual_paused;
                            t.update_status(
                                manual_paused,
                                false,
                                if manual_paused {
                                    "frame-rust — Now Playing (Paused)"
                                } else {
                                    "frame-rust — Now Playing"
                                },
                            );
                        }
                        TrayCommand::Reload => {
                            // Drop old surfaces BEFORE creating new swapchains on the same HWND.
                            drop(bundle_opt.take());
                            let mut fresh = MusicRenderBundle::build(
                                &host,
                                gpu_cfg,
                                render_cfg,
                                &settings,
                                background_wallpaper,
                                we_assets,
                            )?;
                            fresh.renderer.set_repeat_enabled(repeat.is_enabled());
                            cover_pipeline.reapply_to(
                                &mut fresh,
                                smtc_monitor.latest(),
                                Instant::now(),
                            );
                            fresh.drain_scene_sound_ops();
                            bundle_opt = Some(fresh);
                            scene_time = 0.0;
                            last_scene_tick = None;
                            previous_scene_cursor = None;
                            media_rev = 0;
                        }
                        TrayCommand::Exit => {
                            stop_flag.store(true, Ordering::Release);
                        }
                    }
                }
            }

            let check_pause = last_pause_check.elapsed() >= pause_poll_interval;
            if check_pause {
                last_pause_check = Instant::now();
            }
            let ev = host.poll_events(check_pause).map_err(|e| e.to_string())?;
            crate::trim_after_display_change(!ev.topology_diff.is_empty());
            if ev.quit_requested {
                break None;
            }
            if !ev.topology_diff.is_empty()
                && let Some(ref mut bundle) = bundle_opt
            {
                for lost in &ev.topology_diff.removed {
                    bundle.surfaces.remove(lost);
                }
                bundle.sync_with_host(&host)?;
                cover_pipeline.reapply_to(bundle, smtc_monitor.latest(), Instant::now());
                unpainted = crate::unpainted_monitors(&host);
                crate::owe_new_windows_a_frame(&mut unpainted, &ev.topology_diff);
            }

            let all_paused = manual_paused
                || (!ev.pause_states.is_empty() && ev.pause_states.values().all(|r| r.is_paused()));
            if all_paused && windows_revealed && unpainted.is_empty() {
                if !was_all_paused {
                    was_all_paused = true;
                    if let Some(ref bundle) = bundle_opt
                        && let Some(scene) = bundle.scene.as_ref()
                    {
                        scene.run_script_gc();
                        scene.set_pointer_buttons(false, false);
                        scene.release_cursor();
                    }
                    previous_scene_cursor = None;
                    last_scene_tick = None;
                    if let Some(ref audio) = audio_capture
                        && !audio_is_paused
                    {
                        audio_is_paused = true;
                        audio.set_paused(true);
                    }
                    if let Some(ref bundle) = bundle_opt {
                        bundle.gpu.wait_idle();
                    }
                    trim_process_working_set();
                }
                host.wait_for_events(500);
                next_frame = Instant::now();
                continue;
            }
            if was_all_paused {
                was_all_paused = false;
                // Discard mouse clicks made inside fullscreen games/apps while paused.
                let _ = host.take_raw_left_button_events();
                let (down, _) = host.poll_left_mouse_button();
                prev_lbutton_down = down;
                previous_scene_cursor = None;
            }

            let Some(ref mut bundle) = bundle_opt else {
                break None;
            };

            // Pull SMTC updates with lock-free revision gating (single lock/clone per update).
            let now_media = Instant::now();
            if let Some(snap) = smtc_monitor.snapshot_if_changed(&mut media_rev) {
                cover_pipeline.apply_to(bundle, snap, now_media);
                let _ = smtc_monitor.timeline_if_changed(&mut timeline_rev);
            } else if smtc_monitor
                .timeline_if_changed(&mut timeline_rev)
                .is_some()
            {
                let latest = smtc_monitor.latest();
                cover_pipeline.apply_to(bundle, latest, now_media);
            }
            cover_pipeline.poll_and_apply(bundle, &smtc_monitor, now_media);

            // Pause WASAPI loopback capture when IDLE or paused (unless a background scene
            // reacts to audio), and resume immediately when playback starts.
            if let Some(ref audio) = audio_capture {
                let want_audio_paused = !scene_needs_audio && !bundle.renderer.is_playing();
                if want_audio_paused != audio_is_paused {
                    audio_is_paused = want_audio_paused;
                    audio.set_paused(want_audio_paused);
                }
                if !want_audio_paused {
                    let spectrum = audio.snapshot();
                    if scene_needs_audio && let Some(scene) = &bundle.scene {
                        scene.set_audio_spectrum(spectrum);
                    }
                    if render_cfg.visualizer_enabled {
                        bundle.renderer.update_spectrum(spectrum);
                    }
                }
            }

            // Lightweight desktop transport button and background-scene pointer handling
            // (zero extra threads).
            let scene_needs_cursor = bundle
                .scene
                .as_ref()
                .is_some_and(SceneRenderer::needs_cursor_tracking);
            if render_cfg.show_controls || scene_needs_cursor {
                let (raw_downs, raw_ups) = host.take_raw_left_button_events();
                let (lbutton_down, lbutton_pressed) = host.poll_left_mouse_button();
                let was_lbutton_down = prev_lbutton_down;
                let clicked = raw_downs > 0
                    || (lbutton_down && !was_lbutton_down)
                    || (!was_lbutton_down && lbutton_pressed);
                prev_lbutton_down = lbutton_down;

                let cursor = host
                    .sample_cursor_now()
                    .filter(|c| {
                        c.over_desktop
                            && (!cfg!(target_os = "linux")
                                || !ev
                                    .pause_states
                                    .get(&c.monitor_device)
                                    .is_some_and(|r| r.is_paused()))
                    })
                    .cloned();
                let mut hovered = None;
                if render_cfg.show_controls
                    && let Some(cursor) = cursor.as_ref()
                    && let Some(win) = host
                        .windows()
                        .iter()
                        .find(|w| w.monitor().device_name == cursor.monitor_device)
                {
                    hovered = bundle.renderer.hit_test_control(
                        win.monitor().bounds.width(),
                        win.monitor().bounds.height(),
                        cursor.local_px.0 as f32,
                        cursor.local_px.1 as f32,
                    );
                }
                bundle.renderer.set_hovered_control(hovered);
                // Keep hover feedback active in IDLE, but ignore clicks and emit no commands.
                if clicked
                    && bundle.renderer.has_track_info()
                    && let Some(btn) = hovered
                {
                    match btn {
                        MusicControlButton::Previous => {
                            if repeat.cancel_on_manual_skip() {
                                bundle.renderer.set_repeat_enabled(false);
                                smtc_monitor
                                    .send_transport(MediaTransportCommand::SetRepeat(false));
                            }
                            smtc_monitor.send_transport(MediaTransportCommand::Previous);
                        }
                        MusicControlButton::PlayPause => {
                            smtc_monitor.send_transport(MediaTransportCommand::PlayPause);
                        }
                        MusicControlButton::Next => {
                            if repeat.cancel_on_manual_skip() {
                                bundle.renderer.set_repeat_enabled(false);
                                smtc_monitor
                                    .send_transport(MediaTransportCommand::SetRepeat(false));
                            }
                            smtc_monitor.send_transport(MediaTransportCommand::Next);
                        }
                        MusicControlButton::Shuffle => {
                            smtc_monitor.send_transport(MediaTransportCommand::ToggleShuffle);
                        }
                        MusicControlButton::Repeat => {
                            let snap = cover_pipeline.delivered_or(smtc_monitor.latest());
                            if snap.is_vlc_fallback() {
                                smtc_monitor.send_transport(MediaTransportCommand::CycleVlcRepeat);
                            } else {
                                let enabled = repeat.toggle(&snap, Instant::now());
                                bundle.renderer.set_repeat_enabled(enabled);
                                smtc_monitor
                                    .send_transport(MediaTransportCommand::SetRepeat(enabled));
                            }
                        }
                    }
                }

                // A click on a transport control belongs to Music, not to the scene beneath it.
                if scene_needs_cursor && let Some(scene) = bundle.scene.as_ref() {
                    if let Some(cursor) = cursor.as_ref().filter(|_| hovered.is_none()) {
                        let (x, y) = cursor.normalized_xy;
                        if !previous_scene_cursor.as_ref().is_some_and(|(dev, xy)| {
                            *dev == cursor.monitor_device && *xy == cursor.local_px
                        }) {
                            scene.dispatch_cursor_move(x, y);
                            previous_scene_cursor =
                                Some((cursor.monitor_device.clone(), cursor.local_px));
                        }
                        if scene.needs_pointer_buttons() {
                            scene.set_pointer_buttons(lbutton_down, clicked);
                            if clicked {
                                scene.dispatch_cursor_down(x, y);
                            }
                            if raw_ups > 0 || (!lbutton_down && was_lbutton_down) {
                                scene.dispatch_cursor_up(x, y);
                            }
                        }
                    } else if previous_scene_cursor.take().is_some() {
                        scene.set_pointer_buttons(false, false);
                        scene.release_cursor();
                    }
                }
            }

            // Per-track Repeat controller: automatically disables Repeat when switching tracks
            // or closing media, and loops browsers smoothly via `SeekToStart`.
            if repeat.is_enabled() {
                let snap = cover_pipeline.delivered_or(smtc_monitor.latest());
                match repeat.tick(&snap, Instant::now()) {
                    RepeatAction::None => {}
                    RepeatAction::SendSetRepeat(enabled) => {
                        bundle.renderer.set_repeat_enabled(enabled);
                        smtc_monitor.send_transport(MediaTransportCommand::SetRepeat(enabled));
                    }
                    RepeatAction::SeekToStart => {
                        smtc_monitor.send_transport(MediaTransportCommand::SeekToStart);
                    }
                    RepeatAction::RescuePreviousAndSeek => {
                        smtc_monitor.send_transport(MediaTransportCommand::Previous);
                        smtc_monitor.send_transport(MediaTransportCommand::SeekToStart);
                    }
                }
            }

            let now = Instant::now();
            let needs_immediate = !windows_revealed || bundle.renderer.take_needs_redraw();
            let continuous =
                bundle.renderer.needs_continuous_redraw() || bundle.scene_is_continuous();
            let due_progress = bundle.renderer.is_playing()
                && render_cfg.show_progress
                && last_draw.elapsed() >= progress_idle_period;

            let owed = !unpainted.is_empty()
                || outdated.due(
                    host.windows()
                        .iter()
                        .map(|w| w.monitor().device_name.as_str()),
                    |dev| ev.pause_states.get(dev).is_some_and(|r| r.is_paused()),
                );
            if needs_immediate || due_progress || ((continuous || owed) && now >= next_frame) {
                break Some(ev);
            }

            // Static backgrounds can sleep until the next media or input update.
            if continuous {
                let left = next_frame.saturating_duration_since(now);
                host.wait_for_frame(
                    left.clamp(Duration::from_millis(1), Duration::from_millis(100)),
                );
            } else {
                let idle_ms = if cover_pipeline.has_pending_timer() {
                    100
                } else if bundle.renderer.is_playing() {
                    250
                } else {
                    350
                };
                host.wait_for_events(idle_ms);
            }
        };

        let Some(ev) = ev else {
            break;
        };

        let now = Instant::now();
        next_frame = (next_frame + active_frame_period).max(now);
        last_draw = now;
        let time_sec = start.elapsed().as_secs_f32();

        let mut need_rebuild = false;
        if let Some(ref mut bundle) = bundle_opt {
            // Advance physics & ease-outs exactly once per frame across all monitors.
            bundle.renderer.step_simulation();
            let scene_cursor = if bundle
                .scene
                .as_ref()
                .is_some_and(SceneRenderer::needs_cursor_tracking)
            {
                host.sample_cursor_now()
                    .cloned()
                    .filter(|c| c.over_desktop || cfg!(target_os = "linux"))
            } else {
                None
            };
            if let Some(scene) = bundle.scene.as_mut() {
                // Keep the scene clock separate from Music so it freezes during a pause.
                if let Some(prev) = last_scene_tick.replace(now) {
                    scene_time += now.duration_since(prev).as_secs_f32().min(0.25) * scene_speed;
                }
                scene.follow_cursor(scene_cursor.as_ref().map(|c| c.normalized_xy));
                scene.fit_effect_targets(&bundle.gpu, scene_time);
            }
            for win in host.windows() {
                let dev = &win.monitor().device_name;
                if windows_revealed
                    && ev.pause_states.get(dev).is_some_and(|r| r.is_paused())
                    && !unpainted.contains(dev)
                {
                    outdated.record(dev, false);
                    continue;
                }
                if let Some(ms) = bundle.surfaces.get(dev) {
                    let outcome = if let Some(scene) = bundle.scene.as_ref() {
                        ms.render_scene_music_frame(
                            &bundle.gpu,
                            scene,
                            &mut bundle.renderer,
                            scene_time,
                            time_sec,
                            scene_cursor.as_ref().and_then(|c| {
                                (c.monitor_device == *dev).then_some(c.normalized_xy)
                            }),
                        )
                    } else {
                        ms.render_music_frame(&bundle.gpu, &mut bundle.renderer, time_sec)
                    };
                    stalls.observe(dev, &outcome);
                    match outcome {
                        Ok(()) => {
                            rendered_frames += 1;
                            unpainted.remove(dev);
                            outdated.record(dev, true);
                        }
                        Err(RenderError::SurfaceAcquire(SurfaceAcquireFailure::Lost)) => {
                            need_rebuild = true;
                            break;
                        }
                        Err(RenderError::SurfaceAcquire(
                            SurfaceAcquireFailure::Timeout | SurfaceAcquireFailure::Outdated,
                        )) => {
                            // Asking again is what makes `stalls` replace a stalled Linux window.
                            if cfg!(target_os = "linux") {
                                outdated.record(dev, false);
                            }
                        }
                        Err(err) => return Err(err.to_string()),
                    }
                }
            }
            bundle.drain_scene_sound_ops();
        }
        if let Some(ref mut bundle) = bundle_opt
            && stalls.recover(&mut host, |dev| {
                bundle.surfaces.remove(dev);
            })?
        {
            bundle.sync_with_host(&host)?;
            unpainted = crate::unpainted_monitors(&host);
        }
        if !windows_revealed {
            host.reveal_windows();
            windows_revealed = true;
        }
        // Linux windows map with their first frame, so the ready event waits for it.
        if !ready_signaled && (rendered_frames > 0 || cfg!(windows)) {
            ready_signaled = true;
            if let Some(ev_name) = ready_event {
                frame_desktop_host::signal_named_event(ev_name);
                transition.begin();
            }
        }
        if need_rebuild && !host.windows().is_empty() {
            // Drop old surfaces BEFORE creating new swapchains on the same HWND.
            drop(bundle_opt.take());
            let mut fresh = MusicRenderBundle::build(
                &host,
                gpu_cfg,
                render_cfg,
                &settings,
                background_wallpaper,
                we_assets,
            )?;
            fresh.renderer.set_repeat_enabled(repeat.is_enabled());
            cover_pipeline.reapply_to(&mut fresh, smtc_monitor.latest(), Instant::now());
            fresh.drain_scene_sound_ops();
            media_rev = 0;
            if let Some(scene) = &fresh.scene {
                scene_time = scene.resume_time(scene_time);
            }
            last_scene_tick = None;
            bundle_opt = Some(fresh);
            previous_scene_cursor = None;
            unpainted = crate::unpainted_monitors(&host);
        }
    }

    if let Some(ref mut audio) = audio_capture {
        audio.stop();
    }
    smtc_monitor.stop();
    drop(bundle_opt);
    drop(tray);
    drop(host);
    println!(
        "Clean music wallpaper shutdown complete: rendered_frames={rendered_frames}, elapsed={:.2}s",
        start.elapsed().as_secs_f64()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        MediaCoverPipeline, OutdatedDisplays, RepeatAction, RepeatController, resolve_background,
    };
    use frame_audio::{MediaMetadataSnapshot, MediaPlaybackState};
    use std::time::{Duration, Instant};

    #[test]
    fn music_accepts_scene_manifests_without_requiring_a_loose_entry() {
        let dir = std::env::temp_dir().join(format!("frame_music_project_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let project = |kind: &str, file: &str| {
            let manifest = serde_json::json!({"type": kind, "file": file});
            std::fs::write(dir.join("project.json"), manifest.to_string()).unwrap();
            resolve_background(&dir)
        };
        assert_eq!(project("scene", "scene.json"), Ok(dir.as_path()));
        assert!(project("scene", "../scene.json").is_err());
        assert!(project("scene", "").is_err());
        assert!(project("video", "loop.mp4").is_err());
        assert!(project("web", "index.html").is_err());
        assert!(project("application", "app.exe").is_err());
        assert!(project("preset", "scene.json").is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn track(src: &str, title: &str, artist: &str, pos: f64, dur: f64) -> MediaMetadataSnapshot {
        MediaMetadataSnapshot {
            source_app_id: src.to_string(),
            title: title.to_string(),
            artist: artist.to_string(),
            state: MediaPlaybackState::Playing,
            position_sec: pos,
            duration_sec: dur,
            ..Default::default()
        }
    }

    #[test]
    fn repeat_disables_when_switching_tracks_in_browser() {
        let mut r = RepeatController::default();
        let t0 = Instant::now();
        let song_a = track("Chrome", "Song A", "Artist A", 30.0, 200.0);
        let song_b = track("Chrome", "Song B", "Artist B", 1.0, 180.0);

        assert!(r.toggle(&song_a, t0));
        assert_eq!(
            r.tick(&song_a, t0 + Duration::from_secs(1)),
            RepeatAction::None
        );
        assert_eq!(
            r.tick(&song_b, t0 + Duration::from_secs(2)),
            RepeatAction::SendSetRepeat(false)
        );
        assert!(!r.is_enabled());
    }

    #[test]
    fn repeat_does_not_rescue_when_switching_with_4s_left() {
        let mut r = RepeatController::default();
        let t0 = Instant::now();
        let song_a_near = track("Chrome", "Song A", "Artist A", 196.0, 200.0);
        let song_b = track("Chrome", "Song B", "Artist B", 0.5, 210.0);

        assert!(r.toggle(&song_a_near, t0));
        assert_eq!(
            r.tick(&song_b, t0 + Duration::from_millis(300)),
            RepeatAction::SendSetRepeat(false)
        );
        assert!(!r.is_enabled());
    }

    #[test]
    fn repeat_seeks_to_start_near_end_of_browser_track() {
        let mut r = RepeatController::default();
        let t0 = Instant::now();
        let song_a = track("Chrome", "Song A", "Artist A", 100.0, 200.0);
        let song_end = track("Chrome", "Song A", "Artist A", 199.3, 200.0);

        assert!(r.toggle(&song_a, t0));
        assert_eq!(
            r.tick(&song_end, t0 + Duration::from_secs(1)),
            RepeatAction::SeekToStart
        );
        assert_eq!(
            r.tick(&song_end, t0 + Duration::from_millis(1200)),
            RepeatAction::None
        );
    }

    #[test]
    fn repeat_rescues_once_then_disables_if_new_track_stays() {
        let mut r = RepeatController::default();
        let t0 = Instant::now();
        let song_a_end = track("Chrome", "Song A", "Artist A", 199.0, 200.0);
        let song_b = track("Chrome", "Song B", "Artist B", 0.2, 180.0);

        assert!(r.toggle(&song_a_end, t0));
        assert_eq!(
            r.tick(&song_b, t0 + Duration::from_millis(400)),
            RepeatAction::RescuePreviousAndSeek
        );
        assert_eq!(
            r.tick(&song_b, t0 + Duration::from_millis(1000)),
            RepeatAction::None
        );
        assert_eq!(
            r.tick(&song_b, t0 + Duration::from_millis(2600)),
            RepeatAction::SendSetRepeat(false)
        );
        assert!(!r.is_enabled());
    }

    #[test]
    fn repeat_disables_on_manual_skip_and_when_media_closes() {
        let mut r = RepeatController::default();
        let t0 = Instant::now();
        let song_a = track("Spotify.exe", "Song A", "Artist A", 20.0, 200.0);
        let empty = MediaMetadataSnapshot::default();

        assert!(r.toggle(&song_a, t0));
        assert!(r.cancel_on_manual_skip());
        assert!(!r.is_enabled());

        assert!(r.toggle(&song_a, t0));
        assert_eq!(
            r.tick(&empty, t0 + Duration::from_secs(1)),
            RepeatAction::SendSetRepeat(false)
        );
        assert!(!r.is_enabled());
    }

    #[test]
    fn a_display_that_missed_a_frame_is_drawn_once_it_is_no_longer_paused() {
        let displays = || ["a", "b"].into_iter();
        let mut outdated = OutdatedDisplays::default();
        assert!(!outdated.due(displays(), |_| false));
        outdated.record("a", false);
        outdated.record("b", true);
        assert!(!outdated.due(displays(), |name| name == "a"));
        assert!(outdated.due(displays(), |_| false));
        // An unplugged display must not keep the others drawing.
        assert!(!outdated.due(["b"].into_iter(), |_| false));
        outdated.record("a", true);
        assert!(!outdated.due(displays(), |_| false));
    }

    #[test]
    fn switch_grace_holds_previous_cover_through_empty_and_artless_glitches() {
        let mut g = MediaCoverPipeline::new_offline();
        let t0 = Instant::now();
        let mut song_a = track("Chrome", "Song A", "Artist A", 10.0, 200.0);
        song_a.thumbnail_bytes = Some(std::sync::Arc::from(vec![1u8; 16]));
        song_a.thumbnail_rev = 1;
        let first = g.filter(song_a, t0).expect("initial track");
        let rev_a = first.thumbnail_rev;

        // Transient empty tick within 600ms is ignored.
        let empty = MediaMetadataSnapshot {
            thumbnail_rev: 2,
            ..Default::default()
        };
        assert!(
            g.filter(empty.clone(), t0 + Duration::from_millis(200))
                .is_none()
        );

        // Flushing after 600ms elapsed since the first empty tick releases cleanly.
        let flushed = g
            .flush_if_due(empty, t0 + Duration::from_millis(850))
            .expect("empty grace expired");
        assert!(!flushed.has_track_info());
        assert_ne!(flushed.thumbnail_rev, rev_a);

        // Re-seed track A with art, then switch to track B without art yet: keep rev until 800ms.
        let mut song_a2 = track("Chrome", "Song A", "Artist A", 15.0, 200.0);
        song_a2.thumbnail_bytes = Some(std::sync::Arc::from(vec![2u8; 16]));
        song_a2.thumbnail_rev = 3;
        let rev_a2 = g
            .filter(song_a2, t0 + Duration::from_secs(1))
            .unwrap()
            .thumbnail_rev;

        let mut song_b = track("Chrome", "Song B", "Artist B", 0.0, 180.0);
        song_b.thumbnail_rev = 4;
        let held = g
            .filter(song_b.clone(), t0 + Duration::from_millis(1200))
            .unwrap();
        assert_eq!(held.thumbnail_rev, rev_a2);

        let released = g
            .flush_if_due(song_b, t0 + Duration::from_millis(2100))
            .expect("artless hold expired");
        assert_ne!(released.thumbnail_rev, rev_a2);
    }

    #[test]
    fn switch_grace_guards_flush_preserves_delivered_and_reapplies_nonzero_rev() {
        let mut g = MediaCoverPipeline::new_offline();
        let t0 = Instant::now();
        let mut song_a = track("Chrome", "Song A", "Artist A", 12.0, 200.0);
        song_a.thumbnail_bytes = Some(std::sync::Arc::from(vec![3u8; 16]));
        song_a.thumbnail_rev = 0;
        let first = g.filter(song_a.clone(), t0).expect("initial track");
        assert_eq!(first.thumbnail_rev, 1);
        assert!(!g.has_pending_flush(t0));

        // Same-album track switch with identical thumbnail bytes keeps rev steady.
        let mut song_b = track("Chrome", "Song B", "Artist A", 0.0, 180.0);
        song_b.thumbnail_bytes = Some(std::sync::Arc::from(vec![3u8; 16]));
        song_b.thumbnail_rev = 0;
        let same_art = g.filter(song_b, t0 + Duration::from_millis(100)).unwrap();
        assert_eq!(same_art.thumbnail_rev, first.thumbnail_rev);

        // Transient empty tick keeps delivered_or returning the held track and arms flush.
        let empty = MediaMetadataSnapshot::default();
        assert!(
            g.filter(empty.clone(), t0 + Duration::from_millis(200))
                .is_none()
        );
        assert!(!g.has_pending_flush(t0 + Duration::from_millis(400)));
        assert!(g.delivered_or(empty.clone()).has_track_info());
        assert!(g.has_pending_flush(t0 + Duration::from_millis(850)));

        // Reapplying during empty grace restores held art with non-zero thumbnail_rev.
        let reapplied = g.prepare_reapply(empty.clone(), t0 + Duration::from_millis(300));
        assert!(reapplied.has_track_info());
        assert!(reapplied.thumbnail_bytes.is_some());
        assert!(reapplied.thumbnail_rev >= 1);

        // After empty grace expires, flush clears held state and delivered_or returns empty.
        let flushed = g
            .flush_if_due(empty.clone(), t0 + Duration::from_millis(850))
            .expect("empty grace expired");
        assert!(!flushed.has_track_info());
        assert!(!g.delivered_or(empty).has_track_info());
    }

    #[test]
    fn switch_grace_does_not_reset_artless_deadline_on_rapid_skips() {
        let mut g = MediaCoverPipeline::new_offline();
        let t0 = Instant::now();
        let mut song_a = track("Chrome", "Song A", "Artist A", 5.0, 200.0);
        song_a.thumbnail_bytes = Some(std::sync::Arc::from(vec![9u8; 16]));
        song_a.thumbnail_rev = 1;
        let rev_a = g.filter(song_a, t0).unwrap().thumbnail_rev;

        let mut song_b = track("Chrome", "Song B", "Artist B", 0.0, 180.0);
        song_b.thumbnail_rev = 2;
        assert_eq!(
            g.filter(song_b, t0 + Duration::from_millis(100))
                .unwrap()
                .thumbnail_rev,
            rev_a
        );

        let mut song_c = track("Chrome", "Song C", "Artist C", 0.0, 180.0);
        song_c.thumbnail_rev = 2;
        assert_eq!(
            g.filter(song_c.clone(), t0 + Duration::from_millis(600))
                .unwrap()
                .thumbnail_rev,
            rev_a
        );
        // 800ms after Song B (at t0 + 900ms), artless grace expires even though Song C arrived at +600ms.
        assert!(g.has_pending_flush(t0 + Duration::from_millis(900)));
        let expired = g
            .flush_if_due(song_c, t0 + Duration::from_millis(900))
            .expect("artless hold expired without reset");
        assert_ne!(expired.thumbnail_rev, rev_a);
    }
}
