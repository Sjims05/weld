//! Changes to server types: new fields (per-object mod data), wider visibility, extra derives.

use anyhow::{Result, bail};
use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};
use syn::{Fields, Item, Visibility};

use crate::config::Field;
use crate::edit::{Edit, LineIndex};

/// A field to add, with who adds it.
pub struct NewField<'a> {
    pub field: &'a Field,
    pub mod_id: &'a str,
    pub rank: usize,
}

fn find_item<'a>(items: &'a [Item], name: &str, out: &mut Vec<&'a Item>) {
    for item in items {
        let ident = match item {
            Item::Fn(i) => Some(&i.sig.ident),
            Item::Struct(i) => Some(&i.ident),
            Item::Enum(i) => Some(&i.ident),
            Item::Union(i) => Some(&i.ident),
            Item::Mod(i) => Some(&i.ident),
            Item::Const(i) => Some(&i.ident),
            Item::Static(i) => Some(&i.ident),
            Item::Type(i) => Some(&i.ident),
            Item::Trait(i) => Some(&i.ident),
            _ => None,
        };
        if ident.is_some_and(|i| i == name) {
            out.push(item);
        }
        if let Item::Mod(m) = item
            && let Some((_, items)) = &m.content
        {
            find_item(items, name, out);
        }
    }
}

fn find_struct<'a>(ast: &'a syn::File, name: &str) -> Result<&'a syn::ItemStruct> {
    let mut found = Vec::new();
    find_item(&ast.items, name, &mut found);
    let structs: Vec<_> = found.into_iter().filter_map(|i| if let Item::Struct(s) = i { Some(s) } else { None }).collect();
    match structs.as_slice() {
        [s] => Ok(s),
        [] => bail!("struct `{name}` not found (the server may have renamed or moved it)"),
        _ => bail!("struct `{name}` is ambiguous ({} in this file)", structs.len()),
    }
}

fn derives(attrs: &[syn::Attribute]) -> Vec<String> {
    attrs
        .iter()
        .filter(|a| a.path().is_ident("derive"))
        .filter_map(|a| a.parse_args_with(Punctuated::<syn::Path, syn::Token![,]>::parse_terminated).ok())
        .flatten()
        .filter_map(|p| p.segments.last().map(|s| s.ident.to_string()))
        .collect()
}

/// Adds the fields to the struct's definition.
pub fn field_def_edits(text: &str, ast: &syn::File, target: &str, fields: &[NewField]) -> Result<Vec<Edit>> {
    let lines = LineIndex::new(text);
    let s = find_struct(ast, target)?;
    let Fields::Named(named) = &s.fields else {
        bail!("struct `{target}` has no named fields, so fields can't be added to it");
    };
    let serde = derives(&s.attrs).iter().any(|d| d == "Serialize" || d == "Deserialize");
    let rank = fields.iter().map(|f| f.rank).min().unwrap_or_default();
    let owner = format!("fields added to `{target}`");
    let mut edits = Vec::new();
    if let Some(syn::punctuated::Pair::End(last)) = named.named.pairs().next_back() {
        edits.push(Edit::open(lines.range(last).1, ",", rank, &owner));
    }
    let mut out = String::new();
    for f in fields {
        let name = &f.field.name;
        if named.named.iter().any(|x| x.ident.as_ref().is_some_and(|i| i == name)) {
            bail!("mod `{}` adds field `{name}` to `{target}`, which already has one by that name", f.mod_id);
        }
        // Saved data stays as it was: added fields aren't written or read by serde.
        let skip = if serde { "    #[serde(skip)]\n" } else { "" };
        out += &format!("    /// Added by mod `{}`.\n{skip}    pub {name}: {},\n", f.mod_id, f.field.ty);
    }
    // Before the closing brace, on lines of their own.
    let close = lines.offset(named.brace_token.span.close().start());
    let indent = text[..close].rsplit('\n').next().unwrap_or_default();
    let at = if indent.trim().is_empty() {
        close - indent.len()
    } else {
        out.insert(0, '\n');
        close
    };
    edits.push(Edit::open(at, out, rank, &owner));
    Ok(edits)
}

