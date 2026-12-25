//! Commands sent from the UI thread to the engine thread.

use crate::error::CoreResult;
use mpv_bindings::command::{LoadMode, SeekFlags, SeekMode};
use serde::{Deserialize, Serialize};

// ---- Random / shuffle mode ----------------------------------------------

/// Describes how the random/shuffle feature selects the next file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum RandomMode {
    /// Shuffle is disabled; normal sequential playback.
    #[default]
    Off,
    /// Standard shuffle: plays the queue in random order. With nothing else
    /// queued it picks from the current file's folder.
    Standard,
    /// Randomly pick from media files in the **same directory** as the
    /// currently playing file.
    SameFolder,
    /// Randomly pick from media files in the **entire folder tree** below the
    /// folder that was current when the mode was chosen.
    WholeTree,
    /// Two-level random over that tree: first uniformly pick a folder that
    /// holds media, then a file within it, so a folder with many files does
    /// not crowd out the rest (and a folder never always starts at its first
    /// file).
    StepAware,
}

/// Mode, menu label, status-bar label. Order is the cycle order of the
/// shuffle button and the `S` key: the first click from Off is Standard.
const RANDOM_MODES: [(RandomMode, &str, &str); 5] = [
    (RandomMode::Off, "Off", "rand:off"),
    (RandomMode::Standard, "Standard", "rand:std"),
    (RandomMode::SameFolder, "Same Folder", "rand:folder"),
    (RandomMode::WholeTree, "Whole Tree", "rand:tree"),
    (RandomMode::StepAware, "Step-Aware", "rand:step"),
];

impl RandomMode {
    /// Every mode in cycle order.
    pub fn all() -> impl Iterator<Item = RandomMode> {
        RANDOM_MODES.iter().map(|(m, _, _)| *m)
    }

    fn row(self) -> (RandomMode, &'static str, &'static str) {
        RANDOM_MODES
            .iter()
            .copied()
            .find(|(m, _, _)| *m == self)
            .expect("RandomMode is exhaustive over RANDOM_MODES")
    }

    /// Next mode: Off → Standard → Same Folder → Whole Tree → Step-Aware → Off.
    pub fn cycle(self) -> Self {
        let idx = RANDOM_MODES
            .iter()
            .position(|(m, _, _)| *m == self)
            .expect("RandomMode is exhaustive over RANDOM_MODES");
        RANDOM_MODES[(idx + 1) % RANDOM_MODES.len()].0
    }

    /// Short name for menus ("Same Folder").
    pub fn name(self) -> &'static str {
        self.row().1
    }

    /// Human-readable label ("Random: Same Folder").
    pub fn label(self) -> String {
        format!("Random: {}", self.name())
    }

    /// Short label for the status bar.
    pub fn short_label(self) -> &'static str {
        self.row().2
    }

    /// True for the modes that pick files from disk rather than the queue.
    pub fn scans_folders(self) -> bool {
        matches!(self, RandomMode::SameFolder | RandomMode::WholeTree | RandomMode::StepAware)
    }
}

// ---- Playback speed ------------------------------------------------------

/// Slowest playback speed offered by the controls.
pub const SPEED_MIN: f32 = 0.25;
/// Fastest playback speed offered by the controls.
pub const SPEED_MAX: f32 = 25.0;

/// Step size by speed band: (band starts at, step). Fine steps where small
/// changes matter, coarse ones on the way up to 25×.
const SPEED_BANDS: [(f32, f32); 3] = [(0.0, 0.25), (4.0, 1.0), (10.0, 2.5)];

/// The next speed one wheel notch or key press up (`up`) or down from
/// `speed`, snapped to the band's grid and clamped to SPEED_MIN..=SPEED_MAX.
pub fn speed_step(speed: f32, up: bool) -> f32 {
    // Pick the band on the side we move into, so 4.0 down is 3.75, not 3.0.
    let probe = if up { speed + 1e-3 } else { speed - 1e-3 };
    let step = SPEED_BANDS
        .iter()
        .rev()
        .find(|(start, _)| probe >= *start)
        .map_or(SPEED_BANDS[0].1, |(_, step)| *step);
    let snapped = if up {
        ((speed + 1e-3) / step).floor() * step + step
    } else {
        ((speed - 1e-3) / step).ceil() * step - step
    };
    snapped.clamp(SPEED_MIN, SPEED_MAX)
}

