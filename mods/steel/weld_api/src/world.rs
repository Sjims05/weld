//! Operator tools for saves (design, cross-cutting §3, "the way out"): a chunk the load path keeps on
//! disk stays unloaded until someone acts, so these find such chunks and remove one when the operator
//! decides to.
//!
//! They run inside the woven server program, so they read saves with the same registry, mods and
//! chunk format as the server. `weld steel world ...` starts it with `--weld-world`; a `head` hook on
//! SteelMC's `steel_main` runs the tool and exits before any config or world loads.
//!
//! ```text
//! weld steel world check <saves folder>                        list every chunk that wouldn't load
//! weld steel world discard-chunk <world folder> <x> <z>        back up its region file, then delete the chunk
//! weld steel world content <file>                              write the modded blocks and items for Weld Client
//! ```
//!
//! Stop the server first: these read and write region files directly.

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Weak;

use steel_registry::{REGISTRY, RegistryExt as _};
use steel_utils::{ChunkPos, Identifier};

use crate::bootstrap::init_globals;
use crate::chunk_saver::{
    CHUNK_TABLE_SIZE, ChunkEntry, ChunkStorage, FILE_HEADER_SIZE, PersistentChunk, REGION_MAGIC, REGION_SIZE,
    RegionHeader, SECTOR_SIZE,
};

/// What `check` found wrong with one chunk.
#[derive(Debug, PartialEq, Eq)]
pub enum Finding {
    /// It names content this server doesn't have: the server leaves it on disk, unloaded.
    Unknown(String),
    /// It's damaged: the server deletes it and generates it again.
    Damaged(String),
}

/// Hook (`head` on SteelMC's `steel_main`): runs a tool and exits when the program was started with
/// `--weld-world`; otherwise the server starts as usual.
pub fn run_tool<R>() -> Option<R> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let at = args.iter().position(|a| a == "--weld-world")?;
    let code = match tool(&args[at + 1..]) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("weld world: {e}");
            2
        }
    };
    std::process::exit(code)
}

fn tool(args: &[String]) -> io::Result<i32> {
    let usage = || {
        io::Error::other("usage: check <saves folder> | discard-chunk <world folder> <x> <z> | content <file>")
    };
    match args {
        [cmd, saves] if cmd == "check" => {
            init_globals();
            let (checked, found) = check_saves(Path::new(saves))?;
            print!("{}", report(checked, &found));
            Ok(i32::from(!found.is_empty()))
        }
        [cmd, world, x, z] if cmd == "discard-chunk" => {
            let parse = |s: &String| s.parse::<i32>().map_err(|_| usage());
            let pos = ChunkPos::new(parse(x)?, parse(z)?);
            let backup = discard_chunk(Path::new(world), pos)?;
            println!(
                "Deleted chunk ({}, {}); it will be generated again. The region file was backed up to {}",
                pos.0.x,
                pos.0.y,
                backup.display()
            );
            Ok(0)
        }
        [cmd, file] if cmd == "content" => {
            init_globals();
            let registered = super::registered().ok_or_else(|| io::Error::other("the registry wasn't built"))?;
            fs::write(file, content_json(registered))?;
            println!("Wrote {} modded block(s) and item(s) to {file}", registered.client.len());
            Ok(0)
        }
        _ => Err(usage()),
    }
}

/// The content list Weld Client reads (design, phase2 §3): every modded block and item in registration
/// order, so the client registers them in the same order and gets the same ids, plus vanilla's counts,
/// so a client on another game version can tell its ids would differ.
#[must_use]
pub fn content_json(registered: &super::Registered) -> String {
    fn text(s: &str) -> String {
        let mut out = String::from('"');
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                c if (c as u32) < 0x20 => {
                    let _ = write!(out, "\\u{:04x}", c as u32);
                }
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }
    let mut out = String::new();
    let _ = writeln!(out, "{{");
    let _ = writeln!(out, "  \"minecraft\": {},", text(steel_utils::MC_VERSION));
    let _ = writeln!(out, "  \"vanilla_blocks\": {},", registered.vanilla_blocks);
    let _ = writeln!(out, "  \"vanilla_states\": {},", registered.vanilla_states);
    let _ = writeln!(out, "  \"vanilla_items\": {},", registered.vanilla_items);
    let _ = writeln!(out, "  \"entries\": [");
    for (i, e) in registered.client.iter().enumerate() {
        let kind = match e.kind {
            super::Kind::Block => "block",
            super::Kind::Item if e.block_item => "block_item",
            super::Kind::Item => "item",
        };
        let comma = if i + 1 < registered.client.len() { "," } else { "" };
        let _ = writeln!(
            out,
            "    {{ \"kind\": \"{kind}\", \"id\": {}, \"copy_of\": {}, \"looks_like\": {}, \"name\": {} }}{comma}",
            text(&e.id.to_string()),
            text(&e.copy_of.to_string()),
            text(&e.looks_like.to_string()),
            text(&e.name)
        );
    }
    let _ = writeln!(out, "  ]");
    let _ = writeln!(out, "}}");
    out
}

