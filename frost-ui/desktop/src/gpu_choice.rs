//! Global Frost adapter preference. The inventory is an advisory result
//! from physical Vulkan discovery, NOT proof a logical device opened or
//! that scaling/FG will fit. The worker must reopen the exact DeviceKey.
use frost_vulkan_demo::adapters::DeviceKey;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Choice {
    #[default]
    Automatic,
    Pinned(DeviceKey),
}
impl Choice {
    pub fn encode(self) -> String {
        match self {
            Self::Automatic => "auto".into(),
            Self::Pinned(key) => key.to_string(),
        }
    }
    pub fn decode(value: &str) -> Option<Self> {
        if value == "auto" {
            Some(Self::Automatic)
        } else {
            value.parse().ok().map(Self::Pinned)
        }
    }
}

#[derive(Clone, Debug)]
pub struct AdapterEntry {
    pub key: DeviceKey,
    pub name: String,
    pub driver: String,
    label: String,
}
fn clean(value: &str, max: usize) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .take(max)
        .collect()
}
fn valid(key: DeviceKey) -> bool {
    key.device_uuid != [0; 16] && key.driver_uuid != [0; 16]
}
impl AdapterEntry {
    pub fn new(key: DeviceKey, name: String, driver: String) -> Self {
        let name = clean(&name, 100);
        let name = if name.trim().is_empty() {
            "Adaptador Vulkan".into()
        } else {
            name
        };
        Self {
            key,
            label: name.clone(),
            name,
            driver: clean(&driver, 60),
        }
    }
    pub fn label(&self) -> &str {
        &self.label
    }
}