// ---- Magic dialog-request strings --------------------------------------------
//
// The overlay UI can't open native file dialogs itself (rfd blocks the event
// loop). Instead, it sends a Cmd with one of these magic path strings. The
// main app (player-app) intercepts them in render_overlay(), spawns an rfd
// worker thread, and forwards the result back as a real Cmd once the user
// picks a file.
//
// Defined here (not in player-app) so both player-ui and player-app can
// reference them without a circular dependency.

/// Sent by the UI to request a native "Load File" open dialog.
pub const MAGIC_FILE_DIALOG: &str = "__file_dialog__";
/// Sent by the UI to request a native "Load Folder" picker.
pub const MAGIC_FOLDER_DIALOG: &str = "__folder_dialog__";
/// Sent by the UI to request a native multi-select "Load Playlist" dialog.
pub const MAGIC_PLAYLIST_DIALOG: &str = "__playlist_dialog__";
/// Sent by the UI to request a native "Save Markers (txt)" dialog.
pub const MAGIC_SAVE_DIALOG_TXT: &str = "__save_dialog_txt__";
/// Sent by the UI to request a native "Save Markers (json)" dialog.
pub const MAGIC_SAVE_DIALOG_JSON: &str = "__save_dialog_json__";
/// Sent by the UI to request a native "Load Subtitle File" dialog.
pub const MAGIC_SUBTITLE_DIALOG: &str = "__subtitle_dialog__";
/// Sent by the UI to request a native "Import Markers" dialog.
pub const MAGIC_IMPORT_MARKERS_DIALOG: &str = "__import_markers_dialog__";
/// Sent by the UI to request a native "Export A-B Loop Video" save dialog.
/// The main app intercepts this, reads A/B markers from engine state, opens
/// a save dialog, then spawns ffmpeg to render the segment.
pub const MAGIC_EXPORT_VIDEO_DIALOG: &str = "__export_video_dialog__";

/// What the UI wants the engine to do.
///
/// Design rule: every variant is *non-blocking* — the engine thread should be
/// able to apply each one in O(1) FFI calls and immediately move on.
#[derive(Debug, Clone)]
pub enum Cmd {
    // ---- Existing / core playback --------------------------------------

    /// Load a file (or URL). Replaces current playback by default.
    LoadFile {
        path: String,
        options: LoadOptions,
    },

    /// Toggle pause.
    PlayPause,

    /// Set pause state explicitly (avoids a round-trip read).
    SetPaused(bool),

    /// Seek by an offset in seconds (relative) or to a position (absolute).
    Seek {
        target_secs: f64,
        mode: SeekMode,
        flags: SeekFlags,
    },

    /// Set volume. 0.0..=1.0 (mapped to 0..=100 in libmpv). NEVER > 1.0 —
    /// software amplification is disabled per the PipeWire clash lesson.
    SetVolume(f32),

    /// Adjust volume by a delta (e.g. wheel scroll). Clamped to 0..=1.0.
    AdjustVolume(f32),

    /// Toggle mute.
    ToggleMute,

    /// Set mute explicitly.
    SetMute(bool),

    /// Stop playback and clear the playlist.
    Stop,

    /// Step one frame forward (pauses automatically).
    FrameStep,

    /// Step one frame backward.
    FrameBackStep,

    /// Tell libmpv to render into a specific native window. Set `None` to detach.
    /// On X11 this is the XID; on Wayland this is a wl_surface* — passed as a
    /// string like "12345" for X11. The engine thread calls mpv_set_option_string
    /// ("wid", value) BEFORE initialize — so this only works pre-init.
    SetWindowId(String),

