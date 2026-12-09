//! Mirrors the untouched server into the work copy, with the woven files swapped in.
//!
//! Only files whose content changed are written, so cargo rebuilds only what changed. A small
//! state file remembers each mirrored file's size and modification time, so unchanged server
//! files aren't even read on the next run.

use anyhow::Result;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;
use walkdir::{DirEntry, WalkDir};

/// Files the weaver added to the work copy (not in the server), so the next run can remove the
/// ones no longer wanted without touching files the build itself creates (downloaded data, ...).
const ADDED_LIST: &str = ".weld-added";
/// Size and modification time of each server file as last mirrored.
const STATE: &str = ".weld-state";

pub struct Synced {
    pub written: usize,
    pub skipped: usize,
}

fn stamp(entry: &DirEntry) -> Option<String> {
    let meta = entry.metadata().ok()?;
    let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos();
    Some(format!("{}:{modified}", meta.len()))
}

/// Mirrors `upstream` into `work` (skipping `.git` and `target`) with `overrides` swapped in.
/// With `full`, every file is compared again, as on a first run.
pub fn sync_tree(upstream: &Path, work: &Path, overrides: &BTreeMap<PathBuf, String>, full: bool) -> Result<Synced> {
    let skip = |e: &DirEntry| e.depth() == 1 && matches!(e.file_name().to_str(), Some(".git" | "target"));
    let old_state: HashMap<String, String> = if full {
        HashMap::new()
    } else {
        fs::read_to_string(work.join(STATE))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    };
    let mut state = Vec::new();
    let mut wanted = HashSet::new();
    let mut synced = Synced { written: 0, skipped: 0 };
    let mut write_if_changed = |rel: &Path, bytes: &[u8]| -> Result<()> {
        let dest = work.join(rel);
        if fs::read(&dest).ok().as_deref() != Some(bytes) {
            fs::create_dir_all(dest.parent().unwrap())?;
            fs::write(&dest, bytes)?;
            synced.written += 1;
        }
        Ok(())
    };

    for entry in WalkDir::new(upstream).into_iter().filter_entry(|e| !skip(e)) {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry.path().strip_prefix(upstream)?.to_path_buf();
        let key = rel.to_string_lossy().replace('\\', "/");
        match overrides.get(&rel) {
            Some(text) => write_if_changed(&rel, text.as_bytes())?,
            None => {
                let stamp = stamp(&entry);
                if stamp.is_some() && old_state.get(&key) == stamp.as_ref() && work.join(&rel).exists() {
                    synced.skipped += 1;
                } else {
                    write_if_changed(&rel, &fs::read(entry.path())?)?;
                }
                if let Some(stamp) = stamp {
                    state.push(format!("{key}\t{stamp}"));
                }
            }
        }
        wanted.insert(rel);
    }
    let mut added = Vec::new();
    for (rel, text) in overrides {
        if !wanted.contains(rel) {
            write_if_changed(rel, text.as_bytes())?;
            added.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    // Remove files an earlier run added that no mod provides any more (`.weave-added` is the
    // proof of concept's name for the list).
    for list in [".weave-added", ADDED_LIST] {
        let list = work.join(list);
        for old in fs::read_to_string(&list).unwrap_or_default().lines() {
            if !added.iter().any(|a| a == old) {
                let _ = fs::remove_file(work.join(old));
            }
        }
    }
    let _ = fs::remove_file(work.join(".weave-added"));
    fs::write(work.join(ADDED_LIST), added.join("\n"))?;
    fs::write(work.join(STATE), state.join("\n"))?;
    Ok(synced)
}
