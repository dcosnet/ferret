# Changelog — ferret

Earlier releases are summarized under "Roadmap → Done" in README.md.

## [1.4.0] - 2026-12-19

### Added
- Delete the playing file: trash button in the control bar and the `Del`
  key. Asks first, moves the file to the desktop Trash, removes its queue
  entries and plays the next entry.
- Random mode **Standard**, the first step of the shuffle button: shuffles
  the queue with mpv's own shuffle (turning it off restores the order); with
  one file queued it picks from that file's folder.
- **A-B Loop** menu to the right of Playback, holding the loop toggle, the
  marker positions, Set A / Set B / Clear, Export A-B Clip, Save Markers
  (.txt / .json) and Load Markers. The Playback menu loses those entries.
- Speed up to 25×: log-scale slider, mouse wheel over the slider, and steps
  of 0.25× up to 4×, 1× up to 10×, 2.5× up to 25× (wheel, `-`/`=`, menu).
  Playback → Speed → Normal Speed 1×.
- Pan with Ctrl+arrow keys and with ◀ ▶ ▲ ▼ steps in Video → Zoom / Pan.

### Fixed
- Pan by dragging the video, Ctrl+wheel zoom, and showing the bars on mouse
  movement over the video: libmpv's child window took every pointer event
  (`input-cursor` is now off).
- Random modes: Whole Tree and Step-Aware keep the folder chosen as the root
  instead of shrinking to the subfolder of the last pick; no file repeats
  until every candidate played; the current file is never picked; the folder
  modes play at end of file and on Next (they only acted on `R`); Random Next
  keeps the queue instead of replacing it; Step-Aware reaches folders at any
  depth; hidden and symlinked folders are skipped.
- A-B loop: the loop toggle shows the real state (mpv looped as soon as both
  markers existed); turning the loop off keeps the markers; a marker set past
  its partner swaps with it; markers on the same spot are refused; a new file
  starts without the previous file's loop; turning the loop on outside A..B
  jumps to A.
- Speed: a click on the slider applies; the label follows keyboard and menu
  changes after a preset was clicked.
- Audio track selection kept when mpv reports `aid` as `auto`.
- Open menus drew a black box over the video beside the dropdown.
- Wheel events reach the overlay UI (lists and sliders scroll).

### Changed
- `rust-version` 1.80 (the code needs `LazyLock`), inherited by every crate;
  unused dependencies removed (`libc`, `tracing`, `cc` from mpv-bindings;
  `anyhow`, `serde_json` from player-core; `crossbeam-utils`).
- New dependency: `trash` 5 (FreeDesktop Trash).
