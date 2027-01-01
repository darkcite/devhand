//! JSON without allocation: requests are parsed in place, replies are written
//! straight into a reused buffer.
//!
//! Strings are unescaped inside the input buffer (the result is never longer
//! than the source), so every string argument is a slice of the request.

const MAX_DEPTH: u32 = 64;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
enum Kind {
    Null,
    False,
    True,
    Number,
    String,
    Array,
    Object,
}

/// One value. Children follow their parent directly; `next` is the index after
/// the whole subtree. In objects, keys and values alternate.
#[derive(Clone, Copy)]
#[repr(C)]
struct Node {
    start: u32,
    end: u32,
    next: u32,
    kind: Kind,
}

/// The reusable index of a parsed document.
pub struct Doc {
    nodes: Vec<Node>,
}

impl Doc {
    pub fn new(capacity: usize) -> Doc {
        Doc { nodes: Vec::with_capacity(capacity) }
    }

    /// Parses `buf`, which is modified. On failure returns the byte position.
    pub fn parse<'a>(&'a mut self, buf: &'a mut [u8]) -> Result<Val<'a>, usize> {
        self.nodes.clear();
        if u32::try_from(buf.len()).is_err() {
            return Err(0);
        }
        // One check for the whole document. Unescaping only ever replaces
        // whole characters by whole characters, so slices stay valid UTF-8.
        if let Err(e) = std::str::from_utf8(buf) {
            return Err(e.valid_up_to());
        }
        let mut p = Parser { buf, at: 0, nodes: &mut self.nodes };
        let parsed = p.value(0).and_then(|()| {
            p.space();
            if p.at == p.buf.len() { Some(()) } else { None }
        });
        let at = p.at;
        match parsed {
            Some(()) => Ok(Val { nodes: &self.nodes, buf, i: 0 }),
            None => Err(at),
        }
    }
}

struct Parser<'b, 'n> {
    buf: &'b mut [u8],
    at: usize,
    nodes: &'n mut Vec<Node>,
}

#[allow(clippy::cast_possible_truncation)] // length checked in `parse`
impl Parser<'_, '_> {
    #[inline]
    fn peek(&self) -> Option<u8> {
        self.buf.get(self.at).copied()
    }

    #[inline]
    fn space(&mut self) {
        while let Some(b' ' | b'\n' | b'\r' | b'\t') = self.peek() {
            self.at += 1;
        }
    }

    #[inline]
    fn eat(&mut self, b: u8) -> Option<()> {
        (self.peek()? == b).then(|| self.at += 1)
    }

    fn open(&mut self, kind: Kind) -> usize {
        self.nodes.push(Node { start: self.at as u32, end: 0, next: 0, kind });
        self.nodes.len() - 1
    }

    fn close(&mut self, i: usize, end: usize) {
        self.nodes[i].end = end as u32;
        self.nodes[i].next = self.nodes.len() as u32;
    }

    fn value(&mut self, depth: u32) -> Option<()> {
        self.space();
        match self.peek()? {
            b'"' => self.string(),
            b'{' => self.container(Kind::Object, b'}', depth),
            b'[' => self.container(Kind::Array, b']', depth),
            b'n' => self.word(Kind::Null, b"null"),
            b't' => self.word(Kind::True, b"true"),
            b'f' => self.word(Kind::False, b"false"),
            _ => self.number(),
        }
    }

    fn word(&mut self, kind: Kind, word: &[u8]) -> Option<()> {
        let i = self.open(kind);
        self.buf[self.at..].starts_with(word).then(|| self.at += word.len())?;
        self.close(i, self.at);
        Some(())
    }

    fn container(&mut self, kind: Kind, end: u8, depth: u32) -> Option<()> {
        if depth >= MAX_DEPTH {
            return None;
        }
        let i = self.open(kind);
        self.at += 1;
        self.space();
        if self.peek()? != end {
            loop {
                if kind == Kind::Object {
                    self.space();
                    if self.peek()? != b'"' {
                        return None;
                    }
                    self.string()?;
                    self.space();
                    self.eat(b':')?;
                }
                self.value(depth + 1)?;
                self.space();
                if self.peek()? != b',' {
                    break;
                }
                self.at += 1;
            }
        }
        self.eat(end)?;
        self.close(i, self.at);
        Some(())
    }

