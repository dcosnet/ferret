//! Integration test: with default options, audio track selection must prefer
//! English over the container's default-flagged track.
//!
//! Generates (via ffmpeg, when available) a short MKV with a Japanese audio
//! track flagged `default` and an English track flagged nothing, loads it in
//! a real headless libmpv engine, and asserts the English track is selected.
//! Skips passively when ffmpeg is missing.

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use crossbeam_channel::RecvTimeoutError;

use player_core::event::EngineEvent;
use player_core::{Cmd, EngineOptions, LoadOptions, PlayerEngine};

fn make_multilang_media() -> Option<PathBuf> {
    let ffmpeg = which_ffmpeg()?;
    let out = std::env::temp_dir().join(format!("ferret-alang-test-{}.mkv", std::process::id()));
    let status = Command::new(ffmpeg)
        .args([
            "-y", "-hide_banner", "-loglevel", "error",
            "-f", "lavfi", "-i", "sine=frequency=440:duration=6",
            "-f", "lavfi", "-i", "sine=frequency=880:duration=6",
            "-f", "lavfi", "-i", "testsrc=duration=6:size=160x120:rate=5",
            "-map", "2:v", "-map", "0:a", "-map", "1:a",
            "-metadata:s:a:0", "language=jpn",
            "-metadata:s:a:1", "language=eng",
            "-disposition:a:0", "default",
            "-disposition:a:1", "0",
            "-c:v", "libx264", "-preset", "ultrafast",
            "-c:a", "aac",
            "-shortest",
        ])
        .arg(&out)
        .status()
        .ok()?;
    if status.success() { Some(out) } else { None }
}

fn which_ffmpeg() -> Option<String> {
    for candidate in ["/usr/bin/ffmpeg", "/usr/local/bin/ffmpeg"] {
        if PathBuf::from(candidate).exists() {
            return Some(candidate.to_string());
        }
    }
    let from_path = std::env::var_os("PATH")
        .and_then(|p| std::ffi::OsString::into_string(p).ok())
        .and_then(|paths| {
            paths
                .split(':')
                .map(|d| format!("{d}/ffmpeg"))
                .find(|f| PathBuf::from(f).exists())
        });
    from_path
}

#[test]
fn audio_defaults_to_english_over_container_default() {
    let Some(media) = make_multilang_media() else {
        eprintln!("skipping: ffmpeg not available to build test media");
        return;
    };

    // Headless: no video window, silent audio — only track selection matters.
    let opts = EngineOptions {
        vo: "null".into(),
        initial_volume: 0.0,
        ..EngineOptions::default()
    };

    let mut engine = PlayerEngine::new(opts).expect("engine init");
    engine.start().expect("engine thread start");
    let rx = engine.take_event_receiver().expect("event receiver");

    engine
        .send(Cmd::LoadFile {
            path: media.to_string_lossy().into_owned(),
            options: LoadOptions { mode: Default::default(), pause: true },
        })
        .expect("send load");

    // Wait for the file to come up.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if Instant::now() > deadline {
            panic!("timed out waiting for FileLoaded");
        }
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(EngineEvent::FileLoaded { .. }) => break,
            Ok(EngineEvent::Error { message }) => panic!("engine error: {message}"),
            Ok(EngineEvent::Shutdown) => panic!("engine shut down unexpectedly"),
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => panic!("engine channel closed"),
        }
    }

    // Wait for the track list mirror to populate (refresh happens right
    // after FileLoaded; give the engine thread a moment).
    let deadline = Instant::now() + Duration::from_secs(10);
    let selected = loop {
        let s = engine.state();
        if let (true, Some(id)) = (s.audio_tracks.len() >= 2, s.current_audio_track) {
            break s.audio_tracks.iter().find(|t| t.id == id).cloned();
        }
        if Instant::now() > deadline {
            panic!("timed out waiting for audio tracks (got {:?})", s.audio_tracks);
        }
        std::thread::sleep(Duration::from_millis(100));
    };

    let track = selected.expect("a selected audio track");
    assert_eq!(
        track.lang.as_deref(),
        Some("eng"),
        "expected English audio by default, got {:?} (tracks: {:?})",
        track.lang,
        engine.state().audio_tracks
    );

    let _ = engine.send(Cmd::Shutdown);
    let _ = std::fs::remove_file(&media);
}
