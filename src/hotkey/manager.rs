//! Hotkey manager: owns the hotkey set, decides how each hotkey is delivered, and maps
//! hotkey IDs to actions.
//!
//! # Delivery
//!
//! Every hotkey is first offered to `RegisterHotKey`, because a registered system hotkey
//! is consumed by the window manager before it reaches the focused window: it works while
//! an elevated window has focus (for combinations that include a modifier) and it cannot
//! leak the key into that window.
//!
//! Combinations that Windows already owns — `Win+1`..`Win+9`, `Win+L`, `Win+E`, ... —
//! fail with `ERROR_HOTKEY_ALREADY_REGISTERED (1409)`. Those fall back to the low-level
//! keyboard hook ([`crate::hotkey::LowLevelKeyHook`]), which intercepts the key before
//! the shell and posts `WM_HOTKEY` itself. The hook is therefore still the mechanism for
//! overriding Windows shortcuts; it is no longer the mechanism for every Win combination.
//!
//! A hook installed by a non-elevated process does not receive input destined for an
//! elevated window (UIPI), so hook-dispatched hotkeys are best-effort while an elevated
//! window has focus. Registered hotkeys with modifiers do not have that limitation.
//!
//! A non-Win combination that `RegisterHotKey` refuses is marked
//! [`HotkeyDispatch::Unavailable`] instead of failing startup: the hotkey is skipped,
//! and [`HotkeyManager::conflict_mask`] reports it to the Settings UI.
//!
//! Both mechanisms post `WM_HOTKEY` with the same IDs, so
//! [`HotkeyManager::action_from_id`] works uniformly.

use tracing::{info, warn};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_SHIFT,
    MOD_WIN,
};

use super::low_level_hook::LowLevelHotkey;

/// `RegisterHotKey` returns this error when Windows or another application already owns
/// the combination.
const ERROR_HOTKEY_ALREADY_REGISTERED: i32 = 1409;

/// Checks for `ERROR_HOTKEY_ALREADY_REGISTERED` in a Win32 error HRESULT.
fn is_already_registered(code: i32) -> bool {
    (code & 0xFFFF) == ERROR_HOTKEY_ALREADY_REGISTERED
}

/// Hotkey ID for [`HotkeyAction::CycleLeft`].
pub const HOTKEY_ID_CYCLE_LEFT: i32 = 1;
/// Hotkey ID for [`HotkeyAction::CycleRight`].
pub const HOTKEY_ID_CYCLE_RIGHT: i32 = 2;
/// First hotkey ID for `Jump to Desktop`: desktop indices 0..=8 use
/// `HOTKEY_ID_JUMP_DESKTOP_FIRST..HOTKEY_ID_JUMP_DESKTOP_FIRST + 9`.
pub const HOTKEY_ID_JUMP_DESKTOP_FIRST: i32 = 11;

/// How a hotkey is delivered to the application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HotkeyDispatch {
    /// Registered with `RegisterHotKey`; Windows posts `WM_HOTKEY` when pressed.
    Registered,
    /// Intercepted by the low-level keyboard hook; we post `WM_HOTKEY` ourselves.
    LowLevelHook,
    /// `RegisterHotKey` failed and the low-level hook does not apply; the hotkey is
    /// skipped so the app still starts.
    Unavailable,
}

/// Actions that can be triggered by global hotkeys.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum HotkeyAction {
    /// Cycle focus to the left window on the Taskbar.
    CycleLeft,
    /// Cycle focus to the right window on the Taskbar.
    CycleRight,
    /// Switch to the Virtual Desktop with the specified index (0-based).
    SwitchVirtualDesktop(u32),
}

/// Stores the details and state of a specific hotkey.
struct Hotkey {
    /// Unique identifier (ID) of the hotkey within the application scope.
    id: i32,
    /// The action to be executed when this hotkey is pressed.
    action: HotkeyAction,
    /// Accompanying modifier keys (such as Alt, Ctrl, Shift).
    modifiers: HOT_KEY_MODIFIERS,
    /// Virtual Key Code of the main key.
    vk: u32,
    /// How this hotkey is delivered to the application.
    dispatch: HotkeyDispatch,
}

impl Hotkey {
    fn has_win_modifier(&self) -> bool {
        self.modifiers.0 & MOD_WIN.0 != 0
    }

