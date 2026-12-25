//! The PlayerEngine — owns a libmpv instance on a dedicated thread.
//!
//! Architecture:
//!
//!   UI thread ──[Cmd]──▶  Engine thread ──[mpv_*()]──▶ libmpv
//!                          │
//!                          └──[EngineEvent]──▶ UI thread
//!
//! The engine thread runs a single loop:
//!   1. Poll the Cmd channel (non-blocking) — apply any new commands.
//!   2. Call `mpv_wait_event(timeout=0.05)` — drain any pending libmpv events.
//!   3. Translate events to `EngineEvent`s and publish to the bus.
//!   4. Sleep briefly if nothing happened (to avoid busy-looping).
//!
//! The engine owns the `MpvHandle`. When the loop exits, the handle is dropped
//! and libmpv is torn down.

use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use std::path::Path;

use crossbeam_channel::{bounded, Receiver, Sender};
use parking_lot::Mutex;
use rand::Rng;
use tracing::{debug, error, info, warn};

use mpv_bindings::event::{Event as MpvEvent, EventId, LogLevel};
use mpv_bindings::handle::Builder as MpvBuilder;
use mpv_bindings::property::{Format, Property};
use mpv_bindings::MpvHandle;

use crate::cmd::{build_loadfile, build_seek, Cmd, LoopMode, MarkerExportFormat, RandomMode};
use crate::error::{CoreError, CoreResult};
use crate::event::{EngineEvent, EngineEventBus, EngineEventSender, EndReason};
use crate::options::EngineOptions;
use crate::state::{PlaybackState, Track};

/// Tags for observed properties. We use these to look up which property
/// changed when we receive a PropertyChange event.
const PROP_TIME_POS: EventId = 1;
const PROP_DURATION: EventId = 2;
const PROP_PAUSE: EventId = 3;
const PROP_VOLUME: EventId = 4;
const PROP_MUTE: EventId = 5;
const PROP_PATH: EventId = 6;
const PROP_MEDIA_TITLE: EventId = 7;
const PROP_SPEED: EventId = 8;
const PROP_EOF_REACHED: EventId = 9;
const PROP_TRACK_LIST_COUNT: EventId = 10;
const PROP_AID: EventId = 13;
const PROP_SID: EventId = 14;
const PROP_SUB_VISIBILITY: EventId = 15;
const PROP_VO_CONFIGURED: EventId = 16;
const PROP_PLAYLIST_COUNT: EventId = 17;
const PROP_PLAYLIST_POS: EventId = 18;
const PROP_VIDEO_ZOOM: EventId = 19;
const PROP_VIDEO_PAN_X: EventId = 20;
const PROP_VIDEO_PAN_Y: EventId = 21;
const PROP_VIDEO_WIDTH: EventId = 22;
const PROP_VIDEO_HEIGHT: EventId = 23;

/// The engine. Construct with `PlayerEngine::new()`, then `start()`, then
/// issue commands via `send()`. Consume events via `take_event_receiver()`.
pub struct PlayerEngine {
    /// Options captured at construction. The engine thread reads these once.
    options: EngineOptions,
    /// Channel for commands from UI to engine.
    cmd_tx: Sender<Cmd>,
    /// Receiver, consumed by `start()`.
    cmd_rx: Option<Receiver<Cmd>>,
    /// Sender for events from engine to UI. The engine thread writes to this.
    event_tx: EngineEventSender,
    /// Receiver, handed out once via `take_event_receiver()`.
    event_rx: Option<Receiver<EngineEvent>>,
    /// Latest state snapshot, shared with subscribers.
    state: Arc<Mutex<PlaybackState>>,
    /// The engine thread handle (None until start()).
    thread: Option<JoinHandle<()>>,
    /// Wakeup handle so the engine can break out of mpv_wait_event on shutdown.
    /// We hold an Arc<MpvHandle> separately so the main thread can call wakeup().
    handle: Option<Arc<MpvHandle>>,
}

impl PlayerEngine {
    /// Construct a new engine. Does NOT start the thread — call `start()` next.
    pub fn new(options: EngineOptions) -> CoreResult<Self> {
        let (cmd_tx, cmd_rx) = bounded::<Cmd>(64);
        let (event_tx, event_rx) = bounded::<EngineEvent>(256);
        let state = Arc::new(Mutex::new(PlaybackState::default()));
        Ok(Self {
            options,
            cmd_tx,
            cmd_rx: Some(cmd_rx),
            event_tx,
            event_rx: Some(event_rx),
            state,
            thread: None,
            handle: None,
        })
    }

    /// Spawn the engine thread. Returns `Ok` once the engine is ready, or
    /// `Err` if libmpv failed to initialize. Bounds the caller's wait to the
    /// libmpv init time — never longer — and surfaces any init failure as an
    /// `Err`.
    ///
    /// Uses a one-shot channel for the init handshake: the engine thread
    /// publishes `Ok(handle)` or `Err(message)` exactly once when its init
    /// work completes, so `start()` blocks for exactly as long as libmpv
    /// takes to come up.
    pub fn start(&mut self) -> CoreResult<()> {
        if self.thread.is_some() {
            return Err(CoreError::EngineNotRunning);
        }
        let cmd_rx = self.cmd_rx.take().ok_or(CoreError::EngineNotRunning)?;
        let options = self.options.clone();
        let event_tx = self.event_tx.clone();
        let state = self.state.clone();

        let (init_tx, init_rx) = bounded::<Result<Arc<MpvHandle>, String>>(1);

        let thread = thread::Builder::new()
            .name("ferret-engine".into())
            .spawn(move || {
                engine_main(options, cmd_rx, event_tx, state, init_tx);
            })
            .map_err(|e| CoreError::Io(std::io::Error::new(e.kind(), e.to_string())))?;

        let init_result = init_rx
            .recv()
            .map_err(|_| CoreError::EngineStopped)?;

        match init_result {
            Ok(handle) => {
                self.handle = Some(handle);
                self.thread = Some(thread);
                Ok(())
            }
            Err(msg) => {
                // Reap the engine thread to release the JoinHandle. The error
                // event has already been published on the event channel.
                let _ = thread.join();
                Err(CoreError::Other(msg))
            }
        }
    }

    /// Send a command to the engine. Non-blocking; errors only if the channel
    /// is full or the engine has exited.
    pub fn send(&self, cmd: Cmd) -> CoreResult<()> {
        self.cmd_tx.send(cmd).map_err(|_| CoreError::EngineStopped)
    }

    /// Take the event receiver (one-shot; only one consumer is supported).
    pub fn take_event_receiver(&mut self) -> Option<Receiver<EngineEvent>> {
        self.event_rx.take()
    }

    /// Get a clone of the event sender. Single-receiver contract: with
    /// crossbeam bounded channels, the sole consumer obtains the receiver via
    /// `take_event_receiver()`. This accessor exposes the sender for internal
    /// tooling that needs to publish into the same channel.
    #[deprecated(note = "use take_event_receiver() instead")]
    pub fn subscribe(&self) -> EngineEventSender {
        self.event_tx.clone()
    }

    /// Get a clone of the event bus (sender + shared state snapshot).
    pub fn event_bus(&self) -> EngineEventBus {
        EngineEventBus::new(self.event_tx.clone(), self.state.clone())
    }

    /// Snapshot the current playback state.
    pub fn state(&self) -> PlaybackState {
        self.state.lock().clone()
    }

    /// Wake up the engine's `mpv_wait_event` call (used for shutdown).
    pub fn wakeup(&self) {
        if let Some(h) = &self.handle {
            h.wakeup();
        }
    }

    /// Shutdown the engine and wait for the thread to exit.
    pub fn shutdown(&mut self) -> CoreResult<()> {
        if let Some(h) = &self.handle {
            h.wakeup();
        }
        let _ = self.cmd_tx.send(Cmd::Shutdown);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.handle = None;
        Ok(())
    }
}

