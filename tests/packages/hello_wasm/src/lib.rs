//! A test package (steps 6b, 6d): the same registration a woven mod would do, built as WebAssembly, with
//! declared drops sent as loot nodes.

use weld_mod::loot::correct_tool;
use weld_mod::prelude::*;

pub fn register(reg: &mut Registrar) {
    weld_mod::log::info(&format!("registering as {}", reg.owner()));
    let block = reg
        .block("glow_block")
        .copy_of("minecraft:glowstone")
        .looks_like("minecraft:sea_lantern")
        .strength(1.0)
        .mined_with(Tool::Pickaxe, Tier::Wood)
        .drops(Loot::new().when(correct_tool(), |l| l.item("hello_wasm:glow_dust").count(2..=4).fortune_uniform(1)))
        .register();
    reg.block_item(block);
    reg.block_tag("minecraft:mineable/pickaxe", block);
    reg.item("glow_dust").copy_of("minecraft:glowstone_dust").name("Glow Dust").register();
}

weld_mod::export!(register);
