//! Turns raw terminal output into compact text, written straight into the
//! reply as JSON string content. One pass, no intermediate buffer.

/// How line ends are written.
#[derive(Clone, Copy, PartialEq)]
pub enum Lines {
    Keep,
    /// Joined with ` ; `, for one-line summaries.
    Join,
}

/// Removes escape sequences, applies backspaces and keeps only the final state
/// of lines that were redrawn with carriage returns.
pub fn clean(out: &mut Vec<u8>, raw: &[u8], lines: Lines) {
    let mut line = out.len();
    let mut redraw = false;
    let mut esc = Escape::None;
    for chunk in raw.utf8_chunks() {
        let text = chunk.valid();
        let b = text.as_bytes();
        let mut i = 0;
        while i < b.len() {
            // The common case: a run of ordinary characters, copied whole.
            if esc == Escape::None {
                let run = b[i..].iter().take_while(|c| PLAIN[usize::from(**c)]).count();
                if run > 0 {
                    if redraw {
                        out.truncate(line);
                        redraw = false;
                    }
                    out.extend_from_slice(&b[i..i + run]);
                    i += run;
                    continue;
                }
            }
            let c = b[i];
            i += 1;
            if esc != Escape::None {
                esc = esc.next(c);
                if c >= 0x80 {
                    // Skip the whole character, not just its first byte.
                    i += b[i..].iter().take_while(|c| **c & 0b1100_0000 == 0b1000_0000).count();
                }
                continue;
            }
            match c {
                0x1b => esc = Escape::Start,
                b'\n' => {
                    out.extend_from_slice(if lines == Lines::Keep { b"\\n" } else { b" ; " });
                    line = out.len();
                    redraw = false;
                }
                b'\r' => redraw = true,
                8 => pop(out, line),
                b'"' | b'\\' | b'\t' => {
                    if redraw {
                        out.truncate(line);
                        redraw = false;
                    }
                    out.extend_from_slice(match c {
                        b'"' => b"\\\"",
                        b'\\' => b"\\\\",
                        _ => b"\\t",
                    });
                }
                _ => {}
            }
        }
        if !chunk.invalid().is_empty() && esc == Escape::None {
            if redraw {
                out.truncate(line);
                redraw = false;
            }
            out.extend_from_slice("\u{fffd}".as_bytes());
        }
    }
}

/// Bytes that are copied unchanged: everything except controls, `"` and `\`.
const PLAIN: [bool; 256] = {
    let mut t = [true; 256];
    let mut i = 0;
    while i < 32 {
        t[i] = false;
        i += 1;
    }
    t[0x7f] = false;
    t[b'"' as usize] = false;
    t[b'\\' as usize] = false;
    t
};

/// Removes the last character of the current line from escaped output.
fn pop(out: &mut Vec<u8>, line: usize) {
    while out.len() > line && out[out.len() - 1] & 0b1100_0000 == 0b1000_0000 {
        out.pop();
    }
    if out.len() <= line {
        return;
    }
    let last = out[out.len() - 1];
    out.pop();
    // `\"`, `\\` and `\t` are two bytes. A backslash that is itself escaped
    // does not count, hence the parity of the run before the character.
    let slashes = out[line..].iter().rev().take_while(|b| **b == b'\\').count();
    if last == b'\\' || (matches!(last, b'"' | b't') && slashes % 2 == 1) {
        out.pop();
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Escape {
    None,
    Start,
    /// `ESC [ ... final byte`
    Control,
    /// `ESC ] ... BEL` or `ESC \`
    Text,
    TextEnd,
    /// One more byte, as in `ESC ( B`
    One,
}

impl Escape {
    fn next(self, c: u8) -> Escape {
        match (self, c) {
            (Escape::Start, b'[') => Escape::Control,
            (Escape::Start, b']' | b'P' | b'_' | b'^') => Escape::Text,
            (Escape::Start, b'(' | b')' | b'#' | b'%') => Escape::One,
            (Escape::Control, 0x40..=0x7e) => Escape::None,
            (Escape::Control, _) => Escape::Control,
            (Escape::Text, 7) => Escape::None,
            (Escape::Text, 0x1b) => Escape::TextEnd,
            (Escape::Text, _) => Escape::Text,
            _ => Escape::None,
        }
    }
}

/// Number of trailing bytes that belong to an unfinished UTF-8 character.
pub fn partial_tail(buf: &[u8]) -> usize {
    for back in 1..=buf.len().min(3) {
        let b = buf[buf.len() - back];
        if b & 0b1100_0000 == 0b1000_0000 {
            continue;
        }
        let need = match b {
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF7 => 4,
            _ => 1,
        };
        return if need > back { back } else { 0 };
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cleaned(raw: &[u8], lines: Lines) -> String {
        let mut out = b"\"".to_vec();
        clean(&mut out, raw, lines);
        out.push(b'"');
        serde_json::from_slice(&out).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out)))
    }

    #[test]
    fn strips_terminal_noise() {
        for (raw, want) in [
            (&b"\x1b[1;32mok\x1b[0m\r\nnext"[..], "ok\nnext"),
            (b"10%\r50%\r100%\ndone", "100%\ndone"),
            (b"^D\x08\x08pty", "pty"),
            (b"\x1b]0;title\x07a\x1b(Bb\x00c\td", "abc\td"),
            (b"\x1b]8;;http://x\x1b\\link", "link"),
            (b"bad \xff byte", "bad \u{fffd} byte"),
            (b"say \"hi\" c:\\dir", "say \"hi\" c:\\dir"),
            ("é😀\u{8}x".as_bytes(), "éx"),
            (b"a\"\x08b\\\x08c\t\x08d", "abcd"),
            (b"\\t\x08", "\\"),
            (b"\\\\\"\x08", "\\\\"),
            (b"\x08\x08a\n\x08b", "a\nb"),
            (b"old\r\"new", "\"new"),
            ("\u{1b}éx\u{1b}(éy".as_bytes(), "xy"),
        ] {
            assert_eq!(cleaned(raw, Lines::Keep), want, "{}", String::from_utf8_lossy(raw));
        }
        assert_eq!(cleaned(b"a\nb", Lines::Join), "a ; b");
    }

    /// Whatever the input, the output is valid JSON string content.
    #[test]
    fn output_is_always_valid() {
        let alphabet = b"\x08\x08\r\n\t\"\\\x1b[]m(a\xc3\xa9\xff\x07t";
        let mut seed = 88_172_645_463_325_252_u64;
        for _ in 0..100_000 {
            let raw: Vec<u8> = (0..12)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    alphabet[usize::try_from(seed % alphabet.len() as u64).unwrap()]
                })
                .collect();
            cleaned(&raw, Lines::Keep);
        }
    }

    #[test]
    fn finds_partial_characters() {
        assert_eq!(partial_tail("aé".as_bytes()), 0);
        assert_eq!(partial_tail(&"aé".as_bytes()[..2]), 1);
        assert_eq!(partial_tail(&"😀".as_bytes()[..3]), 3);
        assert_eq!(partial_tail(b""), 0);
        assert_eq!(partial_tail(b"\xff"), 0);
    }
}