    /// Toggle fullscreen mode on the video window. Handled by the main app,
    /// not the engine — but we route it through the same channel so the UI
    /// can request it without needing a reference to the window.
    ToggleFullscreen,

    // ---- Loop / playlist -----------------------------------------------

    /// Set the loop mode for the current file. Off = play once, File = loop
    /// the current file forever, Playlist = loop the entire playlist.
    SetLoopMode(LoopMode),

    /// Skip to the next playlist entry. (mpv `playlist-next`.)
    PlaylistNext,

    /// Skip to the previous playlist entry. (mpv `playlist-prev`.)
    PlaylistPrev,

    /// Move the queue entry at index `from` so that it takes the place of the
    /// entry currently at index `to` (mpv `playlist-move` semantics: the moved
    /// entry is inserted *before* the entry at `to`; `to == playlist.len()`
    /// appends to the end; after `playlist-move i j` with `i < j` the entry
    /// lands at `j - 1`). Indices are 0-based.
    PlaylistMove {
        from: usize,
        to: usize,
    },

    /// Remove the queue entry at `index`. (mpv `playlist-remove`.)
    PlaylistRemove {
        index: usize,
    },

    /// Jump to playing the queue entry at `index`. (mpv `playlist-play-index`.)
    PlaylistPlayIndex {
        index: usize,
    },

    // ---- Speed ---------------------------------------------------------

    /// Set playback speed. mpv range is 0.01..=100.0; we expose 0.25..=4.0
    /// from the UI and pass through.
    SetSpeed(f32),

    // ---- Audio track selection -----------------------------------------

    /// Select an audio track by mpv track id (1-based). Pass `None` to
    /// auto-select. (mpv `aid` property.)
    SetAudioTrack(Option<i64>),

    // ---- Subtitle track selection --------------------------------------

    /// Select a subtitle track by mpv track id (1-based). Pass `None` to
    /// disable subtitles. (mpv `sid` property.)
    SetSubtitleTrack(Option<i64>),

    /// Toggle subtitle visibility on/off. (mpv `sub-visibility` property.)
    /// Useful for hiding subs without losing the selected track.
    ToggleSubVisibility,

    /// Load an external subtitle file (e.g. .srt, .ass) and attach it to the
    /// current file. (mpv `sub-add` command.) Pass the absolute path.
    LoadSubtitleFile {
        path: String,
    },

    // ---- Video rotation / flip ----------------------------------------

    /// Set video rotation in degrees. Must be 0, 90, 180, or 270.
    /// (mpv `video-rotate` property.)
    SetVideoRotate(u16),

    /// Flip the video horizontally (mirror left-right). Toggles mpv's
    /// `vf` filter `hflip`. Pass `true` to enable, `false` to disable.
    SetVideoFlipH(bool),

    /// Flip the video vertically (upside-down). Toggles mpv's `vf` filter
    /// `vflip`. Pass `true` to enable, `false` to disable.
    SetVideoFlipV(bool),

    // ---- Video zoom / pan ----------------------------------------------

    /// Set the video zoom directly, in log2 units (mpv `video-zoom`):
    /// 0 = fit-to-window, 1.0 = 2×, -1.0 = ½×. Clamped to
    /// [`VIDEO_ZOOM_RANGE`].
    SetVideoZoom(f32),

    /// Adjust zoom by a delta in log2 units (menu steps, Ctrl+wheel).
    /// Clamped to [`VIDEO_ZOOM_RANGE`].
    AdjustVideoZoom(f32),

    /// Set the video pan directly, in screen-fraction units (mpv
    /// `video-pan-x` / `video-pan-y`). Positive x = right, positive
    /// y = down. Each axis is clamped to ±[`VIDEO_PAN_LIMIT`].
    SetVideoPan {
        x: f32,
        y: f32,
    },

    /// Pan by deltas in screen-fraction units — the drag-the-video
    /// gesture. Positive dx = right, positive dy = down (window coords).
    AdjustVideoPan {
        dx: f32,
        dy: f32,
    },

