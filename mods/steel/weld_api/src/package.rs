//! WebAssembly mods (design: docs/design/wasm.md §2): `.weld` packages from the server's `mods/` folder,
//! loaded in the registration window after the woven mods.
//!
//! A package is a zip: `mod.toml`, `mod.wasm` (a WebAssembly component built for `wasm32-wasip2`),
//! `assets/<id>/...` (into the content bundle) and `data/<id>/...` (reserved). Anything else refuses it.
//!
//! Registration crosses the boundary as a list: the mod's `register` export calls the `registrar`
//! imports, which only record what it asked for; after `register` returns, the list is replayed into
//! the same `Registrar` woven mods use, so every check and error message is the same. (`Registrar`
//! borrows the registry, so it can't live in a wasmtime store.)

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use serde::Deserialize;
use wasmtime::component::{Component, HasSelf, Linker, Resource, ResourceTable};
use wasmtime::{Config, Engine, Store, StoreLimits, StoreLimitsBuilder};
use wasmtime_wasi::p2::pipe::MemoryOutputPipe;
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

use super::{ModBlock, ModItem, Registrar};

wasmtime::component::bindgen!({
    path: "src/mods/weld_api/wit",
    world: "weld-mod",
    with: {
        "weld:api/registrar.block-builder": BlockSpec,
        "weld:api/registrar.item-builder": ItemSpec,
    },
});

use weld::api::log::Level;

/// The folder packages are loaded from, in the server's working folder. Fixed: registration runs
/// before the server's config is read (wasm.md §2).
pub const MODS_DIR: &str = "mods";
/// The interface version this server implements: a mod built for `0.1.P` with `P` at most this patch runs.
pub const API_MINOR: &str = "0.1";
pub const API_PATCH: u32 = 1;

/// Limits on a package (as for the content bundle).
const MAX_FILES: usize = 4096;
const MAX_FILE_BYTES: u64 = 32 << 20;
const MAX_TOTAL_BYTES: u64 = 128 << 20;
/// A mod's memory.
const MAX_MEMORY: usize = 64 << 20;
/// How long `register` may run, in epochs (one per millisecond while packages load).
const REGISTER_DEADLINE_MS: u64 = 5000;
/// How much a mod may print to stdout and stderr during one call; the rest is cut off.
const OUTPUT_CAPACITY: usize = 64 << 10;

/// The WASI interfaces a mod may import: the ones Rust's standard library needs, linked with nothing
/// behind them (no folders, no network, no environment; waiting returns at once). Anything else
/// (files, sockets) refuses the package.
const ALLOWED_WASI: &[&str] = &[
    "wasi:io/poll",
    "wasi:io/error",
    "wasi:io/streams",
    "wasi:clocks/monotonic-clock",
    "wasi:clocks/wall-clock",
    "wasi:random/random",
    "wasi:random/insecure",
    "wasi:random/insecure-seed",
    "wasi:cli/stdout",
    "wasi:cli/stderr",
    "wasi:cli/stdin",
    "wasi:cli/environment",
    "wasi:cli/exit",
    "wasi:cli/terminal-input",
    "wasi:cli/terminal-output",
    "wasi:cli/terminal-stdin",
    "wasi:cli/terminal-stdout",
    "wasi:cli/terminal-stderr",
];

/// A package that was loaded, kept for the rest of the run.
#[derive(Debug)]
pub struct PackageInfo {
    pub id: &'static str,
    pub version: &'static str,
    /// The weld_api version its component imports (`0.1.P`).
    pub api_version: String,
    /// `(path in the content bundle, bytes)`, `assets/<id>/...`.
    pub assets: Vec<(String, Vec<u8>)>,
}

/// `mod.toml` of a package.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    id: String,
    name: Option<String>,
    version: String,
    mode: String,
    weld_api: String,
    #[serde(default)]
    requires: Vec<String>,
    license: Option<String>,
}

/// A package read from its zip and checked, before its code runs.
#[derive(Debug)]
struct Package {
    file: String,
    manifest: Manifest,
    wasm: Vec<u8>,
    assets: Vec<(String, Vec<u8>)>,
}

// ---- Reading packages ----

/// Reads and checks a package's zip: layout, limits, `mod.toml`.
fn read_package(file: &str, bytes: &[u8]) -> Result<Package, String> {
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|e| format!("not a zip: {e}"))?;
    if zip.len() > MAX_FILES {
        return Err(format!("{} files, more than the {MAX_FILES} allowed", zip.len()));
    }
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut total = 0u64;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|e| format!("entry {i}: {e}"))?;
        let name = entry.name().map_err(|e| format!("entry {i}: {e}"))?.into_owned();
        if name.contains('\\') || name.starts_with('/') || name.split('/').any(|p| p == ".." || p == ".") {
            return Err(format!("`{name}` is not a plain path inside the package"));
        }
        if entry.is_dir() {
            continue;
        }
        if entry.size() > MAX_FILE_BYTES {
            return Err(format!("`{name}` is {} bytes, more than the {MAX_FILE_BYTES} allowed", entry.size()));
        }
        let mut data = Vec::new();
        // Read at most one byte past the limit: the size in the zip's header can lie.
        (&mut entry).take(MAX_FILE_BYTES + 1).read_to_end(&mut data).map_err(|e| format!("`{name}`: {e}"))?;
        if data.len() as u64 > MAX_FILE_BYTES {
            return Err(format!("`{name}` is larger than the {MAX_FILE_BYTES} bytes allowed"));
        }
        total += data.len() as u64;
        if total > MAX_TOTAL_BYTES {
            return Err(format!("its files add up to more than the {MAX_TOTAL_BYTES} bytes allowed"));
        }
        if files.insert(name.clone(), data).is_some() {
            return Err(format!("`{name}` is in it twice"));
        }
    }
    let toml_bytes = files.remove("mod.toml").ok_or("it has no mod.toml")?;
    let text = String::from_utf8(toml_bytes).map_err(|_| "mod.toml is not UTF-8".to_owned())?;
    let manifest: Manifest = toml::from_str(&text).map_err(|e| format!("mod.toml: {e}"))?;
    check_manifest(&manifest)?;
    let wasm = files.remove("mod.wasm").ok_or("it has no mod.wasm")?;
    let assets_prefix = format!("assets/{}/", manifest.id);
    let data_prefix = format!("data/{}/", manifest.id);
    let mut assets = Vec::new();
    for (name, data) in files {
        if name.starts_with(&assets_prefix) {
            assets.push((name, data));
        } else if name.starts_with(&data_prefix) {
            // Reserved: no data files are read yet (wasm.md §1).
        } else {
            return Err(format!(
                "`{name}` doesn't belong in a package (only mod.toml, mod.wasm, {assets_prefix}... and {data_prefix}...)"
            ));
        }
    }
    Ok(Package { file: file.to_owned(), manifest, wasm, assets })
}

