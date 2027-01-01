//! Turns raw terminal output into compact text for the model.

/// Removes escape sequences, applies backspaces and keeps only the final state
/// of lines that were redrawn with carriage returns.
pub fn clean(raw: &[u8]) -> String {
    let src = String::from_utf8_lossy(raw);
    let mut out = String::with_capacity(src.len());
    let mut line = String::new();
    let mut redraw = false;
    let mut it = src.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\u{1b}' => skip_escape(&mut it),
            '\n' => {
                out.push_str(&line);
                out.push('\n');
                line.clear();
                redraw = false;
            }
            '\r' => redraw = true,
            '\u{8}' => {
                line.pop();
            }
            c if c.is_control() && c != '\t' => {}
            c => {
                if redraw {
                    line.clear();
                    redraw = false;
                }
                line.push(c);
            }
        }
    }
    out.push_str(&line);
    out
}

fn skip_escape(it: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match it.next() {
        Some('[') => {
            for c in it.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&c) {
                    break;
                }
            }
        }
        Some(']' | 'P' | '_' | '^') => {
            while let Some(c) = it.next() {
                if c == '\u{7}' {
                    break;
                }
                if c == '\u{1b}' {
                    it.next_if_eq(&'\\');
                    break;
                }
            }
        }
        Some('(' | ')' | '#' | '%') => {
            it.next();
        }
        _ => {}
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

    #[test]
    fn strips_terminal_noise() {
        assert_eq!(clean(b"\x1b[1;32mok\x1b[0m\r\nnext"), "ok\nnext");
        assert_eq!(clean(b"10%\r50%\r100%\ndone"), "100%\ndone");
        assert_eq!(clean(b"^D\x08\x08pty"), "pty");
        assert_eq!(clean(b"\x1b]0;title\x07a\x1b(Bb\x00c\td"), "abc\td");
        assert_eq!(clean(b"\x1b]8;;http://x\x1b\\link"), "link");
        assert_eq!(clean(b"bad \xff byte"), "bad \u{fffd} byte");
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
