//! The content list and the start check (design, cross-cutting §3, points 1–2).
//!
//! `weld-content.toml`, at the save root, lists every mod that ever added content to this save, with
//! its blocks (and their properties and values), its items, and what each looks like to vanilla
//! clients. It's a union: nothing is taken out when a mod is missing for one start. Before any world
//! loads, the registry is compared with it, and the start stops cleanly on anything the save could
//! contain that this server no longer has. The list is written only after the check passes.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use steel_utils::Identifier;

use super::Registered;
use super::migrate::Migrations;

/// The file's name, at the save root.
pub const FILE: &str = "weld-content.toml";

/// What a save may contain from mods.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentList {
    #[serde(default)]
    pub mods: BTreeMap<String, ModContent>,
}

/// One mod's content.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModContent {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    #[serde(default)]
    pub blocks: BTreeMap<String, BlockContent>,
    #[serde(default)]
    pub items: BTreeMap<String, ItemContent>,
}

/// A block: its properties (name → every value) and its look-alike.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockContent {
    pub looks_like: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub properties: BTreeMap<String, Vec<String>>,
}

/// An item and its look-alike.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemContent {
    pub looks_like: String,
}

/// The list's entry for a mod, made with its version if it's new.
fn mod_entry<'l>(list: &'l mut ContentList, id: &str, versions: &[(&str, &str)]) -> &'l mut ModContent {
    list.mods.entry(id.to_owned()).or_insert_with(|| ModContent {
        version: versions.iter().find(|(m, _)| *m == id).map(|(_, v)| (*v).to_owned()).unwrap_or_default(),
        ..ModContent::default()
    })
}

impl ContentList {
    /// What this server registered. A mod's content is everything in its namespace.
    #[must_use]
    pub fn current(registered: &Registered, versions: &[(&str, &str)]) -> Self {
        let mut list = Self::default();
        for look in &registered.look_alikes {
            let key = look.modded.to_string();
            let m = mod_entry(&mut list, &look.modded.namespace, versions);
            match look.kind {
                super::Kind::Block => {
                    let block = registered.blocks.iter().find(|b| b.key == look.modded).expect("a registered block");
                    let properties = block
                        .properties
                        .iter()
                        .map(|p| {
                            (p.get_name().to_owned(), p.get_possible_value_names().iter().map(|v| (*v).to_owned()).collect())
                        })
                        .collect();
                    m.blocks.insert(key, BlockContent { looks_like: look.vanilla.to_string(), properties });
                }
                super::Kind::Item => {
                    m.items.insert(key, ItemContent { looks_like: look.vanilla.to_string() });
                }
            }
        }
        list
    }

