//! The content bundle (design, phase2 §3, "Weld Client v1"): one zip per server that Weld Client
//! installs. It holds the content list (`weld/content.json`: every modded block and item in
//! registration order) and the mods' assets, plus a `pack.mcmeta`, so the same file is also a
//! resource pack.
//!
//! The zip is built to be **deterministic**: entries sorted by name, a fixed date, no extra fields,
//! and stored rather than compressed (PNGs are compressed already, and the connection compresses
//! the rest). So the same content always gives the same bytes, and its SHA-256 is its identity: a
//! client with that hash has exactly this server's content, in this order.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::OnceLock;

use sha2::{Digest as _, Sha256};
use steel_utils::version::RESOURCE_PACK_VERSION;

use crate::mods::ASSETS;

use super::{Kind, Registered};

/// The bundle layout's version. A client that only knows older formats asks for an update
/// instead of downloading.
pub const BUNDLE_FORMAT: u32 = 1;

/// A built bundle: its bytes and their SHA-256.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bundle {
    pub bytes: Vec<u8>,
    pub sha256: [u8; 32],
}

impl Bundle {
    /// The hash as lowercase hex, the way files and logs name a bundle.
    #[must_use]
    pub fn hex(&self) -> String {
        hex(&self.sha256)
    }
}

static BUNDLE: OnceLock<Bundle> = OnceLock::new();

/// This server's bundle, built once from what was registered and the mods' assets; `None` until the
/// registry has been built.
#[must_use]
pub fn bundle() -> Option<&'static Bundle> {
    if let Some(b) = BUNDLE.get() {
        return Some(b);
    }
    let registered = super::registered()?;
    Some(BUNDLE.get_or_init(|| {
        // The woven mods' embedded assets, then each package's.
        let mut assets: Vec<(&str, &[u8])> = ASSETS.to_vec();
        for p in &registered.packages {
            assets.extend(p.assets.iter().map(|(path, bytes)| (path.as_str(), bytes.as_slice())));
        }
        build(registered, &assets)
    }))
}

/// Builds the bundle from a registration and the mods' assets (paths like
/// `assets/<mod>/textures/block/x.png`).
#[must_use]
pub fn build(registered: &Registered, assets: &[(&str, &[u8])]) -> Bundle {
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (path, bytes) in assets {
        files.insert((*path).to_owned(), bytes.to_vec());
    }
    files.insert("pack.mcmeta".into(), pack_mcmeta().into_bytes());
    files.insert("weld/content.json".into(), content_json(registered).into_bytes());
    // Names a mod doesn't translate itself: from what it registered.
    for (namespace, lang) in missing_names(registered, &files) {
        files.insert(format!("assets/{namespace}/lang/en_us.json"), lang.into_bytes());
    }
    let bytes = zip_stored(&files);
    let sha256 = Sha256::digest(&bytes).into();
    Bundle { bytes, sha256 }
}

fn pack_mcmeta() -> String {
    let (major, minor) = pack_version(RESOURCE_PACK_VERSION);
    format!(
        "{{\n  \"pack\": {{\n    \"description\": \"Content of a server built with Weld\",\n    \
         \"min_format\": [{major}, {minor}],\n    \"max_format\": [{major}, {minor}]\n  }}\n}}\n"
    )
}

/// `"75.0"` → (75, 0); a plain `"75"` → (75, 0).
fn pack_version(text: &str) -> (u32, u32) {
    let mut parts = text.split('.').map(|p| p.parse().unwrap_or(0));
    (parts.next().unwrap_or(0), parts.next().unwrap_or(0))
}

/// One `en_us.json` per namespace that has modded entries but no language file of its own.
fn missing_names(registered: &Registered, files: &BTreeMap<String, Vec<u8>>) -> BTreeMap<String, String> {
    let mut by_namespace: BTreeMap<String, Vec<(String, &str)>> = BTreeMap::new();
    for e in &registered.client {
        let key = match e.kind {
            Kind::Block => format!("block.{}.{}", e.id.namespace, e.id.path),
            // A block item uses its block's name.
            Kind::Item if e.block_item => continue,
            Kind::Item => format!("item.{}.{}", e.id.namespace, e.id.path),
        };
        by_namespace.entry(e.id.namespace.to_string()).or_default().push((key, &e.name));
    }
    by_namespace
        .into_iter()
        .filter(|(ns, _)| !files.contains_key(&format!("assets/{ns}/lang/en_us.json")))
        .map(|(ns, names)| {
            let mut out = String::from("{\n");
            for (i, (key, name)) in names.iter().enumerate() {
                let comma = if i + 1 < names.len() { "," } else { "" };
                let _ = writeln!(out, "  {}: {}{comma}", json_text(key), json_text(name));
            }
            out.push_str("}\n");
            (ns, out)
        })
        .collect()
}