#[derive(Clone, Debug, Default)]
pub enum Inventory {
    #[default]
    Unscanned,
    Queued,
    Pending,
    Ready {
        adapters: Vec<AdapterEntry>,
        rejected: Vec<String>,
        ambiguous: usize,
    },
    Failed(String),
}
impl Inventory {
    pub fn ready(mut entries: Vec<AdapterEntry>, rejected: Vec<String>) -> Self {
        // Exclude ALL occurrences of an ambiguous identity, not merely the
        // repeated one. No index or display name is used for admission.
        let identities: Vec<_> = entries.iter().map(|a| a.key).collect();
        let original = entries.len();
        entries.retain(|a| {
            valid(a.key) && identities.iter().filter(|&&key| key == a.key).count() == 1
        });
        let ambiguous = original - entries.len();
        entries.sort_by(|a, b| {
            (&a.name, &a.driver, a.key.to_string()).cmp(&(&b.name, &b.driver, b.key.to_string()))
        });
        // Usually the actual adapter name suffices. Identical names require
        // the full identity (prefixes can collide); never number by order.
        let names: Vec<_> = entries.iter().map(|a| a.name.clone()).collect();
        for entry in &mut entries {
            if names.iter().filter(|name| **name == entry.name).count() > 1 {
                entry.label = format!("{} · {} · {}", entry.name, entry.driver, entry.key);
            }
        }
        Self::Ready {
            adapters: entries,
            rejected: rejected.into_iter().map(|r| clean(&r, 160)).collect(),
            ambiguous,
        }
    }
    pub fn entries(&self) -> &[AdapterEntry] {
        match self {
            Self::Ready { adapters, .. } => adapters,
            _ => &[],
        }
    }
    pub fn detail(&self) -> Option<String> {
        match self {
            Self::Ready {
                rejected,
                ambiguous,
                ..
            } if !rejected.is_empty() || *ambiguous > 0 => {
                let mut details = Vec::new();
                if *ambiguous > 0 {
                    details.push(format!(
                        "{ambiguous} identidades ambiguas/no válidas excluidas."
                    ));
                }
                details.extend(rejected.iter().take(2).map(|r| format!("No apta: {r}")));
                if rejected.len() > 2 {
                    details.push(format!("+ {} no aptas.", rejected.len() - 2));
                }
                Some(details.join(" "))
            }
            Self::Failed(reason) => Some(format!(
                "No se pudieron consultar las GPU: {}",
                clean(reason, 160)
            )),
            _ => None,
        }
    }
}
#[derive(Clone, Debug)]
pub struct State {
    /// None means malformed persisted preference, NOT automatic selection.
    pub choice: Option<Choice>,
    pub inventory: Inventory,
}
impl Default for State {
    fn default() -> Self {
        Self {
            choice: Some(Choice::Automatic),
            inventory: Inventory::Unscanned,
        }
    }
}
impl State {
    pub fn refreshing(&self) -> bool {
        matches!(self.inventory, Inventory::Queued | Inventory::Pending)
    }
    pub fn request_refresh(&mut self) -> bool {
        if self.refreshing() {
            return false;
        }
        self.inventory = Inventory::Queued;
        true
    }
    pub fn take_refresh(&mut self) -> bool {
        if !matches!(self.inventory, Inventory::Queued) {
            return false;
        }
        self.inventory = Inventory::Pending;
        true
    }
    pub fn finish_refresh(&mut self, inventory: Inventory) {
        if matches!(self.inventory, Inventory::Pending)
            && matches!(inventory, Inventory::Ready { .. } | Inventory::Failed(_))
        {
            self.inventory = inventory;
        }
        // Never clear a saved pin, even on a failed or empty refresh.
    }
    pub fn choose(&mut self, choice: Choice) -> bool {
        if matches!(choice, Choice::Pinned(key)
            if !self.inventory.entries().iter().any(|a| a.key == key))
        {
            return false;
        }
        self.choice = Some(choice);
        true
    }
    /// Automatic binds exactly one eligible adapter; ambiguous or unavailable
    /// choices fail without trying another device. OFF/CPU paths need not
    /// call this. A legacy verification harness bypasses GUI admission.
    pub fn launch_pin(&self) -> Result<Option<DeviceKey>, &'static str> {
        let choice = self
            .choice
            .ok_or("Preferencia GPU inválida. Elige Automática o una GPU.")?;
        let Inventory::Ready {
            adapters,
            ambiguous,
            ..
        } = &self.inventory
        else {
            return Err(if self.refreshing() {
                "Consultando GPU Vulkan. Espera o desactiva la generación."
            } else {
                "Actualiza la lista de GPU o desactiva la generación."
            });
        };
        match choice {
            Choice::Automatic if adapters.len() == 1 && *ambiguous == 0 => {
                Ok(Some(adapters[0].key))
            }
            Choice::Automatic if adapters.is_empty() => {
                Err("Sin GPU Vulkan compatible. Puedes escalar por CPU sin generación.")
            }
            Choice::Automatic => Err("Hay varias GPU Vulkan; elige una para Frost."),
            Choice::Pinned(key) if adapters.iter().any(|a| a.key == key) => Ok(Some(key)),
            Choice::Pinned(_) => Err("La GPU o el controlador elegidos no están disponibles."),
        }
    }
    pub fn device_label(&self, key: DeviceKey) -> String {
        self.inventory
            .entries()
            .iter()
            .find(|a| a.key == key)
            .map(|a| a.label().to_owned())
            .unwrap_or_else(|| format!("GPU Vulkan · {key}"))
    }
    pub fn status(&self) -> String {
        let selection = match self.choice {
            None => "Preferencia GPU inválida".into(),
            Some(Choice::Automatic) => match &self.inventory {
                Inventory::Ready {
                    adapters,
                    ambiguous,
                    ..
                } if adapters.len() == 1 && *ambiguous == 0 => {
                    format!("Automática · {}", adapters[0].name)
                }
                Inventory::Ready { adapters, .. } if adapters.is_empty() => {
                    "Automática · sin GPU compatible".into()
                }
                Inventory::Ready { .. } => "Automática · elige una GPU".into(),
                _ => "Automática".into(),
            },
            Some(Choice::Pinned(key)) => {
                match self.inventory.entries().iter().find(|a| a.key == key) {
                    Some(entry) => format!("Elegida · {}", entry.label()),
                    None => format!("GPU elegida no confirmada · {key}"),
                }
            }
        };
        match &self.inventory {
            Inventory::Unscanned => format!("{selection} · sin consultar"),
            Inventory::Queued | Inventory::Pending => format!("{selection} · consultando…"),
            Inventory::Failed(_) => format!("{selection} · consulta fallida"),
            Inventory::Ready { .. } => selection,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(device: u8, driver: u8) -> DeviceKey {
        DeviceKey {
            device_uuid: [device; 16],
            driver_uuid: [driver; 16],
        }
    }
    fn entry(k: DeviceKey, name: &str) -> AdapterEntry {
        AdapterEntry::new(k, name.into(), "driver".into())
    }
    fn refresh(state: &mut State, entries: Vec<AdapterEntry>) {
        assert!(state.request_refresh());
        assert!(!state.request_refresh());
        assert!(state.take_refresh());
        assert!(!state.take_refresh());
        state.finish_refresh(Inventory::ready(entries, Vec::new()));
    }
    #[test]
    fn exact_key_roundtrip_and_validation() {
        let k = key(1, 2);
        for c in [Choice::Automatic, Choice::Pinned(k)] {
            assert_eq!(Choice::decode(&c.encode()), Some(c));
        }
        for bad in [
            "",
            "AUTO",
            "1:2",
            "auto\n",
            &key(0, 2).to_string(),
            &key(1, 0).to_string(),
        ] {
            assert_eq!(Choice::decode(bad), None);
        }
    }
    #[test]
    fn auto_binds_only_one_and_does_not_infer_by_name_or_order() {
        let mut s = State::default();
        assert!(s.launch_pin().is_err());
        let a = key(1, 2);
        let b = key(3, 4);
        refresh(&mut s, vec![entry(a, "Intel")]);
        assert_eq!(s.launch_pin(), Ok(Some(a)));
        refresh(&mut s, vec![entry(a, "Intel"), entry(b, "NVIDIA")]);
        assert!(s.launch_pin().is_err());
        assert!(s.choose(Choice::Pinned(b)));
        assert_eq!(s.launch_pin(), Ok(Some(b)));
        refresh(&mut s, vec![entry(b, "NVIDIA"), entry(a, "Intel")]);
        assert_eq!(s.launch_pin(), Ok(Some(b)));
        assert!(s.choose(Choice::Automatic));
        assert!(s.launch_pin().is_err());
    }
    #[test]
    fn changed_driver_missing_pin_and_failed_refresh_do_not_substitute() {
        let mut s = State::default();
        let original = key(1, 2);
        let changed = key(1, 3);
        s.choice = Some(Choice::Pinned(original));
        refresh(&mut s, vec![entry(changed, "same GPU")]);
        assert!(s.launch_pin().is_err());
        assert_eq!(s.choice, Some(Choice::Pinned(original)));
        assert!(s.status().contains("no confirmada"));
        assert!(!s.choose(Choice::Pinned(original)));
        assert!(s.request_refresh() && s.take_refresh());
        s.finish_refresh(Inventory::Failed("driver error".into()));
        assert!(s.launch_pin().is_err());
        assert_eq!(s.choice, Some(Choice::Pinned(original)));
        assert!(s.choose(Choice::Automatic));
    }
    #[test]
    fn duplicate_identity_never_selectable_and_same_name_distinct() {
        let mut s = State::default();
        let a = key(1, 2);
        let b = key(3, 4);
        refresh(
            &mut s,
            vec![entry(a, "GPU"), entry(a, "GPU"), entry(b, "GPU")],
        );
        assert!(s.launch_pin().is_err());
        assert!(!s.choose(Choice::Pinned(a)));
        assert!(s.choose(Choice::Pinned(b)));
        assert_eq!(s.launch_pin(), Ok(Some(b)));
        refresh(&mut s, vec![entry(a, "GPU"), entry(b, "GPU")]);
        let entries = s.inventory.entries();
        assert_ne!(entries[0].label(), entries[1].label());
    }
    #[test]
    fn malformed_preference_can_only_be_replaced_by_explicit_choice() {
        let mut s = State {
            choice: None,
            ..State::default()
        };
        refresh(&mut s, vec![entry(key(1, 2), "GPU")]);
        assert!(s.launch_pin().is_err());
        assert!(s.status().starts_with("Preferencia GPU inválida"));
        assert!(s.choose(Choice::Automatic));
        assert_eq!(s.launch_pin(), Ok(Some(key(1, 2))));
    }
    #[test]
    fn stale_refresh_result_is_ignored_and_zero_key_rejected() {
        let mut s = State::default();
        s.finish_refresh(Inventory::ready(vec![entry(key(1, 2), "GPU")], Vec::new()));
        assert!(s.inventory.entries().is_empty());
        refresh(&mut s, vec![entry(key(0, 2), "GPU")]);
        assert!(s.inventory.entries().is_empty());
        assert!(s.launch_pin().is_err());
    }
}