    /// Everything in either list; for anything in both, this server's (`now`) details win.
    #[must_use]
    pub fn union(&self, now: &Self) -> Self {
        let mut out = self.clone();
        for (id, m) in &now.mods {
            let o = out.mods.entry(id.clone()).or_default();
            if !m.version.is_empty() {
                o.version.clone_from(&m.version);
            }
            o.blocks.extend(m.blocks.iter().map(|(k, v)| (k.clone(), v.clone())));
            o.items.extend(m.items.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        out
    }

    /// What the save has (`self`) that this server (`now`) can't load, after `migrations` (renamed
    /// blocks, added properties with a default). Empty means the start may go on.
    #[must_use]
    pub fn problems(&self, now: &Self, migrations: &Migrations) -> Vec<String> {
        let mut out = Vec::new();
        for (id, saved) in &self.mods {
            let Some(current) = now.mods.get(id) else {
                let version = if saved.version.is_empty() { String::new() } else { format!(" {}", saved.version) };
                out.push(format!(
                    "mod `{id}`{version} was removed, but this world was played with it ({} block(s), {} item(s))",
                    saved.blocks.len(),
                    saved.items.len()
                ));
                continue;
            };
            for (key, block) in &saved.blocks {
                let now_key = key.parse().map(|k: Identifier| migrations.renamed(&k).to_string()).unwrap_or_else(|_| key.clone());
                let Some(now_block) = current.blocks.get(&now_key) else {
                    out.push(format!("block `{key}` (mod `{id}`) was removed"));
                    continue;
                };
                let defaults: Vec<String> = now_key
                    .parse::<Identifier>()
                    .map(|k| migrations.defaults_for(&k).map(|(p, _)| p.to_owned()).collect())
                    .unwrap_or_default();
                for (property, values) in &block.properties {
                    let Some(now_values) = now_block.properties.get(property) else {
                        out.push(format!("block `{key}` lost its property `{property}`"));
                        continue;
                    };
                    for value in values.iter().filter(|v| !now_values.contains(v)) {
                        out.push(format!("block `{key}`'s property `{property}` lost its value `{value}`"));
                    }
                }
                for property in now_block
                    .properties
                    .keys()
                    .filter(|p| !block.properties.contains_key(*p) && !defaults.contains(*p))
                {
                    out.push(format!(
                        "block `{now_key}` gained the property `{property}`: blocks saved without it can't load \
                         (its mod can give old saves a default with `migrate_property`)"
                    ));
                }
            }
            for key in saved.items.keys().filter(|k| !current.items.contains_key(*k)) {
                out.push(format!("item `{key}` (mod `{id}`) was removed"));
            }
        }
        out
    }

    /// Reads the list; a missing file is an empty list.
    pub fn read(path: &Path) -> Result<Self, String> {
        match fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|e| format!("{} can't be read: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("{} can't be read: {e}", path.display())),
        }
    }

    /// Writes the list (through a temporary file, so a crash can't leave half a list).
    pub fn write(&self, path: &Path) -> Result<(), String> {
        let text = format!(
            "# Written by Weld: every mod content this save may contain. Don't edit it by hand unless\n\
             # you know the world has none of an entry's content left (back the save up first).\n\n{}",
            toml::to_string_pretty(self).map_err(|e| e.to_string())?
        );
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, text).and_then(|()| fs::rename(&tmp, path)).map_err(|e| format!("can't write {}: {e}", path.display()))
    }
}

/// Compares the save at `save_root` with this server's content; on success, writes the updated list.
pub fn check(save_root: &Path, registered: &Registered, versions: &[(&str, &str)]) -> Result<(), String> {
    let path = save_root.join(FILE);
    let saved = ContentList::read(&path)?;
    let now = ContentList::current(registered, versions);
    let problems = saved.problems(&now, &registered.migrations);
    if !problems.is_empty() {
        let mut message = String::from("Weld: this world can't be loaded with these mods:\n");
        for p in &problems {
            let _ = writeln!(message, "  - {p}");
        }
        let _ = write!(
            message,
            "Re-add what's missing. If the world has none of it left, remove its entry from {} (back the save up \
             first); a `weld steel world remove-mod` command that converts it safely is planned.",
            path.display()
        );
        return Err(message);
    }
    let merged = saved.union(&now);
    if merged != saved {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("can't create {}: {e}", dir.display()))?;
        }
        merged.write(&path)?;
    }
    Ok(())
}

/// The save root, captured when the server resolves its worlds (see the hooks in `weld_api`).
pub(super) static SAVE_ROOT: Mutex<Option<PathBuf>> = Mutex::new(None);

#[cfg(test)]
mod tests {
    use super::{BlockContent, ContentList, ItemContent, Migrations, ModContent};

    fn gems(properties: &[(&str, &[&str])]) -> ContentList {
        let mut m = ModContent { version: "0.1.0".into(), ..ModContent::default() };
        m.blocks.insert(
            "gems:ruby_ore".into(),
            BlockContent {
                looks_like: "minecraft:redstone_ore".into(),
                properties: properties.iter().map(|(p, v)| ((*p).into(), v.iter().map(|s| (*s).into()).collect())).collect(),
            },
        );
        m.items.insert("gems:ruby".into(), ItemContent { looks_like: "minecraft:emerald".into() });
        let mut list = ContentList::default();
        list.mods.insert("gems".into(), m);
        list
    }

