//! A test package (step 6b): waiting must return at once, and a panic must name the mod.

use weld_mod::prelude::*;

pub fn register(_reg: &mut Registrar) {
    weld_mod::log::warn("about to sleep and fail");
    std::thread::sleep(std::time::Duration::from_secs(10));
    panic!("this mod fails on purpose");
}

weld_mod::export!(register);
