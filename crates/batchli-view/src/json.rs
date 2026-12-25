//! Just enough JSON to hand a picture to the page.

use std::fmt::Write;

#[derive(Default)]
pub struct Json(pub String);

impl Json {
    fn comma(&mut self) {
        if !matches!(self.0.chars().last(), None | Some('{' | '[' | ':')) {
            self.0.push(',');
        }
    }
    pub fn open(&mut self, bracket: char) {
        self.comma();
        self.0.push(bracket);
    }
    pub fn close(&mut self, bracket: char) {
        self.0.push(bracket);
    }
    pub fn key(&mut self, key: &str) {
        self.text(key);
        self.0.push(':');
    }
    pub fn text(&mut self, text: &str) {
        self.comma();
        self.0.push('"');
        for c in text.chars() {
            match c {
                '"' | '\\' => self.0.extend(['\\', c]),
                c if c.is_control() => drop(write!(self.0, "\\u{:04x}", c as u32)),
                c => self.0.push(c),
            }
        }
        self.0.push('"');
    }
    /// JSON has no infinity and no NaN: they become null.
    pub fn number(&mut self, number: f64) {
        self.comma();
        let _ = if number.is_finite() { write!(self.0, "{number}") } else { write!(self.0, "null") };
    }
    pub fn pair(&mut self, key: &str, text: &str) {
        self.key(key);
        self.text(text);
    }
    pub fn count(&mut self, key: &str, number: f64) {
        self.key(key);
        self.number(number);
    }
}