fn check_manifest(m: &Manifest) -> Result<(), String> {
    let valid = |s: &str| !s.is_empty() && s.chars().all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_'));
    if !valid(&m.id) {
        return Err(format!("mod.toml: id \"{}\" must be a-z, 0-9 and _", m.id));
    }
    if m.mode != "api" {
        return Err(format!("mod.toml: mode is \"{}\"; a package must be mode = \"api\"", m.mode));
    }
    if m.weld_api != API_MINOR {
        return Err(format!(
            "mod.toml: built for weld_api {}, but this server has weld_api {API_MINOR}.{API_PATCH}",
            m.weld_api
        ));
    }
    if let Some(bad) = m.requires.iter().find(|r| !valid(r)) {
        return Err(format!("mod.toml: requires \"{bad}\", which is not a mod id"));
    }
    let _ = (&m.name, &m.license);
    Ok(())
}

/// Checks what the component imports: `weld:api` at a version this server has, and only the allowed
/// WASI interfaces. Returns the `weld:api` version it was built for (mod.toml's if it imports none).
fn check_imports(engine: &Engine, component: &Component, manifest: &Manifest) -> Result<String, String> {
    let mut api: Option<String> = None;
    for (name, _) in component.component_type().imports(engine) {
        let (iface, version) = name.split_once('@').unwrap_or((name, ""));
        if iface.starts_with("weld:api/") {
            let Some(patch) = version.strip_prefix("0.1.").and_then(|p| p.parse::<u32>().ok()) else {
                return Err(format!(
                    "its code was built for weld_api {version}, but this server has weld_api {API_MINOR}.{API_PATCH}"
                ));
            };
            if patch > API_PATCH {
                return Err(format!(
                    "its code was built for weld_api {version}, newer than this server's weld_api {API_MINOR}.{API_PATCH}"
                ));
            }
            api = Some(version.to_owned());
        } else if iface.starts_with("wasi:") {
            if !ALLOWED_WASI.contains(&iface) {
                return Err(format!(
                    "its code imports `{name}`, which mods may not use (no files, network or other system access)"
                ));
            }
        } else {
            return Err(format!("its code imports `{name}`, which this server doesn't provide"));
        }
    }
    // A mod that never calls the server imports no weld:api: mod.toml's version stands.
    let Some(api) = api else { return Ok(manifest.weld_api.clone()) };
    if !api.starts_with(&format!("{}.", manifest.weld_api)) {
        return Err(format!("mod.toml says weld_api {}, but its code was built for {api}", manifest.weld_api));
    }
    Ok(api)
}

/// Orders packages: a package's `requires` first, then by id. Errors name the package.
fn load_order(mut packages: Vec<Package>, woven: &[&str]) -> (Vec<Package>, Vec<String>) {
    let mut errors = Vec::new();
    packages.sort_by(|a, b| a.manifest.id.cmp(&b.manifest.id));
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut unique = Vec::new();
    for p in packages {
        let id = &p.manifest.id;
        if woven.contains(&id.as_str()) {
            errors.push(format!("package {}: mod `{id}` is also built into this server; a mod is either woven or a package", p.file));
        } else if !seen.insert(id.clone()) {
            errors.push(format!("package {}: another package is also mod `{id}`", p.file));
        } else {
            unique.push(p);
        }
    }
    let ids: BTreeSet<String> = unique.iter().map(|p| p.manifest.id.clone()).collect();
    let mut ordered: Vec<Package> = Vec::new();
    let mut placed: BTreeSet<String> = BTreeSet::new();
    let mut rest = unique;
    loop {
        let before = rest.len();
        let mut still = Vec::new();
        for p in rest {
            let missing: Vec<&String> =
                p.manifest.requires.iter().filter(|r| !woven.contains(&r.as_str()) && !ids.contains(*r)).collect();
            if !missing.is_empty() {
                let list = missing.iter().map(|m| format!("`{m}`")).collect::<Vec<_>>().join(", ");
                errors.push(format!("mod `{}`: requires {list}, which this server doesn't have", p.manifest.id));
                continue;
            }
            if p.manifest.requires.iter().all(|r| woven.contains(&r.as_str()) || placed.contains(r)) {
                placed.insert(p.manifest.id.clone());
                ordered.push(p);
            } else {
                still.push(p);
            }
        }
        rest = still;
        if rest.is_empty() || rest.len() == before {
            break;
        }
    }
    for p in rest {
        errors.push(format!("mod `{}`: its `requires` go round in a circle", p.manifest.id));
    }
    (ordered, errors)
}