/// The report `check` prints: one line per chunk, then a summary.
#[must_use]
pub fn report(checked: usize, found: &[(PathBuf, ChunkPos, Finding)]) -> String {
    let mut out = String::new();
    for (world, pos, finding) in found {
        let (what, detail) = match finding {
            Finding::Unknown(d) => ("won't load (unknown content)", d),
            Finding::Damaged(d) => ("damaged (would be generated again)", d),
        };
        let _ = writeln!(out, "{}: chunk ({}, {}) {what}: {detail}", world.display(), pos.0.x, pos.0.y);
    }
    let unknown = found.iter().filter(|f| matches!(f.2, Finding::Unknown(_))).count();
    if found.is_empty() {
        let _ = writeln!(out, "Checked {checked} chunk(s): all of them load.");
    } else {
        let _ = writeln!(
            out,
            "Checked {checked} chunk(s): {unknown} won't load, {} damaged. For one that won't load: re-add \
             the missing mod, or `weld steel world discard-chunk <world folder> <x> <z>`.",
            found.len() - unknown
        );
    }
    out
}

/// Checks every world under a saves folder (`<saves>/<domain>/worlds/<name>/region`).
/// Returns how many chunks were checked, and what was found.
pub fn check_saves(saves: &Path) -> io::Result<(usize, Vec<(PathBuf, ChunkPos, Finding)>)> {
    let mut found = Vec::new();
    let mut checked = 0;
    for domain in sorted_dirs(saves)? {
        let worlds = domain.join("worlds");
        if !worlds.is_dir() {
            continue;
        }
        for world in sorted_dirs(&worlds)? {
            let key = Identifier::new(file_name(&domain), file_name(&world));
            let min_y = REGISTRY.dimension_types.by_key(&key).map_or(0, |d| d.min_y);
            let (count, findings) = check_world(&world, min_y)?;
            checked += count;
            for (pos, finding) in findings {
                found.push((world.clone(), pos, finding));
            }
        }
    }
    Ok((checked, found))
}

/// Checks one world's region files. `min_y` is the world's bottom (its height comes from each chunk).
/// Returns how many chunks were checked, and what was found.
pub fn check_world(world: &Path, min_y: i32) -> io::Result<(usize, Vec<(ChunkPos, Finding)>)> {
    let mut found = Vec::new();
    let mut checked = 0;
    let region_dir = world.join("region");
    if !region_dir.is_dir() {
        return Ok((0, found));
    }
    let mut files: Vec<PathBuf> = fs::read_dir(&region_dir)?.map(|e| e.map(|e| e.path())).collect::<io::Result<_>>()?;
    files.sort();
    for file in files {
        let Some((rx, rz)) = region_coords(&file) else { continue };
        let bytes = fs::read(&file)?;
        let header = match read_header(&bytes) {
            Ok(h) => h,
            Err(e) => {
                found.push((ChunkPos::new(rx * 32, rz * 32), Finding::Damaged(format!("region file {}: {e}", file.display()))));
                continue;
            }
        };
        for (index, entry) in header.entries.iter().enumerate() {
            if !entry.exists() {
                continue;
            }
            let (lx, lz) = RegionHeader::index_to_local(index);
            let pos = ChunkPos::new(rx * REGION_SIZE as i32 + lx as i32, rz * REGION_SIZE as i32 + lz as i32);
            checked += 1;
            if let Some(finding) = check_chunk(&bytes, *entry, pos, min_y) {
                found.push((pos, finding));
            }
        }
    }
    Ok((checked, found))
}

