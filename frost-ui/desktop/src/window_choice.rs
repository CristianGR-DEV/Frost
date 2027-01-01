//! Elección de ventana válida únicamente durante la sesión de Frost.
//! La identidad opaca pertenece al backend. Los nombres son informativos.
#[derive(Clone, Debug)]
pub struct Entry<K> {
    pub key: K,
    pub label: String,
}

#[derive(Clone, Debug)]
pub enum Inventory<K> {
    Unscanned,
    Ready(Vec<Entry<K>>),
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct State<K> {
    pub open: bool,
    pub inventory: Inventory<K>,
    selected: Option<Entry<K>>,
    queued: bool,
    pending: bool,
}
impl<K> Default for State<K> {
    fn default() -> Self {
        Self {
            open: false,
            inventory: Inventory::Unscanned,
            selected: None,
            queued: false,
            pending: false,
        }
    }
}
impl<K: Clone + Eq> State<K> {
    pub fn toggle(&mut self) {
        if self.open {
            self.close();
        } else {
            self.open = true;
            self.request_refresh();
        }
    }
    pub fn close(&mut self) {
        self.open = false;
        // Only a chosen token should retain backend identity resources.
        // Old list tokens are unnecessary once the selector closes.
        self.inventory = Inventory::Unscanned;
        self.queued = false;
    }
    pub fn request_refresh(&mut self) {
        if self.open && !self.refreshing() {
            self.queued = true;
        }
    }
    pub fn refreshing(&self) -> bool {
        self.queued || self.pending
    }
    pub fn take_refresh(&mut self) -> bool {
        if self.queued {
            self.queued = false;
            self.pending = true;
            true
        } else {
            false
        }
    }
    pub fn finish_refresh(&mut self, inventory: Inventory<K>) {
        if self.pending {
            self.pending = false;
            // Do not rebind the selected identity when refreshing. The
            // backend may issue entirely new tokens for the new list.
            if self.open {
                self.inventory = inventory;
            }
        }
    }
    pub fn entries(&self) -> &[Entry<K>] {
        match &self.inventory {
            Inventory::Ready(entries) => entries,
            _ => &[],
        }
    }
    pub fn selected(&self) -> Option<&Entry<K>> {
        self.selected.as_ref()
    }
    pub fn automatic(&mut self) {
        self.selected = None;
        self.close();
    }
    pub fn choose(&mut self, key: K) -> bool {
        if !self.open || self.refreshing() {
            return false;
        }
        let mut matches = self.entries().iter().filter(|entry| entry.key == key);
        let Some(entry) = matches.next() else {
            return false;
        };
        if matches.next().is_some() {
            // Reject ambiguous backend identity, even if labels differ.
            return false;
        }
        self.selected = Some(entry.clone());
        self.close();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn entry(key: u32) -> Entry<u32> {
        Entry { key, label: "Juego · 1920 × 1080".into() }
    }
    fn ready(state: &mut State<u32>, keys: &[u32]) {
        if !state.open {
            state.toggle();
        } else {
            state.request_refresh();
        }
        assert!(state.take_refresh());
        state.finish_refresh(Inventory::Ready(keys.iter().copied().map(entry).collect()));
    }

    #[test]
    fn exact_key_not_title_and_refresh_never_rebinds() {
        let mut state = State::default();
        ready(&mut state, &[1, 2]);
        assert!(state.choose(2));
        assert_eq!(state.selected().unwrap().key, 2);
        assert!(!state.open);
        ready(&mut state, &[3, 4]);
        assert_eq!(state.selected().unwrap().key, 2);
        assert!(!state.choose(2));
        assert!(state.choose(4));
        assert_eq!(state.selected().unwrap().key, 4);
    }

    #[test]
    fn automatic_clears_explicit_and_never_uses_inventory() {
        let mut state = State::default();
        ready(&mut state, &[1]);
        assert!(state.choose(1));
        state.toggle();
        assert!(state.take_refresh());
        state.automatic();
        state.finish_refresh(Inventory::Ready(vec![entry(2)]));
        assert!(state.selected().is_none());
        assert!(!state.open);
        assert!(!state.choose(2));
    }

    #[test]
    fn single_refresh_and_failed_inventory_keep_selection() {
        let mut state = State::default();
        ready(&mut state, &[1]);
        assert!(state.choose(1));
        state.toggle();
        assert!(state.take_refresh());
        state.request_refresh();
        assert!(!state.take_refresh());
        assert!(!state.choose(1));
        state.finish_refresh(Inventory::Failed("fallo".into()));
        assert_eq!(state.selected().unwrap().key, 1);
        assert!(matches!(state.inventory, Inventory::Failed(_)));
        assert!(!state.refreshing());
        state.close();
        assert!(matches!(state.inventory, Inventory::Unscanned));
        state.toggle();
        assert!(state.take_refresh());
        assert!(!state.take_refresh());
        state.close();
        state.finish_refresh(Inventory::Ready(vec![entry(2)]));
        assert!(matches!(state.inventory, Inventory::Unscanned));
        assert_eq!(state.selected().unwrap().key, 1);
        assert!(!state.refreshing());
    }

    #[test]
    fn ambiguous_and_old_results_are_rejected() {
        let mut state = State::default();
        state.finish_refresh(Inventory::Ready(vec![entry(1)]));
        assert!(matches!(state.inventory, Inventory::Unscanned));
        ready(&mut state, &[1, 1]);
        assert!(!state.choose(1));
        assert!(state.selected().is_none());
        assert!(!state.choose(7));
    }
}