// ---- The host side of the interface ----

/// What `register` asked for, replayed into the `Registrar` afterwards (in order: ids follow it).
#[derive(Debug, Clone)]
enum Op {
    Block(BlockSpec),
    Item(ItemSpec),
    BlockItem(u32),
    BlockTag(String, u32),
    ItemTag(String, u32),
    MigrateProperty(u32, String, String),
    MigrateRename(String, u32),
}

/// A block being built by a package (the `block-builder` resource).
#[derive(Debug, Clone, Default)]
pub struct BlockSpec {
    name: String,
    copy_of: Option<String>,
    looks_like: Option<String>,
    display: Option<String>,
    settings: Vec<Setting>,
    drops: Option<Drops>,
    mined: Option<(super::loot::Tool, super::loot::Tier)>,
    vanilla: bool,
}

#[derive(Debug, Clone, Copy)]
enum Setting {
    Strength(f32),
    Hardness(f32),
    BlastResistance(f32),
    Friction(f32),
    RequiresTool(bool),
}

#[derive(Debug, Clone)]
enum Drops {
    /// 0.1.0's `drops-like`.
    Like(String),
    /// 0.1.0's `drops-nothing`.
    Nothing,
    /// 0.1.1's `drops`, read back from its nodes.
    Loot(super::loot::Loot),
}

/// An item being built by a package (the `item-builder` resource).
#[derive(Debug, Clone, Default)]
pub struct ItemSpec {
    name: String,
    copy_of: Option<String>,
    looks_like: Option<String>,
    display: Option<String>,
}

/// A package's store data.
struct State {
    wasi: WasiCtx,
    table: ResourceTable,
    limits: StoreLimits,
    owner: &'static str,
    ops: Vec<Op>,
    blocks: u32,
    items: u32,
    /// A mistake in how the mod used the interface (not a registration mistake), reported after.
    misuse: Vec<String>,
}

impl WasiView for State {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView { ctx: &mut self.wasi, table: &mut self.table }
    }
}

impl State {
    fn block_spec(&mut self, r: &Resource<BlockSpec>) -> Option<&mut BlockSpec> {
        match self.table.get_mut(r) {
            Ok(s) => Some(s),
            Err(e) => {
                self.misuse.push(format!("a block builder: {e}"));
                None
            }
        }
    }
    fn item_spec(&mut self, r: &Resource<ItemSpec>) -> Option<&mut ItemSpec> {
        match self.table.get_mut(r) {
            Ok(s) => Some(s),
            Err(e) => {
                self.misuse.push(format!("an item builder: {e}"));
                None
            }
        }
    }
}

impl weld::api::registrar::HostBlockBuilder for State {
    fn new(&mut self, name: String) -> Resource<BlockSpec> {
        self.table.push(BlockSpec { name, ..BlockSpec::default() }).expect("the resource table has room")
    }
    fn copy_of(&mut self, r: Resource<BlockSpec>, key: String) {
        if let Some(s) = self.block_spec(&r) {
            s.copy_of = Some(key);
        }
    }
    fn looks_like(&mut self, r: Resource<BlockSpec>, key: String) {
        if let Some(s) = self.block_spec(&r) {
            s.looks_like = Some(key);
        }
    }
    fn name(&mut self, r: Resource<BlockSpec>, display: String) {
        if let Some(s) = self.block_spec(&r) {
            s.display = Some(display);
        }
    }
    fn strength(&mut self, r: Resource<BlockSpec>, value: f32) {
        if let Some(s) = self.block_spec(&r) {
            s.settings.push(Setting::Strength(value));
        }
    }
    fn hardness(&mut self, r: Resource<BlockSpec>, value: f32) {
        if let Some(s) = self.block_spec(&r) {
            s.settings.push(Setting::Hardness(value));
        }
    }
    fn blast_resistance(&mut self, r: Resource<BlockSpec>, value: f32) {
        if let Some(s) = self.block_spec(&r) {
            s.settings.push(Setting::BlastResistance(value));
        }
    }
    fn friction(&mut self, r: Resource<BlockSpec>, value: f32) {
        if let Some(s) = self.block_spec(&r) {
            s.settings.push(Setting::Friction(value));
        }
    }
    fn mined_with(&mut self, r: Resource<BlockSpec>, tool: weld::api::loot::Tool, tier: weld::api::loot::Tier) {
        if let Some(s) = self.block_spec(&r) {
            s.mined = Some((wire::tool(tool), wire::tier(tier)));
        }
    }
    fn vanilla_behavior(&mut self, r: Resource<BlockSpec>) {
        if let Some(s) = self.block_spec(&r) {
            s.vanilla = true;
        }
    }
    fn drops(&mut self, r: Resource<BlockSpec>, loot: Vec<weld::api::loot::LootNode>) {
        let nodes: Vec<_> = loot.into_iter().map(wire::node).collect();
        match super::loot::Loot::from_nodes(&nodes) {
            Ok(loot) => {
                if let Some(s) = self.block_spec(&r) {
                    s.drops = Some(Drops::Loot(loot));
                }
            }
            Err(e) => self.misuse.push(format!("a block's drops: {e}")),
        }
    }
    fn requires_tool(&mut self, r: Resource<BlockSpec>, value: bool) {
        if let Some(s) = self.block_spec(&r) {
            s.settings.push(Setting::RequiresTool(value));
        }
    }
    fn drops_like(&mut self, r: Resource<BlockSpec>, key: String) {
        if let Some(s) = self.block_spec(&r) {
            s.drops = Some(Drops::Like(key));
        }
    }
    fn drops_nothing(&mut self, r: Resource<BlockSpec>) {
        if let Some(s) = self.block_spec(&r) {
            s.drops = Some(Drops::Nothing);
        }
    }
    fn register(&mut self, r: Resource<BlockSpec>) -> u32 {
        let spec = self.block_spec(&r).cloned().unwrap_or_default();
        self.ops.push(Op::Block(spec));
        self.blocks += 1;
        self.blocks - 1
    }
    fn drop(&mut self, r: Resource<BlockSpec>) -> wasmtime::Result<()> {
        self.table.delete(r)?;
        Ok(())
    }
}