/// Decodes one chunk the way the server does, with the load path's checks, and says what's wrong.
fn check_chunk(region: &[u8], entry: ChunkEntry, pos: ChunkPos, min_y: i32) -> Option<Finding> {
    let start = entry.sector_offset as usize * SECTOR_SIZE;
    let Some(compressed) = region.get(start..start + entry.size_bytes as usize) else {
        return Some(Finding::Damaged("its data is past the end of the region file".into()));
    };
    let data = match zstd::decode_all(compressed) {
        Ok(d) => d,
        Err(e) => return Some(Finding::Damaged(format!("zstd: {e}"))),
    };
    let persistent: PersistentChunk<'_> = match wincode::deserialize(&data) {
        Ok(p) => p,
        Err(e) => return Some(Finding::Damaged(format!("decode: {e}"))),
    };
    let height = persistent.sections.len() as i32 * 16;
    let checked = super::load::check_names(&persistent);
    let mut result = ChunkStorage::try_persistent_to_chunk(checked, pos, entry.status, min_y, height, Weak::new());
    super::load::close_scope(&mut result);
    match result {
        Ok(_) => None,
        Err(e) => {
            let text = e.to_string();
            Some(match text.strip_prefix(super::load::MARKER) {
                Some(rest) => Finding::Unknown(rest.trim_start_matches(": ").to_owned()),
                None => Finding::Damaged(text),
            })
        }
    }
}

/// Backs up the region file holding `pos`, then deletes the chunk from it, so the server generates it
/// again. Returns the backup's path.
pub fn discard_chunk(world: &Path, pos: ChunkPos) -> io::Result<PathBuf> {
    let (rx, rz) = (pos.0.x.div_euclid(32), pos.0.y.div_euclid(32));
    let file = world.join("region").join(format!("r.{rx}.{rz}.srg"));
    let mut bytes = fs::read(&file).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", file.display())))?;
    let mut header = read_header(&bytes)?;
    let index = RegionHeader::chunk_index(pos.0.x.rem_euclid(32) as usize, pos.0.y.rem_euclid(32) as usize);
    if !header.entries[index].exists() {
        return Err(io::Error::other(format!("chunk ({}, {}) isn't saved in {}", pos.0.x, pos.0.y, file.display())));
    }
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let backup = file.with_extension(format!("srg.backup-{stamp}"));
    fs::copy(&file, &backup)?;
    header.entries[index] = ChunkEntry::empty();
    bytes[FILE_HEADER_SIZE..FILE_HEADER_SIZE + CHUNK_TABLE_SIZE].copy_from_slice(&header.to_bytes());
    let temp = file.with_extension("srg.weld-tmp");
    fs::write(&temp, &bytes)?;
    fs::rename(&temp, &file)?;
    Ok(backup)
}

/// Whether a region file's bytes hold `pos`.
#[must_use]
pub fn chunk_is_saved(region: &[u8], pos: ChunkPos) -> bool {
    let index = RegionHeader::chunk_index(pos.0.x.rem_euclid(32) as usize, pos.0.y.rem_euclid(32) as usize);
    read_header(region).is_ok_and(|h| h.entries[index].exists())
}

fn read_header(bytes: &[u8]) -> io::Result<RegionHeader> {
    if bytes.len() < FILE_HEADER_SIZE + CHUNK_TABLE_SIZE || bytes[..4] != REGION_MAGIC {
        return Err(io::Error::other("not a SteelMC region file"));
    }
    RegionHeader::from_bytes(&bytes[FILE_HEADER_SIZE..FILE_HEADER_SIZE + CHUNK_TABLE_SIZE])
        .map_err(|i| io::Error::other(format!("chunk table entry {i} is invalid")))
}

/// `r.<x>.<z>.srg` → its region coordinates.
fn region_coords(file: &Path) -> Option<(i32, i32)> {
    let name = file.file_name()?.to_str()?.strip_prefix("r.")?.strip_suffix(".srg")?;
    let (x, z) = name.split_once('.')?;
    Some((x.parse().ok()?, z.parse().ok()?))
}

