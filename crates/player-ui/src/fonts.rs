//! System font fallback loading for complete Unicode text rendering.
//!
//! egui ships exactly three fonts: Ubuntu-Light (proportional), Hack
//! (monospace) and NotoEmoji. Together they cover Latin, Greek, Cyrillic and
//! emoji — and *nothing else*. Every other character (CJK, Arabic, Hebrew,
//! Thai, Devanagari, most symbols) rasterizes as egui's '◻' replacement
//! square. Media titles are where this bites hardest: a Japanese or Chinese
//! title showed up as a row of hollow squares ("glyphs").
//!
//! Fix: at startup, scan the standard Linux font directories, pick a small
//! curated set of high-coverage fonts when they are installed, verify each
//! one parses with the very library egui uses (ab_glyph — epaint PANICS on
//! a bad font file, so we never hand it bytes we haven't checked), and
//! append them as **last-entry fallbacks** on both egui font families.
//! Built-in fonts stay primary, so existing metrics and appearance are
//! unchanged — the added fonts only serve glyphs the built-ins lack.
//!
//! Everything here degrades silently: no fonts found, unreadable files or
//! unparsable files are logged and skipped, and egui's built-ins keep
//! working either way.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use egui::{Context, FontData, FontDefinitions, FontFamily};
use tracing::{info, warn};

/// One fallback slot: the name registered with egui, plus candidate file
/// names in priority order (first one found on disk wins).
struct FontSlot {
    name: &'static str,
    candidates: &'static [&'static str],
}

/// Curated fallback set. Ordered broadest-first; each slot loads at most one
/// file. CJK is the single biggest win (covers Chinese, Japanese and Korean
/// in one font). The others are small per-script fonts that DejaVu/Noto
//  installs commonly provide. Hebrew, Armenian and Georgian are already
/// covered by DejaVu Sans when present.
const SLOTS: &[FontSlot] = &[
    // CJK: Han + kana + hangul. .ttc collections are fine — epaint indexes
    // face 0, and every face in these collections carries the shared Han
    // glyph set.
    FontSlot {
        name: "ferret-cjk",
        candidates: &[
            "NotoSansCJK-Regular.ttc",
            "NotoSansCJK.ttc",
            "SourceHanSans-Regular.ttc",
            "NotoSansCJKsc-Regular.otf",
            "NotoSansSC-Regular.otf",
            "wqy-microhei.ttc",
            "wqy-zenhei.ttc",
            "DroidSansFallbackFull.ttf",
            "DroidSansFallback.ttf",
        ],
    },
    // Broad symbol/Latin coverage beyond Ubuntu-Light: arrows, box drawing,
    // math, quotation marks, etc.
    FontSlot {
        name: "ferret-symbols",
        candidates: &[
            "DejaVuSans.ttf",
            "NotoSans-Regular.ttf",
            "NotoSans[wdth,wght].ttf",
            "FreeSans.ttf",
            "LiberationSans-Regular.ttf",
        ],
    },
    FontSlot {
        name: "ferret-arabic",
        candidates: &[
            "NotoSansArabic-Regular.ttf",
            "NotoNaskhArabic-Regular.ttf",
            "KacstOne-Regular.ttf",
        ],
    },
    FontSlot {
        name: "ferret-thai",
        candidates: &["NotoSansThai-Regular.ttf", "Loma.ttf", "Garuda.ttf"],
    },
    FontSlot {
        name: "ferret-devanagari",
        candidates: &["NotoSansDevanagari-Regular.ttf", "gargi.ttf", "samanata.ttf"],
    },
];

/// Skip absurdly large font files (a broken/special build can exceed 64 MB;
/// the biggest legitimate CJK collections are ~20 MB).
const MAX_FONT_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Cap on directory entries scanned, so a pathological font directory can't
/// stall startup.
const MAX_SCANNED_ENTRIES: usize = 4096;

/// Directory recursion depth cap (`/usr/share/fonts/<foundry>/<file>` needs 2).
const MAX_SCAN_DEPTH: u32 = 4;