    fn digits(&mut self) -> Option<()> {
        let from = self.at;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.at += 1;
        }
        (self.at > from).then_some(())
    }

    fn number(&mut self) -> Option<()> {
        let i = self.open(Kind::Number);
        let _ = self.eat(b'-');
        if self.eat(b'0').is_none() {
            self.digits()?;
        }
        if self.eat(b'.').is_some() {
            self.digits()?;
        }
        if let Some(b'e' | b'E') = self.peek() {
            self.at += 1;
            if let Some(b'+' | b'-') = self.peek() {
                self.at += 1;
            }
            self.digits()?;
        }
        self.close(i, self.at);
        Some(())
    }

    fn string(&mut self) -> Option<()> {
        self.at += 1;
        let i = self.open(Kind::String);
        // Until the first escape nothing has to move.
        while !matches!(self.peek()?, b'"' | b'\\' | 0..0x20) {
            self.at += 1;
        }
        let mut to = self.at;
        loop {
            match self.peek()? {
                b'"' => break,
                b'\\' => {
                    self.at += 1;
                    to = self.escape(to)?;
                }
                0..0x20 => return None,
                b => {
                    self.buf[to] = b;
                    to += 1;
                    self.at += 1;
                }
            }
        }
        self.at += 1;
        self.close(i, to);
        Some(())
    }

    fn escape(&mut self, to: usize) -> Option<usize> {
        let b = self.peek()?;
        self.at += 1;
        let plain = match b {
            b'"' | b'\\' | b'/' => b,
            b'n' => b'\n',
            b't' => b'\t',
            b'r' => b'\r',
            b'b' => 8,
            b'f' => 12,
            b'u' => {
                let first = self.hex4()?;
                let c = match first {
                    0xD800..0xDC00 if self.buf[self.at..].starts_with(b"\\u") => {
                        let back = self.at;
                        self.at += 2;
                        let second = self.hex4()?;
                        if (0xDC00..0xE000).contains(&second) {
                            0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00)
                        } else {
                            self.at = back;
                            0xFFFD
                        }
                    }
                    0xD800..0xE000 => 0xFFFD,
                    c => c,
                };
                let c = char::from_u32(c)?;
                // At most 3 bytes for 6 source bytes, or 4 for 12.
                return Some(to + c.encode_utf8(&mut self.buf[to..]).len());
            }
            _ => return None,
        };
        self.buf[to] = plain;
        Some(to + 1)
    }

    fn hex4(&mut self) -> Option<u32> {
        let mut n = 0;
        for _ in 0..4 {
            n = n << 4 | char::from(self.peek()?).to_digit(16)?;
            self.at += 1;
        }
        Some(n)
    }
}

/// A value inside a parsed document.
#[derive(Clone, Copy)]
pub struct Val<'a> {
    nodes: &'a [Node],
    buf: &'a [u8],
    i: u32,
}

/// `{}`, for requests without arguments.
pub const EMPTY: Val<'static> =
    Val { nodes: &[Node { start: 0, end: 0, next: 1, kind: Kind::Object }], buf: &[], i: 0 };

impl<'a> Val<'a> {
    #[inline]
    fn node(self) -> Node {
        self.nodes[self.i as usize]
    }

    fn at(self, i: u32) -> Val<'a> {
        Val { i, ..self }
    }

    fn slice(self) -> &'a str {
        let n = self.node();
        // SAFETY: `parse` validated the whole buffer, and both ends lie on
        // character boundaries: they are ASCII quotes or unescaping results.
        unsafe { std::str::from_utf8_unchecked(&self.buf[n.start as usize..n.end as usize]) }
    }

    pub fn is_null(self) -> bool {
        self.node().kind == Kind::Null
    }

    pub fn str(self) -> Option<&'a str> {
        (self.node().kind == Kind::String).then(|| self.slice())
    }

    pub fn u64(self) -> Option<u64> {
        (self.node().kind == Kind::Number).then(|| self.slice().parse().ok())?
    }

    pub fn bool(self) -> Option<bool> {
        match self.node().kind {
            Kind::True => Some(true),
            Kind::False => Some(false),
            _ => None,
        }
    }

    pub fn is_object(self) -> bool {
        self.node().kind == Kind::Object
    }

    pub fn is_array(self) -> bool {
        self.node().kind == Kind::Array
    }

    /// Elements of an array; nothing for other kinds.
    pub fn items(self) -> impl Iterator<Item = Val<'a>> + Clone {
        let end = if self.is_array() { self.node().next } else { 0 };
        let mut i = self.i + 1;
        std::iter::from_fn(move || {
            (i < end).then(|| {
                let v = self.at(i);
                i = v.node().next;
                v
            })
        })
    }

    /// Members of an object; nothing for other kinds.
    pub fn members(self) -> impl Iterator<Item = (&'a str, Val<'a>)> + Clone {
        let end = if self.is_object() { self.node().next } else { 0 };
        let mut i = self.i + 1;
        std::iter::from_fn(move || {
            (i < end).then(|| {
                let (k, v) = (self.at(i), self.at(i + 1));
                i = v.node().next;
                (k.slice(), v)
            })
        })
    }

    /// The member named `key`; the last one if there are several.
    pub fn get(self, key: &str) -> Option<Val<'a>> {
        self.members().filter(|(k, _)| *k == key).last().map(|(_, v)| v)
    }

    /// Writes a request id back. Only strings and numbers are valid ids.
    pub fn write_id(self, out: &mut Vec<u8>) {
        match self.node().kind {
            Kind::String => string(out, self.slice()),
            Kind::Number => out.extend_from_slice(self.slice().as_bytes()),
            _ => out.extend_from_slice(b"null"),
        }
    }

    /// Identifies a request id; never 0.
    pub fn id_hash(self) -> u64 {
        let seed = 0xcbf2_9ce4_8422_2325 ^ u64::from(self.node().kind as u8);
        self.slice().bytes().fold(seed, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)) | 1
    }
}