/// Every `Target { .. }` literal gets the new fields' starting values, and every `Target { .. }`
/// pattern without `..` gets one, wherever they are.
pub fn literal_edits(text: &str, ast: &syn::File, target: &str, fields: &[NewField]) -> Vec<Edit> {
    let lines = LineIndex::new(text);
    let inits: String = fields
        .iter()
        .map(|f| format!(" {}: {},", f.field.name, f.field.default.as_deref().unwrap_or("::core::default::Default::default()")))
        .collect();
    let mut v = Literals { target, lines: &lines, inits: &inits, in_impl: Vec::new(), edits: Vec::new() };
    v.visit_file(ast);
    v.edits
}

struct Literals<'a> {
    target: &'a str,
    lines: &'a LineIndex<'a>,
    inits: &'a str,
    /// Whether each enclosing `impl` is for the target (so `Self { .. }` means it).
    in_impl: Vec<bool>,
    edits: Vec<Edit>,
}

impl Literals<'_> {
    fn is_target(&self, path: &syn::Path) -> bool {
        let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        match segs.as_slice() {
            [only] if only == "Self" => self.in_impl.last().copied().unwrap_or(false),
            // `Target`, or `module::Target`; not an enum variant like `Kind::Target`.
            [modules @ .., last] => {
                last == self.target && modules.iter().all(|m| m.starts_with(|c: char| c.is_lowercase()))
            }
            [] => false,
        }
    }
}

impl<'ast> Visit<'ast> for Literals<'_> {
    fn visit_item_impl(&mut self, i: &'ast syn::ItemImpl) {
        let is = matches!(&*i.self_ty, syn::Type::Path(tp) if tp.path.segments.last().is_some_and(|s| s.ident == self.target));
        self.in_impl.push(is);
        visit::visit_item_impl(self, i);
        self.in_impl.pop();
    }

    fn visit_expr_struct(&mut self, e: &'ast syn::ExprStruct) {
        if self.is_target(&e.path) {
            let open = self.lines.offset(e.brace_token.span.open().start()) + 1;
            self.edits.push(Edit::open(open, self.inits, 0, "added fields"));
        }
        visit::visit_expr_struct(self, e);
    }

    fn visit_pat_struct(&mut self, p: &'ast syn::PatStruct) {
        if self.is_target(&p.path) && p.rest.is_none() {
            let (at, text) = match p.fields.pairs().next_back() {
                None => (self.lines.offset(p.brace_token.span.open().end()), " .."),
                Some(syn::punctuated::Pair::Punctuated(_, comma)) => (self.lines.range(comma).1, " .."),
                Some(syn::punctuated::Pair::End(field)) => (self.lines.range(field).1, ", .."),
            };
            self.edits.push(Edit::open(at, text, 0, "added fields"));
        }
        visit::visit_pat_struct(self, p);
    }

    fn visit_macro(&mut self, _: &'ast syn::Macro) {}
}