    /// Human-readable combination, for startup/reload logs.
    fn combo(&self) -> String {
        let mut parts = Vec::new();
        if self.modifiers.0 & MOD_WIN.0 != 0 {
            parts.push("Win");
        }
        if self.modifiers.0 & MOD_CONTROL.0 != 0 {
            parts.push("Ctrl");
        }
        if self.modifiers.0 & MOD_ALT.0 != 0 {
            parts.push("Alt");
        }
        if self.modifiers.0 & MOD_SHIFT.0 != 0 {
            parts.push("Shift");
        }

        let key = format!("0x{:02X}", self.vk);
        if parts.is_empty() {
            key
        } else {
            format!("{}+{}", parts.join("+"), key)
        }
    }

    /// Tries to claim the combination with [`RegisterHotKey`].
    ///
    /// On success the system owns the combination and posts `WM_HOTKEY`, which also
    /// means the key never reaches the focused window. If the combination has a Win
    /// modifier and registration fails, Windows (or another application) already owns
    /// it and the hotkey falls back to the low-level hook. Any other failure leaves the
    /// hotkey [`HotkeyDispatch::Unavailable`] and is only logged: a conflict must not
    /// prevent the app from starting.
    fn register(&mut self) {
        match unsafe { RegisterHotKey(None, self.id, self.modifiers, self.vk) } {
            Ok(()) => {
                self.dispatch = HotkeyDispatch::Registered;
                info!(id = self.id, combo = %self.combo(), "hotkey registered");
            }
            Err(error) if self.has_win_modifier() => {
                let code = error.code().0;
                self.dispatch = HotkeyDispatch::LowLevelHook;
                if is_already_registered(code) {
                    warn!(
                        id = self.id,
                        combo = %self.combo(),
                        "hotkey is already owned; using the low-level hook (unavailable while an elevated window has focus)"
                    );
                } else {
                    warn!(
                        id = self.id,
                        combo = %self.combo(),
                        error = %error,
                        "RegisterHotKey failed; using the low-level hook"
                    );
                }
            }
            Err(error) => {
                self.dispatch = HotkeyDispatch::Unavailable;
                if is_already_registered(error.code().0) {
                    warn!(
                        id = self.id,
                        combo = %self.combo(),
                        "hotkey is already in use; skipping it"
                    );
                } else {
                    warn!(
                        id = self.id,
                        combo = %self.combo(),
                        error = %error,
                        "RegisterHotKey failed; skipping it"
                    );
                }
            }
        }
    }

    /// Unregisters this hotkey from the Windows system.
    fn unregister(&self) {
        if self.dispatch != HotkeyDispatch::Registered {
            return;
        }
        unsafe {
            let _ = UnregisterHotKey(None, self.id);
        }
    }
}

/// Builds the configured hotkey set.
///
/// Dispatch starts as `Registered` for every hotkey; `Hotkey::register()` decides
/// whether it can stay there or must fall back to the low-level hook.
fn build_hotkeys(config: &crate::app_setting::AppConfig) -> Vec<Hotkey> {
    let mut hotkeys = Vec::new();

    if config.cycle_taskbar_based {
        hotkeys.push(Hotkey {
            id: HOTKEY_ID_CYCLE_LEFT,
            action: HotkeyAction::CycleLeft,
            modifiers: HOT_KEY_MODIFIERS(config.hotkey_left_modifiers),
            vk: config.hotkey_left_vk,
            dispatch: HotkeyDispatch::Registered,
        });
        hotkeys.push(Hotkey {
            id: HOTKEY_ID_CYCLE_RIGHT,
            action: HotkeyAction::CycleRight,
            modifiers: HOT_KEY_MODIFIERS(config.hotkey_right_modifiers),
            vk: config.hotkey_right_vk,
            dispatch: HotkeyDispatch::Registered,
        });
    }

    if config.jump_desktop_modifiers != 0 {
        for i in 1..=9 {
            hotkeys.push(Hotkey {
                id: HOTKEY_ID_JUMP_DESKTOP_FIRST + i as i32 - 1,
                action: HotkeyAction::SwitchVirtualDesktop(i as u32 - 1),
                modifiers: HOT_KEY_MODIFIERS(config.jump_desktop_modifiers),
                vk: 0x30 + i as u32,
                dispatch: HotkeyDispatch::Registered,
            });
        }
    }

    hotkeys
}

