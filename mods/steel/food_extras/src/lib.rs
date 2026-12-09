//! Food Extras (SteelMC): every kind of change Weld can make, on the hunger system. With the
//! default settings everything plays like vanilla; change `config/weld/food_extras.toml` to tune it.

use std::sync::OnceLock;
use std::sync::atomic::Ordering;

use serde::Deserialize;

use crate::player::Player;
use crate::player::food_data::{FoodData, FoodTickResult, saturation_by_modifier};

/// This mod's settings (see `config.toml`).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub saturation_drain: f32,
    pub max_exhaustion: f32,
    pub saturation_bonus: f32,
    pub heal_multiplier: f32,
    pub starvation_chance: f32,
    pub starvation_damage: f32,
}

pub fn settings() -> &'static Settings {
    static SETTINGS: OnceLock<Settings> = OnceLock::new();
    SETTINGS.get_or_init(weld::config)
}

pub fn init() {
    let s = settings();
    log::info!(
        "[Food Extras] saturation drain {}, max exhaustion {}, saturation x{}, healing x{}, starvation chance {}",
        s.saturation_drain,
        s.max_exhaustion,
        s.saturation_bonus,
        s.heal_multiplier,
        s.starvation_chance
    );
}

/// `tail` on `FoodData::tick`: every return passes through here.
pub fn after_food_tick(food: &mut FoodData, _result: &mut FoodTickResult) {
    food.ticks_seen += 1;
}

/// `constant` 1.0 in `FoodData::tick`: the saturation used up.
pub fn saturation_drain(_vanilla: f32) -> f32 {
    settings().saturation_drain
}

/// `read` of `food_level` in `FoodData::tick`: a mod could show the regeneration checks another value.
pub fn food_level_seen(level: i32) -> i32 {
    level
}

/// `write` of `exhaustion_level` in `FoodData::add_exhaustion`: the new value, capped.
pub fn cap_exhaustion(new: f32) -> f32 {
    new.min(settings().max_exhaustion)
}

/// `replace` of `FoodData::eat`, using `FoodData::add`, which was private until widened.
pub fn eat(food: &mut FoodData, nutrition: i32, saturation_modifier: f32) {
    let saturation = saturation_by_modifier(nutrition, saturation_modifier) * settings().saturation_bonus;
    food.add(nutrition, saturation);
}

/// `after` the `food.tick(..)` call in `Player::tick_food_data`: scales healing.
pub fn scale_heal(_player: &Player, result: &mut FoodTickResult) {
    if let FoodTickResult::Heal { amount, .. } = result {
        *amount *= settings().heal_multiplier;
    }
}

/// `before` the `self.heal(..)` call: counts heals in the player's new field.
pub fn count_heal(player: &Player) -> Option<()> {
    player.food_heals.fetch_add(1, Ordering::Relaxed);
    None
}

/// `wrap` around the starvation `self.hurt(..)` call: only sometimes runs it.
pub fn maybe_starve(hurt: impl FnOnce() -> bool) -> bool {
    if fastrand::f32() < settings().starvation_chance { hurt() } else { false }
}

/// `arg` 2 of the starvation `self.hurt(..)` call: the damage.
pub fn starve_damage(_vanilla: f32) -> f32 {
    settings().starvation_damage
}

#[cfg(test)]
mod tests {
    use steel_utils::types::Difficulty;

    use crate::player::food_data::FoodData;

    #[test]
    fn ticks_are_counted_and_food_data_compares() {
        let mut food = FoodData::new();
        let before = food.clone();
        assert!(food == before, "PartialEq is derived");
        let _ = food.tick(Difficulty::Normal, true, 20.0, 20.0);
        let _ = food.tick(Difficulty::Normal, true, 20.0, 20.0);
        assert_eq!(food.ticks_seen, 2);
        assert!(food != before);
    }

    #[test]
    fn exhaustion_is_capped() {
        let mut food = FoodData::new();
        food.add_exhaustion(1000.0);
        assert!(food.exhaustion_level <= super::settings().max_exhaustion);
    }

    #[test]
    fn eating_uses_the_saturation_bonus() {
        let mut food = FoodData::new();
        food.food_level = 10;
        food.saturation_level = 0.0;
        food.eat(4, 0.5);
        assert_eq!(food.food_level, 14);
        assert!((food.saturation_level - 4.0 * super::settings().saturation_bonus).abs() < 1e-6);
    }
}