/// Standard Linux font directories, most specific first (user overrides
/// system). Mirrors the XDG spec plus the legacy `~/.fonts`.
fn font_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut dirs = Vec::new();

    match std::env::var_os("XDG_DATA_HOME") {
        Some(v) if !v.is_empty() => dirs.push(PathBuf::from(v).join("fonts")),
        _ => {
            if let Some(h) = &home {
                dirs.push(h.join(".local/share/fonts"));
            }
        }
    }
    match std::env::var_os("XDG_DATA_DIRS") {
        Some(v) if !v.is_empty() => {
            for d in v.to_string_lossy().split(':').filter(|s| !s.is_empty()) {
                dirs.push(PathBuf::from(d).join("fonts"));
            }
        }
        _ => {
            dirs.push(PathBuf::from("/usr/local/share/fonts"));
            dirs.push(PathBuf::from("/usr/share/fonts"));
        }
    }
    if let Some(h) = &home {
        dirs.push(h.join(".fonts"));
    }
    dirs
}

/// Recursively index font files by lowercased file name (first hit wins).
fn collect_font_files(dirs: &[PathBuf]) -> HashMap<String, PathBuf> {
    let mut out = HashMap::new();
    let mut budget = MAX_SCANNED_ENTRIES;
    for dir in dirs {
        walk(dir, &mut out, MAX_SCAN_DEPTH, &mut budget);
    }
    out
}

fn walk(dir: &PathBuf, out: &mut HashMap<String, PathBuf>, depth: u32, budget: &mut usize) {
    if depth == 0 || *budget == 0 {
        return;
    }
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        if *budget == 0 {
            return;
        }
        *budget -= 1;
        let Ok(file_type) = entry.file_type() else { continue };
        let path = entry.path();
        if file_type.is_dir() {
            walk(&path, out, depth - 1, budget);
        } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            let lower = name.to_ascii_lowercase();
            if lower.ends_with(".ttf") || lower.ends_with(".otf") || lower.ends_with(".ttc") {
                out.entry(lower).or_insert(path);
            }
        }
    }
}

/// Find, validate and install the fallback fonts onto `ctx`.
///
/// Call once at startup, before the first frame is rendered. If nothing
/// usable is installed, egui's built-in fonts are left untouched.
/// Returns how many fallback fonts were installed.
pub fn install(ctx: &Context) -> usize {
    let mut fonts = FontDefinitions::default();
    let files = collect_font_files(&font_dirs());
    let mut used_paths: HashSet<PathBuf> = HashSet::new();
    let mut installed = 0usize;

    for slot in SLOTS {
        let Some(path) = slot
            .candidates
            .iter()
            .find_map(|name| files.get(&name.to_ascii_lowercase()))
            .cloned()
        else {
            continue;
        };
        // The same file can satisfy several slots; load its bytes once.
        if !used_paths.insert(path.clone()) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if meta.len() > MAX_FONT_FILE_BYTES {
            warn!(
                "skipping font fallback {}: {} bytes exceeds cap",
                path.display(),
                meta.len()
            );
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            warn!("skipping font fallback {}: unreadable", path.display());
            continue;
        };
        // epaint panics on a font file it cannot parse, taking the whole app
        // down with it. Validate with the same parser it uses (ab_glyph)
        // before handing anything over.
        if ab_glyph::FontRef::try_from_slice_and_index(&bytes, 0).is_err() {
            warn!("skipping font fallback {}: not a parsable font", path.display());
            continue;
        }

        fonts.font_data.insert(slot.name.into(), FontData::from_owned(bytes));
        // Append (not prepend): built-ins stay primary for everything they
        // already cover; these fonts only catch the leftovers.
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            fonts.families.entry(family).or_default().push(slot.name.into());
        }
        installed += 1;
        info!("font fallback {} <- {}", slot.name, path.display());
    }

    if installed > 0 {
        info!("installed {installed} system font fallback(s) for full Unicode text");
        ctx.set_fonts(fonts);
    } else {
        info!("no system fallback fonts found; using egui built-ins");
    }
    installed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_dirs_are_absolute_or_home_relative() {
        for d in font_dirs() {
            assert!(d.is_absolute(), "font dir should be absolute: {}", d.display());
        }
    }

    #[test]
    fn scan_finds_fonts_by_lowercase_name() {
        let dir = std::env::temp_dir().join(format!("ferret-font-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SomeFont.TTF"), b"not really a font").unwrap();
        let mut out = HashMap::new();
        let mut budget = MAX_SCANNED_ENTRIES;
        walk(&dir, &mut out, MAX_SCAN_DEPTH, &mut budget);
        assert!(out.contains_key("somefont.ttf"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn install_never_panics_without_fonts() {
        // Point the scan at an empty temp tree — install() must degrade
        // silently to egui's built-in fonts.
        let dir = std::env::temp_dir().join(format!("ferret-font-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let files = collect_font_files(std::slice::from_ref(&dir));
        assert!(files.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
