//! File picking for the folder-based random modes (Same Folder, Whole Tree,
//! Step-Aware), and for Standard when there is no queue to shuffle.
//!
//! The picker remembers, per session:
//!   - the **root** of the tree being shuffled, fixed when the mode is chosen,
//!     so a pick inside a subfolder does not shrink the tree to that subfolder;
//!   - the files **already played**, so nothing repeats until every candidate
//!     has had its turn (then the round starts over).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use rand::seq::SliceRandom;
use rand::Rng;

use crate::cmd::RandomMode;

/// File extensions treated as playable media.
const MEDIA_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "mp3", "flac", "wav", "ogg", "opus",
    "m4a", "aac", "wma", "m2ts", "ts", "3gp", "f4v", "ogv", "weba", "m4v", "mpg", "mpeg",
];

/// Deepest folder level scanned below the root. Bounds the walk on huge or
/// looping trees.
const MAX_DEPTH: usize = 16;

pub fn is_media_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| MEDIA_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

/// Media files directly in `dir`, sorted (sorting keeps picks reproducible
/// under a seeded RNG in tests).
fn media_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && is_media_file(p))
        .collect();
    files.sort();
    files
}

/// Every folder under `root` (inclusive) that holds media, each with its
/// files. Symlinked and hidden folders are skipped: symlinks can loop, and
/// hidden folders are caches and thumbnails, not a library.
fn media_folders(root: &Path) -> Vec<(PathBuf, Vec<PathBuf>)> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let files = media_in(&dir);
        if !files.is_empty() {
            out.push((dir.clone(), files));
        }
        if depth >= MAX_DEPTH {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        let mut subdirs: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
            .map(|e| e.path())
            .collect();
        subdirs.sort();
        stack.extend(subdirs.into_iter().rev().map(|d| (d, depth + 1)));
    }
    out
}

/// Folder a file path belongs to (the path itself when it is a folder).
fn folder_of(path: &Path) -> Option<PathBuf> {
    if path.is_dir() {
        return Some(path.to_path_buf());
    }
    path.parent().filter(|d| !d.as_os_str().is_empty()).map(Path::to_path_buf)
}

#[derive(Debug, Default)]
pub struct RandomPicker {
    root: Option<PathBuf>,
    played: HashSet<PathBuf>,
}

impl RandomPicker {
    /// Start over: forget the root and the played set. Called when the mode
    /// changes.
    pub fn reset(&mut self) {
        self.root = None;
        self.played.clear();
    }

    /// Record a file as played (it started, whoever picked it).
    pub fn mark_played(&mut self, path: &Path) {
        self.played.insert(path.to_path_buf());
    }

    /// Root for the tree modes: fixed at the current file's folder the first
    /// time, moved only when playback leaves the tree (the user opened a file
    /// elsewhere).
    fn tree_root(&mut self, current: &Path) -> Option<PathBuf> {
        let folder = folder_of(current)?;
        match &self.root {
            Some(root) if folder.starts_with(root) => Some(root.clone()),
            _ => {
                self.root = Some(folder.clone());
                self.played.clear();
                Some(folder)
            }
        }
    }

    /// Candidate groups for `mode`: one group per folder for Step-Aware, a
    /// single group otherwise.
    fn groups(&mut self, current: &Path, mode: RandomMode) -> Vec<Vec<PathBuf>> {
        match mode {
            RandomMode::Off => Vec::new(),
            RandomMode::Standard | RandomMode::SameFolder => {
                folder_of(current).map(|d| vec![media_in(&d)]).unwrap_or_default()
            }
            RandomMode::WholeTree => self
                .tree_root(current)
                .map(|root| vec![media_folders(&root).into_iter().flat_map(|(_, f)| f).collect()])
                .unwrap_or_default(),
            RandomMode::StepAware => self
                .tree_root(current)
                .map(|root| media_folders(&root).into_iter().map(|(_, f)| f).collect())
                .unwrap_or_default(),
        }
    }