impl weld::api::registrar::HostItemBuilder for State {
    fn new(&mut self, name: String) -> Resource<ItemSpec> {
        self.table.push(ItemSpec { name, ..ItemSpec::default() }).expect("the resource table has room")
    }
    fn copy_of(&mut self, r: Resource<ItemSpec>, key: String) {
        if let Some(s) = self.item_spec(&r) {
            s.copy_of = Some(key);
        }
    }
    fn looks_like(&mut self, r: Resource<ItemSpec>, key: String) {
        if let Some(s) = self.item_spec(&r) {
            s.looks_like = Some(key);
        }
    }
    fn name(&mut self, r: Resource<ItemSpec>, display: String) {
        if let Some(s) = self.item_spec(&r) {
            s.display = Some(display);
        }
    }
    fn register(&mut self, r: Resource<ItemSpec>) -> u32 {
        let spec = self.item_spec(&r).cloned().unwrap_or_default();
        self.ops.push(Op::Item(spec));
        self.items += 1;
        self.items - 1
    }
    fn drop(&mut self, r: Resource<ItemSpec>) -> wasmtime::Result<()> {
        self.table.delete(r)?;
        Ok(())
    }
}

impl weld::api::registrar::Host for State {
    fn block_item(&mut self, block: u32) -> u32 {
        self.ops.push(Op::BlockItem(block));
        self.items += 1;
        self.items - 1
    }
    fn block_tag(&mut self, tag: String, block: u32) {
        self.ops.push(Op::BlockTag(tag, block));
    }
    fn item_tag(&mut self, tag: String, item: u32) {
        self.ops.push(Op::ItemTag(tag, item));
    }
    fn migrate_property(&mut self, block: u32, property: String, default: String) {
        self.ops.push(Op::MigrateProperty(block, property, default));
    }
    fn migrate_rename(&mut self, old_name: String, block: u32) {
        self.ops.push(Op::MigrateRename(old_name, block));
    }
    fn owner(&mut self) -> String {
        self.owner.to_owned()
    }
}

impl weld::api::loot::Host for State {}

/// The `loot` interface's types, as the model's (`loot_model.rs`).
mod wire {
    use super::super::loot::{Count, Node, NodeBonus, Tier, Tool};
    use super::weld::api::loot as w;

    pub(super) const fn tier(t: w::Tier) -> Tier {
        match t {
            w::Tier::Wood => Tier::Wood,
            w::Tier::Stone => Tier::Stone,
            w::Tier::Iron => Tier::Iron,
            w::Tier::Diamond => Tier::Diamond,
            w::Tier::Netherite => Tier::Netherite,
        }
    }

    pub(super) const fn tool(t: w::Tool) -> Tool {
        match t {
            w::Tool::Pickaxe => Tool::Pickaxe,
            w::Tool::Axe => Tool::Axe,
            w::Tool::Shovel => Tool::Shovel,
            w::Tool::Hoe => Tool::Hoe,
        }
    }

    pub(super) fn node(n: w::LootNode) -> Node {
        match n {
            w::LootNode::Loot(b) => Node::Loot { rules: b.rules, explosion_proof: b.explosion_proof },
            w::LootNode::Branches(b) => Node::Branches { arms: b.arms, otherwise: b.otherwise },
            w::LootNode::Item(d) => Node::Item {
                item: d.item,
                count: match d.count {
                    w::Count::Fixed(n) => Count::Fixed(n),
                    w::Count::Range((a, b)) => Count::Range(a, b),
                },
                bonus: match d.bonus {
                    w::Bonus::None => NodeBonus::None,
                    w::Bonus::Ore => NodeBonus::Ore,
                    w::Bonus::Uniform(m) => NodeBonus::Uniform(m),
                },
            },
            w::LootNode::Chance((p, l)) => Node::Chance(p, l),
            w::LootNode::ChanceByLevel(c) => Node::ChanceByLevel(c.enchantment, c.chances, c.then),
            w::LootNode::Pick(list) => Node::Pick(list),
            w::LootNode::Like(b) => Node::Like(b),
            w::LootNode::Nested(l) => Node::Nested(l),
            w::LootNode::CorrectTool => Node::CorrectTool,
            w::LootNode::SilkTouch => Node::SilkTouch,
            w::LootNode::Shears => Node::Shears,
            w::LootNode::Enchantment(e) => Node::Enchantment(e.id, e.min, e.max),
            w::LootNode::Tool(i) => Node::Tool(i),
            w::LootNode::ToolTag(t) => Node::ToolTag(t),
            w::LootNode::ToolTier(t) => Node::ToolTier(tier(t)),
            w::LootNode::RandomChance(p) => Node::RandomChance(p),
            w::LootNode::All(list) => Node::All(list),
            w::LootNode::Any(list) => Node::Any(list),
            w::LootNode::Not(c) => Node::Not(c),
        }
    }
}

