//! Global shortcut registration and display.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

use crate::config::{Shortcut, ShortcutSettings};
use crate::events::{UiEvent, UiSender};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyAction {
    Panel,
    Pause,
    PastePlain,
}

// Windows delivers registered combinations as WM_HOTKEY on the UI thread,
// bypassing the recorder's XAML key handler.
struct Recorder {
    hwnd: isize,
    on_pressed: windows_reactor::Callback<u32>,
}

thread_local! {
    static RECORDER: RefCell<Option<Recorder>> = const { RefCell::new(None) };
}

pub fn record_registered(on_pressed: windows_reactor::Callback<u32>) -> impl FnOnce() {
    let hwnd = crate::platform::process::foreground_hwnd();
    RECORDER.replace(Some(Recorder { hwnd, on_pressed }));
    || {
        RECORDER.replace(None);
    }
}

pub struct Hotkeys {
    manager: GlobalHotKeyManager,
    registered: [Option<HotKey>; Shortcut::ALL.len()],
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
            let recorder = RECORDER.with_borrow(|recorder| {
                recorder
                    .as_ref()
                    .filter(|active| active.hwnd == crate::platform::process::foreground_hwnd())
                    .map(|active| active.on_pressed.clone())
            });
            if let Some(recorder) = recorder {
                recorder.call(event.id);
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
            registered: [None; Shortcut::ALL.len()],
            ids,
        }
    }

    pub fn bindings(&self) -> ShortcutSettings {
        let mut bindings = ShortcutSettings::default();
        for action in Shortcut::ALL {
            bindings.set(action, self.registered[action as usize]);
        }
        bindings
    }

    pub fn register(
        &mut self,
        action: Shortcut,
        key: Option<HotKey>,
    ) -> Result<(), global_hotkey::Error> {
        let index = action as usize;
        if self.registered[index] == key {
            return Ok(());
        }
        let previous = self.registered[index];
        // Register the replacement before dropping the old binding so a conflict
        // leaves the existing shortcut active.
        if let Some(key) = key {
            self.manager.register(key)?;
        }
        if let Some(old) = previous
            && let Err(error) = self.manager.unregister(old)
        {
            if let Some(key) = key {
                self.manager.unregister(key)?;
            }
            return Err(error);
        }
        let mut ids = self.ids.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(old) = previous {
            ids.remove(&old.id());
        }
        if let Some(key) = key {
            ids.insert(key.id(), action.into());
        }
        self.registered[index] = key;
        Ok(())
    }
}

impl From<Shortcut> for HotkeyAction {
    fn from(value: Shortcut) -> Self {
        match value {
            Shortcut::Panel => Self::Panel,
            Shortcut::Pause => Self::Pause,
            Shortcut::PastePlain => Self::PastePlain,
        }
    }
}
