//! Messages: a verb, then `key=value` lines. Used on the socket, in the journal and in small files.

use std::fmt::Write;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Message {
    pub verb: String,
    pub fields: Vec<(String, String)>,
}

/// Write a value so that it fits on one line. `unescape` is the inverse.
pub fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out
}

pub fn unescape(value: &str) -> Result<String, String> {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        out.push(match chars.next() {
            Some('\\') => '\\',
            Some('n') => '\n',
            Some('r') => '\r',
            Some('t') => '\t',
            other => return Err(format!("bad escape \\{}", other.map(String::from).unwrap_or_default())),
        });
    }
    Ok(out)
}

/// Make text from jobs harmless for a terminal: control characters are shown, not sent.
pub fn printable(text: &str, keep_newlines: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\t' || (c == '\n' && keep_newlines) || !c.is_control() {
            out.push(c);
        } else {
            let _ = write!(out, "\\x{:02x}", c as u32);
        }
    }
    out
}

impl Message {
    pub fn new(verb: &str) -> Self {
        Message { verb: verb.to_string(), fields: Vec::new() }
    }

    pub fn with(mut self, key: &str, value: impl ToString) -> Self {
        self.push(key, value);
        self
    }

    pub fn push(&mut self, key: &str, value: impl ToString) {
        debug_assert!(!key.is_empty() && !key.contains(['=', '\n', '\t']), "bad key {key:?}");
        self.fields.push((key.to_string(), value.to_string()));
    }

    pub fn push_some(&mut self, key: &str, value: Option<impl ToString>) {
        if let Some(value) = value {
            self.push(key, value);
        }
    }

    /// The first value of a key.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    pub fn all<'a>(&'a self, key: &'a str) -> impl Iterator<Item = &'a str> {
        self.fields.iter().filter(move |(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    pub fn need(&self, key: &str) -> Result<&str, String> {
        self.get(key).ok_or_else(|| format!("{}: {key}= is missing", self.verb))
    }

    /// A value that may be absent, but not malformed.
    pub fn parse<T: std::str::FromStr>(&self, key: &str) -> Result<Option<T>, String> {
        match self.get(key) {
            None => Ok(None),
            Some(v) => v.parse().map(Some).map_err(|_| format!("{}: {key}={v} is not valid", self.verb)),
        }
    }

    pub fn number<T: std::str::FromStr>(&self, key: &str) -> Result<T, String> {
        self.parse(key)?.ok_or_else(|| format!("{}: {key}= is missing", self.verb))
    }

    /// Lines, ended by an empty line.
    pub fn encode(&self) -> String {
        let mut out = format!("{}\n", escape(&self.verb));
        for (k, v) in &self.fields {
            let _ = writeln!(out, "{k}={}", escape(v));
        }
        out.push('\n');
        out
    }

    pub fn decode(text: &str) -> Result<Self, String> {
        Self::from_parts(text.lines().take_while(|l| !l.is_empty()))
    }

    /// One line, with tabs between the parts.
    pub fn encode_line(&self) -> String {
        let mut out = escape(&self.verb);
        for (k, v) in &self.fields {
            let _ = write!(out, "\t{k}={}", escape(v));
        }
        out
    }

    pub fn decode_line(line: &str) -> Result<Self, String> {
        Self::from_parts(line.split('\t'))
    }

    fn from_parts<'a>(mut parts: impl Iterator<Item = &'a str>) -> Result<Self, String> {
        let verb = unescape(parts.next().unwrap_or(""))?;
        if verb.is_empty() {
            return Err("empty message".into());
        }
        let mut fields = Vec::new();
        for part in parts {
            let (k, v) = part.split_once('=').ok_or_else(|| format!("no '=' in {part:?}"))?;
            if k.is_empty() {
                return Err(format!("no key in {part:?}"));
            }
            fields.push((k.to_string(), unescape(v)?));
        }
        Ok(Message { verb, fields })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NASTY: &str = "a=b\n\tc\\n \r\n\n\\ é 日本 '\"$x";

    #[test]
    fn escape_round_trip() {
        for text in ["", "plain", NASTY, "\\", "\\\\n", "\n"] {
            assert_eq!(unescape(&escape(text)).unwrap(), text);
            assert!(!escape(text).contains(['\n', '\t', '\r']));
        }
    }

    #[test]
    fn bad_escapes_are_errors() {
        assert!(unescape("a\\").is_err());
        assert!(unescape("\\q").is_err());
    }

    #[test]
    fn message_round_trip_in_both_forms() {
        let m = Message::new("run").with("arg", NASTY).with("arg", "").with("n", 7);
        assert_eq!(Message::decode(&m.encode()).unwrap(), m);
        assert_eq!(Message::decode_line(&m.encode_line()).unwrap(), m);
        assert!(!m.encode_line().contains('\n'));
    }

    #[test]
    fn values_never_end_a_message_early() {
        let m = Message::new("run").with("a", "x\n\ny").with("b", "z");
        assert_eq!(Message::decode(&m.encode()).unwrap().get("b"), Some("z"));
    }

    #[test]
    fn repeated_keys_keep_their_order() {
        let m = Message::new("run").with("arg", "a").with("x", 1).with("arg", "b");
        assert_eq!(m.all("arg").collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(m.get("arg"), Some("a"));
    }

    #[test]
    fn malformed_messages_are_errors() {
        for text in ["", "\n", "run\nnonsense\n\n", "run\n=x\n\n", "run\na=\\q\n\n"] {
            assert!(Message::decode(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn numbers_are_checked() {
        let m = Message::new("run").with("n", "12").with("bad", "x");
        assert_eq!(m.number::<u32>("n").unwrap(), 12);
        assert!(m.number::<u32>("bad").unwrap_err().contains("bad=x"));
        assert!(m.number::<u32>("none").unwrap_err().contains("missing"));
        assert_eq!(m.parse::<u32>("none").unwrap(), None);
        assert!(m.parse::<u32>("bad").is_err());
        assert!(m.need("none").is_err());
    }

    #[test]
    fn terminals_get_no_control_characters() {
        assert_eq!(printable("a\x1b[31mb\u{9b}c\n", false), "a\\x1b[31mb\\x9bc\\x0a");
        assert_eq!(printable("a\tb\nc", true), "a\tb\nc");
    }

    #[test]
    fn push_some_skips_none() {
        let mut m = Message::new("x");
        m.push_some("a", None::<u8>);
        m.push_some("b", Some(1));
        assert_eq!(m.fields, [("b".to_string(), "1".to_string())]);
    }
}