impl weld::api::log::Host for State {
    fn log(&mut self, level: Level, message: String) {
        let owner = self.owner;
        match level {
            Level::Error => log::error!("[{owner}] {message}"),
            Level::Warn => log::warn!("[{owner}] {message}"),
            Level::Info => log::info!("[{owner}] {message}"),
            Level::Debug => log::debug!("[{owner}] {message}"),
        }
    }
}

/// A pollable that is always ready: a mod's sleep or wait returns at once (wasm.md §6). A mod sleeping
/// inside host code would block the thread where the epoch deadline is never checked.
struct Ready;

#[wasmtime_wasi::async_trait]
impl wasmtime_wasi::p2::Pollable for Ready {
    async fn ready(&mut self) {}
}

// ---- Running packages ----

/// The engine every package runs on.
fn engine() -> &'static Engine {
    static ENGINE: OnceLock<Engine> = OnceLock::new();
    ENGINE.get_or_init(|| {
        let mut config = Config::new();
        config.epoch_interruption(true);
        Engine::new(&config).expect("wasmtime's default settings are valid")
    })
}

/// The linker for one package: WASI with nothing behind it, waiting stubbed under the names the
/// package imports, and weld:api.
fn linker(engine: &Engine, component: &Component) -> wasmtime::Result<Linker<State>> {
    let mut linker = Linker::new(engine);
    wasmtime_wasi::p2::add_to_linker_sync(&mut linker)?;
    linker.allow_shadowing(true);
    for (name, _) in component.component_type().imports(engine) {
        if !name.starts_with("wasi:clocks/monotonic-clock@") {
            continue;
        }
        let mut clock = linker.instance(name)?;
        clock.func_wrap("subscribe-duration", |mut c: wasmtime::StoreContextMut<'_, State>, (_,): (u64,)| {
            let table = &mut c.data_mut().table;
            let ready = table.push(Ready)?;
            Ok((wasmtime_wasi::p2::subscribe(table, ready)?,))
        })?;
        clock.func_wrap("subscribe-instant", |mut c: wasmtime::StoreContextMut<'_, State>, (_,): (u64,)| {
            let table = &mut c.data_mut().table;
            let ready = table.push(Ready)?;
            Ok((wasmtime_wasi::p2::subscribe(table, ready)?,))
        })?;
    }
    WeldMod::add_to_linker::<_, HasSelf<_>>(&mut linker, |s| s)?;
    Ok(linker)
}

/// Writes what the mod printed to the log, one line at a time.
fn log_output(owner: &str, stdout: &MemoryOutputPipe, stderr: &MemoryOutputPipe) {
    for line in String::from_utf8_lossy(&stdout.contents()).lines() {
        log::info!("[{owner}] {line}");
    }
    for line in String::from_utf8_lossy(&stderr.contents()).lines() {
        log::warn!("[{owner}] {line}");
    }
}

/// A package's running instance, kept for the server's run after `register` (its hooks call into it,
/// wasm.md §5). Reached only through its mod's lock (`hooks::ModRef`), so one call at a time.
pub(crate) struct Live {
    store: Store<State>,
    #[expect(dead_code, reason = "the hooks call into it (step 6d part 3)")]
    instance: wasmtime::component::Instance,
}

impl std::fmt::Debug for Live {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Live").field("mod", &self.store.data().owner).finish_non_exhaustive()
    }
}

/// Compiles a package and runs its `register`, returning what it asked for, its weld_api version, and
/// the instance, kept running for its hooks.
fn run_register(package: &Package, owner: &'static str) -> Result<(Vec<Op>, String, Live), String> {
    let engine = engine();
    let component = Component::new(engine, &package.wasm).map_err(|e| format!("its code doesn't load: {e:#}"))?;
    let api = check_imports(engine, &component, &package.manifest)?;
    let linker = linker(engine, &component).map_err(|e| format!("linking: {e:#}"))?;
    let stdout = MemoryOutputPipe::new(OUTPUT_CAPACITY);
    let stderr = MemoryOutputPipe::new(OUTPUT_CAPACITY);
    let wasi = WasiCtxBuilder::new().stdout(stdout.clone()).stderr(stderr.clone()).build();
    let limits = StoreLimitsBuilder::new().memory_size(MAX_MEMORY).build();
    let state = State {
        wasi,
        table: ResourceTable::new(),
        limits,
        owner,
        ops: Vec::new(),
        blocks: 0,
        items: 0,
        misuse: Vec::new(),
    };
    let mut store = Store::new(engine, state);
    store.limiter(|s| &mut s.limits);
    store.set_epoch_deadline(REGISTER_DEADLINE_MS);
    let result = (|| -> wasmtime::Result<wasmtime::component::Instance> {
        let instance = linker.instantiate(&mut store, &component)?;
        let register = instance.get_typed_func::<(), ()>(&mut store, "register")?;
        register.call(&mut store, ())?;
        Ok(instance)
    })();
    log_output(owner, &stdout, &stderr);
    let instance = match result {
        Ok(instance) => instance,
        Err(e) => return Err(register_failed(&e, &stderr)),
    };
    let state = store.data_mut();
    if let Some(m) = state.misuse.first() {
        return Err(format!("used the interface wrongly: {m}"));
    }
    let ops = std::mem::take(&mut state.ops);
    Ok((ops, api, Live { store, instance }))
}