impl Drop for PlayerEngine {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

// ---- Engine main loop ----

fn engine_main(
    options: EngineOptions,
    cmd_rx: Receiver<Cmd>,
    event_tx: EngineEventSender,
    state: Arc<Mutex<PlaybackState>>,
    init_tx: Sender<Result<Arc<MpvHandle>, String>>,
) {
    let bus = EngineEventBus::new(event_tx.clone(), state.clone());

    // Build the libmpv instance.
    let mut builder = MpvBuilder::new().log_level(parse_log_level(&options.log_level));
    for (k, v) in options.to_mpv_options() {
        builder = builder.option(k, v);
    }
    let mpv = match builder.build() {
        Ok(h) => h,
        Err(e) => {
            let msg = format!("libmpv init: {e}");
            error!("{msg}");
            bus.send(EngineEvent::Error { message: msg.clone() });
            bus.send(EngineEvent::Shutdown);
            let _ = init_tx.send(Err(msg));
            return;
        }
    };

    // Observe properties we care about.
    let observed = [
        (PROP_TIME_POS, "time-pos", Format::Double),
        (PROP_DURATION, "duration", Format::Double),
        (PROP_PAUSE, "pause", Format::Flag),
        (PROP_VOLUME, "volume", Format::Double),
        (PROP_MUTE, "mute", Format::Flag),
        (PROP_PATH, "path", Format::String),
        (PROP_MEDIA_TITLE, "media-title", Format::String),
        (PROP_SPEED, "speed", Format::Double),
        (PROP_EOF_REACHED, "eof-reached", Format::Flag),
        // Track list size — fires when a file loads / unloads, prompting us
        // to enumerate audio tracks via `track-list/N/...` properties.
        (PROP_TRACK_LIST_COUNT, "track-list/count", Format::Int64),
        // Current audio track id (mpv `aid`). Can be "auto" or a number;
        // observe as String so we can handle "auto" cleanly.
        (PROP_AID, "aid", Format::String),
        // Current subtitle track id (mpv `sid`). Same semantics as `aid`.
        (PROP_SID, "sid", Format::String),
        // Subtitle visibility — when false, subtitles are hidden even if a
        // track is selected. (mpv `sub-visibility`.)
        (PROP_SUB_VISIBILITY, "sub-visibility", Format::Flag),
        // Video output health. Flips true once mpv has actually initialized
        // a VO and presented a frame; if it stays false after a file loads,
        // the VO failed (no GL context, bad driver, ...) and the UI can warn
        // the user instead of showing a silent black window.
        (PROP_VO_CONFIGURED, "vo-configured", Format::Flag),
        // Queue/playlist size — fires when entries are added or removed,
        // prompting a full re-enumeration of playlist/N/filename (see
        // `refresh_playlist`). Reorders don't change the count, so the
        // Playlist* commands also refresh explicitly.
        (PROP_PLAYLIST_COUNT, "playlist-count", Format::Int64),
        // Currently-playing queue index — changes as playback advances
        // through the queue, and when the user jumps to another entry.
        (PROP_PLAYLIST_POS, "playlist-playing-pos", Format::Int64),
        // Video zoom / pan — the movable-object-on-a-canvas controls. Zoom
        // is log2 units (1 = 2x); pan is screen fractions. Observed so the
        // state mirror stays true even if mpv changes them itself.
        (PROP_VIDEO_ZOOM, "video-zoom", Format::Double),
        (PROP_VIDEO_PAN_X, "video-pan-x", Format::Double),
        (PROP_VIDEO_PAN_Y, "video-pan-y", Format::Double),
        // Source video dimensions — needed to map the on-screen zoom/pan
        // focus area back to source pixels for the A-B clip export.
        (PROP_VIDEO_WIDTH, "width", Format::Int64),
        (PROP_VIDEO_HEIGHT, "height", Format::Int64),
    ];
    for (tag, name, fmt) in observed {
        if let Err(e) = mpv.observe_property(tag, name, fmt) {
            warn!("observe_property({name}) failed: {e}");
        }
    }

    // Initialize state from options (loop mode, etc).
    bus.update_state(|s| {
        s.loop_mode = options.loop_mode;
    });

    // Publish the handle to the caller (start()) and signal readiness.
    let mpv_arc = Arc::new(mpv);
    let _ = init_tx.send(Ok(mpv_arc.clone()));

    info!("ferret engine ready");
    bus.send(EngineEvent::Ready);

    // Random-mode memory (tree root, played files, queued pick) lives as
    // long as the engine thread.
    let mut random = RandomSession::default();

    // Main loop.
    loop {
        // 1. Drain pending commands (non-blocking). The first Shutdown wins
        //    and tears the engine down; everything else is dispatched in order.
        for cmd in cmd_rx.try_iter() {
            if matches!(cmd, Cmd::Shutdown) {
                info!("engine received shutdown");
                bus.send(EngineEvent::Shutdown);
                return;
            }
            if let Err(e) = apply_cmd(&mpv_arc, &bus, &cmd, &mut random) {
                warn!("cmd apply failed: {cmd:?} -> {e}");
                bus.send(EngineEvent::Error { message: format!("{e}") });
            }
        }

        // 2. Wait for next mpv event with a short timeout. This keeps the
        //    loop responsive to commands even when no events arrive.
        match mpv_arc.wait_event(0.05) {
            Ok(Some(event)) => handle_mpv_event(&event, &bus, &mpv_arc, &mut random),
            Ok(None) => {
                // No event this round.
            }
            Err(mpv_bindings::MpvError::Terminated) => {
                info!("libmpv terminated");
                bus.send(EngineEvent::Shutdown);
                return;
            }
            Err(e) => {
                warn!("mpv_wait_event error: {e:?}");
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn apply_cmd(mpv: &MpvHandle, bus: &EngineEventBus, cmd: &Cmd, random: &mut RandomSession) -> CoreResult<()> {
    match cmd {
        Cmd::LoadFile { path, options } => {
            let mpv_cmd = build_loadfile(path, options)?;
            mpv.command(&mpv_cmd)?;
            if options.pause {
                mpv.set_property(&Property::flag("pause", true))?;
            }
            // Update state immediately so UI shows "loading".
            bus.update_state(|s| {
                s.path = Some(path.clone());
                s.paused = options.pause;
                s.time_pos = None;
                s.duration = None;
            });
            bus.send(EngineEvent::StateChanged);
            Ok(())
        }
        Cmd::PlayPause => {
            let now_paused = mpv.get_property_flag("pause").unwrap_or(false);
            mpv.set_property(&Property::flag("pause", !now_paused))?;
            Ok(())
        }
        Cmd::SetPaused(p) => {
            mpv.set_property(&Property::flag("pause", *p))?;
            Ok(())
        }
        Cmd::Seek { target_secs, mode, flags } => {
            let mpv_cmd = build_seek(*target_secs, *mode, *flags)?;
            mpv.command(&mpv_cmd)?;
            Ok(())
        }
        Cmd::SetVolume(v) => {
            let clamped = v.clamp(0.0, 1.0);
            mpv.set_property(&Property::double("volume", (clamped * 100.0) as f64))?;
            if clamped > 0.0 && mpv.get_property_flag("mute").unwrap_or(false) {
                mpv.set_property(&Property::flag("mute", false))?;
            }
            Ok(())
        }
        Cmd::AdjustVolume(delta) => {
            let cur = mpv.get_property_f64("volume").unwrap_or(0.0) / 100.0;
            let new_v = (cur + f64::from(*delta)).clamp(0.0, 1.0);
            mpv.set_property(&Property::double("volume", new_v * 100.0))?;
            Ok(())
        }
        Cmd::ToggleMute => {
            let m = mpv.get_property_flag("mute").unwrap_or(false);
            mpv.set_property(&Property::flag("mute", !m))?;
            Ok(())
        }
        Cmd::SetMute(m) => {
            mpv.set_property(&Property::flag("mute", *m))?;
            Ok(())
        }
        Cmd::Stop => {
            mpv.command(&mpv_bindings::command::Command::stop())?;
            Ok(())
        }
        Cmd::FrameStep => {
            mpv.set_property(&Property::flag("pause", true))?;
            mpv.command(&mpv_bindings::command::Command::frame_step())?;
            Ok(())
        }
        Cmd::FrameBackStep => {
            mpv.set_property(&Property::flag("pause", true))?;
            mpv.command(&mpv_bindings::command::Command::frame_back_step())?;
            Ok(())
        }
        Cmd::SetWindowId(_) => {
            warn!("SetWindowId ignored (must be set before engine start)");
            Ok(())
        }
        Cmd::ToggleFullscreen => {
            // This is a window-level concern, not an engine concern. The main
            // app should intercept this command before it reaches the engine.
            // If we get here, log and no-op.
            debug!("ToggleFullscreen reached engine — main app should intercept");
            Ok(())
        }

        // ---- Loop / playlist --------------------------------------------

        Cmd::SetLoopMode(mode) => {
            apply_loop_mode(mpv, *mode)?;
            bus.update_state(|s| s.loop_mode = *mode);
            bus.send(EngineEvent::StateChanged);
            Ok(())
        }
        Cmd::PlaylistNext => {
            let cmd = mpv_bindings::command::Command::new()
                .arg("playlist-next")?
                .arg("weak")?;
            mpv.command(&cmd)?;
            Ok(())
        }
        Cmd::PlaylistPrev => {
            let cmd = mpv_bindings::command::Command::new()
                .arg("playlist-prev")?
                .arg("weak")?;
            mpv.command(&cmd)?;
            Ok(())
        }
        Cmd::PlaylistMove { from, to } => {
            let count = mpv.get_property_i64("playlist-count").unwrap_or(0).max(0) as usize;
            let from = (*from).min(count.saturating_sub(1));
            let to = (*to).min(count);
            if from != to {
                let cmd = mpv_bindings::command::Command::new()
                    .arg("playlist-move")?
                    .arg(from.to_string())?
                    .arg(to.to_string())?;
                mpv.command(&cmd)?;
                // playlist-count doesn't change on a move, so the observer
                // won't fire — refresh the mirror explicitly.
                refresh_playlist(mpv, bus);
            }
            Ok(())
        }
        Cmd::PlaylistRemove { index } => {
            let count = mpv.get_property_i64("playlist-count").unwrap_or(0).max(0) as usize;
            if *index < count {
                let cmd = mpv_bindings::command::Command::new()
                    .arg("playlist-remove")?
                    .arg(index.to_string())?;
                mpv.command(&cmd)?;
                // The count observer fires on removal too, but refreshing
                // here keeps the UI in the same frame as the click.
                refresh_playlist(mpv, bus);
            }
            Ok(())
        }
        Cmd::PlaylistPlayIndex { index } => {
            let cmd = mpv_bindings::command::Command::new()
                .arg("playlist-play-index")?
                .arg(index.to_string())?;
            mpv.command(&cmd)?;
            Ok(())
        }

        // ---- Speed ------------------------------------------------------

        Cmd::SetSpeed(s) => {
            let v = (*s as f64).clamp(0.01, 100.0);
            mpv.set_property(&Property::double("speed", v))?;
            Ok(())
        }

        // ---- Audio track selection -------------------------------------

        Cmd::SetAudioTrack(opt_id) => {
            match opt_id {
                Some(id) => {
                    mpv.set_property(&Property::int("aid", *id))?;
                }
                None => {
                    // "auto" lets mpv pick the default track.
                    mpv.set_property_string("aid", "auto")?;
                }
            }
            Ok(())
        }

        // ---- Subtitle track selection -----------------------------------

        Cmd::SetSubtitleTrack(opt_id) => {
            match opt_id {
                Some(id) => {
                    mpv.set_property(&Property::int("sid", *id))?;
                    // Selecting a track should also make it visible.
                    mpv.set_property(&Property::flag("sub-visibility", true))?;
                }
                None => {
                    // `sid=no` disables subtitles entirely.
                    mpv.set_property_string("sid", "no")?;
                }
            }
            Ok(())
        }
        Cmd::ToggleSubVisibility => {
            let now = mpv.get_property_flag("sub-visibility").unwrap_or(false);
            mpv.set_property(&Property::flag("sub-visibility", !now))?;
            Ok(())
        }
        Cmd::LoadSubtitleFile { path } => {
            // mpv `sub-add <path> [select|auto|cached] [title] [lang]`.
            // We use "select" so the loaded sub becomes active immediately.
            let cmd = mpv_bindings::command::Command::new()
                .arg("sub-add")?
                .arg(path)?
                .arg("select")?;
            mpv.command(&cmd)?;
            // Refresh track list so the new subtitle appears in the dropdown.
            refresh_audio_tracks(mpv, bus);
            Ok(())
        }

        // ---- Video rotation / flip ------------------------------------

        Cmd::SetVideoRotate(deg) => {
            // mpv's `video-rotate` accepts 0/90/180/270. Anything else snaps to 0.
            // `deg` is `&u16` here (we match on `&Cmd`); deref before forwarding
            // so the result is `u16`, not `&u16`.
            const ALLOWED: &[u16] = &[0, 90, 180, 270];
            let deg: u16 = if ALLOWED.contains(deg) { *deg } else { 0 };
            mpv.set_property_string("video-rotate", &deg.to_string())?;
            bus.update_state(|s| s.video_rotate = deg);
            bus.send(EngineEvent::StateChanged);
            Ok(())
        }
        Cmd::SetVideoFlipH(enable) => {
            // Toggle the `hflip` video filter. mpv's vf list is comma-separated;
            // we add or remove `hflip` from it.
            apply_vf_toggle(mpv, "hflip", *enable)?;
            bus.update_state(|s| s.video_flip_h = *enable);
            bus.send(EngineEvent::StateChanged);
            Ok(())
        }
        Cmd::SetVideoFlipV(enable) => {
            apply_vf_toggle(mpv, "vflip", *enable)?;
            bus.update_state(|s| s.video_flip_v = *enable);
            bus.send(EngineEvent::StateChanged);
            Ok(())
        }

        // ---- Video zoom / pan --------------------------------------------

        Cmd::SetVideoZoom(v) => {
            let v = crate::cmd::clamp_video_zoom(*v);
            mpv.set_property(&Property::double("video-zoom", v as f64))?;
            bus.update_state(|s| s.video_zoom = v);
            bus.send(EngineEvent::StateChanged);
            Ok(())
        }
        Cmd::AdjustVideoZoom(d) => {
            let cur = bus.snapshot().video_zoom;
            let v = crate::cmd::clamp_video_zoom(cur + *d);
            mpv.set_property(&Property::double("video-zoom", v as f64))?;
            bus.update_state(|s| s.video_zoom = v);
            bus.send(EngineEvent::StateChanged);
            Ok(())
        }
        Cmd::SetVideoPan { x, y } => {
            let x = crate::cmd::clamp_video_pan(*x);
            let y = crate::cmd::clamp_video_pan(*y);
            mpv.set_property(&Property::double("video-pan-x", x as f64))?;
            mpv.set_property(&Property::double("video-pan-y", y as f64))?;
            bus.update_state(|s| {
                s.video_pan_x = x;
                s.video_pan_y = y;
            });
            bus.send(EngineEvent::StateChanged);
            Ok(())
        }
        Cmd::AdjustVideoPan { dx, dy } => {
            let (px, py) = {
                let st = bus.snapshot();
                (st.video_pan_x, st.video_pan_y)
            };
            let x = crate::cmd::clamp_video_pan(px + *dx);
            let y = crate::cmd::clamp_video_pan(py + *dy);
            if x != px {
                mpv.set_property(&Property::double("video-pan-x", x as f64))?;
            }
            if y != py {
                mpv.set_property(&Property::double("video-pan-y", y as f64))?;
            }
            bus.update_state(|s| {
                s.video_pan_x = x;
                s.video_pan_y = y;
            });
            bus.send(EngineEvent::StateChanged);
            Ok(())
        }
        Cmd::ResetVideoPanZoom => {
            mpv.set_property(&Property::double("video-zoom", 0.0))?;
            mpv.set_property(&Property::double("video-pan-x", 0.0))?;
            mpv.set_property(&Property::double("video-pan-y", 0.0))?;
            bus.update_state(|s| {
                s.video_zoom = 0.0;
                s.video_pan_x = 0.0;
                s.video_pan_y = 0.0;
            });
            bus.send(EngineEvent::StateChanged);
            info!("video zoom/pan reset");
            Ok(())
        }

        // ---- A/B markers -----------------------------------------------

        Cmd::SetMarkerA => place_marker_now(mpv, bus, Marker::A),
        Cmd::SetMarkerB => place_marker_now(mpv, bus, Marker::B),
        Cmd::ClearMarkers => {
            bus.update_state(|s| {
                s.marker_a = None;
                s.marker_b = None;
                s.marker_loop_enabled = false;
            });
            sync_ab_loop(mpv, bus)?;
            bus.send(EngineEvent::StateChanged);
            info!("markers cleared");
            Ok(())
        }
        Cmd::ToggleMarkerLoop => {
            let st = bus.snapshot();
            let enable = !st.marker_loop_enabled;
            if enable && (st.marker_a.is_none() || st.marker_b.is_none()) {
                bus.send(EngineEvent::Error {
                    message: "Set both A and B markers before turning on the A-B loop".into(),
                });
                return Ok(());
            }
            // Turning the loop off keeps the markers, so it can be turned on
            // again without placing them anew.
            bus.update_state(|s| s.marker_loop_enabled = enable);
            sync_ab_loop(mpv, bus)?;
            if enable {
                jump_into_ab_range(mpv, bus)?;
            }
            bus.send(EngineEvent::StateChanged);
            info!("A-B loop {}", if enable { "on" } else { "off" });
            Ok(())
        }
        Cmd::ExportMarkers { path, format } => {
            let st = bus.snapshot();
            match export_markers_to_file(path, *format, &st) {
                Ok(()) => {
                    info!("markers exported to {path}");
                    Ok(())
                }
                Err(e) => {
                    let msg = format!("marker export failed: {e}");
                    warn!("{msg}");
                    bus.send(EngineEvent::Error { message: msg.clone() });
                    Err(CoreError::Other(msg))
                }
            }
        }
        Cmd::ImportMarkers { path } => {
            match import_markers_from_file(path) {
                Ok((a, b)) => {
                    let (a, b) = order_markers(a, b);
                    bus.update_state(|s| {
                        s.marker_a = a;
                        s.marker_b = b;
                        s.marker_loop_enabled = a.is_some() && b.is_some();
                    });
                    sync_ab_loop(mpv, bus)?;
                    bus.send(EngineEvent::StateChanged);
                    info!("markers imported from {path} (A={a:?}, B={b:?})");
                    Ok(())
                }
                Err(e) => {
                    let msg = format!("marker import failed: {e}");
                    warn!("{msg}");
                    bus.send(EngineEvent::Error { message: msg.clone() });
                    Err(CoreError::Other(msg))
                }
            }
        }

        Cmd::ExportABLoopVideo { .. } => {
            // This command is intercepted by the main app (which reads A/B
            // markers from state and spawns ffmpeg). If it reaches the engine,
            // something went wrong — log and no-op.
            warn!("ExportABLoopVideo reached engine — should be intercepted by main app");
            Ok(())
        }

        // ---- Random / shuffle -------------------------------------------

        Cmd::SetRandomMode(mode) => set_random_mode(mpv, bus, random, *mode),
        Cmd::RandomNext => random_next(mpv, bus, random),
        Cmd::DeleteCurrentFile { path } => delete_current_file(mpv, bus, random, path),

        Cmd::Shutdown => unreachable!("handled by caller"),
    }
}

// ---- Random / shuffle ------------------------------------------------------------
//
// Standard shuffles mpv's queue in place (`playlist-shuffle`), so mpv's own
// end-of-file advance, Next and Previous follow the shuffled order. The folder
// modes keep one picked file queued right after the current entry: mpv plays
// it at end of file or on Next, and Previous walks back through what played.

#[derive(Debug, Default)]
struct RandomSession {
    picker: crate::random::RandomPicker,
    /// File this session queued after the current entry and that has not
    /// started yet.
    pending: Option<String>,
    /// True while the queue is in mpv's shuffled order (Standard).
    shuffled: bool,
}

/// (entry count, index of the playing entry or -1).
fn queue_shape(mpv: &MpvHandle) -> (i64, i64) {
    let count = mpv.get_property_i64("playlist-count").unwrap_or(0);
    let pos = mpv.get_property_i64("playlist-playing-pos").unwrap_or(-1);
    (count, pos)
}

fn run(mpv: &MpvHandle, args: &[&str]) -> CoreResult<()> {
    let mut cmd = mpv_bindings::command::Command::new();
    for a in args {
        cmd = cmd.arg(*a)?;
    }
    mpv.command(&cmd)?;
    Ok(())
}

/// Queue `path` right after the playing entry.
fn insert_after_current(mpv: &MpvHandle, path: &str) -> CoreResult<()> {
    run(mpv, &["loadfile", path, "append"])?;
    let (count, pos) = queue_shape(mpv);
    let last = count - 1;
    let target = pos + 1;
    if pos >= 0 && target < last {
        run(mpv, &["playlist-move", &last.to_string(), &target.to_string()])?;
    }
    Ok(())
}

/// Index of the first entry after the playing one whose file is `path`.
fn queued_index_after_current(mpv: &MpvHandle, path: &str) -> Option<i64> {
    let (count, pos) = queue_shape(mpv);
    ((pos + 1).max(0)..count).find(|i| {
        mpv.get_property_string(&format!("playlist/{i}/filename"))
            .ok()
            .flatten()
            .is_some_and(|f| f == path)
    })
}

impl RandomSession {
    /// Take the queued, not yet played pick back out of the queue.
    fn drop_pending(&mut self, mpv: &MpvHandle) -> CoreResult<()> {
        if let Some(path) = self.pending.take() {
            if let Some(i) = queued_index_after_current(mpv, &path) {
                run(mpv, &["playlist-remove", &i.to_string()])?;
            }
        }
        Ok(())
    }

    /// Mode used for picking from disk: the folder modes as they are, and
    /// Standard when the queue holds nothing else to shuffle.
    fn disk_mode(mode: RandomMode, queue_len: i64) -> Option<RandomMode> {
        match mode {
            RandomMode::Off => None,
            RandomMode::Standard if queue_len > 1 => None,
            m => Some(m),
        }
    }

    /// Make sure the next entry is a random pick when a folder mode is on.
    fn prepare_next(&mut self, mpv: &MpvHandle, bus: &EngineEventBus) -> CoreResult<()> {
        if self.pending.is_some() {
            return Ok(());
        }
        let st = bus.snapshot();
        // Standard picks from disk only when there was no queue to shuffle;
        // entries this session queued itself do not count as one.
        let (count, _) = queue_shape(mpv);
        let queue_len = if self.shuffled { count } else { count.min(1) };
        let Some(mode) = Self::disk_mode(st.random_mode, queue_len) else {
            return Ok(());
        };
        let Some(current) = st.path.clone() else { return Ok(()) };
        if let Some(pick) = self.picker.pick(Path::new(&current), mode, &mut rand::thread_rng()) {
            let pick = pick.to_string_lossy().into_owned();
            insert_after_current(mpv, &pick)?;
            refresh_playlist(mpv, bus);
            debug!("random: queued {pick}");
            self.pending = Some(pick);
        }
        Ok(())
    }

    fn on_file_loaded(&mut self, mpv: &MpvHandle, bus: &EngineEventBus, path: &str) {
        self.picker.mark_played(Path::new(path));
        if self.pending.as_deref() == Some(path) {
            self.pending = None;
        } else if let Err(e) = self.drop_pending(mpv) {
            // The user jumped elsewhere; the queued pick does not follow the new file.
            warn!("random: removing stale pick: {e}");
        }
        if let Err(e) = self.prepare_next(mpv, bus) {
            warn!("random: queueing next pick: {e}");
        }
    }
}

fn set_random_mode(mpv: &MpvHandle, bus: &EngineEventBus, random: &mut RandomSession, mode: RandomMode) -> CoreResult<()> {
    random.drop_pending(mpv)?;
    if random.shuffled {
        run(mpv, &["playlist-unshuffle"])?;
        random.shuffled = false;
    }
    random.picker.reset();
    bus.update_state(|s| s.random_mode = mode);
    let (count, _) = queue_shape(mpv);
    if mode == RandomMode::Standard && count > 1 {
        run(mpv, &["playlist-shuffle"])?;
        random.shuffled = true;
        // Put the playing entry first so the whole shuffled queue lies ahead.
        let (_, pos_after) = queue_shape(mpv);
        if pos_after > 0 {
            run(mpv, &["playlist-move", &pos_after.to_string(), "0"])?;
        }
    }
    refresh_playlist(mpv, bus);
    random.prepare_next(mpv, bus)?;
    bus.send(EngineEvent::StateChanged);
    info!("random mode set to {}", mode.label());
    Ok(())
}

/// The `R` key / Random Next: jump to a random file now. With the mode Off it
/// acts as Standard for this one jump.
fn random_next(mpv: &MpvHandle, bus: &EngineEventBus, random: &mut RandomSession) -> CoreResult<()> {
    let st = bus.snapshot();
    let Some(current) = st.path.clone() else {
        bus.send(EngineEvent::Error { message: "Random Next: no file loaded".into() });
        return Ok(());
    };
    let mode = match st.random_mode {
        RandomMode::Off => RandomMode::Standard,
        m => m,
    };
    let (count, pos) = queue_shape(mpv);
    if random.pending.is_some() {
        run(mpv, &["playlist-next", "force"])?;
    } else if mode == RandomMode::Standard && count > 1 {
        // A random other queue entry.
        let mut idx = rand::thread_rng().gen_range(0..count - 1);
        if idx >= pos {
            idx += 1;
        }
        run(mpv, &["playlist-play-index", &idx.to_string()])?;
    } else {
        let disk_mode = RandomSession::disk_mode(mode, 1).unwrap_or(RandomMode::SameFolder);
        let Some(pick) = random.picker.pick(Path::new(&current), disk_mode, &mut rand::thread_rng()) else {
            bus.send(EngineEvent::Error { message: format!("No other media files for {}", mode.label()) });
            return Ok(());
        };
        let pick = pick.to_string_lossy().into_owned();
        insert_after_current(mpv, &pick)?;
        random.pending = Some(pick);
        run(mpv, &["playlist-next", "force"])?;
    }
    mpv.set_property(&Property::flag("pause", false))?;
    Ok(())
}

/// Move the playing file to the Trash. The queue entry goes first, so mpv
/// moves on to the next entry (or goes idle) and lets go of the file.
fn delete_current_file(mpv: &MpvHandle, bus: &EngineEventBus, random: &mut RandomSession, path: &str) -> CoreResult<()> {
    let st = bus.snapshot();
    if st.path.as_deref() != Some(path) {
        bus.send(EngineEvent::Error { message: "Not deleted: a different file is playing now".into() });
        return Ok(());
    }
    let file = Path::new(path);
    if !file.is_file() {
        bus.send(EngineEvent::Error { message: "Not deleted: only local files can be deleted".into() });
        return Ok(());
    }
    // With a folder mode on, queue the next pick before the current entry goes.
    random.prepare_next(mpv, bus)?;
    run(mpv, &["playlist-remove", "current"])?;
    // Earlier entries of the same file (replays, random history) would point
    // at nothing once it is in the Trash.
    let (count, _) = queue_shape(mpv);
    for i in (0..count).rev() {
        let same = mpv
            .get_property_string(&format!("playlist/{i}/filename"))
            .ok()
            .flatten()
            .is_some_and(|f| f == path);
        if same {
            run(mpv, &["playlist-remove", &i.to_string()])?;
        }
    }
    refresh_playlist(mpv, bus);
    let name = file.file_name().map_or_else(|| path.to_string(), |n| n.to_string_lossy().into_owned());
    match trash::delete(file) {
        Ok(()) => {
            info!("moved to Trash: {path}");
            bus.send(EngineEvent::Notice { message: format!("Moved to Trash: {name}") });
        }
        Err(e) => {
            warn!("trash {path}: {e}");
            bus.send(EngineEvent::Error { message: format!("Could not move {name} to Trash: {e}") });
        }
    }
    Ok(())
}

// ---- A-B loop ----------------------------------------------------------------
//
// The markers live in `PlaybackState`; mpv's `ab-loop-a` / `ab-loop-b` are set
// only while the loop is on. mpv loops as soon as both options hold a time, so
// mirroring the markers unconditionally would loop with the toggle shown off.

/// Shortest A-B span accepted, in seconds. Two markers closer than this are
/// a double click on the same spot, not a loop.
const MIN_AB_SPAN: f64 = 0.05;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Marker {
    A,
    B,
}

/// Put both markers in playback order: A is never after B.
fn order_markers(a: Option<f64>, b: Option<f64>) -> (Option<f64>, Option<f64>) {
    match (a, b) {
        (Some(x), Some(y)) if x > y => (Some(y), Some(x)),
        pair => pair,
    }
}

/// Markers after placing `which` at `t`. A marker placed past its partner
/// swaps roles with it, so the pair always reads A before B. Err when the
/// two would sit on the same spot.
fn place_marker(
    a: Option<f64>,
    b: Option<f64>,
    which: Marker,
    t: f64,
) -> Result<(Option<f64>, Option<f64>), &'static str> {
    let (a, b) = match which {
        Marker::A => (Some(t), b),
        Marker::B => (a, Some(t)),
    };
    if let (Some(x), Some(y)) = (a, b) {
        if (x - y).abs() < MIN_AB_SPAN {
            return Err("A and B are at the same position");
        }
    }
    Ok(order_markers(a, b))
}

/// Mirror the loop into mpv: both times while it is on, "no" otherwise.
fn sync_ab_loop(mpv: &MpvHandle, bus: &EngineEventBus) -> CoreResult<()> {
    let st = bus.snapshot();
    match (st.marker_loop_enabled, st.marker_a, st.marker_b) {
        (true, Some(a), Some(b)) => {
            mpv.set_property(&Property::double("ab-loop-a", a))?;
            mpv.set_property(&Property::double("ab-loop-b", b))?;
        }
        _ => {
            // mpv takes the string "no" to unset; 0 would be a real time.
            mpv.set_property_string("ab-loop-a", "no")?;
            mpv.set_property_string("ab-loop-b", "no")?;
        }
    }
    Ok(())
}

/// When the loop turns on with playback outside A..B, start at A: mpv only
/// jumps back when playback crosses B.
fn jump_into_ab_range(mpv: &MpvHandle, bus: &EngineEventBus) -> CoreResult<()> {
    let st = bus.snapshot();
    let (Some(a), Some(b)) = (st.marker_a, st.marker_b) else {
        return Ok(());
    };
    let pos = mpv.get_property_f64("time-pos").ok();
    if pos.is_some_and(|p| p < a || p > b) {
        let cmd = build_seek(a, mpv_bindings::command::SeekMode::Absolute, mpv_bindings::command::SeekFlags::Exact)?;
        mpv.command(&cmd)?;
    }
    Ok(())
}

/// Drop marker `which` at the current position. Completing the pair turns the
/// loop on; moving a marker of a running loop moves the loop with it.
fn place_marker_now(mpv: &MpvHandle, bus: &EngineEventBus, which: Marker) -> CoreResult<()> {
    let Ok(t) = mpv.get_property_f64("time-pos") else {
        warn!("set marker {which:?}: no playback position (no file loaded?)");
        return Ok(());
    };
    let st = bus.snapshot();
    let (a, b) = match place_marker(st.marker_a, st.marker_b, which, t) {
        Ok(pair) => pair,
        Err(msg) => {
            bus.send(EngineEvent::Error { message: msg.into() });
            return Ok(());
        }
    };
    let completes_pair = (st.marker_a.is_none() || st.marker_b.is_none()) && a.is_some() && b.is_some();
    bus.update_state(|s| {
        s.marker_a = a;
        s.marker_b = b;
        if completes_pair {
            s.marker_loop_enabled = true;
        }
    });
    sync_ab_loop(mpv, bus)?;
    bus.send(EngineEvent::StateChanged);
    info!("marker {which:?} set at {t:.3}s (A={a:?}, B={b:?})");
    Ok(())
}

fn handle_mpv_event(event: &MpvEvent, bus: &EngineEventBus, mpv: &MpvHandle, random: &mut RandomSession) {
    match event {
        MpvEvent::StartFile => {
            debug!("mpv: start-file");
            bus.send(EngineEvent::StartFile);
        }
        MpvEvent::FileLoaded => {
            debug!("mpv: file-loaded");
            // Pull metadata immediately so the UI has it.
            let path = mpv.get_property_string("path").ok().flatten().unwrap_or_default();
            let raw_title = mpv.get_property_string("media-title").ok().flatten();
            // Container title tags are the main source of garbled titles
            // (broken encodings, embedded control codes). If the tag is not
            // clean display text, fall back to the file name.
            let title = raw_title
                .as_deref()
                .and_then(clean_display_string)
                .or_else(|| file_stem_display(&path));
            let duration = mpv.get_property_f64("duration").ok();
            let time_pos = mpv.get_property_f64("time-pos").ok();
            bus.update_state(|s| {
                s.path = Some(path.clone());
                s.title = title.clone();
                s.duration = duration;
                s.time_pos = time_pos;
                s.paused = false; // assume playing unless we hear otherwise
                // Clear A/B markers — they belong to the previous file.
                s.marker_a = None;
                s.marker_b = None;
                s.marker_loop_enabled = false;
            });
            // mpv's ab-loop-a/b are global options: unset them too, or the
            // new file would loop at the old file's times.
            if let Err(e) = sync_ab_loop(mpv, bus) {
                warn!("clearing A-B loop for the new file: {e}");
            }
            // Refresh audio tracks — track-list/count may not have fired yet.
            refresh_audio_tracks(mpv, bus);
            // Same for the queue: the first loadfile replaces the (empty)
            // playlist, later ones append; either way the mirror should be
            // correct the moment the file comes up.
            refresh_playlist(mpv, bus);
            random.on_file_loaded(mpv, bus, &path);
            bus.send(EngineEvent::FileLoaded { path, title });
        }
        MpvEvent::EndFile { reason, error } => {
            info!("mpv: end-file reason={reason:?} error={error:?}");
            // Table-driven enum projection. `EndFileReason` is `#[repr(u8)]`,
            // so the discriminant indexes 1:1 into END_REASON_MAP.
            let r = END_REASON_MAP[(*reason) as usize];
            if let Some(code) = *error {
                let msg = unsafe_libmpv_error_string(code);
                bus.send(EngineEvent::Error { message: format!("end-file: {msg}") });
            }
            bus.update_state(|s| {
                s.time_pos = None;
            });
            bus.send(EngineEvent::EndReached { reason: r });
        }
        MpvEvent::PropertyChange { reply_userdata, name, value } => {
            let (changed, want_track_refresh, want_playlist_refresh) =
                apply_property_change(bus, *reply_userdata, name, value);
            if want_track_refresh {
                refresh_audio_tracks(mpv, bus);
            }
            if want_playlist_refresh {
                refresh_playlist(mpv, bus);
            }
            if changed {
                bus.send(EngineEvent::StateChanged);
            }
        }
        MpvEvent::LogMessage { prefix, level, text } => {
            debug!("mpv log [{prefix}/{level}]: {}", text.trim_end());
            bus.send(EngineEvent::Log {
                prefix: prefix.clone(),
                level: level.clone(),
                text: text.clone(),
            });
        }
        MpvEvent::Shutdown => {
            info!("mpv: shutdown");
            bus.send(EngineEvent::Shutdown);
        }
        MpvEvent::Hook { id, name } => {
            debug!("mpv: hook {name} ({id}) — auto-continuing");
            // We don't use hooks yet, but if one fires we must continue it
            // via `hook-ack <id>`. Constructed as a one-arg command.
            if let Ok(cmd) = mpv_bindings::command::Command::new()
                .arg("hook-ack")
                .and_then(|c| c.arg(format!("{id}")))
            {
                let _ = mpv.command(&cmd);
            }
        }
        MpvEvent::Other { event_id } => {
            debug!("mpv: unhandled event_id={event_id}");
        }
    }
}

fn apply_property_change(
    bus: &EngineEventBus,
    tag: EventId,
    name: &str,
    value: &mpv_bindings::event::PropertyValue,
) -> (bool, bool, bool) {
    use mpv_bindings::event::PropertyValue as V;
    let mut changed = true;
    let mut want_track_refresh = false;
    let mut want_playlist_refresh = false;
    bus.update_state(|s| {
        match (tag, value) {
            (PROP_TIME_POS, V::Double(d)) => s.time_pos = Some(*d),
            (PROP_DURATION, V::Double(d)) => s.duration = Some(*d),
            (PROP_PAUSE, V::Flag(b)) => s.paused = *b,
            (PROP_VO_CONFIGURED, V::Flag(b)) => s.vo_configured = *b,
            (PROP_VOLUME, V::Double(d)) => s.volume = (*d as f32 / 100.0).clamp(0.0, 1.0),
            (PROP_MUTE, V::Flag(b)) => s.muted = *b,
            (PROP_PATH, V::String(s2)) => s.path = Some(s2.clone()),
            (PROP_MEDIA_TITLE, V::String(s2)) => {
                // Same hygiene as at FileLoaded: reject broken tag text and
                // fall back to the file name instead of showing garbage.
                s.title = clean_display_string(s2)
                    .or_else(|| s.path.as_deref().and_then(file_stem_display));
            }
            (PROP_SPEED, V::Double(d)) => s.speed = *d as f32,
            (PROP_EOF_REACHED, V::Flag(_)) => {
                // eof-reached fires before end-file; let end-file drive the state change.
                changed = false;
            }
            // Track list size changed — re-enumerate audio tracks. We don't
            // update state here; refresh_audio_tracks() does that.
            (PROP_TRACK_LIST_COUNT, V::Int64(_)) => {
                want_track_refresh = true;
                changed = false;
            }
            // Queue size changed — re-enumerate the playlist mirror.
            // refresh_playlist() does the actual state update.
            (PROP_PLAYLIST_COUNT, V::Int64(_)) => {
                want_playlist_refresh = true;
                changed = false;
            }
            (PROP_PLAYLIST_POS, V::Int64(i)) => s.playlist_pos = *i,
            (PROP_VIDEO_ZOOM, V::Double(d)) => s.video_zoom = *d as f32,
            (PROP_VIDEO_PAN_X, V::Double(d)) => s.video_pan_x = *d as f32,
            (PROP_VIDEO_PAN_Y, V::Double(d)) => s.video_pan_y = *d as f32,
            (PROP_VIDEO_WIDTH, V::Int64(w)) => s.video_width = (*w).max(0) as u32,
            (PROP_VIDEO_HEIGHT, V::Int64(h)) => s.video_height = (*h).max(0) as u32,
            (PROP_AID, V::String(st)) => {
                // A number, or "auto"/"no". "auto" says nothing about which
                // track mpv picked: keep the one the track list marks as
                // selected and re-read the list.
                s.current_audio_track = st
                    .parse::<i64>()
                    .ok()
                    .or_else(|| s.audio_tracks.iter().find(|t| t.selected).map(|t| t.id));
                want_track_refresh = true;
            }
            (PROP_AID, V::Int64(id)) => s.current_audio_track = Some(*id),
            (PROP_SID, V::String(st)) => {
                // "no" means no subtitle track selected; otherwise a number.
                s.current_subtitle_track = if st == "no" { None } else { st.parse::<i64>().ok() };
            }
            (PROP_SID, V::Int64(id)) => s.current_subtitle_track = Some(*id),
            (PROP_SUB_VISIBILITY, V::Flag(b)) => s.sub_visibility = *b,
            // Properties can become None when the file unloads.
            (_, V::None) => {
                // Likely time-pos or duration going to None on end-of-file.
                match tag {
                    PROP_TIME_POS => s.time_pos = None,
                    PROP_DURATION => s.duration = None,
                    PROP_AID => s.current_audio_track = None,
                    PROP_SID => s.current_subtitle_track = None,
                    PROP_PLAYLIST_POS => s.playlist_pos = -1,
                    PROP_VIDEO_WIDTH => s.video_width = 0,
                    PROP_VIDEO_HEIGHT => s.video_height = 0,
                    _ => changed = false,
                }
            }
            _ => {
                changed = false;
            }
        }
    });
    let _ = name;
    (changed, want_track_refresh, want_playlist_refresh)
}

/// Enumerate every track (audio + sub) by walking `track-list/N/*`
/// properties.
///
/// mpv exposes the track list as a series of indexed properties. Without
/// the node format (not yet wrapped in `mpv-bindings::property`), we read
/// each field individually. Audio and subtitle tracks are refreshed
/// together because they share the same `track-list/N` namespace.
fn refresh_audio_tracks(mpv: &MpvHandle, bus: &EngineEventBus) {
    let Some(count) = mpv.get_property_i64("track-list/count").ok() else {
        return;
    };
    if count <= 0 {
        bus.update_state(|s| {
            s.audio_tracks.clear();
            s.subtitle_tracks.clear();
            s.current_audio_track = None;
            s.current_subtitle_track = None;
        });
        bus.send(EngineEvent::StateChanged);
        return;
    }

    let (audio, subs): (Vec<Track>, Vec<Track>) = (0..count)
        .filter_map(|i| read_track(mpv, i))
        .partition(|t| t.kind == "audio");

    let cur_audio = audio.iter().find(|t| t.selected).map(|t| t.id);
    let cur_sub = subs.iter().find(|t| t.selected).map(|t| t.id);
    bus.update_state(|s| {
        s.audio_tracks = audio;
        s.subtitle_tracks = subs;
        s.current_audio_track = cur_audio;
        s.current_subtitle_track = cur_sub;
    });
    bus.send(EngineEvent::StateChanged);
}

/// Mirror mpv's playlist (the queue) into the shared state snapshot.
/// Called whenever the playlist changes shape (count observer, FileLoaded)
/// and explicitly after PlaylistMove/PlaylistRemove — a reorder keeps the
/// count constant, so the observer alone would miss it.
fn refresh_playlist(mpv: &MpvHandle, bus: &EngineEventBus) {
    let Some(count) = mpv.get_property_i64("playlist-count").ok() else {
        return;
    };
    let count = count.max(0);
    let mut entries = Vec::with_capacity(count as usize);
    for i in 0..count {
        // Keep index alignment with mpv even if an entry fails to read.
        let name = mpv
            .get_property_string(&format!("playlist/{i}/filename"))
            .ok()
            .flatten()
            .unwrap_or_default();
        entries.push(name);
    }
    let pos = mpv.get_property_i64("playlist-playing-pos").unwrap_or(-1);
    bus.update_state(|s| {
        s.playlist = entries;
        s.playlist_pos = pos;
    });
    bus.send(EngineEvent::StateChanged);
}

/// Read one `track-list/N` entry into a `Track`. Returns `None` for video
/// tracks and unreadable entries — audio/sub tracks only.
fn read_track(mpv: &MpvHandle, i: i64) -> Option<Track> {
    let kind = mpv
        .get_property_string(&format!("track-list/{i}/type"))
        .ok()
        .flatten()
        .unwrap_or_default();
    if kind != "audio" && kind != "sub" {
        return None;
    }
    Some(Track {
        id: mpv.get_property_i64(&format!("track-list/{i}/id")).unwrap_or(0),
        kind,
        title: mpv
            .get_property_string(&format!("track-list/{i}/title"))
            .ok()
            .flatten()
            .and_then(|t| clean_display_string(&t)),
        lang: mpv.get_property_string(&format!("track-list/{i}/lang")).ok().flatten(),
        selected: mpv.get_property_flag(&format!("track-list/{i}/selected")).unwrap_or(false),
        default: mpv.get_property_flag(&format!("track-list/{i}/default")).unwrap_or(false),
        forced: mpv.get_property_flag(&format!("track-list/{i}/forced")).unwrap_or(false),
    })
}

/// Toggle a video filter on or off by name. mpv's `vf` property is a
/// comma-separated list of filter strings (e.g. "hflip,vflip"). We read the
/// current list, add or remove the named filter, and write it back.
///
/// This is a simple string-based approach — it doesn't handle filter
/// parameters (e.g. `rotate=90`), only bare filter names like `hflip`,
/// `vflip`, `flip`, `mirror`. For rotation we use the `video-rotate`
/// property instead.
fn apply_vf_toggle(mpv: &MpvHandle, filter: &str, enable: bool) -> CoreResult<()> {
    let current = mpv
        .get_property_string("vf")
        .ok()
        .flatten()
        .unwrap_or_default();
    // mpv returns "" when no filters are set, or a comma-separated list.
    let mut filters: Vec<&str> = if current.is_empty() {
        Vec::new()
    } else {
        current.split(',').collect()
    };
    let already_present = filters.iter().any(|f| {
        // Match the filter name (before any '=' if params present).
        f.split('=').next().unwrap_or(f) == filter
    });
    if enable && !already_present {
        filters.push(filter);
    } else if !enable && already_present {
        filters.retain(|f| f.split('=').next().unwrap_or(f) != filter);
    } else {
        // No change needed.
        return Ok(());
    }
    let new_vf = filters.join(",");
    mpv.set_property_string("vf", &new_vf)?;
    Ok(())
}

/// Translate a `LoopMode` into the corresponding mpv property sets.
///
/// Table-driven: each row is `(file_value, playlist_value)`. `loop-file` and
/// `loop-playlist` are independent mpv properties; only one of them carries
/// `"inf"` at a time per our `LoopMode` enum.
fn apply_loop_mode(mpv: &MpvHandle, mode: LoopMode) -> CoreResult<()> {
    const TABLE: [(LoopMode, &str, &str); 3] = [
        (LoopMode::Off, "no", "no"),
        (LoopMode::File, "inf", "no"),
        (LoopMode::Playlist, "no", "inf"),
    ];
    let (_, file_v, list_v) = TABLE
        .iter()
        .copied()
        .find(|(m, _, _)| *m == mode)
        .expect("LoopMode is exhaustive over the TABLE rows");
    mpv.set_property_string("loop-file", file_v)?;
    mpv.set_property_string("loop-playlist", list_v)?;
    Ok(())
}

/// Write A/B markers to a file. Plain text or JSON depending on `format`.
fn export_markers_to_file(
    path: &str,
    format: MarkerExportFormat,
    state: &PlaybackState,
) -> std::io::Result<()> {
    use std::fs;
    use std::io::Write;

    let content = match format {
        MarkerExportFormat::Text => {
            let mut s = String::new();
            if let Some(p) = &state.path {
                s.push_str(&format!("# file: {}\n", p));
            }
            if let Some(d) = state.duration {
                s.push_str(&format!("# duration: {:.3}s\n", d));
            }
            s.push_str(&format!("# speed: {:.2}x\n", state.speed));
            s.push('\n');
            match state.marker_a {
                Some(t) => s.push_str(&format!("A {}\n", format_hms(t))),
                None => s.push_str("A -\n"),
            }
            match state.marker_b {
                Some(t) => s.push_str(&format!("B {}\n", format_hms(t))),
                None => s.push_str("B -\n"),
            }
            if state.marker_loop_enabled {
                s.push_str("LOOP on\n");
            } else {
                s.push_str("LOOP off\n");
            }
            s
        }
        MarkerExportFormat::Json => {
            // Hand-rolled JSON to keep the output stable and avoid pulling
            // in a JSON serializer just for this one feature.
            let mut s = String::new();
            s.push('{');
            s.push_str(&format!(
                "\"file\":{},",
                json_string(state.path.as_deref().unwrap_or(""))
            ));
            s.push_str(&format!(
                "\"duration\":{},",
                json_num(state.duration.unwrap_or(0.0))
            ));
            s.push_str(&format!("\"speed\":{},", json_num(state.speed as f64)));
            s.push_str(&format!(
                "\"a\":{},",
                state.marker_a.map(json_num).unwrap_or_else(|| "null".into())
            ));
            s.push_str(&format!(
                "\"b\":{},",
                state.marker_b.map(json_num).unwrap_or_else(|| "null".into())
            ));
            s.push_str(&format!(
                "\"loop\":{}",
                if state.marker_loop_enabled { "true" } else { "false" }
            ));
            s.push('}');
            s.push('\n');
            s
        }
    };

    // Create parent dirs if needed (e.g. ~/.config/ferret/markers/x.txt).
    if let Some(parent) = std::path::Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }
    let mut f = fs::File::create(path)?;
    f.write_all(content.as_bytes())?;
    Ok(())
}

/// Read a marker file (.txt or .json) and extract the A and B marker
/// positions in seconds. Returns `(Option<a>, Option<b>)` — `None` for
/// either means the marker was absent or invalid.
///
/// Format detection steps down by extension: `.json` tries the JSON parser,
/// and on any parse failure steps down to the plain-text parser. All other
/// extensions go straight to the text parser.
fn import_markers_from_file(path: &str) -> std::io::Result<(Option<f64>, Option<f64>)> {
    use std::fs;
    let content = fs::read_to_string(path)?;
    if path.ends_with(".json") {
        if let Ok((a, b)) = parse_markers_json(&content) {
            return Ok((a, b));
        }
    }
    Ok(parse_markers_text(&content))
}

/// Parse the plain-text marker format written by `export_markers_to_file`:
///
/// ```text
/// # file: /path/to/video.mp4
/// # duration: 180.000s
/// # speed: 1.00x
///
/// A 00:01:23.456
/// B 00:02:45.000
/// LOOP on
/// ```
///
/// Lines starting with `#` are comments. `A`/`B` lines carry an
/// `HH:MM:SS.mmm` (or `MM:SS` or plain seconds) timestamp. Missing or
/// `-` means the marker is absent.
fn parse_markers_text(content: &str) -> (Option<f64>, Option<f64>) {
    let mut a: Option<f64> = None;
    let mut b: Option<f64> = None;
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // Split on first whitespace: "A 00:01:23.456" → ("A", "00:01:23.456").
        let mut parts = line.splitn(2, char::is_whitespace);
        let key = parts.next().unwrap_or("");
        let val = parts.next().unwrap_or("").trim();
        match key {
            "A" => a = parse_timestamp(val),
            "B" => b = parse_timestamp(val),
            _ => {}
        }
    }
    (a, b)
}

/// Parse the JSON marker format written by `export_markers_to_file`. Only
/// extracts the `a` and `b` fields; ignores everything else.
fn parse_markers_json(content: &str) -> std::io::Result<(Option<f64>, Option<f64>)> {
    // Hand-rolled JSON parsing — we only need to find "a" and "b" keys with
    // numeric or null values. This avoids pulling in a JSON parser dep just
    // for this one feature.
    //
    // We look for `"a": <number>` and `"b": <number>` (or `null`).
    let a = find_json_number(content, "\"a\":");
    let b = find_json_number(content, "\"b\":");
    Ok((a, b))
}

/// Find `"<key>": <value>` in a JSON string and return the value as a number.
/// Returns None if the key is absent or the value is `null`.
fn find_json_number(content: &str, key: &str) -> Option<f64> {
    let idx = content.find(key)?;
    let after = &content[idx + key.len()..];
    let after = after.trim_start();
    if after.starts_with("null") {
        return None;
    }
    // Take chars until we hit a comma, brace, or whitespace.
    let num_str: String = after
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == '-' || *c == '+' || *c == 'e' || *c == 'E')
        .collect();
    num_str.parse::<f64>().ok()
}

/// Parse a timestamp in `HH:MM:SS.mmm`, `MM:SS`, or plain-seconds form.
/// Returns None if the string is `-` or unparseable.
fn parse_timestamp(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.is_empty() || s == "-" {
        return None;
    }
    // Plain seconds (e.g. "83.456").
    if let Ok(v) = s.parse::<f64>() {
        return Some(v);
    }
    // HH:MM:SS.mmm or MM:SS — weights table-driven by segment count.
    let parts: Vec<&str> = s.split(':').collect();
    let weights: &[f64] = match parts.len() {
        3 => &[3600.0, 60.0, 1.0],
        2 => &[60.0, 1.0],
        _ => return None,
    };
    parts
        .iter()
        .zip(weights.iter())
        .map(|(p, w)| p.parse::<f64>().ok().map(|v| v * w))
        .collect::<Option<Vec<f64>>>()
        .map(|terms| terms.iter().sum())
}

fn json_string(s: &str) -> String {
    // Minimal JSON string escaping — enough for paths and titles.
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json_num(f: f64) -> String {
    if f.is_finite() {
        format!("{:.3}", f)
    } else {
        "null".into()
    }
}

/// Format seconds as "HH:MM:SS.mmm" — always 3-digit milliseconds for
/// frame-accurate comparison across exports.
fn format_hms(secs: f64) -> String {
    let total_ms = (secs.max(0.0) * 1000.0).round() as u64;
    let h = total_ms / 3_600_000;
    let m = (total_ms % 3_600_000) / 60_000;
    let s = (total_ms % 60_000) / 1000;
    let ms = total_ms % 1000;
    format!("{h:02}:{m:02}:{s:02}.{ms:03}")
}

fn parse_log_level(s: &str) -> LogLevel {
    const TABLE: &[(&[&str], LogLevel)] = &[
        (&["no", "quiet"], LogLevel::Quiet),
        (&["fatal"], LogLevel::Fatal),
        (&["error"], LogLevel::Error),
        (&["warn"], LogLevel::Warn),
        (&["info"], LogLevel::Info),
        (&["status"], LogLevel::Status),
        (&["v", "verbose"], LogLevel::Verbose),
        (&["debug"], LogLevel::Debug),
        (&["trace"], LogLevel::Trace),
    ];
    let needle = s.to_ascii_lowercase();
    TABLE
        .iter()
        .find(|(keys, _)| keys.iter().any(|k| *k == needle))
        .map(|(_, lvl)| *lvl)
        .unwrap_or(LogLevel::Warn)
}

/// Index-mapped projection from `mpv_bindings::event::EndFileReason` to our
/// `EndReason`. `EndFileReason` carries `#[repr(u8)]` and declares variants in
/// the same order as the rows below, so the discriminant indexes 1:1.
const END_REASON_MAP: [EndReason; 6] = [
    EndReason::Eof,      // EndFileReason::Eof      = 0
    EndReason::Stop,     // EndFileReason::Stop     = 1
    EndReason::Quit,     // EndFileReason::Quit     = 2
    EndReason::Error,    // EndFileReason::Error    = 3
    EndReason::Redirect, // EndFileReason::Redirect = 4
    EndReason::Unknown,  // EndFileReason::Unknown  = 5
];

/// Convert a libmpv error code to a human-readable string via libmpv itself.
/// Steps down to a numeric string when libmpv declines to describe the code.
///
/// Goes through the bindgen-generated `sys::mpv_error_string` rather than a
/// hand-rolled extern declaration, so the FFI surface stays in one place.
fn unsafe_libmpv_error_string(code: i32) -> String {
    unsafe {
        let p = mpv_bindings::sys::mpv_error_string(code);
        if p.is_null() {
            return format!("mpv error {code}");
        }
        std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
    }
}

// ---------------------------------------------------------------------------
// Title / metadata display hygiene
// ---------------------------------------------------------------------------

/// Sanitize a metadata string (media title, track title) for single-line UI
/// display:
///
/// - control characters (newlines, tabs, C0/C1 codes) become spaces,
/// - runs of whitespace collapse to a single space,
/// - leading/trailing whitespace is trimmed.
///
/// Returns `None` when nothing printable remains, or when the string contains
/// U+FFFD — the replacement character our lossy FFI decode inserts for bytes
/// that were not valid UTF-8. A tag that decodes that badly is garbage (wrong
/// charset in the file's metadata), and the caller should fall back to the
/// file name rather than render mojibake.
fn clean_display_string(raw: &str) -> Option<String> {
    if raw.contains('\u{FFFD}') {
        return None;
    }
    let mut out = String::with_capacity(raw.len());
    let mut last_was_space = true; // also trims leading whitespace
    for c in raw.chars() {
        let c = if c.is_control() { ' ' } else { c };
        if c.is_whitespace() {
            if !last_was_space {
                out.push(' ');
            }
            last_was_space = true;
        } else {
            out.push(c);
            last_was_space = false;
        }
    }
    let trimmed = out.trim_end().to_owned();
    if trimmed.is_empty() { None } else { Some(trimmed) }
}

/// Human-friendly display name for a media path: the file name without its
/// extension. Falls back to the whole path when there is no file stem.
fn file_stem_display(path: &str) -> Option<String> {
    let stem = Path::new(path)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_owned());
    clean_display_string(&stem).or_else(|| clean_display_string(path))
}

#[cfg(test)]
mod title_tests {
    use super::{clean_display_string, file_stem_display};