/// Manager for the application's global hotkeys.
pub struct HotkeyManager {
    /// List of managed hotkey instances.
    hotkeys: Vec<Hotkey>,
}

impl HotkeyManager {
    /// Initializes the manager and registers the default hotkeys with the system.
    ///
    /// Defaults:
    /// - ID 1: `Alt+[` -> Cycle left ([`HotkeyAction::CycleLeft`]).
    /// - ID 2: `Alt+]` -> Cycle right ([`HotkeyAction::CycleRight`]).
    /// - ID 11-19: `Alt+1` -> `Alt+9` -> Switch to respective VD ([`HotkeyAction::SwitchVirtualDesktop`]).
    ///
    /// Hotkeys that cannot be claimed are skipped instead of failing initialization; see
    /// [`Self::conflict_mask`].
    ///
    /// TODO: Allow users to customize hotkeys.
    pub fn new(config: &crate::app_setting::AppConfig) -> Self {
        let mut this = Self {
            hotkeys: build_hotkeys(config),
        };
        this.register_all();
        this
    }

    /// Registers every hotkey and records which mechanism each one uses.
    fn register_all(&mut self) {
        for hotkey in &mut self.hotkeys {
            hotkey.register();
        }
    }

    /// Unregisters all hotkeys established with Windows.
    ///
    /// This method is called automatically when the `HotkeyManager` object is dropped ([`Drop`]).
    pub fn unregister_all(&self) {
        for hotkey in &self.hotkeys {
            hotkey.unregister();
        }
    }

    /// Bitmask of hotkeys that could not be registered: bit `id` is set for every
    /// hotkey whose ID is one of the `HOTKEY_ID_*` constants.
    ///
    /// The Settings UI reads this over `WM_APP_HOTKEY_STATUS` to flag the affected rows.
    pub fn conflict_mask(&self) -> u32 {
        self.hotkeys
            .iter()
            .filter(|h| h.dispatch == HotkeyDispatch::Unavailable)
            .fold(0, |mask, h| mask | (1u32 << h.id as u32))
    }

    /// Returns the hotkeys that `RegisterHotKey` could not claim and that are therefore
    /// intercepted by the low-level keyboard hook.
    pub fn low_level_hotkeys(&self) -> Vec<LowLevelHotkey> {
        self.hotkeys
            .iter()
            .filter(|h| h.dispatch == HotkeyDispatch::LowLevelHook)
            .map(|h| LowLevelHotkey {
                id: h.id,
                modifiers: h.modifiers.0,
                vk: h.vk,
            })
            .collect()
    }

    /// Looks up the action corresponding to the hotkey ID received from the system message.
    pub fn action_from_id(&self, id: i32) -> Option<HotkeyAction> {
        self.hotkeys.iter().find(|h| h.id == id).map(|h| h.action)
    }

    /// Reloads the hotkey configuration: unregisters old ones, loads new ones, and registers them again.
    pub fn reload(&mut self, config: &crate::app_setting::AppConfig) {
        self.unregister_all();
        self.hotkeys = build_hotkeys(config);
        self.register_all();
    }
}

impl Drop for HotkeyManager {
    fn drop(&mut self) {
        self.unregister_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_the_already_registered_code() {
        // HRESULT_FROM_WIN32(ERROR_HOTKEY_ALREADY_REGISTERED)
        assert!(is_already_registered(0x8007_0581u32 as i32));
        assert!(!is_already_registered(0x8007_0005u32 as i32));
    }

    #[test]
    fn conflict_mask_marks_only_unavailable_hotkeys() {
        let mut manager = HotkeyManager {
            hotkeys: build_hotkeys(&crate::app_setting::AppConfig::default()),
        };
        for hotkey in &mut manager.hotkeys {
            hotkey.dispatch = HotkeyDispatch::Registered;
        }
        manager.hotkeys[0].dispatch = HotkeyDispatch::Unavailable;
        manager.hotkeys[2].dispatch = HotkeyDispatch::Unavailable;
        manager.hotkeys[3].dispatch = HotkeyDispatch::LowLevelHook;

        assert_eq!(
            manager.conflict_mask(),
            (1u32 << HOTKEY_ID_CYCLE_LEFT) | (1u32 << HOTKEY_ID_JUMP_DESKTOP_FIRST)
        );
    }
}
