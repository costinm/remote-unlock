use kbvm::{
    lookup::LookupTable,
    xkb::{
        diagnostic::{Diagnostic, DiagnosticHandler, Severity},
        Context,
    },
    GroupIndex, Keycode, Keysym, ModifierMask,
};
use std::{fs::File, os::fd::OwnedFd, os::unix::fs::FileExt, sync::Mutex};

const MAX_KEYMAP_SIZE: usize = 1024 * 1024;

pub fn requires_compose(symbol: Keysym) -> bool {
    symbol == kbvm::syms::Multi_key || symbol.name().is_some_and(|name| name.starts_with("dead_"))
}

pub type KeyboardData = Mutex<Keyboard>;

#[derive(Default)]
pub struct Keyboard {
    pub focused: bool,
    pub modifiers: Option<(GroupIndex, ModifierMask)>,
    pub keymap: Option<LookupTable>,
}

impl Keyboard {
    pub fn lookup(&self, key: u32) -> Option<(Keysym, Option<char>)> {
        let (group, modifiers) = self.modifiers?;
        let lookup = self
            .keymap
            .as_ref()?
            .lookup(group, modifiers, Keycode::from_evdev(key));
        let mut keys = lookup.into_iter();
        let key = keys.next()?;
        // Refuse ambiguous multi-symbol mappings rather than guessing.
        keys.next().is_none().then_some((key.keysym(), key.char()))
    }
}

pub fn read_keymap(fd: OwnedFd, size: u32) -> Option<LookupTable> {
    let size = size as usize;
    if !(1..=MAX_KEYMAP_SIZE).contains(&size) {
        return None;
    }
    let file = File::from(fd);
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    // Read at offset zero without mapping the compositor's file. A truncated
    // file is then an ordinary input error, not a potential SIGBUS.
    let mut bytes = vec![0; size];
    file.read_exact_at(&mut bytes, 0).ok()?;
    parse_keymap(&bytes)
}

fn parse_keymap(bytes: &[u8]) -> Option<LookupTable> {
    let bytes = bytes.strip_suffix(b"\0")?;
    if bytes.contains(&0) {
        return None;
    }
    let mut context = Context::builder();
    // A compositor sends a complete XKB map; never fall back to local rules,
    // includes, or environment-dependent layouts for credential input.
    context.enable_environment(false);
    context.enable_default_includes(false);
    context.max_includes(0);
    let mut errors = Errors::default();
    let map = context
        .build()
        .keymap_from_bytes(&mut errors, None, bytes)
        .ok()?;
    if errors.0 {
        return None;
    }
    Some(map.to_builder().build_lookup_table())
}

#[derive(Default)]
struct Errors(bool);

impl DiagnosticHandler for Errors {
    fn handle(&mut self, diagnostic: Diagnostic) {
        self.0 |= diagnostic.kind().severity() >= Severity::Error;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kbvm::syms;

    #[test]
    fn compositor_layout_and_modifiers_determine_text() {
        let keymap = parse_keymap(
            concat!(
                r#"xkb_keymap {
               xkb_keycodes { <KEY> = 38; };
               xkb_types {
                   type "TWO_LEVEL" {
                       modifiers = Shift;
                       map[Shift] = Level2;
                   };
               };
               xkb_compatibility {};
               xkb_symbols {
                   key <KEY> {
                       type = "TWO_LEVEL",
                       symbols[Group1] = [ z, Z ],
                       symbols[Group2] = [ q, Q ]
                   };
               };
            };"#,
                "\0"
            )
            .as_bytes(),
        )
        .unwrap();
        let mut keyboard = Keyboard {
            keymap: Some(keymap),
            ..Keyboard::default()
        };
        assert_eq!(keyboard.lookup(30), None); // No guessed modifier state.
        keyboard.modifiers = Some((GroupIndex(0), ModifierMask(0)));
        assert_eq!(keyboard.lookup(30), Some((syms::z, Some('z')))); // Not US-layout 'a'.
        keyboard.modifiers = Some((GroupIndex(1), ModifierMask(1)));
        assert_eq!(keyboard.lookup(30), Some((syms::Q, Some('Q'))));
        assert_eq!(keyboard.lookup(31), None);
    }

    #[test]
    fn malformed_keymaps_are_not_used() {
        assert!(parse_keymap(b"not a map\0").is_none());
        assert!(parse_keymap(b"xkb_keymap {};\0trailing\0").is_none());
        assert!(parse_keymap(b"xkb_keymap {};").is_none());
    }

    #[test]
    fn compose_starters_are_not_plain_text() {
        assert!(requires_compose(syms::dead_acute));
        assert!(requires_compose(syms::Multi_key));
        assert!(!requires_compose(syms::eacute));
    }
}
