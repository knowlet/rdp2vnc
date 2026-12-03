//! RDP scan-code/UTF-16 input to RFB X11 keysyms. No native input injection.
use crate::{rfb::Input, viewport::Viewport};
use clap::ValueEnum;
use ironrdp_server::{KeyboardEvent, MouseButton, MouseEvent, RdpServerInputHandler};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::{Notify, mpsc};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum Keymap {
    #[default]
    Auto,
    Pc,
    Mac,
}

pub fn unicode_keysym(codepoint: u32) -> Option<u32> {
    char::from_u32(codepoint).map(|_| {
        if codepoint <= 255 {
            codepoint
        } else {
            0x0100_0000 | codepoint
        }
    })
}

/// Keypad keys send their digit keysym with NumLock on, else navigation.
fn keypad(num: bool, digit: u32, navigation: u32) -> u32 {
    if num { digit } else { navigation }
}

pub fn scancode(
    code: u8,
    extended: bool,
    shift: bool,
    caps: bool,
    num: bool,
    mac: bool,
) -> Option<u32> {
    if extended {
        return Some(match code {
            0x1c => 0xff8d,
            0x1d => 0xffe4,
            0x35 => u32::from(b'/'),
            0x38 => {
                if mac {
                    0xffea
                } else {
                    0xfe03
                }
            }
            0x47 => 0xff50,
            0x48 => 0xff52,
            0x49 => 0xff55,
            0x4b => 0xff51,
            0x4d => 0xff53,
            0x4f => 0xff57,
            0x50 => 0xff54,
            0x51 => 0xff56,
            0x52 => 0xff63,
            0x53 => 0xffff,
            // macOS Screen Sharing maps Super to Command; Meta is not reliable.
            0x5b => 0xffeb,
            0x5c => 0xffec,
            0x5d => 0xff67,
            _ => return None,
        });
    }
    let letter = match code {
        0x10..=0x19 => Some(b"qwertyuiop"[usize::from(code - 0x10)]),
        0x1e..=0x26 => Some(b"asdfghjkl"[usize::from(code - 0x1e)]),
        0x2c..=0x32 => Some(b"zxcvbnm"[usize::from(code - 0x2c)]),
        _ => None,
    };
    if let Some(c) = letter {
        return Some(u32::from(if shift ^ caps {
            c.to_ascii_uppercase()
        } else {
            c
        }));
    }
    if (0x02..=0x0b).contains(&code) {
        return Some(u32::from(if shift {
            b"!@#$%^&*()"[usize::from(code - 2)]
        } else {
            b"1234567890"[usize::from(code - 2)]
        }));
    }
    let pair = match code {
        0x0c => Some((b'-', b'_')),
        0x0d => Some((b'=', b'+')),
        0x1a => Some((b'[', b'{')),
        0x1b => Some((b']', b'}')),
        0x27 => Some((b';', b':')),
        0x28 => Some((b'\'', b'"')),
        0x29 => Some((b'`', b'~')),
        0x2b => Some((b'\\', b'|')),
        0x33 => Some((b',', b'<')),
        0x34 => Some((b'.', b'>')),
        0x35 => Some((b'/', b'?')),
        _ => None,
    };
    if let Some((a, b)) = pair {
        return Some(u32::from(if shift { b } else { a }));
    }
    Some(match code {
        0x01 => 0xff1b,
        0x0e => 0xff08,
        0x0f => 0xff09,
        0x1c => 0xff0d,
        0x1d => 0xffe3,
        0x2a => 0xffe1,
        0x36 => 0xffe2,
        0x37 => u32::from(b'*'),
        0x38 => 0xffe9,
        0x39 => u32::from(b' '),
        0x3a => 0xffe5,
        0x3b..=0x44 => 0xffbe + u32::from(code - 0x3b),
        0x45 => 0xff7f,
        0x46 => 0xff14,
        0x47 => keypad(num, 0xffb7, 0xff50),
        0x48 => keypad(num, 0xffb8, 0xff52),
        0x49 => keypad(num, 0xffb9, 0xff55),
        0x4a => 0xffad,
        0x4b => keypad(num, 0xffb4, 0xff51),
        0x4c => 0xffb5,
        0x4d => keypad(num, 0xffb6, 0xff53),
        0x4e => 0xffab,
        0x4f => keypad(num, 0xffb1, 0xff57),
        0x50 => keypad(num, 0xffb2, 0xff54),
        0x51 => keypad(num, 0xffb3, 0xff56),
        0x52 => keypad(num, 0xffb0, 0xff63),
        0x53 => keypad(num, 0xffae, 0xffff),
        0x57 => 0xffc8,
        0x58 => 0xffc9,
        _ => return None,
    })
}

