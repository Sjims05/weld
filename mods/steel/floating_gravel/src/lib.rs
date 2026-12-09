//! Floating Gravel (SteelMC): the blocks listed in the settings stay where they are instead of falling.

use std::sync::{Arc, OnceLock};

use serde::Deserialize;
use steel_registry::blocks::block_state_ext::BlockStateExt as _;
use steel_utils::{BlockPos, BlockStateId};

use crate::entity::entities::FallingBlockEntity;
use crate::world::World;

/// This mod's settings (see `config.toml`).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Block ids, like `minecraft:gravel`.
    pub floating: Vec<String>,
}

pub fn settings() -> &'static Settings {
    static SETTINGS: OnceLock<Settings> = OnceLock::new();
    SETTINGS.get_or_init(weld::config)
}

pub fn init() {
    log::info!("[Floating Gravel] these blocks don't fall: {}", settings().floating.join(", "));
}

/// `head` on `FallingBlock::tick` (the scheduled fall check). Returning `Some(None)` ends the check
/// with "nothing fell".
pub fn maybe_float(
    state: &mut BlockStateId,
    _world: &mut &Arc<World>,
    _pos: &mut BlockPos,
) -> Option<Option<Arc<FallingBlockEntity>>> {
    let id = state.get_block().key.to_string();
    settings().floating.contains(&id).then_some(None)
}

#[cfg(test)]
mod tests {
    #[test]
    fn default_settings_float_gravel() {
        assert_eq!(super::settings().floating, ["minecraft:gravel"]);
    }
}
