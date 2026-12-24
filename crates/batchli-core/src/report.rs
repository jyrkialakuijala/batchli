//! Lines that a program prints to report results: `@batchli score=0.91 bytes=48211`.

use std::collections::BTreeMap;

pub const MAX_KEYS: usize = 64;
/// Keys with a meaning for the service. They are not results.
pub const PROTOCOL_KEYS: [&str; 6] = ["done", "total", "memory_min", "memory_want", "revision", "checkpoint"];

/// A number as JSON writes it, so not `NaN`, `inf`, `.5` or `+1`.
pub fn is_number(text: &str) -> bool {
    fn digits(b: &[u8]) -> usize {
        b.iter().take_while(|c| c.is_ascii_digit()).count()
    }
    let mut b = text.as_bytes();
    b = b.strip_prefix(b"-").unwrap_or(b);
    let n = digits(b);
    if n == 0 || (n > 1 && b[0] == b'0') {
        return false;
    }
    b = &b[n..];
    if let Some(rest) = b.strip_prefix(b".") {
        let n = digits(rest);
        if n == 0 {
            return false;
        }
        b = &rest[n..];
    }
    if let Some(rest) = b.strip_prefix(b"e").or_else(|| b.strip_prefix(b"E")) {
        let rest = rest.strip_prefix(b"-").or_else(|| rest.strip_prefix(b"+")).unwrap_or(rest);
        let n = digits(rest);
        if n == 0 {
            return false;
        }
        b = &rest[n..];
    }
    b.is_empty()
}

pub fn check_pair(pair: &str) -> Result<(String, String), String> {
    let (key, value) = pair.split_once('=').ok_or_else(|| format!("{pair:?} is not key=value"))?;
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') {
        return Err(format!("the key {key:?} may contain only a-z, 0-9 and _"));
    }
    if key.starts_with("batchli_") {
        return Err(format!("the key {key:?} is reserved: it starts with batchli_"));
    }
    if value.is_empty() {
        return Err(format!("{key}= has no value"));
    }
    Ok((key.to_string(), value.replace("%20", " ")))
}

/// `None` when the line is not a report at all.
pub fn parse_line(line: &str) -> Option<Result<Vec<(String, String)>, String>> {
    let rest = line.trim_end_matches(['\n', '\r']).strip_prefix("@batchli")?;
    let rest = rest.strip_prefix(' ')?;
    if line.len() > 4096 {
        return Some(Err("a report line is longer than 4096 bytes".into()));
    }
    Some(rest.split(' ').map(check_pair).collect())
}

/// Everything one attempt reported. The last value of a key counts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reports {
    pub values: BTreeMap<String, String>,
    pub protocol: BTreeMap<String, String>,
    /// The first problem, to be told once.
    pub problem: Option<String>,
}

impl Reports {
    pub fn add_text(&mut self, text: &str) {
        for line in text.lines() {
            match parse_line(line) {
                None => {}
                Some(Ok(pairs)) => pairs.into_iter().for_each(|(k, v)| self.add(k, v)),
                Some(Err(e)) => self.complain(e),
            }
        }
    }

    fn add(&mut self, key: String, value: String) {
        if PROTOCOL_KEYS.contains(&key.as_str()) {
            self.protocol.insert(key, value);
        } else if self.values.len() < MAX_KEYS || self.values.contains_key(&key) {
            self.values.insert(key, value);
        } else {
            self.complain(format!("more than {MAX_KEYS} keys; {key} was dropped"));
        }
    }

    fn complain(&mut self, problem: String) {
        self.problem.get_or_insert(problem);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_those_of_json() {
        for good in ["0", "-1", "0.5", "12.25", "1e9", "1E-3", "-0.0", "1.5e+10"] {
            assert!(is_number(good), "{good}");
        }
        for bad in ["", "-", "NaN", "inf", ".5", "5.", "01", "+1", "1e", "0x10", "1 ", "1_000", "--1"] {
            assert!(!is_number(bad), "{bad}");
        }
    }

    #[test]
    fn ordinary_lines_are_not_reports() {
        for line in ["", "hello", " @batchli a=1", "@batchlia=1", "@batchli", "x @batchli a=1"] {
            assert!(parse_line(line).is_none(), "{line:?}");
        }
    }

    #[test]
    fn a_report_has_pairs() {
        let got = parse_line("@batchli score=0.9 note=very%20good\r\n").unwrap().unwrap();
        assert_eq!(got, [("score".into(), "0.9".into()), ("note".into(), "very good".into())]);
    }

    #[test]
    fn a_value_may_contain_an_equals_sign() {
        assert_eq!(check_pair("a=b=c").unwrap().1, "b=c");
    }

    #[test]
    fn bad_reports_are_errors() {
        for line in ["@batchli score", "@batchli Score=1", "@batchli a=1  b=2", "@batchli =1", "@batchli a=", "@batchli batchli_x=1"] {
            assert!(parse_line(line).unwrap().is_err(), "{line:?}");
        }
        assert!(parse_line(&format!("@batchli a={}", "x".repeat(5000))).unwrap().is_err());
    }

    #[test]
    fn the_last_value_counts() {
        let mut r = Reports::default();
        r.add_text("@batchli score=1\nnoise\n@batchli score=2\n");
        assert_eq!(r.values["score"], "2");
        assert_eq!(r.problem, None);
    }

    #[test]
    fn protocol_keys_are_kept_apart() {
        let mut r = Reports::default();
        r.add_text("@batchli done=5 total=9 score=1");
        assert_eq!(r.values.len(), 1);
        assert_eq!(r.protocol["done"], "5");
    }

    #[test]
    fn too_many_keys_are_dropped_but_known_ones_still_change() {
        let mut r = Reports::default();
        for i in 0..70 {
            r.add_text(&format!("@batchli k{i}={i}"));
        }
        r.add_text("@batchli k0=99");
        assert_eq!(r.values.len(), MAX_KEYS);
        assert_eq!(r.values["k0"], "99");
        assert!(r.problem.unwrap().contains("k64"));
    }

    #[test]
    fn a_bad_line_does_not_hide_good_ones() {
        let mut r = Reports::default();
        r.add_text("@batchli BAD=1\n@batchli good=1");
        assert_eq!(r.values["good"], "1");
        assert!(r.problem.is_some());
    }
}
