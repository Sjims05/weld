//! Hunger Tweak (SteelMC): scales how fast players get hungry.
//!
//! The code is compiled into SteelMC's core crate, so it can use any of its internals through `crate::`.
//! The factor is in `config/weld/hunger_tweak.toml` in the server folder (made on first start).

use std::sync::OnceLock;

use serde::Deserialize;

use crate::player::food_data::FoodData;

/// This mod's settings (see `config.toml`).
#[derive(Deserialize)]
pub struct Settings {
    /// How much of the normal exhaustion a player gains.
    pub multiplier: f32,
}

pub fn settings() -> &'static Settings {
    static SETTINGS: OnceLock<Settings> = OnceLock::new();
    SETTINGS.get_or_init(weld::config)
}

pub fn init() {
    log::info!("[Hunger Tweak] players gain exhaustion at x{}", settings().multiplier);
}

/// Runs at the start of `FoodData::add_exhaustion`. Returning `None` lets the original code run on
/// with the changed amount; `Some(())` would skip it.
pub fn on_add_exhaustion(_food: &mut FoodData, amount: &mut f32) -> Option<()> {
    *amount *= settings().multiplier;
    None
}

#[cfg(test)]
mod tests {
    use crate::player::food_data::FoodData;

    #[test]
    fn exhaustion_is_scaled() {
        let mut food = FoodData::new();
        food.add_exhaustion(2.0);
        assert!((food.exhaustion_level - 2.0 * super::settings().multiplier).abs() < 1e-6);
    }
}