    #[test]
    fn the_same_content_has_no_problems_and_round_trips() {
        let list = gems(&[("lit", &["true", "false"])]);
        assert!(list.problems(&list, &Migrations::default()).is_empty());
        let dir = std::env::temp_dir().join(format!("weld-content-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(super::FILE);
        list.write(&path).unwrap();
        assert_eq!(ContentList::read(&path).unwrap(), list);
        assert_eq!(ContentList::read(&dir.join("missing.toml")).unwrap(), ContentList::default());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn removals_and_added_properties_are_problems() {
        let saved = gems(&[("lit", &["true", "false"])]);
        assert_eq!(saved.problems(&ContentList::default(), &Migrations::default()).len(), 1, "a removed mod is one problem");
        assert!(saved.problems(&ContentList::default(), &Migrations::default())[0].contains("mod `gems` 0.1.0 was removed"));

        let mut no_item = saved.clone();
        no_item.mods.get_mut("gems").unwrap().items.clear();
        assert_eq!(saved.problems(&no_item, &Migrations::default()), ["item `gems:ruby` (mod `gems`) was removed"]);

        let fewer_values = gems(&[("lit", &["true"])]);
        assert_eq!(saved.problems(&fewer_values, &Migrations::default()), ["block `gems:ruby_ore`'s property `lit` lost its value `false`"]);

        let no_property = gems(&[]);
        assert_eq!(saved.problems(&no_property, &Migrations::default()), ["block `gems:ruby_ore` lost its property `lit`"]);

        let added = gems(&[("lit", &["true", "false"]), ("facing", &["north"])]);
        let problems = saved.problems(&added, &Migrations::default());
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("gained the property `facing`"));
    }

    #[test]
    fn migrations_cover_a_rename_and_an_added_property() {
        let saved = gems(&[]);
        let mut now = gems(&[("lit", &["true", "false"])]);
        let m = now.mods.get_mut("gems").unwrap();
        let ore = m.blocks.remove("gems:ruby_ore").unwrap();
        m.blocks.insert("gems:ruby_lamp".into(), ore);
        assert_eq!(saved.problems(&now, &Migrations::default()).len(), 1, "without migrations: the block was removed");

        let rename_only = Migrations { renames: vec![("gems:ruby_ore".parse().unwrap(), "gems:ruby_lamp".parse().unwrap())], ..Migrations::default() };
        let p = saved.problems(&now, &rename_only);
        assert!(p.len() == 1 && p[0].contains("`gems:ruby_lamp` gained the property `lit`"), "{p:?}");

        let both = Migrations {
            defaults: vec![("gems:ruby_lamp".parse().unwrap(), "lit".into(), "false".into())],
            ..rename_only
        };
        assert!(saved.problems(&now, &both).is_empty());
    }

    #[test]
    fn adding_content_is_fine_and_the_list_is_a_union() {
        let saved = gems(&[]);
        let mut more = saved.clone();
        more.mods.get_mut("gems").unwrap().items.insert("gems:sapphire".into(), ItemContent { looks_like: "minecraft:diamond".into() });
        more.mods.insert("other".into(), ModContent::default());
        assert!(saved.problems(&more, &Migrations::default()).is_empty(), "added content is fine");

        // a mod missing for one start isn't forgotten
        let merged = more.union(&ContentList::default());
        assert!(merged.mods.contains_key("gems") && merged.mods.contains_key("other"));
        assert!(!merged.problems(&ContentList::default(), &Migrations::default()).is_empty());
    }

    #[test]
    fn the_check_writes_the_list_only_when_it_passes() {
        let dir = std::env::temp_dir().join(format!("weld-content-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let registered = super::super::Registered::default();
        super::check(&dir, &registered, &[]).expect("an empty save and no mods pass");
        assert!(!dir.join(super::FILE).exists(), "nothing to record, nothing written");

        std::fs::create_dir_all(&dir).unwrap();
        gems(&[]).write(&dir.join(super::FILE)).unwrap();
        let before = std::fs::read(dir.join(super::FILE)).unwrap();
        let err = super::check(&dir, &registered, &[]).unwrap_err();
        assert!(err.contains("mod `gems` 0.1.0 was removed"), "{err}");
        assert_eq!(std::fs::read(dir.join(super::FILE)).unwrap(), before, "a failed check leaves the list as it was");
        let _ = std::fs::remove_dir_all(dir);
    }
}
