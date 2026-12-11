//! Weld API, in steel-core's build script: `vanilla_behavior()` for modded blocks (design, wasm.md §4).
//!
//! SteelMC's build script generates one statement per vanilla block,
//! `registry.set_behavior(&vanilla_blocks::X, Box::new(Class::new(&vanilla_blocks::X, args…)))`. From the
//! same statements this adds `weld_vanilla_behavior(source, block)`: the behaviour of `source` (a vanilla
//! block), built for `block` (the modded copy), so every vanilla class gets its own arguments for free and
//! follows SteelMC's updates. It works on the generated text (`quote`'s spacing); if that ever changes
//! shape, the build stops here with a message instead of silently leaving blocks out.

const START: &str = "registry . set_behavior (& vanilla_blocks :: ";
const BOX: &str = " , Box :: new (";
const END: &str = ") ,) ;";

/// Hook (`after` the `blocks::build` call in `main`): appends `weld_vanilla_behavior` to the generated code.
pub fn add_vanilla_behavior(code: &mut String) {
    let mut arms = String::new();
    let mut count = 0;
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
        let constructor = format!("{}:: new (block{args}", &constructor[..at]);
        arms.push_str(&format!(
            "if ::core::ptr::eq(source, &vanilla_blocks::{block}) {{ return Some(Box::new({constructor})); }}\n"
        ));
        count += 1;
        rest = &after[end..];
    }
    assert!(count > 0, "Weld (weld_api): found no `set_behavior` statements in the generated block behaviours");
    code.push_str(&format!(
        "\n/// Added by Weld (weld_api): the behaviour of vanilla block `source`, built for `block` (its modded \
         copy); `None` for plain blocks.\n\
         pub fn weld_vanilla_behavior(source: steel_registry::blocks::BlockRef, block: steel_registry::blocks::BlockRef) \
         -> Option<Box<dyn crate::behavior::BlockBehavior>> {{\n{arms}None\n}}\n"
    ));
}

fn unexpected(stmt: &str) -> ! {
    let shown: String = stmt.chars().take(200).collect();
    panic!("Weld (weld_api): SteelMC's generated block behaviours changed shape, near `{shown}`; update insert/steel_core_build.rs")
}
