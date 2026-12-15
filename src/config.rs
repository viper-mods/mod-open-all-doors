//! Persistent configuration for Open All Doors.

use viper::{Game, Result};

/// Supported proximity radii (metres) for door unlocking and interior uncapping.
pub const RADIUS_OPTIONS: [f32; 4] = [15.0, 25.0, 40.0, 60.0];
pub const DEFAULT_RADIUS_INDEX: usize = 1; // 25 m

pub const KEY_AUTO_UNLOCK: &str = "auto_unlock";
pub const KEY_RADIUS_INDEX: &str = "radius_index";
pub const KEY_AUTO_UNCAP: &str = "auto_uncap";
pub const KEY_UNLOCK_UNAVAILABLE: &str = "unlock_unavailable_interiors";
pub const KEY_SPRINT_INDOORS: &str = "sprint_indoors";
pub const KEY_ALLOW_WEAPONS_INDOORS: &str = "allow_weapons_indoors";
pub const KEY_AUTO_PUSH: &str = "auto_push_open";
pub const KEY_IGNORE_MISSION: &str = "ignore_mission_doors";

/// Runtime settings persisted under `[mod]` in `mods/<package>/settings.toml`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub auto_unlock: bool,
    pub radius_index: usize,
    pub auto_uncap: bool,
    pub unlock_unavailable_interiors: bool,
    pub sprint_indoors: bool,
    pub allow_weapons_indoors: bool,
    pub auto_push_open: bool,
    pub ignore_mission_doors: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            auto_unlock: true,
            radius_index: DEFAULT_RADIUS_INDEX,
            auto_uncap: true,
            unlock_unavailable_interiors: true,
            sprint_indoors: true,
            allow_weapons_indoors: false,
            auto_push_open: false,
            ignore_mission_doors: false,
        }
    }
}

impl Config {
    /// Active unlock radius in metres.
    pub fn radius_m(self) -> f32 {
        RADIUS_OPTIONS[self.radius_index.min(RADIUS_OPTIONS.len() - 1)]
    }

    /// Formatted label for the currently selected radius (e.g. `"25 m"`).
    pub fn radius_label(self) -> &'static str {
        const LABELS: [&str; 4] = ["15 m", "25 m", "40 m", "60 m"];
        LABELS[self.radius_index.min(LABELS.len() - 1)]
    }

    /// Advances the radius preset to the next option (`15 m -> 25 m -> 40 m -> 60 m -> 15 m`).
    pub fn cycle_radius(&mut self) {
        self.radius_index = (self.radius_index + 1) % RADIUS_OPTIONS.len();
    }

    /// Clamps a persisted radius index into the valid option range.
    pub fn clamp_radius_index(idx: usize) -> usize {
        idx.min(RADIUS_OPTIONS.len() - 1)
    }

    /// Loads persisted values from `g.settings()`, falling back to defaults for any missing key.
    pub fn load(g: &Game<'_>) -> Self {
        let s = g.settings();
        let def = Self::default();
        Self {
            auto_unlock: s.get_bool(KEY_AUTO_UNLOCK).unwrap_or(def.auto_unlock),
            radius_index: s
                .get_u64(KEY_RADIUS_INDEX)
                .map(|v| Self::clamp_radius_index(v as usize))
                .unwrap_or(def.radius_index),
            auto_uncap: s.get_bool(KEY_AUTO_UNCAP).unwrap_or(def.auto_uncap),
            unlock_unavailable_interiors: s
                .get_bool(KEY_UNLOCK_UNAVAILABLE)
                .unwrap_or(def.unlock_unavailable_interiors),
            sprint_indoors: s.get_bool(KEY_SPRINT_INDOORS).unwrap_or(def.sprint_indoors),
            allow_weapons_indoors: s
                .get_bool(KEY_ALLOW_WEAPONS_INDOORS)
                .unwrap_or(def.allow_weapons_indoors),
            auto_push_open: s.get_bool(KEY_AUTO_PUSH).unwrap_or(def.auto_push_open),
            ignore_mission_doors: s
                .get_bool(KEY_IGNORE_MISSION)
                .unwrap_or(def.ignore_mission_doors),
        }
    }

    /// Persists all settings to `mods/<package>/settings.toml`.
    pub fn save(self, g: &Game<'_>) -> Result<()> {
        let s = g.settings();
        s.set(KEY_AUTO_UNLOCK, self.auto_unlock)?;
        s.set(KEY_RADIUS_INDEX, self.radius_index)?;
        s.set(KEY_AUTO_UNCAP, self.auto_uncap)?;
        s.set(KEY_UNLOCK_UNAVAILABLE, self.unlock_unavailable_interiors)?;
        s.set(KEY_SPRINT_INDOORS, self.sprint_indoors)?;
        s.set(KEY_ALLOW_WEAPONS_INDOORS, self.allow_weapons_indoors)?;
        s.set(KEY_AUTO_PUSH, self.auto_push_open)?;
        s.set(KEY_IGNORE_MISSION, self.ignore_mission_doors)?;
        s.save()
    }
}