/// Makes `item`, `Type::field` or `Type::method` (or associated const) `pub`.
pub fn widen_edits(text: &str, ast: &syn::File, target: &str, rank: usize, owner: &str) -> Result<Vec<Edit>> {
    let lines = LineIndex::new(text);
    // (visibility, where `pub ` goes when it has none)
    let mut spots: Vec<(&Visibility, usize)> = Vec::new();
    if let Some((ty, member)) = target.split_once("::") {
        let mut found = Vec::new();
        find_item(&ast.items, ty, &mut found);
        for item in found {
            if let Item::Struct(s) = item {
                for f in &s.fields {
                    if let Some(ident) = f.ident.as_ref().filter(|i| *i == member) {
                        spots.push((&f.vis, lines.range(ident).0));
                    }
                }
            }
        }
        let mut impls = Vec::new();
        collect_impls(&ast.items, ty, &mut impls);
        for imp in impls {
            for it in &imp.items {
                match it {
                    syn::ImplItem::Fn(f) if f.sig.ident == member => spots.push((&f.vis, lines.range(&f.sig).0)),
                    syn::ImplItem::Const(c) if c.ident == member => spots.push((&c.vis, lines.range(&c.const_token).0)),
                    _ => {}
                }
            }
        }
    } else {
        let mut found = Vec::new();
        find_item(&ast.items, target, &mut found);
        for item in found {
            match item {
                Item::Fn(i) => spots.push((&i.vis, lines.range(&i.sig).0)),
                Item::Struct(i) => spots.push((&i.vis, lines.range(&i.struct_token).0)),
                Item::Enum(i) => spots.push((&i.vis, lines.range(&i.enum_token).0)),
                Item::Union(i) => spots.push((&i.vis, lines.range(&i.union_token).0)),
                Item::Mod(i) => spots.push((&i.vis, lines.range(&i.mod_token).0)),
                Item::Const(i) => spots.push((&i.vis, lines.range(&i.const_token).0)),
                Item::Static(i) => spots.push((&i.vis, lines.range(&i.static_token).0)),
                Item::Type(i) => spots.push((&i.vis, lines.range(&i.type_token).0)),
                Item::Trait(i) => spots.push((&i.vis, lines.range(&i.trait_token).0)),
                _ => {}
            }
        }
    }
    if spots.is_empty() {
        bail!("`{target}` not found (the server may have renamed or moved it)");
    }
    let mut edits = Vec::new();
    for (vis, start) in spots {
        match vis {
            Visibility::Public(_) => {}
            Visibility::Restricted(r) => {
                let (a, b) = lines.range(r);
                edits.push(Edit::replace(a, b, "pub", rank, owner));
            }
            // Trait impls can't have a visibility, and don't need one.
            Visibility::Inherited => {
                if !in_trait_impl(ast, start, &lines) {
                    edits.push(Edit::open(start, "pub ", rank, owner));
                }
            }
        }
    }
    Ok(edits)
}

fn collect_impls<'a>(items: &'a [Item], ty: &str, out: &mut Vec<&'a syn::ItemImpl>) {
    for item in items {
        match item {
            Item::Impl(imp) if imp.trait_.is_none() => {
                if matches!(&*imp.self_ty, syn::Type::Path(tp) if tp.path.segments.last().is_some_and(|s| s.ident == ty)) {
                    out.push(imp);
                }
            }
            Item::Mod(m) => {
                if let Some((_, items)) = &m.content {
                    collect_impls(items, ty, out);
                }
            }
            _ => {}
        }
    }
}

fn in_trait_impl(ast: &syn::File, offset: usize, lines: &LineIndex) -> bool {
    ast.items.iter().any(|i| {
        matches!(i, Item::Impl(imp) if imp.trait_.is_some() && {
            let (a, b) = lines.range(imp);
            a <= offset && offset < b
        })
    })
}

/// Adds traits to a struct's or enum's `#[derive(..)]`.
pub fn derive_edits(text: &str, ast: &syn::File, target: &str, traits: &[String], rank: usize, owner: &str) -> Result<Vec<Edit>> {
    let lines = LineIndex::new(text);
    let mut found = Vec::new();
    find_item(&ast.items, target, &mut found);
    let (attrs, vis, keyword) = match found.as_slice() {
        [Item::Struct(s)] => (&s.attrs, &s.vis, lines.range(&s.struct_token).0),
        [Item::Enum(e)] => (&e.attrs, &e.vis, lines.range(&e.enum_token).0),
        _ => bail!("struct or enum `{target}` not found, or more than one"),
    };
    let have = derives(attrs);
    let new: Vec<&str> = traits
        .iter()
        .filter(|t| !have.iter().any(|h| t.rsplit("::").next() == Some(h.as_str())))
        .map(String::as_str)
        .collect();
    if new.is_empty() {
        return Ok(Vec::new());
    }
    let existing = attrs.iter().filter(|a| a.path().is_ident("derive")).find_map(|a| match &a.meta {
        syn::Meta::List(list) => Some(list),
        _ => None,
    });
    let edit = match existing {
        Some(list) => {
            let close = lines.offset(list.delimiter.span().close().start());
            let tokens = list.tokens.to_string();
            let sep = if tokens.trim().is_empty() || tokens.trim_end().ends_with(',') { "" } else { ", " };
            Edit::open(close, format!("{sep}{}", new.join(", ")), rank, owner)
        }
        None => {
            let start = if matches!(vis, Visibility::Inherited) { keyword } else { lines.range(vis).0 };
            Edit::open(start, format!("#[derive({})] ", new.join(", ")), rank, owner)
        }
    };
    Ok(vec![edit])
}