/// The error for a `register` that failed: the mod's panic message if it printed one.
fn register_failed(e: &wasmtime::Error, stderr: &MemoryOutputPipe) -> String {
    {
        let wasi_note = if format!("{e:#}").contains("wasi:") {
            " (if it names a wasi: interface, the mod needs a newer WASI than this server's wasmtime has)"
        } else {
            ""
        };
        // Rust prints "thread '...' panicked at <file>:<line>:" and the message on the next line(s).
        let text = String::from_utf8_lossy(&stderr.contents()).into_owned();
        let panic = text.lines().position(|l| l.contains("panicked at")).map(|i| {
            let mut lines = text.lines().skip(i);
            let at = lines.next().unwrap_or("").split("panicked at ").nth(1).unwrap_or("").trim_end_matches(':');
            let message: Vec<&str> = lines.take_while(|l| !l.starts_with("note:")).collect();
            format!("panicked at {at}: {}", message.join(" "))
        });
        match panic {
            Some(p) => format!("`register` failed: {p}"),
            None => format!("`register` failed: {e:#}{wasi_note}"),
        }
    }
}

/// Replays a package's registration into the `Registrar`, as if a woven mod had made the same calls.
fn replay(reg: &mut Registrar<'_>, ops: Vec<Op>) {
    let mut blocks: Vec<ModBlock> = Vec::new();
    let mut items: Vec<ModItem> = Vec::new();
    let block = |reg: &mut Registrar<'_>, blocks: &[ModBlock], h: u32| -> ModBlock {
        blocks.get(h as usize).copied().unwrap_or_else(|| {
            reg.error(format_args!("used block handle {h}, which it never registered"));
            ModBlock(None)
        })
    };
    let item = |reg: &mut Registrar<'_>, items: &[ModItem], h: u32| -> ModItem {
        items.get(h as usize).copied().unwrap_or_else(|| {
            reg.error(format_args!("used item handle {h}, which it never registered"));
            ModItem(None)
        })
    };
    for op in ops {
        match op {
            Op::Block(spec) => {
                let mut b = reg.block(&spec.name);
                if let Some(k) = &spec.copy_of {
                    b = b.copy_of(k);
                }
                if let Some(k) = &spec.looks_like {
                    b = b.looks_like(k);
                }
                if let Some(d) = &spec.display {
                    b = b.name(d);
                }
                for s in spec.settings {
                    b = match s {
                        Setting::Strength(v) => b.strength(v),
                        Setting::Hardness(v) => b.hardness(v),
                        Setting::BlastResistance(v) => b.blast_resistance(v),
                        Setting::Friction(v) => b.friction(v),
                        // The 0.1 interface's flag, until it gets `mined-with` (6d).
                        Setting::RequiresTool(v) => b.configure(move |c| c.requires_correct_tool_for_drops = v),
                    };
                }
                if let Some((tool, tier)) = spec.mined {
                    b = b.mined_with(tool, tier);
                }
                if spec.vanilla {
                    b = b.vanilla_behavior();
                }
                b = match spec.drops {
                    Some(Drops::Like(k)) => b.drops(super::loot::Loot::like(&k)),
                    Some(Drops::Nothing) => b.drops(super::loot::Loot::nothing()),
                    Some(Drops::Loot(loot)) => b.drops(loot),
                    None => b,
                };
                blocks.push(b.register());
            }
            Op::Item(spec) => {
                let mut b = reg.item(&spec.name);
                if let Some(k) = &spec.copy_of {
                    b = b.copy_of(k);
                }
                if let Some(k) = &spec.looks_like {
                    b = b.looks_like(k);
                }
                if let Some(d) = &spec.display {
                    b = b.name(d);
                }
                items.push(b.register());
            }
            Op::BlockItem(h) => {
                let b = block(reg, &blocks, h);
                items.push(reg.block_item(b));
            }
            Op::BlockTag(tag, h) => {
                let b = block(reg, &blocks, h);
                reg.block_tag(&tag, b);
            }
            Op::ItemTag(tag, h) => {
                let i = item(reg, &items, h);
                reg.item_tag(&tag, i);
            }
            Op::MigrateProperty(h, property, default) => {
                let b = block(reg, &blocks, h);
                reg.migrate_property(b, &property, &default);
            }
            Op::MigrateRename(old, h) => {
                let b = block(reg, &blocks, h);
                reg.migrate_rename(&old, b);
            }
        }
    }
}

/// Advances the engine's epoch every millisecond from the first package on, for the server's run, so
/// deadlines are counted in ms: `register`'s here, the hooks' later (they set their own before each call).
fn start_ticker() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let ticker = std::thread::Builder::new().name("weld-epoch".into()).spawn(|| {
            loop {
                std::thread::sleep(Duration::from_millis(1));
                engine().increment_epoch();
            }
        });
        if let Err(e) = ticker {
            log::error!("[Weld API] couldn't start the WebAssembly clock ({e}): mods' time limits won't hold");
        }
    });
}

/// Loads one already-read package: runs its `register` and replays it into `reg` as mod `id`.
fn load_one(reg: &mut Registrar<'_>, package: Package) {
    let owner: &'static str = Box::leak(package.manifest.id.clone().into_boxed_str());
    reg.owner = owner;
    reg.out.mods.push(owner);
    match run_register(&package, owner) {
        Ok((ops, api_version, live)) => {
            replay(reg, ops);
            super::hooks::ModRef::of(owner).keep_instance(live);
            reg.out.packages.push(PackageInfo {
                id: owner,
                version: Box::leak(package.manifest.version.into_boxed_str()),
                api_version,
                assets: package.assets,
            });
        }
        Err(e) => reg.error(format_args!("(package {}) {e}", package.file)),
    }
}