    /// Reset zoom and pan to neutral (zoom 0, pan 0,0).
    ResetVideoPanZoom,

    // ---- A/B markers ---------------------------------------------------

    /// Drop marker A at the current playback position (mpv `time-pos`).
    /// Stored locally + mirrored to mpv's `ab-loop-a` for visualisation.
    SetMarkerA,

    /// Drop marker B at the current playback position.
    SetMarkerB,

    /// Clear both A and B markers.
    ClearMarkers,

    /// Toggle A→B loop on/off. When on, mpv will loop between `ab-loop-a` and
    /// `ab-loop-b`. We cache the toggle state so the UI can show it.
    ToggleMarkerLoop,

    /// Export the current markers (A, B, plus file path/duration) to disk.
    /// The engine thread handles the file write so the UI doesn't block.
    /// Format is plain text by default; pass `MarkerExportFormat::Json` for
    /// structured output. The path is chosen by the UI (via rfd save dialog).
    ExportMarkers {
        path: String,
        format: MarkerExportFormat,
    },

    /// Import markers from an exported marker file. The engine thread parses
    /// the file and applies the A/B positions to mpv's `ab-loop-a` /
    /// `ab-loop-b` properties. Format is auto-detected from the file
    /// extension (.txt or .json).
    ImportMarkers {
        path: String,
    },

    /// Export the video segment between A and B markers to a new file. The
    /// main app intercepts the magic dialog string, reads A/B from engine
    /// state, opens a save dialog, then spawns ffmpeg to render the clip.
    /// This command never reaches the engine — it's handled entirely in
    /// the main app.
    ExportABLoopVideo {
        path: String,
    },

    // ---- Random / shuffle ------------------------------------------------

    /// Set the random/shuffle mode. Off disables it; other modes control how
    /// the next random file is selected (same folder, whole tree, step-aware).
    SetRandomMode(RandomMode),

    /// Play a random file according to the current `random_mode` (Standard
    /// when the mode is Off).
    RandomNext,

    /// Move the file at `path` to the desktop Trash, if it is the file playing
    /// now. Playback moves on to the next queue entry first (or stops when
    /// there is none) and the entry leaves the queue. The UI asks for
    /// confirmation before sending this.
    DeleteCurrentFile { path: String },

    // ---- Lifecycle -----------------------------------------------------

    /// Shutdown libmpv and exit the engine thread.
    Shutdown,
}

#[derive(Debug, Clone, Default)]
pub struct LoadOptions {
    /// Replace current playlist entry (default) or append.
    pub mode: LoadModeKind,
    /// Pause immediately after load (don't auto-play).
    pub pause: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[derive(Default)]
pub enum LoadModeKind {
    #[default]
    Replace,
    Append,
    AppendPlay,
}


impl LoadModeKind {
    /// Map to the underlying mpv load mode. Single source of truth: the
    /// table below mirrors the `LoadMode` declaration order 1:1.
    pub fn to_mpv(self) -> LoadMode {
        const TABLE: [(LoadModeKind, LoadMode); 3] = [
            (LoadModeKind::Replace, LoadMode::Replace),
            (LoadModeKind::Append, LoadMode::Append),
            (LoadModeKind::AppendPlay, LoadMode::AppendPlay),
        ];
        TABLE
            .iter()
            .copied()
            .find(|(k, _)| *k == self)
            .map(|(_, v)| v)
            .expect("LoadModeKind is exhaustive over TABLE")
    }
}

/// Loop policy for the current file / playlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum LoopMode {
    /// Play once and stop at EOF (or move to next playlist entry).
    #[default]
    Off,
    /// Repeat the current file indefinitely (mpv `loop-file=inf`).
    File,
    /// Repeat the entire playlist indefinitely (mpv `loop-playlist=inf`).
    Playlist,
}

