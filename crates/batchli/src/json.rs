//! Reads the fields of one JSON object, without those of the objects inside. No more is needed to see what a query asks for.

/// The fields of the outermost object and their values, as they are written. What follows an error, or the object, is left
/// out. Names with escaped characters are not decoded.
pub fn fields(text: &[u8]) -> Vec<(&[u8], &[u8])> {
    let mut reader = Reader { text, at: 0 };
    let mut out = Vec::new();
    if !reader.take(b'{') {
        return out;
    }
    while let Some(key) = reader.string() {
        if !reader.take(b':') {
            break;
        }
        let Some(value) = reader.value() else { break };
        out.push((key, value));
        if !reader.take(b',') {
            break;
        }
    }
    out
}

struct Reader<'a> {
    text: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn peek(&mut self) -> Option<u8> {
        while self.text.get(self.at).is_some_and(|b| b" \t\r\n".contains(b)) {
            self.at += 1;
        }
        self.text.get(self.at).copied()
    }

    fn take(&mut self, byte: u8) -> bool {
        let found = self.peek() == Some(byte);
        self.at += usize::from(found);
        found
    }

    /// The content of a string, without the quotes.
    fn string(&mut self) -> Option<&'a [u8]> {
        if !self.take(b'"') {
            return None;
        }
        let start = self.at;
        loop {
            match self.text.get(self.at)? {
                b'"' => break,
                b'\\' => self.at += 2,
                _ => self.at += 1,
            }
        }
        self.at += 1;
        Some(&self.text[start..self.at - 1])
    }

    /// Any value. Of objects and lists only the brackets are counted.
    fn value(&mut self) -> Option<&'a [u8]> {
        self.peek()?;
        let (start, mut depth) = (self.at, 0usize);
        loop {
            match self.text.get(self.at)? {
                b'"' => drop(self.string()?),
                b'{' | b'[' => {
                    depth += 1;
                    self.at += 1;
                }
                b'}' | b']' if depth > 0 => {
                    depth -= 1;
                    self.at += 1;
                }
                // The end of a number or word belongs to the object around it.
                b',' | b'}' | b']' if depth == 0 => break,
                _ => {
                    self.at += 1;
                    continue;
                }
            }
            if depth == 0 {
                break;
            }
        }
        Some(self.text[start..self.at].trim_ascii())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Vec<(String, String)> {
        let word = |b: &[u8]| String::from_utf8(b.to_vec()).unwrap();
        fields(text.as_bytes()).into_iter().map(|(k, v)| (word(k), word(v))).collect()
    }
    fn pairs(all: &[(&str, &str)]) -> Vec<(String, String)> {
        all.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn only_the_outermost_fields() {
        let text = " {\"a\" : 1 ,\n\"b\":{\"a\":[2,{\"a\":3}],\"x\":\"}\"},\"c\":\"a \\\"b\\\": 4,\\\\\",\"d\":[ ],\"e\":true}";
        assert_eq!(
            read(text),
            pairs(&[("a", "1"), ("b", "{\"a\":[2,{\"a\":3}],\"x\":\"}\"}"), ("c", "\"a \\\"b\\\": 4,\\\\\""), ("d", "[ ]"), ("e", "true")])
        );
    }

    #[test]
    fn nonsense_ends_it() {
        assert_eq!(read("{\"a\":1}xxxx"), pairs(&[("a", "1")]));
        assert_eq!(read("{\"a\":1,}"), pairs(&[("a", "1")]));
        for text in ["", "{", "{}", "[1]", "{\"a", "{\"a\"", "{\"a\":", "{\"a\":\"x\\", "{\"a\":[1", "{\"a\\"] {
            assert_eq!(read(text), [], "{text}");
        }
    }
}