    #[test]
    fn keeps_plain_titles() {
        assert_eq!(
            clean_display_string("Director's Commentary").as_deref(),
            Some("Director's Commentary")
        );
    }

    #[test]
    fn strips_control_chars_and_collapses_whitespace() {
        assert_eq!(
            clean_display_string("Episode\t12\r\n-\tFinale  ").as_deref(),
            Some("Episode 12 - Finale")
        );
    }

    #[test]
    fn rejects_broken_utf8_and_empty() {
        assert_eq!(clean_display_string("Brok\u{FFFD}en"), None);
        assert_eq!(clean_display_string(""), None);
        assert_eq!(clean_display_string("  \u{0000}\u{0001} "), None);
    }

    #[test]
    fn file_stem_strips_extension_and_directories() {
        assert_eq!(
            file_stem_display("/media/movies/2001 - A Space Odyssey.mkv").as_deref(),
            Some("2001 - A Space Odyssey")
        );
        assert_eq!(file_stem_display("plainname.mp4").as_deref(), Some("plainname"));
    }
}

#[cfg(test)]
mod ab_marker_tests {
    use super::{order_markers, place_marker, Marker};

    #[test]
    fn first_marker_alone_is_kept() {
        assert_eq!(place_marker(None, None, Marker::A, 5.0), Ok((Some(5.0), None)));
        assert_eq!(place_marker(None, None, Marker::B, 9.0), Ok((None, Some(9.0))));
    }

    #[test]
    fn b_placed_before_a_swaps_roles() {
        assert_eq!(place_marker(Some(10.0), None, Marker::B, 4.0), Ok((Some(4.0), Some(10.0))));
        assert_eq!(place_marker(None, Some(3.0), Marker::A, 8.0), Ok((Some(3.0), Some(8.0))));
    }

    #[test]
    fn moving_a_marker_keeps_the_other() {
        assert_eq!(place_marker(Some(2.0), Some(9.0), Marker::A, 5.0), Ok((Some(5.0), Some(9.0))));
        assert_eq!(place_marker(Some(2.0), Some(9.0), Marker::B, 6.0), Ok((Some(2.0), Some(6.0))));
    }

    #[test]
    fn same_spot_is_refused() {
        assert!(place_marker(Some(5.0), None, Marker::B, 5.01).is_err());
    }

    #[test]
    fn imported_markers_are_ordered() {
        assert_eq!(order_markers(Some(9.0), Some(1.0)), (Some(1.0), Some(9.0)));
        assert_eq!(order_markers(None, Some(1.0)), (None, Some(1.0)));
    }
}