impl LoopMode {
    /// Cycle to the next loop mode: Off → File → Playlist → Off. Table-driven
    /// so the cycle order lives in exactly one place.
    pub fn cycle(self) -> Self {
        const ORDER: [LoopMode; 3] = [
            LoopMode::Off,
            LoopMode::File,
            LoopMode::Playlist,
        ];
        let idx = ORDER
            .iter()
            .position(|m| *m == self)
            .expect("LoopMode is exhaustive over ORDER");
        ORDER[(idx + 1) % ORDER.len()]
    }

    pub fn label(self) -> &'static str {
        const TABLE: [(LoopMode, &str); 3] = [
            (LoopMode::Off, "Loop: Off"),
            (LoopMode::File, "Loop: File"),
            (LoopMode::Playlist, "Loop: List"),
        ];
        TABLE
            .iter()
            .copied()
            .find(|(m, _)| *m == self)
            .map(|(_, l)| l)
            .expect("LoopMode is exhaustive over TABLE")
    }
}

/// Marker export format. Plain text by default (grep-friendly), JSON for
/// feeding back into another tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerExportFormat {
    /// `A 00:01:23.456\nB 00:02:45.000\n...` — one marker per line.
    Text,
    /// `{ "file": "...", "duration": 180.0, "a": 83.456, "b": 165.0 }`
    Json,
}

impl MarkerExportFormat {
    pub fn extension(self) -> &'static str {
        const TABLE: [(MarkerExportFormat, &str); 2] = [
            (MarkerExportFormat::Text, "txt"),
            (MarkerExportFormat::Json, "json"),
        ];
        TABLE
            .iter()
            .copied()
            .find(|(f, _)| *f == self)
            .map(|(_, e)| e)
            .expect("MarkerExportFormat is exhaustive over TABLE")
    }
}

/// Convenience: build the mpv `loadfile` Command from a `Cmd::LoadFile`.
pub(crate) fn build_loadfile(path: &str, opts: &LoadOptions) -> CoreResult<mpv_bindings::command::Command> {
    let cmd = mpv_bindings::command::Command::loadfile(path, opts.mode.to_mpv())?;
    Ok(cmd)
}

/// Convenience: build the mpv `seek` Command.
pub(crate) fn build_seek(target: f64, mode: SeekMode, flags: SeekFlags) -> CoreResult<mpv_bindings::command::Command> {
    Ok(mpv_bindings::command::Command::seek(target, mode, flags)?)
}

/// Translate "move the entry at `from` so its **final** index is `final_pos`"
/// into the `(from, to)` pair used by `Cmd::PlaylistMove` (mpv's
/// insert-before semantics). `len` is the current queue length; `to` may come
/// out as `len`, which mpv interprets as "append at the end".
///
/// Used by the queue sidebar's type-a-number reordering.
pub fn playlist_move_args_for_final(from: usize, final_pos: usize, len: usize) -> (usize, usize) {
    if final_pos <= from {
        (from, final_pos)
    } else {
        (from, (final_pos + 1).min(len))
    }
}

// ---- Video zoom / pan limits -------------------------------------------

/// Allowed zoom range in log2 units: -1.0 = half size, 2.0 = 4×.
/// mpv itself accepts (much) wider values; this keeps the UI from losing
/// the video off-canvas.
pub const VIDEO_ZOOM_RANGE: (f32, f32) = (-1.0, 2.0);

/// Allowed per-axis pan range, in screen fractions. ±1.0 already moves the
/// video a full window across — beyond that there is nothing to look at.
pub const VIDEO_PAN_LIMIT: f32 = 1.0;

/// Clamp a zoom value (log2 units) into [`VIDEO_ZOOM_RANGE`].
pub fn clamp_video_zoom(v: f32) -> f32 {
    v.clamp(VIDEO_ZOOM_RANGE.0, VIDEO_ZOOM_RANGE.1)
}

/// Pan distance of one Ctrl+arrow press or menu step, in screen fractions.
pub const VIDEO_PAN_STEP: f32 = 0.05;

