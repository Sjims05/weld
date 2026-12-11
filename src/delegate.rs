//! `[[delegate]]`: an `impl Trait for <a mod's struct>` generated from the trait itself, so every method is
//! covered, including ones the server adds later (a hand-written delegate would silently fall back to the
//! trait's default for those). Each method passes the call on to a field, except the ones the struct
//! implements itself (`own`, inherent methods with the trait's signature) or leaves to the default (`skip`).
//!
//! The impl is appended to the file defining the trait, where every name in the signatures resolves as it
//! does in the trait.

use anyhow::{Result, bail};
use quote::ToTokens;
use syn::{FnArg, Pat, TraitItem};

use crate::config::Delegate;
use crate::edit::Edit;

/// The edit adding the impl; `for_path` is the struct's full path (`crate::mods::<id>::<for>`).
pub fn edits(text: &str, ast: &syn::File, d: &Delegate, for_path: &str, rank: usize, owner: &str) -> Result<Vec<Edit>> {
    let Some(tr) = ast.items.iter().find_map(|item| match item {
        syn::Item::Trait(t) if t.ident == d.trait_name => Some(t),
        _ => None,
    }) else {
        bail!("no trait `{}` at the top level of {}", d.trait_name, d.file)
    };
    let methods: Vec<&syn::TraitItemFn> = tr
        .items
        .iter()
        .filter_map(|i| match i {
            TraitItem::Fn(f) => Some(f),
            _ => None,
        })
        .collect();
    for name in d.own.iter().chain(&d.skip) {
        if !methods.iter().any(|m| m.sig.ident == name) {
            bail!("`{}` has no method `{name}`", d.trait_name);
        }
    }
    let mut body = String::new();
    for m in methods {
        let name = m.sig.ident.to_string();
        if d.skip.contains(&name) {
            continue;
        }
        let sig = &m.sig;
        if !sig.generics.params.is_empty() || sig.asyncness.is_some() || sig.variadic.is_some() {
            bail!("`{}::{name}` has a shape `[[delegate]]` can't pass on yet (generics or async)", d.trait_name);
        }
        let Some(FnArg::Receiver(receiver)) = sig.inputs.first() else {
            bail!("`{}::{name}` has no `self`", d.trait_name);
        };
        if receiver.reference.is_none() {
            bail!("`{}::{name}` takes `self` by value", d.trait_name);
        }
        // Arguments get plain names (the trait's may be patterns or `_`).
        let mut params = vec![receiver.to_token_stream().to_string()];
        let mut args = Vec::new();
        for (i, input) in sig.inputs.iter().skip(1).enumerate() {
            let FnArg::Typed(t) = input else { unreachable!("only the first input is `self`") };
            let arg = match &*t.pat {
                Pat::Ident(p) if p.subpat.is_none() => p.ident.to_string().trim_start_matches('_').to_owned(),
                _ => String::new(),
            };
            let arg = if arg.is_empty() || args.contains(&arg) { format!("arg{i}") } else { arg };
            params.push(format!("{arg}: {}", t.ty.to_token_stream()));
            args.push(arg);
        }
        let output = sig.output.to_token_stream().to_string();
        let cfgs: String = m
            .attrs
            .iter()
            .filter(|a| a.path().is_ident("cfg"))
            .map(|a| format!("    {}\n", a.to_token_stream()))
            .collect();
        let call = if d.own.contains(&name) {
            format!("{for_path}::{name}({})", std::iter::once("self".to_owned()).chain(args).collect::<Vec<_>>().join(", "))
        } else {
            format!("self.{}.{name}({})", d.field, args.join(", "))
        };
        body.push_str(&format!("{cfgs}    fn {name}({}) {output} {{\n        {call}\n    }}\n", params.join(", ")));
    }
    let trait_name = &d.trait_name;
    let text_end = text.len();
    let generated = format!(
        "\n/// Added by Weld for {owner}: every method passes the call on to `{field}`, except the ones \
         `{for_path}` implements itself.\n#[allow(clippy::all, clippy::pedantic, unused_qualifications)]\n\
         impl {trait_name} for {for_path} {{\n{body}}}\n",
        field = d.field
    );
    Ok(vec![Edit::open(text_end, generated, rank, owner)])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delegate(own: &[&str], skip: &[&str]) -> Delegate {
        Delegate {
            file: "b.rs".into(),
            trait_name: "Behavior".into(),
            for_type: "Adapter".into(),
            field: "base".into(),
            own: own.iter().map(|s| (*s).to_owned()).collect(),
            skip: skip.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    const TRAIT: &str = "
pub trait Behavior: Send {
    #[cfg(feature = \"test\")]
    fn type_name(&self) -> &'static str { \"\" }
    #[must_use]
    fn drops(&self, _state: u16, ctx: &Ctx<'_>) -> Option<Vec<u8>> { None }
    fn tick(&self, (a, b): (u8, u8), _: u8) {}
    #[cfg(unix)]
    fn mutate(&mut self, world: &Arc<World>) -> bool;
}
";

    fn run(own: &[&str], skip: &[&str]) -> Result<String> {
        let ast = syn::parse_file(TRAIT).unwrap();
        let mut list = edits(TRAIT, &ast, &delegate(own, skip), "crate::mods::m::Adapter", 1, "mod `m`")?;
        Ok(list.remove(0).text)
    }

    #[test]
    fn every_method_is_passed_on_except_own_and_skipped() {
        let out = run(&["drops"], &["type_name"]).unwrap();
        assert!(out.contains("impl Behavior for crate::mods::m::Adapter {"), "{out}");
        assert!(!out.contains("fn type_name"), "skipped: {out}");
        assert!(out.contains("fn drops(& self, state: u16, ctx: & Ctx < '_ >) -> Option < Vec < u8 > > {\n        crate::mods::m::Adapter::drops(self, state, ctx)"), "{out}");
        assert!(out.contains("fn tick(& self, arg0: (u8 , u8), arg1: u8)  {\n        self.base.tick(arg0, arg1)"), "{out}");
        // `cfg` attributes are kept (other attributes, such as `must_use`, belong to the trait).
        assert!(out.contains("# [cfg (unix)]\n    fn mutate(& mut self, world: & Arc < World >) -> bool {\n        self.base.mutate(world)"), "{out}");
        assert!(!out.contains("must_use"), "{out}");
        assert!(syn::parse_file(&out).is_ok(), "valid Rust: {out}");
    }

    #[test]
    fn unknown_names_and_traits_are_errors() {
        assert!(run(&["drop"], &[]).unwrap_err().to_string().contains("has no method `drop`"));
        let ast = syn::parse_file(TRAIT).unwrap();
        let mut d = delegate(&[], &[]);
        d.trait_name = "Other".into();
        assert!(edits(TRAIT, &ast, &d, "X", 1, "m").unwrap_err().to_string().contains("no trait `Other`"));
    }
}
