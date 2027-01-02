//! Input as a part takes it: logical pixels of its own area, Kumihimo's keys beside the exact ones.

use std::path::PathBuf;

use handshake_shell_accessibility::NodeKey;
use handshake_shell_input::{KeyInput, LogicalKey, NamedKey, PointerButton};
use kumihimo_ui::composition::CompositionEvent;
use kumihimo_ui::controls::{Key, Mods};
use kumihimo_ui::geom::Point;

use crate::context::OpenTarget;

/// Logical pixels of one line that the wheel scrolls.
pub const WHEEL_LINE: f32 = 20.0;

/// What happened. Time and who did it are in the context.
#[derive(Debug)]
#[non_exhaustive]
pub enum PartInput<'a> {
    /// It got or lost the keyboard.
    Focus(bool),
    /// A key went down or repeats. What it types comes as [`PartInput::Text`]; Ctrl+C is a key and copies nothing itself.
    Key {
        /// As Kumihimo's controls read it; None when they have no such key.
        key: Option<Key>,
        mods: Mods,
        repeat: bool,
        /// The exact key: its position, side and meaning.
        exact: &'a KeyInput,
    },
    /// Text was typed.
    Text(&'a str),
    /// The input method composes text for a field of the part.
    Compose { field: NodeKey, change: CompositionEvent },
    /// The pointer moved. While a button is down it stays with the part that it went down in, also outside its area.
    PointerMoved { at: Point, mods: Mods },
    /// The pointer left the area.
    PointerLeft,
    PointerDown {
        at: Point,
        button: PointerButton,
        /// 1, 2 or 3 for a single, double or triple click.
        clicks: u32,
        mods: Mods,
    },
    PointerUp { at: Point, button: PointerButton, mods: Mods },
    /// Scroll this many logical pixels to the right and down. [`WHEEL_LINE`] is a line.
    Wheel { at: Point, x: f32, y: f32, mods: Mods },
    /// Something of another part, or of this one, is dragged over this place. A part that can take it there says so with
    /// the shape of the pointer.
    Carried { at: Point, what: &'a [OpenTarget] },
    /// It is not over this part any more.
    CarriedAway,
    /// It was dropped here.
    Dropped { at: Point, what: &'a [OpenTarget] },
    /// Files were dropped here from Windows.
    Files { at: Point, paths: &'a [PathBuf] },
}

/// The key as Kumihimo's controls read it.
pub fn key_of(key: &KeyInput) -> Option<Key> {
    Some(match &key.logical {
        LogicalKey::Named(named) => match named {
            NamedKey::ArrowUp => Key::Up,
            NamedKey::ArrowDown => Key::Down,
            NamedKey::ArrowLeft => Key::Left,
            NamedKey::ArrowRight => Key::Right,
            NamedKey::Home => Key::Home,
            NamedKey::End => Key::End,
            NamedKey::PageUp => Key::PageUp,
            NamedKey::PageDown => Key::PageDown,
            NamedKey::Enter => Key::Enter,
            NamedKey::Space => Key::Space,
            NamedKey::Escape => Key::Escape,
            NamedKey::Tab => Key::Tab,
            NamedKey::Backspace => Key::Backspace,
            NamedKey::Delete => Key::Delete,
            NamedKey::ContextMenu => Key::Menu,
            other => Key::F(other.name().strip_prefix('F')?.parse().ok()?),
        },
        LogicalKey::Text(text) => {
            let mut all = text.as_str().chars();
            match (all.next()?, all.next()) {
                (' ', None) => Key::Space,
                (one, None) => Key::Char(one),
                _ => return None,
            }
        }
        _ => return None,
    })
}