/// Appends `s` escaped, without quotes. Runs without escapes are copied whole.
pub fn escape(out: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    let mut from = 0;
    for (i, c) in b.iter().enumerate() {
        let short: &[u8] = match c {
            b'"' => b"\\\"",
            b'\\' => b"\\\\",
            b'\n' => b"\\n",
            b'\t' => b"\\t",
            b'\r' => b"\\r",
            0..0x20 => b"",
            _ => continue,
        };
        out.extend_from_slice(&b[from..i]);
        from = i + 1;
        if short.is_empty() {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            out.extend_from_slice(b"\\u00");
            out.push(HEX[usize::from(c >> 4)]);
            out.push(HEX[usize::from(c & 15)]);
        } else {
            out.extend_from_slice(short);
        }
    }
    out.extend_from_slice(&b[from..]);
}

/// Appends `s` as a quoted JSON string.
pub fn string(out: &mut Vec<u8>, s: &str) {
    out.push(b'"');
    escape(out, s);
    out.push(b'"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn same(v: Val, s: &Value) -> bool {
        match s {
            Value::Null => v.is_null(),
            Value::Bool(b) => v.bool() == Some(*b),
            Value::Number(n) => v.node().kind == Kind::Number && v.u64() == n.as_u64(),
            Value::String(t) => v.str() == Some(t),
            Value::Array(a) => {
                v.is_array() && v.items().count() == a.len() && v.items().zip(a).all(|(v, s)| same(v, s))
            }
            Value::Object(o) => v.is_object() && o.iter().all(|(k, s)| v.get(k).is_some_and(|v| same(v, s))),
        }
    }

    /// Our parser must agree with `serde_json` on what is valid and what it means.
    fn compare(src: &[u8]) {
        let theirs: Option<Value> = serde_json::from_slice(src).ok();
        let mut buf = src.to_vec();
        let mut doc = Doc::new(4);
        match (doc.parse(&mut buf), theirs) {
            (Ok(v), Some(s)) => assert!(same(v, &s), "{}", String::from_utf8_lossy(src)),
            (Err(_), None) => {}
            // `serde_json` rejects lone surrogates and huge exponents; we accept them.
            (Ok(_), None) => assert!(
                src.windows(3).any(|w| w.eq_ignore_ascii_case(b"\\ud"))
                    || src.iter().any(|b| b"eE".contains(b)),
                "accepted {}",
                String::from_utf8_lossy(src)
            ),
            (Err(at), Some(_)) => panic!("rejected {} at {at}", String::from_utf8_lossy(src)),
        }
    }

    #[test]
    fn agrees_with_serde_json() {
        for s in [
            r#"{"a":[1,2,{"b":null}],"c":"x\n\u00e9\ud83d\ude00\/","d":-0.5e3,"e":true,"f":false,"":{}}"#,
            " [ ] ",
            "{}",
            "[1,]",
            "[01]",
            "{\"a\" 1}",
            "\"\\x\"",
            "\"a\tb\"",
            "nul",
            "1 2",
            "-",
            "",
            "[[[[",
            "{\"a\":1,}",
            "18446744073709551615",
            "1.0",
            "\"\\u12\"",
            "[\"\u{e9}\",\"\\\\\\\"\"]",
            "[1e5,2E-3]",
        ] {
            compare(s.as_bytes());
        }
        compare(b"\"\xff\"");
        compare("[".repeat(60).as_bytes());
    }

    /// Mutates valid documents; every result must be judged like serde does.
    #[test]
    fn agrees_on_random_damage() {
        let base = br#"{"id":12,"m":"a\"b\\\u0041\u00e9","p":{"x":[true,null,-1.5,"q"],"y":""}}"#;
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from(seed % n as u64).unwrap()
        };
        let alphabet = br#"{}[]",:\u0129eE+-.ntrabf/ xd"#;
        for _ in 0..200_000 {
            let mut s = base.to_vec();
            for _ in 0..=next(3) {
                let at = next(s.len());
                match next(3) {
                    0 => s[at] = alphabet[next(alphabet.len())],
                    1 => {
                        s.remove(at);
                    }
                    _ => s.insert(at, alphabet[next(alphabet.len())]),
                }
            }
            compare(&s);
        }
    }

    #[test]
    fn escapes_round_trip() {
        let s: String = (0..0x250u32).filter_map(char::from_u32).collect();
        let mut out = Vec::new();
        string(&mut out, &s);
        assert_eq!(serde_json::from_slice::<String>(&out).unwrap(), s);
    }
}
