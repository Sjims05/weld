//! A test package (step 6b): the same registration a woven mod would do, built as WebAssembly.

use weld_mod::prelude::*;

pub fn register(reg: &mut Registrar) {
    weld_mod::log::info(&format!("registering as {}", reg.owner()));
    let block = reg
        .block("glow_block")
        .copy_of("minecraft:glowstone")
        .looks_like("minecraft:sea_lantern")
        .strength(1.0)
        .register();
    reg.block_item(block);
    reg.block_tag("minecraft:mineable/pickaxe", block);
    reg.item("glow_dust").copy_of("minecraft:glowstone_dust").name("Glow Dust").register();
}

weld_mod::export!(register);