/// Nearest representable position under Viewport's endpoint-preserving sampling.
fn closest_axis_position(position: u16, source: u16, output: u16) -> u16 {
    if source == 1 {
        return output / 2;
    }
    let span = u32::from(source - 1);
    ((u32::from(position.min(source - 1)) * u32::from(output - 1) + span / 2) / span) as u16
}

pub struct Handler {
    tx: mpsc::Sender<Input>,
    fatal: Arc<Notify>,
    read_only: bool,
    mac: bool,
    viewport: Option<Arc<Mutex<Viewport>>>,
    position_viewport: Option<Viewport>,
    pressed: BTreeMap<(u8, bool), u32>,
    pending_motion: Option<Weak<Mutex<(u16, u16)>>>,
    caps: bool,
    num: bool,
    surrogate_down: Option<u16>,
    surrogate_up: Option<u16>,
    buttons: u8,
    x: u16,
    y: u16,
    vertical: i32,
    horizontal: i32,
}
impl Handler {
    pub fn new(tx: mpsc::Sender<Input>, fatal: Arc<Notify>, read_only: bool, mac: bool) -> Self {
        Self {
            tx,
            fatal,
            read_only,
            mac,
            viewport: None,
            position_viewport: None,
            pressed: BTreeMap::new(),
            pending_motion: None,
            caps: false,
            num: false,
            surrogate_down: None,
            surrogate_up: None,
            buttons: 0,
            x: 0,
            y: 0,
            vertical: 0,
            horizontal: 0,
        }
    }
    /// Keep pointer coordinates in client space, then map every emitted VNC
    /// motion/button/scroll using the same live viewport as the display.
    pub fn with_viewport(mut self, viewport: Arc<Mutex<Viewport>>) -> Self {
        self.viewport = Some(viewport);
        self
    }
    fn sync_pointer_viewport(&mut self) {
        let next = self
            .viewport
            .as_ref()
            .map(|viewport| *viewport.lock().expect("viewport lock poisoned"));
        if next == self.position_viewport {
            return;
        }
        if let (Some(old), Some(new)) = (self.position_viewport, next) {
            let (x, y) = old.map_input(self.x, self.y);
            self.x = new.content.x + closest_axis_position(x, new.source_width, new.content.width);
            self.y =
                new.content.y + closest_axis_position(y, new.source_height, new.content.height);
        }
        // Do not mutate a motion already queued in the previous viewport.
        // Rebasing is bookkeeping only: it emits no VNC input or releases.
        self.pending_motion = None;
        self.position_viewport = next;
    }
    fn mapped_position(&self) -> (u16, u16) {
        self.position_viewport.map_or((self.x, self.y), |viewport| {
            viewport.map_input(self.x, self.y)
        })
    }
    fn set_position(&mut self, x: u16, y: u16) {
        (self.x, self.y) = if let Some(viewport) = self.position_viewport {
            (
                x.min(viewport.canvas_width - 1),
                y.min(viewport.canvas_height - 1),
            )
        } else {
            (x, y)
        };
    }
    fn relative_position(&mut self, x: i32, y: i32) {
        self.set_position(
            i32::from(self.x).saturating_add(x).clamp(0, 65535) as u16,
            i32::from(self.y).saturating_add(y).clamp(0, 65535) as u16,
        );
    }
    fn send(&mut self, event: Input) {
        // A key/button edge is an ordering barrier for motion coalescing.
        self.pending_motion = None;
        // Never silently drop a key-up: bounded queue exhaustion closes the bridge.
        if !self.read_only && self.tx.try_send(event).is_err() {
            self.fatal.notify_one();
        }
    }
    fn unicode(&mut self, value: u16, down: bool) {
        let pending = if down {
            &mut self.surrogate_down
        } else {
            &mut self.surrogate_up
        };
        let cp = if (0xd800..=0xdbff).contains(&value) {
            *pending = Some(value);
            return;
        } else if (0xdc00..=0xdfff).contains(&value) {
            let Some(high) = pending.take() else {
                return;
            };
            0x10000 + ((u32::from(high) - 0xd800) << 10) + (u32::from(value) - 0xdc00)
        } else {
            *pending = None;
            u32::from(value)
        };
        if let Some(keysym) = unicode_keysym(cp) {
            self.send(Input::Key { down, keysym });
        }
    }
    fn move_pointer(&mut self) {
        if self.read_only {
            return;
        }
        let mapped = self.mapped_position();
        if let Some(position) = self.pending_motion.as_ref().and_then(Weak::upgrade) {
            *position.lock().expect("pointer position lock poisoned") = mapped;
            return;
        }
        // At most one queued move per uninterrupted motion run. Critical edges
        // remain ordered; motion alone cannot exhaust the input queue.
        let position = Arc::new(Mutex::new(mapped));
        self.pending_motion = Some(Arc::downgrade(&position));
        match self.tx.try_send(Input::PointerMove {
            mask: self.buttons,
            position,
        }) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => self.fatal.notify_one(),
        }
    }
    fn send_pointer(&mut self, mask: u8) {
        let (x, y) = self.mapped_position();
        self.send(Input::Pointer { mask, x, y });
    }
    // Drop a held button without reading or changing the client-space anchor.
    // Only the writer knows the source coordinate of the preceding wire event.
    pub(crate) fn release_pointer_in_place(&mut self, bit: u8) {
        if self.read_only || self.buttons & bit == 0 {
            return;
        }
        self.buttons &= !bit;
        self.send(Input::PointerButtons { mask: self.buttons });
    }

    fn button(&mut self, button: MouseButton, down: bool) {
        let bit = match button {
            MouseButton::Left => 1,
            MouseButton::Middle => 2,
            MouseButton::Right => 4,
            _ => return,
        };
        if down {
            self.buttons |= bit;
        } else {
            self.buttons &= !bit;
        }
        self.send_pointer(self.buttons);
    }
    fn scroll(&mut self, value: i32, horizontal: bool) {
        let accumulator = if horizontal {
            &mut self.horizontal
        } else {
            &mut self.vertical
        };
        *accumulator = accumulator.saturating_add(value).clamp(-3840, 3840);
        let ticks = *accumulator / 120;
        *accumulator %= 120;
        let bit = match (horizontal, ticks > 0) {
            (false, true) => 8,
            (false, false) => 16,
            (true, true) => 64,
            (true, false) => 32,
        };
        for _ in 0..ticks.unsigned_abs() {
            self.send_pointer(self.buttons | bit);
            self.send_pointer(self.buttons);
        }
    }
}
impl RdpServerInputHandler for Handler {
    fn keyboard(&mut self, event: KeyboardEvent) {
        if self.read_only {
            return;
        }
        match event {
            KeyboardEvent::Pressed { code, extended } => {
                if let Some(&keysym) = self.pressed.get(&(code, extended)) {
                    self.send(Input::Key { down: true, keysym });
                    return;
                }
                if code == 0x3a && !extended {
                    self.caps = !self.caps;
                }
                if code == 0x45 && !extended {
                    self.num = !self.num;
                }
                let shift = self.pressed.contains_key(&(0x2a, false))
                    || self.pressed.contains_key(&(0x36, false));
                if let Some(keysym) = scancode(code, extended, shift, self.caps, self.num, self.mac)
                {
                    self.pressed.insert((code, extended), keysym);
                    self.send(Input::Key { down: true, keysym });
                }
            }
            KeyboardEvent::Released { code, extended } => {
                if let Some(keysym) = self.pressed.remove(&(code, extended)) {
                    // Different physical keys (for example Home and keypad 7)
                    // can hold the same RFB keysym. Repeats do not add owners.
                    if !self.pressed.values().any(|&held| held == keysym) {
                        self.send(Input::Key {
                            down: false,
                            keysym,
                        });
                    }
                }
            }
            KeyboardEvent::UnicodePressed(v) => self.unicode(v, true),
            KeyboardEvent::UnicodeReleased(v) => self.unicode(v, false),
            KeyboardEvent::Synchronize(flags) => {
                self.caps = flags.bits() & 4 != 0;
                self.num = flags.bits() & 2 != 0;
            }
        }
    }
    fn mouse(&mut self, event: MouseEvent) {
        if self.read_only {
            return;
        }
        self.sync_pointer_viewport();
        match event {
            MouseEvent::Move { x, y } => {
                self.set_position(x, y);
                self.move_pointer();
            }
            MouseEvent::Button {
                x,
                y,
                button,
                pressed,
            } => {
                self.set_position(x, y);
                self.button(button, pressed);
            }
            MouseEvent::ButtonRel {
                x,
                y,
                button,
                pressed,
            } => {
                self.relative_position(x, y);
                self.button(button, pressed);
            }
            MouseEvent::VerticalScroll { value } => self.scroll(i32::from(value), false),
            MouseEvent::HorizontalScroll { value } => self.scroll(i32::from(value), true),
            MouseEvent::Scroll { x, y } => {
                self.scroll(x, true);
                self.scroll(y, false);
            }
            MouseEvent::RelMove { x, y } => {
                self.relative_position(x, y);
                self.move_pointer();
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn viewport_mapping_covers_coalesced_motion_buttons_and_scroll() {
        let viewport = Arc::new(Mutex::new(Viewport::new((8, 4), (4, 4)).unwrap()));
        let (tx, mut rx) = mpsc::channel(16);
        let mut handler =
            Handler::new(tx, Arc::new(Notify::new()), false, false).with_viewport(viewport);
        handler.mouse(MouseEvent::Move { x: 1, y: 1 });
        handler.mouse(MouseEvent::RelMove { x: 2, y: 1 });
        assert_eq!(rx.len(), 1);
        let Input::PointerMove { mask, position } = rx.try_recv().unwrap() else {
            panic!("expected coalesced pointer motion");
        };
        assert_eq!(mask, 0);
        assert_eq!(*position.lock().unwrap(), (7, 3));
        handler.mouse(MouseEvent::Button {
            x: 1,
            y: 1,
            button: MouseButton::Left,
            pressed: true,
        });
        handler.mouse(MouseEvent::VerticalScroll { value: 120 });
        for mask in [1, 9, 1] {
            assert!(
                matches!(rx.try_recv(), Ok(Input::Pointer { mask: actual, x: 2, y: 0 }) if actual == mask)
            );
        }
        // Releasing in the upper black bar still releases the remote button.
        handler.mouse(MouseEvent::Button {
            x: 0,
            y: 0,
            button: MouseButton::Left,
            pressed: false,
        });
        assert!(matches!(
            rx.try_recv(),
            Ok(Input::Pointer {
                mask: 0,
                x: 0,
                y: 0
            })
        ));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn viewport_reconfiguration_updates_mapping_without_changing_client_space_deltas() {
        let viewport = Arc::new(Mutex::new(Viewport::new((8, 4), (4, 4)).unwrap()));
        let (tx, mut rx) = mpsc::channel(16);
        let mut handler =
            Handler::new(tx, Arc::new(Notify::new()), false, false).with_viewport(viewport.clone());
        handler.mouse(MouseEvent::Move { x: 3, y: 2 });
        drop(rx.try_recv().unwrap());
        *viewport.lock().unwrap() = Viewport::new((16, 8), (4, 4)).unwrap();
        handler.mouse(MouseEvent::ButtonRel {
            x: 10,
            y: 10,
            button: MouseButton::Left,
            pressed: true,
        });
        assert!(matches!(
            rx.try_recv(),
            Ok(Input::Pointer {
                mask: 1,
                x: 15,
                y: 7
            })
        ));
        handler.mouse(MouseEvent::RelMove { x: -1, y: -1 });
        let Input::PointerMove { mask, position } = rx.try_recv().unwrap() else {
            panic!("expected mapped relative motion");
        };
        assert_eq!(mask, 1);
        // Client x moved 3 -> 2, which maps to source x=10. It did not move
        // just one source pixel, nor remain stuck beyond the canvas boundary.
        assert_eq!(*position.lock().unwrap(), (10, 7));
    }

    #[test]
    fn relative_delta_rebases_without_overwriting_motion_in_the_old_viewport() {
        let viewport = Arc::new(Mutex::new(Viewport::new((800, 600), (400, 300)).unwrap()));
        let (tx, mut rx) = mpsc::channel(16);
        let mut handler =
            Handler::new(tx, Arc::new(Notify::new()), false, false).with_viewport(viewport.clone());
        let point = |motion: Input| {
            let Input::PointerMove { mask: 0, position } = motion else {
                panic!("expected pointer motion")
            };
            *position.lock().unwrap()
        };
        handler.mouse(MouseEvent::Move { x: 123, y: 87 });
        *viewport.lock().unwrap() = Viewport::new((800, 600), (600, 450)).unwrap();
        handler.mouse(MouseEvent::RelMove { x: 1, y: 0 });
        assert_eq!(
            rx.len(),
            2,
            "a queued old-coordinate move must not be overwritten"
        );
        assert_eq!(point(rx.try_recv().unwrap()), (246, 174));
        assert_eq!(point(rx.try_recv().unwrap()), (247, 173));
        assert!(
            rx.try_recv().is_err(),
            "rebasing did not emit an unsolicited move"
        );
        handler.mouse(MouseEvent::Move { x: 599, y: 449 });
        assert_eq!(point(rx.try_recv().unwrap()), (799, 599));
    }

    #[test]
    fn relative_motion_handles_a_one_pixel_axis_without_warping_the_other_axis() {
        let viewport = Arc::new(Mutex::new(Viewport::new((800, 600), (400, 300)).unwrap()));
        let (tx, mut rx) = mpsc::channel(16);
        let mut handler =
            Handler::new(tx, Arc::new(Notify::new()), false, false).with_viewport(viewport.clone());
        handler.mouse(MouseEvent::Move { x: 123, y: 87 });
        drop(rx.try_recv().unwrap());
        // A one-pixel content axis has only one representable row. The x
        // anchor still stays near its previous source location.
        *viewport.lock().unwrap() = Viewport::new((800, 1), (600, 450)).unwrap();
        handler.mouse(MouseEvent::RelMove { x: 1, y: 1 });
        let Input::PointerMove { mask: 0, position } = rx.try_recv().unwrap() else {
            panic!("expected pointer motion")
        };
        assert_eq!(*position.lock().unwrap(), (247, 0));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn down_arrow_is_not_up_arrow() {
        assert_eq!(
            scancode(0x50, true, false, false, false, false),
            Some(0xff54)
        );
        assert_eq!(
            scancode(0x48, true, false, false, false, false),
            Some(0xff52)
        );
    }
    #[test]
    fn command_option_and_control_are_distinct() {
        assert_eq!(
            scancode(0x5b, true, false, false, false, true),
            Some(0xffeb)
        );
        assert_eq!(
            scancode(0x38, false, false, false, false, true),
            Some(0xffe9)
        );
        assert_eq!(
            scancode(0x1d, false, false, false, false, true),
            Some(0xffe3)
        );
    }
    #[test]
    fn unicode_including_supplementary_plane() {
        assert_eq!(unicode_keysym('中' as u32), Some(0x01004e2d));
        assert_eq!(unicode_keysym(0x1f600), Some(0x0101f600));
        assert_eq!(unicode_keysym(0xd800), None);
        let (tx, mut rx) = mpsc::channel(8);
        let mut h = Handler::new(tx, Arc::new(Notify::new()), false, true);
        h.keyboard(KeyboardEvent::UnicodePressed(0xd83d));
        h.keyboard(KeyboardEvent::UnicodePressed(0xde00));
        assert!(matches!(
            rx.try_recv(),
            Ok(Input::Key {
                down: true,
                keysym: 0x0101f600
            })
        ));
    }
    #[test]
    fn key_up_uses_the_original_keysym_after_shift_changes() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut h = Handler::new(tx, Arc::new(Notify::new()), false, false);
        for e in [
            KeyboardEvent::Pressed {
                code: 0x2a,
                extended: false,
            },
            KeyboardEvent::Pressed {
                code: 0x1e,
                extended: false,
            },
            KeyboardEvent::Released {
                code: 0x2a,
                extended: false,
            },
            KeyboardEvent::Released {
                code: 0x1e,
                extended: false,
            },
        ] {
            h.keyboard(e);
        }
        for _ in 0..3 {
            rx.try_recv().unwrap();
        }
        assert!(matches!(
            rx.try_recv(),
            Ok(Input::Key {
                down: false,
                keysym: 65
            })
        ));
    }
    #[test]
    fn motion_bursts_coalesce_and_leave_room_for_edges() {
        let (tx, mut rx) = mpsc::channel(256);
        let mut h = Handler::new(tx, Arc::new(Notify::new()), false, false);
        for x in 0..10_000 {
            h.mouse(MouseEvent::Move { x, y: 12 });
        }
        assert_eq!(rx.len(), 1);
        h.keyboard(KeyboardEvent::Pressed {
            code: 0x1e,
            extended: false,
        });
        h.mouse(MouseEvent::Button {
            x: 10_000,
            y: 12,
            button: MouseButton::Left,
            pressed: true,
        });
        h.keyboard(KeyboardEvent::Released {
            code: 0x1e,
            extended: false,
        });
        h.mouse(MouseEvent::Button {
            x: 10_000,
            y: 12,
            button: MouseButton::Left,
            pressed: false,
        });
        let Input::PointerMove { mask, position } = rx.try_recv().unwrap() else {
            panic!("expected coalesced motion");
        };
        assert_eq!(mask, 0);
        assert_eq!(*position.lock().unwrap(), (9_999, 12));
        assert!(matches!(
            rx.try_recv(),
            Ok(Input::Key {
                down: true,
                keysym: 97
            })
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(Input::Pointer {
                mask: 1,
                x: 10_000,
                y: 12
            })
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(Input::Key {
                down: false,
                keysym: 97
            })
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(Input::Pointer {
                mask: 0,
                x: 10_000,
                y: 12
            })
        ));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn motion_coalescing_never_crosses_key_or_button_edges() {
        let (tx, mut rx) = mpsc::channel(16);
        let mut h = Handler::new(tx, Arc::new(Notify::new()), false, false);
        h.mouse(MouseEvent::Move { x: 1, y: 2 });
        h.keyboard(KeyboardEvent::Pressed {
            code: 0x1e,
            extended: false,
        });
        h.mouse(MouseEvent::Move { x: 3, y: 4 });
        h.mouse(MouseEvent::Button {
            x: 5,
            y: 6,
            button: MouseButton::Left,
            pressed: true,
        });
        h.mouse(MouseEvent::Move { x: 7, y: 8 });
        h.mouse(MouseEvent::RelMove { x: 2, y: -2 });
        h.mouse(MouseEvent::Button {
            x: 9,
            y: 6,
            button: MouseButton::Left,
            pressed: false,
        });
        for (mask, expected) in [(0, (1, 2)), (0, (3, 4)), (1, (9, 6))] {
            let Input::PointerMove {
                mask: actual,
                position,
            } = rx.try_recv().unwrap()
            else {
                panic!("expected motion before edge");
            };
            assert_eq!(actual, mask);
            assert_eq!(*position.lock().unwrap(), expected);
            match rx.try_recv().unwrap() {
                Input::Key {
                    down: true,
                    keysym: 97,
                } if expected == (1, 2) => {}
                Input::Pointer {
                    mask: 1,
                    x: 5,
                    y: 6,
                } if expected == (3, 4) => {}
                Input::Pointer {
                    mask: 0,
                    x: 9,
                    y: 6,
                } if expected == (9, 6) => {}
                other => panic!("unexpected edge: {other:?}"),
            }
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn consumed_motion_allows_another_motion_to_queue() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut h = Handler::new(tx, Arc::new(Notify::new()), false, false);
        h.mouse(MouseEvent::Move { x: 1, y: 2 });
        drop(rx.try_recv().unwrap());
        h.mouse(MouseEvent::Move { x: 3, y: 4 });
        let Input::PointerMove { position, .. } = rx.try_recv().unwrap() else {
            panic!("expected a new motion");
        };
        assert_eq!(*position.lock().unwrap(), (3, 4));
    }

    #[tokio::test]
    async fn full_queue_drops_motion_but_never_silently_drops_key_edges() {
        let (tx, mut rx) = mpsc::channel(1);
        let fatal = Arc::new(Notify::new());
        let mut h = Handler::new(tx, fatal.clone(), false, false);
        h.keyboard(KeyboardEvent::Pressed {
            code: 0x1e,
            extended: false,
        });
        h.mouse(MouseEvent::Move { x: 1, y: 2 });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(1), fatal.notified())
                .await
                .is_err()
        );
        h.keyboard(KeyboardEvent::Released {
            code: 0x1e,
            extended: false,
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), fatal.notified())
            .await
            .unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(Input::Key {
                down: true,
                keysym: 97
            })
        ));
        h.mouse(MouseEvent::Move { x: 3, y: 4 });
        assert!(matches!(rx.try_recv(), Ok(Input::PointerMove { .. })));
    }

    #[test]
    fn shared_keysym_releases_only_after_last_scancode_even_with_repeats() {
        for first_release in [false, true] {
            let (tx, mut rx) = mpsc::channel(16);
            let mut h = Handler::new(tx, Arc::new(Notify::new()), false, false);
            // Navigation Home and NumLock-off keypad 7 both map to XK_Home.
            for extended in [false, true, false, true] {
                h.keyboard(KeyboardEvent::Pressed {
                    code: 0x47,
                    extended,
                });
                assert!(matches!(
                    rx.try_recv(),
                    Ok(Input::Key {
                        down: true,
                        keysym: 0xff50
                    })
                ));
            }
            h.keyboard(KeyboardEvent::Released {
                code: 0x47,
                extended: first_release,
            });
            assert!(rx.try_recv().is_err());
            h.keyboard(KeyboardEvent::Pressed {
                code: 0x47,
                extended: !first_release,
            });
            assert!(matches!(
                rx.try_recv(),
                Ok(Input::Key {
                    down: true,
                    keysym: 0xff50
                })
            ));
            h.keyboard(KeyboardEvent::Released {
                code: 0x47,
                extended: !first_release,
            });
            assert!(matches!(
                rx.try_recv(),
                Ok(Input::Key {
                    down: false,
                    keysym: 0xff50
                })
            ));
            h.keyboard(KeyboardEvent::Released {
                code: 0x47,
                extended: !first_release,
            });
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn read_only_really_blocks_input() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut h = Handler::new(tx, Arc::new(Notify::new()), true, false);
        h.keyboard(KeyboardEvent::UnicodePressed(65));
        h.mouse(MouseEvent::Move { x: 1, y: 2 });
        assert!(rx.try_recv().is_err());
    }
}

#[cfg(test)]
mod resource_tests {
    use super::*;

    #[tokio::test]
    async fn sustained_motion_and_edges_remain_bounded_and_ordered() {
        let (tx, mut rx) = mpsc::channel(256);
        let fatal = Arc::new(Notify::new());
        let mut handler = Handler::new(tx.clone(), fatal.clone(), false, false);
        for round in 0..1000 {
            for x in 0..1000 {
                handler.mouse(MouseEvent::Move { x, y: round });
            }
            handler.keyboard(KeyboardEvent::UnicodePressed(65));
            handler.keyboard(KeyboardEvent::UnicodeReleased(65));
            assert_eq!(rx.len(), 3);
            let Input::PointerMove { position, .. } = rx.try_recv().unwrap() else {
                panic!("missing coalesced motion");
            };
            assert_eq!(*position.lock().unwrap(), (999, round));
            drop(position);
            for expected in [true, false] {
                assert!(
                    matches!(rx.try_recv(), Ok(Input::Key { down, keysym: 65 }) if down == expected)
                );
            }
        }
        assert_eq!(tx.capacity(), 256);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(1), fatal.notified())
                .await
                .is_err()
        );
        // Critical overload retains the existing fail-closed behavior.
        for _ in 0..257 {
            handler.keyboard(KeyboardEvent::UnicodePressed(65));
        }
        assert_eq!(rx.len(), 256);
        tokio::time::timeout(std::time::Duration::from_secs(1), fatal.notified())
            .await
            .unwrap();
    }
}
