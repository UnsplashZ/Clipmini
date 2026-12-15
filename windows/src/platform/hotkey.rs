//! Global shortcut registration and display.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

use crate::config::{Shortcut, display_hotkey};
use crate::events::{UiEvent, UiSender};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyAction {
    Panel,
    Pause,
}

impl HotkeyAction {
    pub fn shortcut(self) -> Shortcut {
        match self {
            Self::Panel => Shortcut::Panel,
            Self::Pause => Shortcut::Pause,
        }
    }
}

pub struct Hotkeys {
    manager: GlobalHotKeyManager,
    registered: [Option<HotKey>; 2],
    ids: Arc<Mutex<HashMap<u32, HotkeyAction>>>,
}

impl Hotkeys {
    pub fn new(tx: UiSender) -> Self {
        let ids: Arc<Mutex<HashMap<u32, HotkeyAction>>> = Arc::new(Mutex::new(HashMap::new()));
        let callback_ids = Arc::clone(&ids);
        GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
            if event.state() != HotKeyState::Pressed {
                return;
            }
            let action = callback_ids
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(&event.id)
                .copied();
            if let Some(action) = action {
                let _ = tx.send(UiEvent::Hotkey(action));
            }
        }));
        Self {
            manager: GlobalHotKeyManager::new().expect("global hotkey manager"),
            registered: [None, None],
            ids,
        }
    }

    pub fn register(
        &mut self,
        action: Shortcut,
        key: Option<HotKey>,
    ) -> Result<(), global_hotkey::Error> {
        let index = action as usize;
        if let Some(old) = self.registered[index].take() {
            let _ = self.manager.unregister(old);
            self.ids
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&old.id());
        }
        if let Some(key) = key {
            self.manager.register(key)?;
            self.ids
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .insert(key.id(), action.into());
            self.registered[index] = Some(key);
        }
        Ok(())
    }

    pub fn registered(&self, action: Shortcut) -> Option<HotKey> {
        self.registered[action as usize]
    }
}

impl From<Shortcut> for HotkeyAction {
    fn from(value: Shortcut) -> Self {
        match value {
            Shortcut::Panel => Self::Panel,
            Shortcut::Pause => Self::Pause,
        }
    }
}

pub fn label(key: HotKey) -> String {
    display_hotkey(key)
}
