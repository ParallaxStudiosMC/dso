use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const CHANNEL: &str = "parallax:dso_join";
pub const LOBBY: &str = "lobby";

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct NavigatorConfig {
    #[serde(default)]
    pub menu: MenuSettings,
    pub gamemodes: BTreeMap<String, MenuEntry>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct MenuSettings {
    pub enabled: bool,
    pub title: String,
    pub rows: u8,
    pub compass_name: String,
    pub compass_slot: u8,
    pub lobby: MenuEntry,
}

impl Default for MenuSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            title: "Parallax Network".into(),
            rows: 3,
            compass_name: "Game Menu".into(),
            compass_slot: 1,
            lobby: MenuEntry {
                label: "Lobby".into(),
                icon: "minecraft:nether_star".into(),
                menu_slot: None,
            },
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MenuEntry {
    pub label: String,
    pub icon: String,
    pub menu_slot: Option<u8>,
}

impl NavigatorConfig {
    pub fn layout(&self) -> Result<BTreeMap<u8, (String, MenuEntry)>, String> {
        if !(1..=6).contains(&self.menu.rows) {
            return Err("menu.rows must be between 1 and 6".into());
        }
        if !(1..=9).contains(&self.menu.compass_slot) {
            return Err("menu.compass_slot must be between 1 and 9".into());
        }
        if self.menu.title.trim().is_empty() || self.menu.compass_name.trim().is_empty() {
            return Err("menu title and compass name must be nonempty".into());
        }
        if self.gamemodes.contains_key(LOBBY) {
            return Err("lobby is reserved for the lobby button".into());
        }
        let size = self.menu.rows * 9;
        let entries = self
            .gamemodes
            .iter()
            .map(|(id, entry)| (id.as_str(), entry))
            .chain(std::iter::once((LOBBY, &self.menu.lobby)));
        if entries.clone().count() > usize::from(size) {
            return Err("menu needs more slots for its gamemodes and lobby button".into());
        }
        let mut occupied = BTreeSet::new();
        for (id, entry) in entries.clone() {
            if entry.label.trim().is_empty() || entry.icon.trim().is_empty() {
                return Err(format!("{id}: menu label and icon must be nonempty"));
            }
            if let Some(slot) = entry.menu_slot
                && (slot >= size || !occupied.insert(slot))
            {
                return Err(format!("{id}: duplicate or out-of-range menu slot {slot}"));
            }
        }
        let mut free = (0..size).filter(|slot| !occupied.contains(slot));
        let mut layout = BTreeMap::new();
        for (id, entry) in entries {
            let slot = entry
                .menu_slot
                .or_else(|| free.next())
                .ok_or("menu has no open slot")?;
            layout.insert(slot, (id.to_owned(), entry.clone()));
        }
        Ok(layout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_reserves_explicit_slots_before_assigning_the_rest() {
        let mut config = NavigatorConfig::default();
        config.menu.lobby.menu_slot = Some(0);
        config.gamemodes.insert(
            "bridge".into(),
            MenuEntry {
                label: "Bridge".into(),
                icon: "minecraft:blue_terracotta".into(),
                menu_slot: None,
            },
        );
        let layout = config.layout().expect("valid menu");
        assert_eq!(layout[&0].0, LOBBY);
        assert_eq!(layout[&1].0, "bridge");

        config
            .gamemodes
            .get_mut("bridge")
            .expect("configured mode")
            .menu_slot = Some(0);
        assert!(config.layout().is_err());
    }

    #[test]
    fn chest_sizes_check_slot_bounds() {
        let mut config = NavigatorConfig::default();
        config.menu.lobby.menu_slot = Some(26);
        assert!(config.layout().is_ok());
        config.menu.lobby.menu_slot = Some(27);
        assert!(config.layout().is_err());
        config.menu.rows = 6;
        config.menu.lobby.menu_slot = Some(53);
        assert!(config.layout().is_ok());
        config.menu.lobby.menu_slot = Some(54);
        assert!(config.layout().is_err());
    }
}