    /// Pick the next file for `mode`, never the current one and never one
    /// already played this round. When every candidate has played, a new
    /// round starts. None when there is nothing else to play.
    pub fn pick(&mut self, current: &Path, mode: RandomMode, rng: &mut impl Rng) -> Option<PathBuf> {
        // Groups first: choosing a new tree root clears the played set.
        let groups = self.groups(current, mode);
        self.played.insert(current.to_path_buf());
        let fresh = |played: &HashSet<PathBuf>| -> Vec<Vec<PathBuf>> {
            groups
                .iter()
                .map(|g| g.iter().filter(|p| !played.contains(*p)).cloned().collect::<Vec<_>>())
                .filter(|g| !g.is_empty())
                .collect()
        };
        let mut open = fresh(&self.played);
        if open.is_empty() {
            // Round finished: everything but the current file is eligible again.
            self.played.clear();
            self.played.insert(current.to_path_buf());
            open = fresh(&self.played);
        }
        // Step-Aware: a uniform folder first, then a uniform file in it.
        // The other modes have one group, so this is a plain uniform pick.
        let pick = open.choose(rng)?.choose(rng)?.clone();
        self.played.insert(pick.clone());
        Some(pick)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::SeedableRng;
    use std::fs;

    /// root/{a,b,c}.mkv, root/sub/d.mkv, root/sub/deep/e.mkv, root/.cache/x.mkv
    fn tree() -> PathBuf {
        let root = std::env::temp_dir().join(format!("ferret-random-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("sub/deep")).unwrap();
        fs::create_dir_all(root.join(".cache")).unwrap();
        for f in ["a.mkv", "b.mkv", "c.mkv", "notes.txt", "sub/d.mkv", "sub/deep/e.mkv", ".cache/x.mkv"] {
            fs::write(root.join(f), b"x").unwrap();
        }
        root
    }

    fn names(paths: &HashSet<PathBuf>) -> Vec<String> {
        let mut v: Vec<String> = paths
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn same_folder_plays_every_sibling_once_before_repeating() {
        let root = tree();
        let mut picker = RandomPicker::default();
        let mut rng = StdRng::seed_from_u64(1);
        let current = root.join("a.mkv");
        let first: HashSet<PathBuf> = (0..2)
            .map(|_| picker.pick(&current, RandomMode::SameFolder, &mut rng).unwrap())
            .collect();
        assert_eq!(names(&first), ["b.mkv", "c.mkv"]);
        // Round over: picks continue, still never the current file.
        let again = picker.pick(&current, RandomMode::SameFolder, &mut rng).unwrap();
        assert_ne!(again, current);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn whole_tree_keeps_its_root_after_a_pick_lands_in_a_subfolder() {
        let root = tree();
        let mut picker = RandomPicker::default();
        let mut rng = StdRng::seed_from_u64(7);
        let mut current = root.join("a.mkv");
        let mut seen = HashSet::new();
        for _ in 0..4 {
            current = picker.pick(&current, RandomMode::WholeTree, &mut rng).unwrap();
            seen.insert(current.clone());
        }
        // All five files of the tree, hidden folder and non-media excluded.
        seen.insert(root.join("a.mkv"));
        assert_eq!(names(&seen), ["a.mkv", "b.mkv", "c.mkv", "d.mkv", "e.mkv"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn step_aware_reaches_nested_folders() {
        let root = tree();
        let mut rng = StdRng::seed_from_u64(3);
        let mut hit_deep = false;
        for _ in 0..40 {
            let mut picker = RandomPicker::default();
            let pick = picker.pick(&root.join("a.mkv"), RandomMode::StepAware, &mut rng).unwrap();
            hit_deep |= pick.ends_with("sub/deep/e.mkv");
        }
        assert!(hit_deep, "a folder two levels down must be a candidate");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn nothing_to_pick_in_a_folder_with_one_file() {
        let root = tree();
        let mut picker = RandomPicker::default();
        let mut rng = StdRng::seed_from_u64(5);
        let only = root.join("sub/deep/e.mkv");
        assert_eq!(picker.pick(&only, RandomMode::SameFolder, &mut rng), None);
        fs::remove_dir_all(root).unwrap();
    }
}