/// Loads every package in `dir`, after the woven mods (`woven`: their ids). Errors go into `reg`.
pub(crate) fn load_dir(reg: &mut Registrar<'_>, dir: &Path, woven: &[&str]) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "weld"))
        .collect();
    files.sort();
    let mut packages = Vec::new();
    for path in files {
        let file = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let read = std::fs::read(&path).map_err(|e| e.to_string()).and_then(|bytes| read_package(&file, &bytes));
        match read {
            Ok(p) => packages.push(p),
            Err(e) => reg.errors.push(format!("package {file}: {e}")),
        }
    }
    load_packages(reg, packages, woven);
}

fn load_packages(reg: &mut Registrar<'_>, packages: Vec<Package>, woven: &[&str]) {
    if packages.is_empty() {
        return;
    }
    let (ordered, errors) = load_order(packages, woven);
    reg.errors.extend(errors);
    start_ticker();
    for p in ordered {
        load_one(reg, p);
    }
}

#[cfg(test)]
mod tests {
    use steel_registry::Registry;

    use super::*;
    use crate::mods::weld_api::loot::{Loot, Tier, Tool, correct_tool};

    /// A zip from `(name, bytes)` pairs.
    fn zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write as _;
        let mut out = std::io::Cursor::new(Vec::new());
        let mut zip = zip::ZipWriter::new(&mut out);
        for (name, data) in files {
            zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap();
        out.into_inner()
    }

    const TOML: &[u8] = b"id = \"t\"\nversion = \"1.0.0\"\nmode = \"api\"\nweld_api = \"0.1\"\n";

    fn read(files: &[(&str, &[u8])]) -> Result<Package, String> {
        read_package("t.weld", &zip_of(files))
    }

    #[test]
    fn a_package_is_read_and_its_layout_checked() {
        let p = read(&[("mod.toml", TOML), ("mod.wasm", b"\0asm"), ("assets/t/lang/en_us.json", b"{}"), ("data/t/x.json", b"{}")])
            .expect("a well-formed package");
        assert_eq!(p.manifest.id, "t");
        assert_eq!(p.assets.len(), 1, "assets kept, data reserved");
        for (files, want) in [
            (vec![("mod.wasm", &b""[..])], "no mod.toml"),
            (vec![("mod.toml", TOML)], "no mod.wasm"),
            (vec![("mod.toml", TOML), ("mod.wasm", b""), ("assets/other/x.png", b"")], "doesn't belong"),
            (vec![("mod.toml", TOML), ("mod.wasm", b""), ("lib.dll", b"")], "doesn't belong"),
            (vec![("mod.toml", TOML), ("mod.wasm", b""), ("assets/t/../../x", b"")], "not a plain path"),
            (vec![("mod.toml", &b"id = \"T\"\nversion = \"1\"\nmode = \"api\"\nweld_api = \"0.1\"\n"[..]), ("mod.wasm", b"")], "must be a-z"),
            (vec![("mod.toml", &b"id = \"t\"\nversion = \"1\"\nmode = \"woven\"\nweld_api = \"0.1\"\n"[..]), ("mod.wasm", b"")], "mode = \"api\""),
            (vec![("mod.toml", &b"id = \"t\"\nversion = \"1\"\nmode = \"api\"\nweld_api = \"0.2\"\n"[..]), ("mod.wasm", b"")], "built for weld_api 0.2"),
            (vec![("mod.toml", &b"id = \"t\"\nversion = \"1\"\nmode = \"api\"\nweld_api = \"0.1\"\nsurprise = 1\n"[..]), ("mod.wasm", b"")], "unknown field"),
        ] {
            let err = read(&files).err().unwrap_or_else(|| panic!("{files:?} should be refused"));
            assert!(err.contains(want), "{err:?} should contain {want:?}");
        }
        assert!(read_package("x.weld", b"not a zip").unwrap_err().contains("not a zip"));
    }

    #[test]
    fn a_file_larger_than_it_claims_is_refused() {
        // The size check reads at most one byte past the limit, whatever the header says.
        let big = vec![0u8; (MAX_FILE_BYTES + 1) as usize];
        let err = read(&[("mod.toml", TOML), ("mod.wasm", &big)]).unwrap_err();
        assert!(err.contains("more than") || err.contains("larger than"), "{err}");
    }

    fn package(id: &str, requires: &[&str]) -> Package {
        let manifest = Manifest {
            id: id.into(),
            name: None,
            version: "1".into(),
            mode: "api".into(),
            weld_api: "0.1".into(),
            requires: requires.iter().map(|s| (*s).to_owned()).collect(),
            license: None,
        };
        Package { file: format!("{id}.weld"), manifest, wasm: Vec::new(), assets: Vec::new() }
    }

