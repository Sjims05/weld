//! Weld API, in steel-core's build script: `vanilla_behavior()` for modded blocks (design, wasm.md §4).
//!
//! SteelMC's build script generates one statement per vanilla block,
//! `registry.set_behavior(&vanilla_blocks::X, Box::new(Class::new(&vanilla_blocks::X, args…)))`. From the
//! same statements this adds `weld_vanilla_behavior(source, block)`: the behaviour of `source` (a vanilla
//! block), built for `block` (the modded copy), so every vanilla class gets its own arguments for free and
//! follows SteelMC's updates. It works on the generated text (`quote`'s spacing); if that ever changes
//! shape, the build stops here with a message instead of silently leaving blocks out.
//!
//! It also adds `weld_partly_vanilla(source)`: why a copy of `source` would behave only partly as `source`
//! (design §4, "partly vanilla"), for the warning at registration. Found three ways:
//! - its constructor gets other vanilla blocks (a pumpkin stem grows vanilla pumpkins);
//! - it's in a table keyed by vanilla blocks (`build/weathering.json`: copied copper doesn't weather);
//! - SteelMC's code names it (`vanilla_blocks::SCAFFOLDING` in the scaffolding class: a copy doesn't support
//!   itself). Tests, worldgen (which only places blocks) and the generated code are left out.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const START: &str = "registry . set_behavior (& vanilla_blocks :: ";
const BOX: &str = " , Box :: new (";
const END: &str = ") ,) ;";

/// Hook (`after` the `blocks::build` call in `main`): appends `weld_vanilla_behavior` to the generated code.
pub fn add_vanilla_behavior(code: &mut String) {
    let mut arms = String::new();
    let mut count = 0;
    let mut why: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut rest = code.as_str();
    while let Some(at) = rest.find(START) {
        let stmt = &rest[at + START.len()..];
        let (block, after) = stmt.split_once(BOX).unwrap_or_else(|| unexpected(stmt));
        let end = after.find(END).unwrap_or_else(|| unexpected(stmt));
        let constructor = &after[..end];
        // `Class :: new (& vanilla_blocks :: X` then `)` or ` , more args`: the first argument becomes `block`.
        let own = format!(":: new (& vanilla_blocks :: {block}");
        let Some(at) = constructor.find(&own) else { unexpected(stmt) };
        let args = &constructor[at + own.len()..];
        if !(args.starts_with(')') || args.starts_with(" ,")) || !block.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            unexpected(stmt);
        }
        let others: BTreeSet<String> = args
            .split("vanilla_blocks :: ")
            .skip(1)
            .map(|t| t.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect::<String>().to_lowercase())
            .collect();
        if !others.is_empty() {
            let list: Vec<_> = others.into_iter().collect();
            why.entry(block.to_owned()).or_default().push(format!("it's built with other vanilla blocks ({})", list.join(", ")));
        }
        let constructor = format!("{}:: new (block{args}", &constructor[..at]);
        arms.push_str(&format!(
            "if ::core::ptr::eq(source, &vanilla_blocks::{block}) {{ return Some(Box::new({constructor})); }}\n"
        ));
        count += 1;
        rest = &after[end..];
    }
    assert!(count > 0, "Weld (weld_api): found no `set_behavior` statements in the generated block behaviours");
    partly_vanilla_from_sources(&mut why);
    let mut partly = String::new();
    for (block, reasons) in &why {
        // only blocks with a behaviour of their own can be asked for with `vanilla_behavior()`
        if arms.contains(&format!("&vanilla_blocks::{block})")) {
            let text = reasons.join("; ").replace('\\', "/").replace('"', "'");
            partly.push_str(&format!("if ::core::ptr::eq(source, &vanilla_blocks::{block}) {{ return Some(\"{text}\"); }}\n"));
        }
    }
    code.push_str(&format!(
        "\n/// Added by Weld (weld_api): the behaviour of vanilla block `source`, built for `block` (its modded \
         copy); `None` for plain blocks.\n\
         pub fn weld_vanilla_behavior(source: steel_registry::blocks::BlockRef, block: steel_registry::blocks::BlockRef) \
         -> Option<Box<dyn crate::behavior::BlockBehavior>> {{\n{arms}None\n}}\n\
         \n/// Added by Weld (weld_api): why a copy of `source` with `vanilla_behavior()` acts only partly as it.\n\
         pub fn weld_partly_vanilla(source: steel_registry::blocks::BlockRef) -> Option<&'static str> {{\n{partly}None\n}}\n"
    ));
}

/// The tables and code that name vanilla blocks (see the module's docs). Runs in the build script, whose
/// working folder is steel-core's.
fn partly_vanilla_from_sources(why: &mut BTreeMap<String, Vec<String>>) {
    for table in ["weathering", "waxables", "candle_cakes", "skull_types"] {
        // A table SteelMC drops or renames only means fewer warnings, so a missing one is skipped.
        let Ok(text) = std::fs::read_to_string(format!("build/{table}.json")) else { continue };
        let names: BTreeSet<&str> = text.split('"').skip(1).step_by(2).collect();
        for name in names {
            if name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') {
                why.entry(name.to_uppercase()).or_default().push(format!("it's in SteelMC's {table} table"));
            }
        }
    }
    let mut named: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    scan(Path::new("src"), &mut named);
    for (block, files) in named {
        let shown: Vec<_> = files.iter().take(3).cloned().collect();
        let more = if files.len() > 3 { format!(" and {} more", files.len() - 3) } else { String::new() };
        why.entry(block).or_default().push(format!("SteelMC's code names it ({}{more})", shown.join(", ")));
    }
}

fn scan(dir: &Path, named: &mut BTreeMap<String, BTreeSet<String>>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let shown = path.strip_prefix("src").unwrap_or(&path).to_string_lossy().replace('\\', "/");
        let left_out = ["generated", "mods", "worldgen", "test", "fixture"].iter().any(|w| shown.split('/').any(|part| part.contains(w)));
        if left_out {
            continue;
        }
        if path.is_dir() {
            scan(&path, named);
        } else if shown.ends_with(".rs") {
            let Ok(text) = std::fs::read_to_string(&path) else { continue };
            let code = text.split("#[cfg(test)]").next().unwrap_or("");
            for part in code.split("vanilla_blocks::").skip(1) {
                let name: String = part.chars().take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_').collect();
                if !name.is_empty() {
                    named.entry(name).or_default().insert(shown.clone());
                }
            }
        }
    }
}

fn unexpected(stmt: &str) -> ! {
    let shown: String = stmt.chars().take(200).collect();
    panic!("Weld (weld_api): SteelMC's generated block behaviours changed shape, near `{shown}`; update insert/steel_core_build.rs")
}