/// Clamp a pan axis value into ±[`VIDEO_PAN_LIMIT`].
pub fn clamp_video_pan(v: f32) -> f32 {
    v.clamp(-VIDEO_PAN_LIMIT, VIDEO_PAN_LIMIT)
}

#[cfg(test)]
mod playlist_move_tests {
    use super::playlist_move_args_for_final as args;

    #[test]
    fn moving_up_inserts_before_target() {
        // Entry 4 → final index 1: takes the place of the entry at 1.
        assert_eq!(args(4, 1, 6), (4, 1));
    }

    #[test]
    fn moving_down_lands_after_target() {
        // Entry 1 → final index 3 must insert before the entry currently at 4.
        assert_eq!(args(1, 3, 6), (1, 4));
    }

    #[test]
    fn move_to_end_clamps_to_len() {
        // Entry 0 → final index 5 of 6 = last slot; insert-before 6 == append.
        assert_eq!(args(0, 5, 6), (0, 6));
        // Even an out-of-range request clamps instead of overflowing.
        assert_eq!(args(0, 99, 6), (0, 6));
    }

    #[test]
    fn same_position_is_noop() {
        assert_eq!(args(2, 2, 6), (2, 2));
    }
}

#[cfg(test)]
mod zoom_pan_tests {
    use super::{clamp_video_pan, clamp_video_zoom, VIDEO_PAN_LIMIT, VIDEO_ZOOM_RANGE};

    #[test]
    fn zoom_clamps_to_range() {
        assert_eq!(clamp_video_zoom(5.0), VIDEO_ZOOM_RANGE.1);
        assert_eq!(clamp_video_zoom(-9.0), VIDEO_ZOOM_RANGE.0);
        assert_eq!(clamp_video_zoom(0.5), 0.5);
        // -1.0 log2 = half size, 2.0 log2 = 4x — both reachable exactly.
        assert_eq!(clamp_video_zoom(-1.0), -1.0);
        assert_eq!(clamp_video_zoom(2.0), 2.0);
    }

    #[test]
    fn pan_clamps_symmetric() {
        assert_eq!(clamp_video_pan(3.0), VIDEO_PAN_LIMIT);
        assert_eq!(clamp_video_pan(-3.0), -VIDEO_PAN_LIMIT);
        assert_eq!(clamp_video_pan(0.25), 0.25);
        assert_eq!(clamp_video_pan(0.0), 0.0);
    }

    #[test]
    fn speed_steps_reach_25x_and_stay_on_the_grid() {
        use super::{speed_step, SPEED_MAX, SPEED_MIN};
        assert_eq!(speed_step(1.0, true), 1.25);
        assert_eq!(speed_step(3.75, true), 4.0);
        assert_eq!(speed_step(4.0, true), 5.0);
        assert_eq!(speed_step(4.0, false), 3.75);
        assert_eq!(speed_step(10.0, true), 12.5);
        assert_eq!(speed_step(12.5, false), 10.0);
        assert_eq!(speed_step(1.1, true), 1.25);
        assert_eq!(speed_step(SPEED_MAX, true), SPEED_MAX);
        assert_eq!(speed_step(SPEED_MIN, false), SPEED_MIN);
        let mut s = 1.0;
        let mut presses = 0;
        while s < SPEED_MAX {
            s = speed_step(s, true);
            presses += 1;
        }
        assert_eq!(s, 25.0);
        assert!(presses < 30, "1x to 25x takes {presses} notches");
    }

    #[test]
    fn random_cycle_starts_with_standard_and_visits_every_mode() {
        use super::RandomMode;
        assert_eq!(RandomMode::Off.cycle(), RandomMode::Standard);
        let mut m = RandomMode::Off;
        let mut seen = Vec::new();
        for _ in 0..5 {
            m = m.cycle();
            seen.push(m);
        }
        assert_eq!(seen.last(), Some(&RandomMode::Off));
        assert_eq!(seen.len(), RandomMode::all().count());
    }
}