fn sorted_dirs(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut dirs: Vec<PathBuf> =
        fs::read_dir(dir)?.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    Ok(dirs)
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Weak;

    use steel_utils::{ChunkPos, Identifier};

    use super::{Finding, chunk_is_saved, check_saves, discard_chunk, report};
    use crate::bootstrap::init_globals;
    use crate::chunk::Chunk;
    use crate::chunk::section::{ChunkSection, Sections};
    use crate::chunk::status::ChunkStatus;
    use crate::chunk_saver::{ChunkStorage, PreparedChunkSave, RegionManager};

    fn chunk(pos: ChunkPos) -> PreparedChunkSave {
        let sections = Sections::from_owned((0..24).map(|_| ChunkSection::new_empty()).collect());
        let chunk = Chunk::new(sections, pos, -64, 384, Weak::new());
        let mut prepared = ChunkStorage::prepare_chunk_save(&chunk, ChunkStatus::Features, &[], true).unwrap();
        prepared.status = ChunkStatus::Full;
        prepared
    }

    fn save(region_dir: &Path, chunks: Vec<PreparedChunkSave>) {
        std::fs::create_dir_all(region_dir).unwrap();
        let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let manager = RegionManager::new(region_dir);
            for prepared in chunks {
                let pos = prepared.pos;
                manager.acquire_chunk(pos).await.unwrap();
                manager.save_chunk_data(prepared, &pool).await.unwrap();
                manager.release_chunk(pos).await.unwrap();
            }
            manager.close_all().await.unwrap();
        });
    }

    #[test]
    fn check_finds_unknown_content_and_discard_removes_the_chunk() {
        init_globals();
        let saves = std::env::temp_dir().join(format!("weld-world-tools-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&saves);
        let world = saves.join("minecraft").join("worlds").join("overworld");
        let region = world.join("region");

        let mut unknown = chunk(ChunkPos::new(-33, 2)); // region (-2, 0), so negative coordinates are covered
        unknown.persistent.block_states[0].name = Identifier::new("gone", "block");
        save(&region, vec![chunk(ChunkPos::new(0, 0)), unknown, chunk(ChunkPos::new(-34, 2))]);

        let (checked, found) = check_saves(&saves).unwrap();
        assert_eq!(checked, 3);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].1, ChunkPos::new(-33, 2));
        assert!(matches!(&found[0].2, Finding::Unknown(d) if d.contains("gone:block")), "{found:?}");
        assert!(report(3, &found).contains("chunk (-33, 2) won't load"), "{}", report(3, &found));

        let file = region.join("r.-2.0.srg");
        let original = std::fs::read(&file).unwrap();
        let backup = discard_chunk(&world, ChunkPos::new(-33, 2)).unwrap();
        assert_eq!(std::fs::read(&backup).unwrap(), original, "the backup is the region file as it was");
        let now = std::fs::read(&file).unwrap();
        assert!(!chunk_is_saved(&now, ChunkPos::new(-33, 2)), "the chunk is gone");
        assert!(chunk_is_saved(&now, ChunkPos::new(-34, 2)), "its neighbour in the same region stays");
        assert_eq!(check_saves(&saves).unwrap(), (2, Vec::new()), "the save is clean now");
        assert!(discard_chunk(&world, ChunkPos::new(-33, 2)).is_err(), "a chunk that isn't saved is an error");
        let _ = std::fs::remove_dir_all(&saves);
    }

    #[test]
    fn check_reports_damage_without_changing_anything() {
        init_globals();
        let saves = std::env::temp_dir().join(format!("weld-world-damage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&saves);
        let region = saves.join("minecraft").join("worlds").join("overworld").join("region");
        save(&region, vec![chunk(ChunkPos::new(3, 4))]);
        let file = region.join("r.0.0.srg");
        let mut bytes = std::fs::read(&file).unwrap();
        let data = 3 * super::SECTOR_SIZE; // the first chunk's data starts after the header sectors
        bytes[data..data + 8].copy_from_slice(&[0xFF; 8]);
        std::fs::write(&file, &bytes).unwrap();

        let (_, found) = check_saves(&saves).unwrap();
        assert!(matches!(found.as_slice(), [(_, pos, Finding::Damaged(_))] if *pos == ChunkPos::new(3, 4)), "{found:?}");
        assert_eq!(std::fs::read(&file).unwrap(), bytes, "check changes nothing");
        let _ = std::fs::remove_dir_all(&saves);
    }
}