/// Quick check before parsing a file: could it mention `name` at all?
pub fn mentions(text: &str, name: &str) -> bool {
    text.match_indices(name).any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let after = text[i + name.len()..].chars().next();
        let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
        !word(before) && !word(after)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = r#"
#[derive(Debug, Clone, serde::Serialize)]
pub struct Food { pub level: i32, saturation: f32 }

impl Food {
    pub const fn new() -> Self { Self { level: 20, saturation: 5.0 } }
    fn add(&mut self) {}
}

impl Default for Food { fn default() -> Self { Self::new() } }

pub enum Kind { A, B }
mod inner { pub(crate) fn helper() {} }

fn read(f: &Food) -> i32 {
    let Food { level, saturation } = f;
    let Food { level: l, .. } = f;
    let copy = Food { level: 1, ..f.clone() };
    let other = Kind::Food { level: 1 };
    let path = crate::food::Food { level: 2 };
    l
}
"#;

    fn field(name: &str, default: Option<&str>) -> Field {
        Field { file: "f.rs".into(), target: "Food".into(), name: name.into(), ty: "u32".into(), default: default.map(Into::into) }
    }

    fn run(edits: Vec<Edit>) -> String {
        let out = crate::edit::apply(SOURCE, edits).unwrap();
        syn::parse_file(&out).unwrap_or_else(|e| panic!("doesn't parse: {e}\n{out}"));
        out
    }

    #[test]
    fn fields_are_added_with_their_starting_values() {
        let ast = syn::parse_file(SOURCE).unwrap();
        let (a, b) = (field("thirst", Some("20")), field("ticks", None));
        let fields = [NewField { field: &a, mod_id: "m", rank: 0 }, NewField { field: &b, mod_id: "m", rank: 0 }];
        let mut edits = field_def_edits(SOURCE, &ast, "Food", &fields).unwrap();
        edits.extend(literal_edits(SOURCE, &ast, "Food", &fields));
        let out = run(edits);
        assert!(out.contains("saturation: f32, \n    /// Added by mod `m`.\n    #[serde(skip)]\n    pub thirst: u32,"), "{out}");
        assert!(out.contains("Self { thirst: 20, ticks: ::core::default::Default::default(), level: 20"));
        assert!(out.contains("let Food { level, saturation, .. } = f;"));
        assert!(out.contains("let Food { level: l, .. } = f;"));
        assert!(out.contains("Food { thirst: 20,"));
        assert!(out.contains("Kind::Food { level: 1 }"), "enum variants aren't the struct");
        assert!(out.contains("crate::food::Food { thirst: 20,"));
        let taken = field("level", None);
        assert!(field_def_edits(SOURCE, &ast, "Food", &[NewField { field: &taken, mod_id: "m", rank: 0 }]).is_err());
    }

    #[test]
    fn widen_makes_items_public() {
        let ast = syn::parse_file(SOURCE).unwrap();
        let out = run(widen_edits(SOURCE, &ast, "Food::saturation", 0, "m").unwrap());
        assert!(out.contains("pub saturation: f32"));
        let out = run(widen_edits(SOURCE, &ast, "Food::add", 0, "m").unwrap());
        assert!(out.contains("pub fn add(&mut self)"));
        let out = run(widen_edits(SOURCE, &ast, "helper", 0, "m").unwrap());
        assert!(out.contains("pub fn helper()"));
        let out = run(widen_edits(SOURCE, &ast, "inner", 0, "m").unwrap());
        assert!(out.contains("pub mod inner"));
        assert!(widen_edits(SOURCE, &ast, "nothing", 0, "m").is_err());
    }

    #[test]
    fn derive_adds_only_missing_traits() {
        let ast = syn::parse_file(SOURCE).unwrap();
        let traits = vec!["Clone".to_string(), "PartialEq".to_string()];
        let out = run(derive_edits(SOURCE, &ast, "Food", &traits, 0, "m").unwrap());
        assert!(out.contains("#[derive(Debug, Clone, serde::Serialize, PartialEq)]"));
        let out = run(derive_edits(SOURCE, &ast, "Kind", &traits, 0, "m").unwrap());
        assert!(out.contains("#[derive(Clone, PartialEq)] pub enum Kind"));
    }
}