/// The content list Weld Client registers from: every modded block and item in registration
/// order, so the client gets the same ids, plus vanilla's counts and the game version, so a
/// client whose ids would differ can tell.
#[must_use]
pub fn content_json(registered: &Registered) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{{");
    let _ = writeln!(out, "  \"bundle_format\": {BUNDLE_FORMAT},");
    let _ = writeln!(out, "  \"minecraft\": {},", json_text(steel_utils::MC_VERSION));
    let _ = writeln!(out, "  \"vanilla_blocks\": {},", registered.vanilla_blocks);
    let _ = writeln!(out, "  \"vanilla_states\": {},", registered.vanilla_states);
    let _ = writeln!(out, "  \"vanilla_items\": {},", registered.vanilla_items);
    let _ = writeln!(out, "  \"entries\": [");
    for (i, e) in registered.client.iter().enumerate() {
        let kind = match e.kind {
            Kind::Block => "block",
            Kind::Item if e.block_item => "block_item",
            Kind::Item => "item",
        };
        let comma = if i + 1 < registered.client.len() { "," } else { "" };
        let _ = writeln!(
            out,
            "    {{ \"kind\": \"{kind}\", \"id\": {}, \"copy_of\": {}, \"looks_like\": {}, \"name\": {} }}{comma}",
            json_text(&e.id.to_string()),
            json_text(&e.copy_of.to_string()),
            json_text(&e.looks_like.to_string()),
            json_text(&e.name)
        );
    }
    let _ = writeln!(out, "  ]");
    let _ = writeln!(out, "}}");
    out
}

fn json_text(s: &str) -> String {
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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// A zip of stored (uncompressed) entries, in the map's (sorted) order, every one dated
/// 1980-01-01 00:00 and without extra fields, so equal input gives equal bytes.
fn zip_stored(files: &BTreeMap<String, Vec<u8>>) -> Vec<u8> {
    const DATE_1980_01_01: u16 = (1 << 5) | 1;
    const UTF8_NAMES: u16 = 1 << 11;
    let u16le = |out: &mut Vec<u8>, v: u16| out.extend_from_slice(&v.to_le_bytes());
    let u32le = |out: &mut Vec<u8>, v: u32| out.extend_from_slice(&v.to_le_bytes());
    let len32 = |n: usize| u32::try_from(n).expect("a bundle is far below 4 GiB");

    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in files {
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let crc = crc.sum();
        let offset = len32(out.len());
        let name_len = u16::try_from(name.len()).expect("asset paths are short");

        u32le(&mut out, 0x0403_4b50);
        for v in [20, UTF8_NAMES, 0, 0, DATE_1980_01_01] {
            u16le(&mut out, v);
        }
        u32le(&mut out, crc);
        u32le(&mut out, len32(data.len()));
        u32le(&mut out, len32(data.len()));
        u16le(&mut out, name_len);
        u16le(&mut out, 0);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);

        u32le(&mut central, 0x0201_4b50);
        for v in [20, 20, UTF8_NAMES, 0, 0, DATE_1980_01_01] {
            u16le(&mut central, v);
        }
        u32le(&mut central, crc);
        u32le(&mut central, len32(data.len()));
        u32le(&mut central, len32(data.len()));
        for v in [name_len, 0, 0, 0, 0] {
            u16le(&mut central, v);
        }
        u32le(&mut central, 0);
        u32le(&mut central, offset);
        central.extend_from_slice(name.as_bytes());
    }
    let central_offset = len32(out.len());
    let count = u16::try_from(files.len()).expect("fewer than 65,536 files");
    out.extend_from_slice(&central);
    u32le(&mut out, 0x0605_4b50);
    for v in [0, 0, count, count] {
        u16le(&mut out, v);
    }
    u32le(&mut out, len32(central.len()));
    u32le(&mut out, central_offset);
    u16le(&mut out, 0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mods::weld_api::ClientEntry;
    use steel_utils::Identifier;

    fn registered() -> Registered {
        let entry = |kind, path: &'static str, block_item, name: &str| ClientEntry {
            kind,
            id: Identifier::new_static("gems", path),
            copy_of: Identifier::vanilla_static("stone"),
            looks_like: Identifier::vanilla_static("stone"),
            name: name.into(),
            block_item,
        };
        Registered {
            vanilla_blocks: 10,
            vanilla_states: 20,
            vanilla_items: 30,
            client: vec![
                entry(Kind::Block, "ruby_ore", false, "Ruby Ore"),
                entry(Kind::Item, "ruby_ore", true, "Ruby Ore"),
                entry(Kind::Item, "ruby", false, "Ruby \"red\""),
            ],
            ..Registered::default()
        }
    }

    /// The entries of a stored zip, read back by following its central directory.
    fn read_zip(bytes: &[u8]) -> BTreeMap<String, Vec<u8>> {
        let u16at = |i: usize| u16::from_le_bytes([bytes[i], bytes[i + 1]]) as usize;
        let u32at = |i: usize| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap()) as usize;
        let end = bytes.len() - 22;
        assert_eq!(u32at(end), 0x0605_4b50);
        let (count, mut at) = (u16at(end + 10), u32at(end + 16));
        let mut out = BTreeMap::new();
        for _ in 0..count {
            assert_eq!(u32at(at), 0x0201_4b50);
            assert_eq!(u16at(at + 10), 0, "stored, not compressed");
            let (size, name_len, local) = (u32at(at + 24), u16at(at + 28), u32at(at + 42));
            let name = String::from_utf8(bytes[at + 46..at + 46 + name_len].to_vec()).unwrap();
            let data_at = local + 30 + u16at(local + 26);
            out.insert(name, bytes[data_at..data_at + size].to_vec());
            at += 46 + name_len;
        }
        out
    }

    #[test]
    fn the_same_content_gives_the_same_bundle() {
        let assets: &[(&str, &[u8])] = &[("assets/gems/textures/item/ruby.png", b"png"), ("assets/gems/models/item/ruby.json", b"{}")];
        let a = build(&registered(), assets);
        let mut reversed = assets.to_vec();
        reversed.reverse();
        assert_eq!(a, build(&registered(), &reversed), "the order assets are listed in doesn't matter");
        let mut other = registered();
        other.client.swap(1, 2);
        assert_ne!(a.sha256, build(&other, assets).sha256, "the registration order is part of the identity");
    }

    #[test]
    fn it_holds_the_content_list_the_assets_and_a_pack_mcmeta() {
        let b = build(&registered(), &[("assets/gems/textures/item/ruby.png", b"png")]);
        let files = read_zip(&b.bytes);
        assert_eq!(
            files.keys().map(String::as_str).collect::<Vec<_>>(),
            ["assets/gems/lang/en_us.json", "assets/gems/textures/item/ruby.png", "pack.mcmeta", "weld/content.json"]
        );
        assert_eq!(files["assets/gems/textures/item/ruby.png"], b"png");
        let content: serde_json::Value = serde_json::from_slice(&files["weld/content.json"]).unwrap();
        assert_eq!(content["bundle_format"], 1);
        assert_eq!(content["entries"][2]["id"], "gems:ruby");
        let pack: serde_json::Value = serde_json::from_slice(&files["pack.mcmeta"]).unwrap();
        assert!(pack["pack"]["min_format"][0].as_u64().unwrap() > 0);
    }

    #[test]
    fn names_are_filled_in_only_where_a_mod_has_none() {
        let files = read_zip(&build(&registered(), &[]).bytes);
        let lang: serde_json::Value = serde_json::from_slice(&files["assets/gems/lang/en_us.json"]).unwrap();
        assert_eq!(lang["block.gems.ruby_ore"], "Ruby Ore");
        assert_eq!(lang["item.gems.ruby"], "Ruby \"red\"");
        assert!(lang.get("item.gems.ruby_ore").is_none(), "a block item uses its block's name");

        let own: &[(&str, &[u8])] = &[("assets/gems/lang/en_us.json", b"{\"item.gems.ruby\": \"Rubin\"}")];
        let files = read_zip(&build(&registered(), own).bytes);
        assert_eq!(files["assets/gems/lang/en_us.json"], own[0].1, "the mod's own file is kept");
    }
}
