//! Whether the user has typed something into a terminal and not sent it yet.
//!
//! pTerminal cannot see a child's input box, so this is a guess from the
//! bytes the user's own input produced. It errs towards "still a draft":
//! callers must bound how long they wait for one ([`Draft::since`]).

use std::time::Instant;

const ESC: u8 = 0x1b;

/// The unsent text of one terminal. Fed only with user input; text the app
/// itself writes ([`crate::TabTerm::write_input`]) must not reach it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Draft {
    chars: usize,
    last: Option<Instant>,
    esc: bool,
}

impl Draft {
    /// Applies one write of user input. Enter, Ctrl+C and a double Esc (how
    /// Claude Code clears its input box) end the draft, as does deleting
    /// every character. Arrow keys, mouse reports and other control bytes
    /// change nothing.
    pub(crate) fn observe(&mut self, bytes: &[u8], now: Instant) {
        let esc_before = std::mem::replace(&mut self.esc, bytes == [ESC]);
        match bytes {
            b"\r" | [0x03] => *self = Self::default(),
            [ESC] if esc_before => *self = Self::default(),
            [0x7f] | [0x08] => {
                self.chars = self.chars.saturating_sub(1);
                self.last = Some(now);
            },
            b"" => {},
            // A bracketed paste is the one escape sequence that carries text.
            [ESC, ..] if !bytes.starts_with(b"\x1b[200~") => {},
            [b] if *b < 0x20 && *b != b'\n' => {},
            _ => {
                self.chars += String::from_utf8_lossy(bytes).chars().count();
                self.last = Some(now);
            },
        }
    }

    /// When the draft was last touched, or `None` when nothing is unsent.
    pub fn since(&self) -> Option<Instant> {
        if self.chars > 0 { self.last } else { None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after(writes: &[&[u8]]) -> bool {
        let mut d = Draft::default();
        for w in writes {
            d.observe(w, Instant::now());
        }
        d.since().is_some()
    }

    #[test]
    fn typed_and_pasted_text_is_a_draft_until_it_is_sent_or_cleared() {
        assert!(after(&[b"h", b"i"]));
        assert!(after(&["สวัสดี".as_bytes()]));
        assert!(after(&[b"two\r\nlines"]), "a pasted newline does not send");
        assert!(after(&[b"\x1b[200~pasted\x1b[201~"]));
        assert!(after(&[b"a", b"\n"]), "Shift+Enter does not send");
        assert!(!after(&[b"h", b"i", b"\r"]));
        assert!(!after(&[b"h", &[0x03]]));
        assert!(!after(&[b"h", b"\x1b", b"\x1b"]));
        assert!(after(&[b"h", b"\x1b"]), "one Esc does not clear the input box");
        assert!(after(&[b"\x1b", b"h", b"\x1b"]), "the two Escs must be consecutive");
        assert!(!after(&[b"h", b"i", &[0x7f], &[0x7f]]));
        assert!(after(&[b"h", b"i", &[0x7f]]));
    }

    #[test]
    fn navigation_and_control_input_is_not_a_draft() {
        for w in [&b"\x1b[A"[..], b"\x1bOB", b"\x1b[<64;10;5M", b"\x1b[5~", b"\t", &[0x01], &[0x7f], b"\x1b", b""] {
            assert!(!after(&[w]), "{w:?}");
            assert!(after(&[b"h", b"i", w, b"j"]), "{w:?} must not end a draft either");
        }
    }
}
