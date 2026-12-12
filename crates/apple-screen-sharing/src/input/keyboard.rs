//! Keyboard state machine: turns client key events into evdev key presses and modifier masks.
//! Backend-independent so the mapping is testable off Linux.

use std::collections::HashMap;

use super::evdev::*;
use super::keysym::{self, ModKey, Modifier};
use super::kvk;

pub const MOD_SHIFT: u32 = 0x01;
pub const MOD_LOCK: u32 = 0x02;
pub const MOD_CTRL: u32 = 0x04;
pub const MOD_ALT: u32 = 0x08;
pub const MOD_NUM: u32 = 0x10;
pub const MOD_SUPER: u32 = 0x40;
pub const MOD_LEVEL3: u32 = 0x80;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModTarget {
    Ctrl,
    Super,
    Alt,
    AltGr,
}

#[derive(Clone, Debug)]
pub struct KeyboardConfig {
    pub command: ModTarget,
    pub option: ModTarget,
}

impl Default for KeyboardConfig {
    fn default() -> Self {
        Self {
            command: ModTarget::Super,
            option: ModTarget::Alt,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KbAction {
    Key { code: u32, down: bool },
    Modifiers { depressed: u32, locked: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum KeyId {
    Sym(u32),
    Kvk(u16),
}

pub struct KeyboardEngine {
    cfg: KeyboardConfig,
    pressed: HashMap<KeyId, u32>,
    refs: HashMap<u32, u32>,
    locked: u32,
}

impl KeyboardEngine {
    pub fn new(cfg: KeyboardConfig) -> Self {
        Self {
            cfg,
            pressed: HashMap::new(),
            refs: HashMap::new(),
            locked: 0,
        }
    }

    /// `mac_keycode` is set when the client asked for keycode use (flag bits in msgs 16/23-12).
    pub fn key(&mut self, down: bool, keysym: u32, mac_keycode: Option<u16>) -> Vec<KbAction> {
        if mac_keycode == Some(kvk::KVK_FUNCTION) {
            return vec![];
        }
        let id = match mac_keycode {
            Some(k) if kvk::modifier(k).is_some() || kvk::to_evdev(k).is_some() => KeyId::Kvk(k),
            _ => KeyId::Sym(keysym::fold(keysym)),
        };
        if down {
            self.press(id, keysym)
        } else {
            self.release(id)
        }
    }

    pub fn release_all(&mut self) -> Vec<KbAction> {
        let mut out: Vec<KbAction> = self
            .refs
            .drain()
            .filter(|&(_, n)| n > 0)
            .map(|(code, _)| KbAction::Key { code, down: false })
            .collect();
        self.pressed.clear();
        out.push(self.mods());
        out
    }

    fn press(&mut self, id: KeyId, keysym: u32) -> Vec<KbAction> {
        if self.pressed.contains_key(&id) {
            return vec![];
        }
        let Some((code, want_shift)) = self.resolve(id, keysym) else {
            return vec![];
        };
        let mut out = Vec::new();
        self.pressed.insert(id, code);
        let n = self.refs.entry(code).or_insert(0);
        *n += 1;
        if *n > 1 {
            return out;
        }
        let before = self.depressed();
        let have_shift = before & MOD_SHIFT != 0;
        let caps_applies = matches!(char::from_u32(keysym), Some('a'..='z' | 'A'..='Z'));
        let effective_shift = have_shift ^ (caps_applies && self.locked & MOD_LOCK != 0);
        let toggle = want_shift.is_some_and(|w| w != effective_shift);
        if toggle {
            out.push(KbAction::Modifiers {
                depressed: before ^ MOD_SHIFT,
                locked: self.locked,
            });
        }
        out.push(KbAction::Key { code, down: true });
        match code {
            KEY_CAPSLOCK => self.locked ^= MOD_LOCK,
            KEY_NUMLOCK => self.locked ^= MOD_NUM,
            _ => {}
        }
        if toggle || self.is_mod_code(code) || matches!(code, KEY_CAPSLOCK | KEY_NUMLOCK) {
            out.push(self.mods());
        }
        out
    }

    fn release(&mut self, id: KeyId) -> Vec<KbAction> {
        let Some(code) = self.pressed.remove(&id) else {
            return vec![];
        };
        let n = self.refs.entry(code).or_insert(1);
        *n -= 1;
        if *n > 0 {
            return vec![];
        }
        self.refs.remove(&code);
        let mut out = vec![KbAction::Key { code, down: false }];
        if self.is_mod_code(code) {
            out.push(self.mods());
        }
        out
    }

    /// evdev code plus the Shift state the keysym needs (`None` = whatever is held).
    fn resolve(&self, id: KeyId, keysym: u32) -> Option<(u32, Option<bool>)> {
        if let KeyId::Kvk(k) = id {
            if let Some(m) = kvk::modifier(k) {
                return Some((self.modifier_code(m), None));
            }
            return kvk::to_evdev(k).map(|c| (c, None));
        }
        if let Some(m) = keysym::modifier(keysym) {
            return Some((self.modifier_code(m), None));
        }
        // Shortcuts name physical keys. Keep held modifiers, including Shift,
        // rather than correcting them as though this were plain text entry.
        let shortcut = self.depressed() & (MOD_SUPER | MOD_CTRL | MOD_ALT) != 0;
        if shortcut && keysym == u32::from(' ') {
            return Some((KEY_SPACE, None));
        }
        if let Some(c) = keysym::fixed(keysym) {
            return Some((c, None));
        }
        keysym::us(keysym).map(|(c, shift)| (c, if shortcut { None } else { Some(shift) }))
    }

    fn modifier_code(&self, m: Modifier) -> u32 {
        let target = match m.key {
            ModKey::Shift => {
                return if m.right {
                    KEY_RIGHTSHIFT
                } else {
                    KEY_LEFTSHIFT
                };
            }
            ModKey::CapsLock => return KEY_CAPSLOCK,
            ModKey::Control => ModTarget::Ctrl,
            ModKey::Command => self.cfg.command,
            ModKey::Option => self.cfg.option,
        };
        match (target, m.right) {
            (ModTarget::Ctrl, false) => KEY_LEFTCTRL,
            (ModTarget::Ctrl, true) => KEY_RIGHTCTRL,
            (ModTarget::Super, false) => KEY_LEFTMETA,
            (ModTarget::Super, true) => KEY_RIGHTMETA,
            (ModTarget::Alt, false) => KEY_LEFTALT,
            (ModTarget::Alt, true) => KEY_RIGHTALT,
            (ModTarget::AltGr, _) => KEY_RIGHTALT,
        }
    }

    fn mod_mask(&self, code: u32) -> u32 {
        match code {
            KEY_LEFTSHIFT | KEY_RIGHTSHIFT => MOD_SHIFT,
            KEY_LEFTCTRL | KEY_RIGHTCTRL => MOD_CTRL,
            KEY_LEFTMETA | KEY_RIGHTMETA => MOD_SUPER,
            KEY_LEFTALT => MOD_ALT,
            KEY_RIGHTALT if self.altgr() => MOD_LEVEL3,
            KEY_RIGHTALT => MOD_ALT,
            _ => 0,
        }
    }

    fn is_mod_code(&self, code: u32) -> bool {
        self.mod_mask(code) != 0
    }

    fn altgr(&self) -> bool {
        self.cfg.command == ModTarget::AltGr || self.cfg.option == ModTarget::AltGr
    }

    fn depressed(&self) -> u32 {
        self.refs.keys().fold(0, |m, &c| m | self.mod_mask(c))
    }

    fn mods(&self) -> KbAction {
        KbAction::Modifiers {
            depressed: self.depressed(),
            locked: self.locked,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use KbAction::*;

    fn eng() -> KeyboardEngine {
        KeyboardEngine::new(KeyboardConfig::default())
    }

    fn keys(actions: &[KbAction]) -> Vec<(u32, bool)> {
        actions
            .iter()
            .filter_map(|a| match a {
                Key { code, down } => Some((*code, *down)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn plain_letter() {
        let mut e = eng();
        assert_eq!(
            e.key(true, 'a' as u32, None),
            vec![Key {
                code: KEY_A,
                down: true
            }]
        );
        assert_eq!(
            e.key(false, 'a' as u32, None),
            vec![Key {
                code: KEY_A,
                down: false
            }]
        );
    }

    #[test]
    fn shifted_symbol_without_shift_held_gets_temporary_shift() {
        let mut e = eng();
        assert_eq!(
            e.key(true, '!' as u32, None),
            vec![
                Modifiers {
                    depressed: MOD_SHIFT,
                    locked: 0
                },
                Key {
                    code: KEY_1,
                    down: true
                },
                Modifiers {
                    depressed: 0,
                    locked: 0
                },
            ]
        );
    }

    #[test]
    fn shift_then_capital_needs_no_override() {
        let mut e = eng();
        assert_eq!(
            e.key(true, 0xffe1, None),
            vec![
                Key {
                    code: KEY_LEFTSHIFT,
                    down: true
                },
                Modifiers {
                    depressed: MOD_SHIFT,
                    locked: 0
                }
            ]
        );
        assert_eq!(
            e.key(true, 'A' as u32, None),
            vec![Key {
                code: KEY_A,
                down: true
            }]
        );
        // Release arrives lowercase after Shift went up first.
        e.key(false, 0xffe1, None);
        assert_eq!(
            e.key(false, 'a' as u32, None),
            vec![Key {
                code: KEY_A,
                down: false
            }]
        );
    }

    #[test]
    fn printable_us_shortcuts_preserve_all_held_modifiers() {
        for sym in 0x20..0x7f {
            for shifted in [false, true] {
                let mut e = eng();
                e.key(true, 0xffeb, None); // Left Super (Command)
                e.key(true, 0xffe3, None); // Left Ctrl
                e.key(true, 0xffe9, None); // Left Alt
                if shifted {
                    e.key(true, 0xffe1, None); // Left Shift
                }
                let before = e.depressed();
                let (code, _) = keysym::us(sym).unwrap();
                assert_eq!(e.key(true, sym, None), vec![Key { code, down: true }]);
                assert_eq!(e.key(false, sym, None), vec![Key { code, down: false }]);
                assert_eq!(e.depressed(), before);
            }
        }
    }

    #[test]
    fn command_defaults_to_super_and_option_to_alt() {
        let mut e = eng();
        assert_eq!(keys(&e.key(true, 0xffeb, None)), vec![(KEY_LEFTMETA, true)]);
        assert_eq!(keys(&e.key(true, 0xffe9, None)), vec![(KEY_LEFTALT, true)]);
        assert_eq!(e.depressed(), MOD_SUPER | MOD_ALT);
        // Meta keysyms also map to Option -> Alt (matches Apple screensharingd).
        let mut e = eng();
        assert_eq!(keys(&e.key(true, 0xffe7, None)), vec![(KEY_LEFTALT, true)]);
        assert_eq!(e.depressed(), MOD_ALT);
        let mut e = KeyboardEngine::new(KeyboardConfig {
            command: ModTarget::Ctrl,
            ..Default::default()
        });
        assert_eq!(
            keys(&e.key(true, 0x37, Some(0x37))),
            vec![(KEY_LEFTCTRL, true)]
        );
        assert_eq!(e.depressed(), MOD_CTRL);
    }

    #[test]
    fn command_and_control_share_ctrl_refcounted() {
        let mut e = KeyboardEngine::new(KeyboardConfig {
            command: ModTarget::Ctrl,
            ..Default::default()
        });
        assert_eq!(keys(&e.key(true, 0xffe3, None)), vec![(KEY_LEFTCTRL, true)]);
        assert_eq!(keys(&e.key(true, 0xffeb, None)), vec![]);
        assert_eq!(keys(&e.key(false, 0xffe3, None)), vec![]);
        assert_eq!(e.depressed(), MOD_CTRL);
        assert_eq!(
            keys(&e.key(false, 0xffeb, None)),
            vec![(KEY_LEFTCTRL, false)]
        );
        assert_eq!(e.depressed(), 0);
    }

    #[test]
    fn mac_keycode_is_positional() {
        let mut e = eng();
        assert_eq!(
            keys(&e.key(true, 'a' as u32, Some(0x0c))),
            vec![(KEY_Q, true)]
        );
        assert_eq!(
            keys(&e.key(false, 'a' as u32, Some(0x0c))),
            vec![(KEY_Q, false)]
        );
        assert!(e.key(true, 0, Some(kvk::KVK_FUNCTION)).is_empty());
    }

    #[test]
    fn unknown_mac_keycode_falls_back_to_keysym() {
        let mut e = eng();
        assert_eq!(
            keys(&e.key(true, 'z' as u32, Some(0x7f))),
            vec![(KEY_Z, true)]
        );
    }

    #[test]
    fn autorepeat_downs_are_ignored() {
        let mut e = eng();
        e.key(true, 'x' as u32, None);
        assert!(e.key(true, 'x' as u32, None).is_empty());
    }

    #[test]
    fn non_us_keysym_is_ignored() {
        let mut e = eng();
        assert!(e.key(true, 0xe9, None).is_empty());
    }

    #[test]
    fn caps_and_num_lock_toggle_locked_mask() {
        let mut e = eng();
        assert_eq!(
            e.key(true, 0xffe5, None).last(),
            Some(&Modifiers {
                depressed: 0,
                locked: MOD_LOCK
            })
        );
        e.key(false, 0xffe5, None);
        assert_eq!(
            e.key(true, 0xff7f, None).last(),
            Some(&Modifiers {
                depressed: 0,
                locked: MOD_LOCK | MOD_NUM
            })
        );
    }

    #[test]
    fn caps_lock_does_not_synthesize_shift_for_uppercase_letters() {
        let mut e = eng();
        e.key(true, 0xffe5, None);
        e.key(false, 0xffe5, None);
        // Caps Lock is on: 'A' needs bare KEY_A (synthesizing Shift would cancel Caps Lock).
        assert_eq!(
            e.key(true, 'A' as u32, None),
            vec![Key {
                code: KEY_A,
                down: true
            }]
        );
        e.key(false, 'A' as u32, None);
        // Shift + Caps Lock producing 'a' needs no Shift toggle either.
        e.key(true, 0xffe1, None);
        assert_eq!(
            e.key(true, 'a' as u32, None),
            vec![Key {
                code: KEY_A,
                down: true
            }]
        );
        e.key(false, 'a' as u32, None);
        e.key(false, 0xffe1, None);
        // Non-letters are unaffected by Caps Lock and still synthesize Shift for '!'.
        assert_eq!(
            e.key(true, '!' as u32, None),
            vec![
                Modifiers {
                    depressed: MOD_SHIFT,
                    locked: MOD_LOCK,
                },
                Key {
                    code: KEY_1,
                    down: true,
                },
                Modifiers {
                    depressed: 0,
                    locked: MOD_LOCK,
                },
            ]
        );
    }

    #[test]
    fn release_all_lifts_everything() {
        let mut e = eng();
        e.key(true, 0xffe1, None);
        e.key(true, 'b' as u32, None);
        let mut up = keys(&e.release_all());
        up.sort();
        assert_eq!(up, vec![(KEY_LEFTSHIFT, false), (KEY_B, false)]);
        assert_eq!(e.depressed(), 0);
    }
}