    #[test]
    fn packages_load_requires_first_then_by_id() {
        let (order, errors) =
            load_order(vec![package("c", &["a"]), package("b", &[]), package("a", &["woven_one"])], &["woven_one"]);
        assert!(errors.is_empty(), "{errors:?}");
        let ids: Vec<_> = order.iter().map(|p| p.manifest.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"]);
        let (order, errors) = load_order(vec![package("z", &[]), package("a", &["z"])], &[]);
        assert!(errors.is_empty());
        assert_eq!(order.iter().map(|p| p.manifest.id.as_str()).collect::<Vec<_>>(), ["z", "a"]);
    }

    #[test]
    fn package_order_mistakes_are_reported() {
        let (order, errors) = load_order(
            vec![
                package("x", &["missing"]),
                package("woven_one", &[]),
                package("d", &[]),
                package("d", &[]),
                package("p", &["q"]),
                package("q", &["p"]),
            ],
            &["woven_one"],
        );
        assert_eq!(order.iter().map(|p| p.manifest.id.as_str()).collect::<Vec<_>>(), ["d"]);
        let all = errors.join("\n");
        for want in ["requires `missing`", "also built into this server", "another package is also mod `d`", "go round in a circle"] {
            assert!(all.contains(want), "{all}\nshould contain {want:?}");
        }
    }

    #[test]
    fn replay_registers_like_a_woven_mod() {
        let mut registry = Registry::new_vanilla();
        let mut reg = Registrar::new(&mut registry);
        reg.owner = "t";
        let spec = BlockSpec {
            name: "ruby_block".into(),
            copy_of: Some("minecraft:diamond_block".into()),
            looks_like: Some("minecraft:redstone_block".into()),
            display: None,
            settings: vec![Setting::Strength(3.0)],
            drops: Some(Drops::Loot(Loot::ore("minecraft:diamond"))),
            mined: Some((Tool::Pickaxe, Tier::Iron)),
            vanilla: false,
        };
        replay(&mut reg, vec![Op::Block(spec), Op::BlockItem(0), Op::BlockTag("minecraft:mineable/pickaxe".into(), 0), Op::BlockItem(7)]);
        assert_eq!(reg.errors.len(), 1, "{:?}", reg.errors);
        assert!(reg.errors[0].contains("block handle 7"), "{:?}", reg.errors);
        assert_eq!(reg.out.blocks[0].key.to_string(), "t:ruby_block");
        assert_eq!(reg.out.blocks[0].config.destroy_time, 3.0);
        assert_eq!(reg.out.items[0].key.to_string(), "t:ruby_block");
        assert!(reg.out.blocks[0].config.requires_correct_tool_for_drops, "mined_with");
        assert_eq!(reg.out.drops[0].loot, Loot::ore("minecraft:diamond"));
    }

    /// The test packages `weld steel test` builds (`tests/packages/`), when it set `WELD_TEST_PACKAGES`.
    fn test_package(name: &str) -> Option<Vec<u8>> {
        let Some(dir) = std::env::var_os("WELD_TEST_PACKAGES") else {
            eprintln!("WELD_TEST_PACKAGES isn't set (run through `weld steel test`): skipping");
            return None;
        };
        Some(std::fs::read(Path::new(&dir).join(name)).unwrap_or_else(|e| panic!("reading test package {name}: {e}")))
    }

    #[test]
    fn a_built_package_registers_its_blocks_and_items() {
        let Some(bytes) = test_package("hello_wasm.weld") else { return };
        let package = read_package("hello_wasm.weld", &bytes).expect("the test package reads");
        let mut registry = Registry::new_vanilla();
        let mut reg = Registrar::new(&mut registry);
        load_packages(&mut reg, vec![package], &[]);
        assert!(reg.errors.is_empty(), "{:?}", reg.errors);
        let keys: Vec<_> = reg.out.client.iter().map(|c| c.id.to_string()).collect();
        assert_eq!(keys, ["hello_wasm:glow_block", "hello_wasm:glow_block", "hello_wasm:glow_dust"]);
        assert_eq!(reg.out.mods, ["hello_wasm"]);
        let info = &reg.out.packages[0];
        assert_eq!((info.id, info.version, info.api_version.as_str()), ("hello_wasm", "0.1.0", "0.1.1"));
        // the same `Loot` a woven mod would build (tests/packages/hello_wasm), sent as nodes
        let glow = Loot::new().when(correct_tool(), |l| l.item("hello_wasm:glow_dust").count(2..=4).fortune_uniform(1));
        assert_eq!(reg.out.drops[0].loot, glow);
        assert!(reg.out.blocks[0].config.requires_correct_tool_for_drops, "mined_with");
        assert!(info.assets.iter().any(|(p, _)| p == "assets/hello_wasm/lang/en_us.json"));
    }

    #[test]
    fn a_package_built_for_0_1_0_still_loads() {
        // tests/packages/old: hello_wasm as it was built at v0.2.1, against weld_api 0.1.0
        let Some(bytes) = test_package("hello_wasm_0.1.0.weld") else { return };
        let package = read_package("hello_wasm_0.1.0.weld", &bytes).expect("the old package reads");
        let mut registry = Registry::new_vanilla();
        let mut reg = Registrar::new(&mut registry);
        load_packages(&mut reg, vec![package], &[]);
        assert!(reg.errors.is_empty(), "{:?}", reg.errors);
        assert_eq!(reg.out.packages[0].api_version, "0.1.0");
        assert_eq!(reg.out.blocks[0].key.to_string(), "hello_wasm:glow_block");
    }

    #[test]
    fn a_package_that_panics_or_waits_is_handled() {
        let Some(bytes) = test_package("bad_wasm.weld") else { return };
        let package = read_package("bad_wasm.weld", &bytes).expect("the test package reads");
        let mut registry = Registry::new_vanilla();
        let mut reg = Registrar::new(&mut registry);
        let started = std::time::Instant::now();
        load_packages(&mut reg, vec![package], &[]);
        // It sleeps for 10 s before panicking: waiting returns at once, the panic names the mod.
        assert!(started.elapsed() < Duration::from_secs(5), "the sleep was not stubbed");
        assert_eq!(reg.errors.len(), 1, "{:?}", reg.errors);
        assert!(reg.errors[0].starts_with("mod `bad_wasm`: (package bad_wasm.weld) `register` failed:"), "{:?}", reg.errors);
        assert!(reg.errors[0].contains("on purpose"), "{:?}", reg.errors);
        assert!(!super::super::hooks::ModRef::of("bad_wasm").has_instance(), "a failed register keeps nothing");
    }
}
