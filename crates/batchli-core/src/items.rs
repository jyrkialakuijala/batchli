//! Item lists and placeholders, as in GNU parallel: `:::`, `::::`, `-a`, `--colsep`, `{}`, `{1}`, `{.}`, `{/}`, `{#}`.

use crate::hash::item_key;
use std::collections::HashMap;

pub const MAX_ITEMS: usize = 1_000_000;

#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    Values(Vec<String>),
    File(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub columns: Vec<String>,
    pub key: String,
}

impl Item {
    /// The text that names the item: its columns, separated by spaces.
    pub fn text(&self) -> String {
        self.columns.join(" ")
    }
}

/// All combinations of the sources, the last source changing fastest. `read` returns the text of a file.
pub fn expand(
    sources: &[Source],
    separator: Option<&str>,
    read: &mut dyn FnMut(&str) -> Result<String, String>,
) -> Result<Vec<Item>, String> {
    let mut rows: Vec<Vec<String>> = vec![Vec::new()];
    for source in sources {
        let values: Vec<String> = match source {
            Source::Values(values) => values.clone(),
            Source::File(path) => read(path)?.lines().map(str::to_string).collect(),
        };
        let values: Vec<Vec<String>> = values
            .into_iter()
            .map(|v| match separator {
                Some(s) => v.split(s).map(str::to_string).collect(),
                None => vec![v],
            })
            .collect();
        if rows.len().saturating_mul(values.len()) > MAX_ITEMS {
            return Err(format!("more than {MAX_ITEMS} items"));
        }
        rows = rows
            .iter()
            .flat_map(|row| values.iter().map(move |v| row.iter().chain(v).cloned().collect()))
            .collect();
    }
    if sources.is_empty() || rows.is_empty() {
        return Err("the item list is empty".into());
    }
    let mut seen: HashMap<String, u32> = HashMap::new();
    Ok(rows
        .into_iter()
        .map(|columns| {
            let identity = columns.join("\t");
            let count = seen.entry(identity.clone()).or_insert(0);
            let key = item_key(&identity, *count);
            *count += 1;
            Item { columns, key }
        })
        .collect())
}

/// `\t` in `--colsep '\t'` is a tab.
pub fn parse_separator(text: &str) -> Result<String, String> {
    let s = text.replace("\\t", "\t");
    if s.is_empty() { Err("--colsep needs a separator, for example '\\t' or ','".into()) } else { Ok(s) }
}

/// The program and its arguments, or one line for the shell.
#[derive(Clone, Debug, PartialEq)]
pub enum Template {
    Arguments(Vec<String>),
    Shell(String),
}

impl Template {
    /// One word that contains a space or shell syntax is a line for the shell. Several words are never given to a shell.
    pub fn new(words: Vec<String>) -> Result<Self, String> {
        if words.is_empty() {
            return Err("there is no command to run".into());
        }
        if words.len() == 1 && words[0].contains(|c: char| c.is_whitespace() || "|&;<>()$`\"'*?".contains(c)) {
            return Ok(Template::Shell(words.into_iter().next().unwrap_or_default()));
        }
        if let Some(w) = words.iter().find(|w| matches!(w.as_str(), "|" | "||" | "&&" | ";" | ">" | ">>" | "2>" | "<")) {
            return Err(format!("{w:?} needs a shell. Quote the whole command, for example 'zcat {{}} | wc -l'"));
        }
        Ok(Template::Arguments(words))
    }

    pub fn words(&self) -> Vec<String> {
        match self {
            Template::Arguments(words) => words.clone(),
            Template::Shell(line) => vec![line.clone()],
        }
    }

    pub fn is_shell(&self) -> bool {
        matches!(self, Template::Shell(_))
    }

    /// The file that is run, when it can be known.
    pub fn program(&self) -> Option<&str> {
        match self {
            Template::Arguments(words) => words.first().map(String::as_str),
            Template::Shell(_) => None,
        }
    }

    pub fn replace_program(&mut self, program: &str) -> Result<(), String> {
        match self {
            Template::Arguments(words) => {
                words[0] = program.to_string();
                Ok(())
            }
            Template::Shell(line) => Err(format!("--program cannot be used with a shell line. Submit a new one instead of {line:?}")),
        }
    }

    /// A short name: the program's file name, or that of the script for an interpreter.
    pub fn name(&self) -> String {
        let words: Vec<&str> = match self {
            Template::Arguments(words) => words.iter().map(String::as_str).collect(),
            Template::Shell(line) => line.split_whitespace().collect(),
        };
        let file = |w: &str| w.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string();
        let mut name = words.first().map(|w| file(w)).unwrap_or_default();
        let interpreter = ["python", "bash", "sh", "node", "perl", "ruby", "julia", "Rscript"];
        if interpreter.iter().any(|i| name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.') == *i) {
            if let Some(script) = words[1..].iter().find(|w| !w.starts_with('-') && !w.contains(['{', ' '])) {
                name = file(script);
            }
        }
        for ending in [".py", ".sh", ".js", ".pl", ".rb", ".jl", ".R"] {
            name = name.strip_suffix(ending).unwrap_or(&name).to_string();
        }
        let name: String =
            name.chars().filter(|c| c.is_ascii_alphanumeric() || "._-".contains(*c)).take(MAX_NAME).collect();
        if check_name(&name).is_ok() { name } else { "command".into() }
    }

    /// The command for one item. Without a placeholder the item is added at the end, as GNU parallel does.
    pub fn fill(&self, item: &Item, number: usize) -> Result<Vec<String>, String> {
        match self {
            Template::Arguments(words) => {
                let mut found = false;
                let mut out = Vec::with_capacity(words.len() + 1);
                for w in words {
                    let mut text = String::new();
                    for piece in pieces(w) {
                        match piece {
                            Piece::Text(t) => text.push_str(t),
                            Piece::Hole(h) => {
                                found = true;
                                text.push_str(&hole_values(h, item, number)?.join(" "));
                            }
                        }
                    }
                    out.push(text);
                }
                if !found {
                    out.extend(item.columns.iter().cloned());
                }
                Ok(out)
            }
            Template::Shell(line) => {
                let mut quoting = Quoting::default();
                let (mut out, mut found) = (String::new(), false);
                for piece in pieces(line) {
                    match piece {
                        Piece::Text(t) => {
                            quoting.read(t);
                            out.push_str(t);
                        }
                        Piece::Hole(h) => {
                            found = true;
                            let values = hole_values(h, item, number)?;
                            let values: Vec<String> = values.iter().map(|v| quoting.quote(v)).collect();
                            out.push_str(&values.join(" "));
                        }
                    }
                }
                if !found {
                    for c in &item.columns {
                        out.push(' ');
                        out.push_str(&quote(c));
                    }
                }
                Ok(vec!["bash".into(), "-c".into(), out])
            }
        }
    }

    /// The command when there are no items: braces have no meaning.
    pub fn plain(&self) -> Vec<String> {
        match self {
            Template::Arguments(words) => words.clone(),
            Template::Shell(line) => vec!["bash".into(), "-c".into(), line.clone()],
        }
    }
}

enum Piece<'a> {
    Text(&'a str),
    Hole(&'a str),
}

fn is_hole(inner: &str) -> bool {
    let digits = inner.bytes().take_while(u8::is_ascii_digit).count();
    matches!(&inner[digits..], "" | "." | "/" | "//" | "/.") || inner == "#"
}

/// Split at placeholders. Other braces, such as `${x}`, `{a,b}` or JSON, are ordinary text.
fn pieces(text: &str) -> Vec<Piece<'_>> {
    let (mut out, mut start, mut at) = (Vec::new(), 0, 0);
    while let Some(open) = text[at..].find('{').map(|i| i + at) {
        let Some(close) = text[open..].find('}').map(|i| i + open) else { break };
        if !text[..open].ends_with('$') && is_hole(&text[open + 1..close]) {
            if start < open {
                out.push(Piece::Text(&text[start..open]));
            }
            out.push(Piece::Hole(&text[open + 1..close]));
            start = close + 1;
            at = start;
        } else {
            at = open + 1;
        }
    }
    if start < text.len() {
        out.push(Piece::Text(&text[start..]));
    }
    out
}

fn hole_values(hole: &str, item: &Item, number: usize) -> Result<Vec<String>, String> {
    if hole == "#" {
        return Ok(vec![number.to_string()]);
    }
    let digits = hole.bytes().take_while(u8::is_ascii_digit).count();
    let columns: Vec<&str> = if digits == 0 {
        item.columns.iter().map(String::as_str).collect()
    } else {
        let n: usize = hole[..digits].parse().map_err(|_| format!("{{{hole}}} is not a column"))?;
        let column = n.checked_sub(1).and_then(|i| item.columns.get(i));
        let have = item.columns.len();
        vec![column.ok_or_else(|| format!("{{{hole}}} asks for column {n}, but item {:?} has {have}", item.text()))?]
    };
    Ok(columns.into_iter().map(|c| change_path(c, &hole[digits..])).collect())
}

fn change_path(path: &str, how: &str) -> String {
    let (folder, file) = path.rsplit_once('/').map_or((None, path), |(d, f)| (Some(d), f));
    let stem = |f: &str| f.rfind('.').filter(|&i| i > 0).map_or(f.to_string(), |i| f[..i].to_string());
    match how {
        "." => folder.map_or_else(|| stem(file), |d| format!("{d}/{}", stem(file))),
        "/" => file.to_string(),
        "/." => stem(file),
        "//" => match folder {
            None => ".".into(),
            Some("") => "/".into(),
            Some(d) => d.into(),
        },
        _ => path.to_string(),
    }
}

/// Quote a word for the shell, only when needed.
pub fn quote(word: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "_-./:,+=@%".contains(c);
    if !word.is_empty() && word.chars().all(safe) {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// Where we are in a shell line, so that an item can be inserted safely inside quotes too.
#[derive(Default)]
struct Quoting {
    /// Open contexts, innermost last: `"`, `'` or `(` for a command substitution.
    open: Vec<char>,
    escaped: bool,
    last: char,
}

impl Quoting {
    fn read(&mut self, text: &str) {
        for c in text.chars() {
            let inside = self.open.last().copied();
            if self.escaped {
                self.escaped = false;
            } else if inside == Some('\'') {
                if c == '\'' {
                    self.open.pop();
                }
            } else {
                match c {
                    '\\' => self.escaped = true,
                    '"' if inside == Some('"') => drop(self.open.pop()),
                    '"' => self.open.push('"'),
                    '\'' if inside != Some('"') => self.open.push('\''),
                    '(' if self.last == '$' || inside == Some('(') => self.open.push('('),
                    ')' if inside == Some('(') => drop(self.open.pop()),
                    _ => {}
                }
            }
            self.last = c;
        }
    }

    fn quote(&self, word: &str) -> String {
        match self.open.last() {
            Some('\'') => word.replace('\'', "'\\''"),
            Some('"') => word.chars().flat_map(|c| if "$`\"\\".contains(c) { vec!['\\', c] } else { vec![c] }).collect(),
            _ => quote(word),
        }
    }
}

pub const MAX_NAME: usize = 64;

pub fn check_name(name: &str) -> Result<(), String> {
    let good = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    if name.is_empty() || name.len() > MAX_NAME || !name.chars().all(good) || name.starts_with(['.', '-']) {
        return Err(format!("{name:?} is not a good name. Use up to {MAX_NAME} letters, digits, '_', '-' and '.'"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(v: &[&str]) -> Source {
        Source::Values(v.iter().map(|s| s.to_string()).collect())
    }
    fn no_files(_: &str) -> Result<String, String> {
        Err("no files here".into())
    }
    fn item(columns: &[&str]) -> Item {
        Item { columns: columns.iter().map(|s| s.to_string()).collect(), key: String::new() }
    }
    fn words(w: &[&str]) -> Template {
        Template::new(w.iter().map(|s| s.to_string()).collect()).unwrap()
    }
    fn shell(line: &str, columns: &[&str]) -> String {
        words(&[line]).fill(&item(columns), 1).unwrap().remove(2)
    }
    fn texts(items: &[Item]) -> Vec<String> {
        items.iter().map(Item::text).collect()
    }

    #[test]
    fn one_list() {
        assert_eq!(texts(&expand(&[values(&["a", "b c"])], None, &mut no_files).unwrap()), ["a", "b c"]);
    }

    #[test]
    fn lists_are_combined_with_the_last_changing_fastest() {
        let got = expand(&[values(&["1", "2"]), values(&["a", "b"])], None, &mut no_files).unwrap();
        assert_eq!(texts(&got), ["1 a", "1 b", "2 a", "2 b"]);
        assert_eq!(got[1].columns, ["1", "b"]);
    }

    #[test]
    fn a_file_has_one_item_per_line() {
        let got = expand(&[Source::File("f".into())], None, &mut |p| Ok(format!("{p}1\n{p} 2\n"))).unwrap();
        assert_eq!(texts(&got), ["f1", "f 2"]);
    }

    #[test]
    fn columns_are_split() {
        let got = expand(&[values(&["a\tb c", "d\t"])], Some("\t"), &mut no_files).unwrap();
        assert_eq!(got[0].columns, ["a", "b c"]);
        assert_eq!(got[1].columns, ["d", ""]);
    }

    #[test]
    fn repeated_items_get_different_keys() {
        let got = expand(&[values(&["a", "a", "b"])], None, &mut no_files).unwrap();
        assert_ne!(got[0].key, got[1].key);
        assert_eq!(got[2].key, expand(&[values(&["b"])], None, &mut no_files).unwrap()[0].key);
    }

    #[test]
    fn keys_tell_columns_apart() {
        let a = expand(&[values(&["a b"])], None, &mut no_files).unwrap();
        let b = expand(&[values(&["a"]), values(&["b"])], None, &mut no_files).unwrap();
        assert_ne!(a[0].key, b[0].key);
    }

    #[test]
    fn empty_and_huge_lists_are_refused() {
        assert!(expand(&[], None, &mut no_files).is_err());
        assert!(expand(&[values(&[])], None, &mut no_files).is_err());
        let many = Source::Values(vec!["x".into(); 2000]);
        assert!(expand(&[many.clone(), many], None, &mut no_files).unwrap_err().contains("1000000"));
    }

    #[test]
    fn a_missing_file_is_an_error() {
        assert_eq!(expand(&[Source::File("f".into())], None, &mut no_files).unwrap_err(), "no files here");
    }

    #[test]
    fn separators() {
        assert_eq!(parse_separator("\\t").unwrap(), "\t");
        assert_eq!(parse_separator(",").unwrap(), ",");
        assert!(parse_separator("").is_err());
    }

    #[test]
    fn arguments_are_passed_without_a_shell() {
        let got = words(&["./p", "--seed", "{}", "x={}"]).fill(&item(&["a b'$(rm)"]), 1).unwrap();
        assert_eq!(got, ["./p", "--seed", "a b'$(rm)", "x=a b'$(rm)"]);
    }

    #[test]
    fn numbered_columns() {
        let got = words(&["./p", "{2}", "{1}", "{#}"]).fill(&item(&["a", "b"]), 17).unwrap();
        assert_eq!(got, ["./p", "b", "a", "17"]);
    }

    #[test]
    fn a_missing_column_is_an_error() {
        for w in ["{3}", "{0}", "{99999999999999999999999}"] {
            assert!(words(&["./p", w]).fill(&item(&["a", "b"]), 1).is_err(), "{w}");
        }
    }

    #[test]
    fn without_a_placeholder_the_item_goes_last() {
        assert_eq!(words(&["./p", "-v"]).fill(&item(&["a", "b"]), 1).unwrap(), ["./p", "-v", "a", "b"]);
        assert_eq!(shell("wc -l", &["a b"]), "wc -l 'a b'");
    }

    #[test]
    fn path_placeholders() {
        let it = item(&["dir.d/pic.tar.gz"]);
        let got = words(&["p", "{.}", "{/}", "{//}", "{/.}", "{1/.}"]).fill(&it, 1).unwrap();
        assert_eq!(got[1..], ["dir.d/pic.tar", "pic.tar.gz", "dir.d", "pic.tar", "pic.tar"]);
        assert_eq!(change_path("file", "//"), ".");
        assert_eq!(change_path("/file", "//"), "/");
        assert_eq!(change_path("a.b/file", "."), "a.b/file");
        assert_eq!(change_path(".hidden", "."), ".hidden");
    }

    #[test]
    fn other_braces_are_text() {
        let got = words(&["p", "{\"a\": 1}", "${1}", "{a,b}", "{", "}", "{x{}", "{é}"]).fill(&item(&["I"]), 1).unwrap();
        assert_eq!(got[1..], ["{\"a\": 1}", "${1}", "{a,b}", "{", "}", "{xI", "{é}"]);
    }

    #[test]
    fn a_single_command_keeps_its_braces() {
        assert_eq!(words(&["p", "{}"]).plain(), ["p", "{}"]);
        assert_eq!(words(&["a | b"]).plain(), ["bash", "-c", "a | b"]);
    }

    #[test]
    fn one_word_with_shell_syntax_is_a_shell_line() {
        assert!(words(&["zcat {} | wc -l"]).is_shell());
        assert!(!words(&["./p"]).is_shell());
        assert!(!words(&["./my program", "x"]).is_shell());
    }

    #[test]
    fn loose_shell_operators_are_refused() {
        for op in ["|", ">", "&&", ";"] {
            let e = Template::new(vec!["zcat".into(), "{}".into(), op.into(), "wc".into()]).unwrap_err();
            assert!(e.contains("Quote the whole command"), "{e}");
        }
        assert!(Template::new(vec![]).is_err());
    }

    #[test]
    fn items_are_quoted_for_the_shell() {
        assert_eq!(shell("sort {} | uniq", &["a.txt"]), "sort a.txt | uniq");
        assert_eq!(shell("sort {} | uniq", &["a b"]), "sort 'a b' | uniq");
        assert_eq!(shell("echo {}", &["it's; rm"]), "echo 'it'\\''s; rm'");
        assert_eq!(shell("echo {}", &[""]), "echo ''");
    }

    #[test]
    fn items_inside_quotes_stay_whole() {
        assert_eq!(shell("cat \"{}\"", &["a $b\"c"]), "cat \"a \\$b\\\"c\"");
        assert_eq!(shell("cat '{}'", &["a'b"]), "cat 'a'\\''b'");
        assert_eq!(shell("echo \"$(cat {})\" {}", &["a b"]), "echo \"$(cat 'a b')\" 'a b'");
        assert_eq!(shell("echo \\\" {}", &["a b"]), "echo \\\" 'a b'");
        assert_eq!(shell("echo \"it's\" {}", &["a b"]), "echo \"it's\" 'a b'");
    }

    #[test]
    fn names_come_from_the_program() {
        for (command, name) in [
            (vec!["./generate", "--seed"], "generate"),
            (vec!["target/release/fit"], "fit"),
            (vec!["python3", "-u", "tools/sweep.py", "x"], "sweep"),
            (vec!["python3.12", "a.py"], "a"),
            (vec!["python3", "-c", "print({})"], "python3"),
            (vec!["zcat {} | wc -l"], "zcat"),
            (vec!["((1))x"], "1x"),
            (vec!["()"], "command"),
            (vec!["run.sh"], "run"),
        ] {
            assert_eq!(words(&command).name(), name, "{command:?}");
        }
    }

    #[test]
    fn names_are_checked() {
        for good in ["a", "sweep7", "a.b-c_d"] {
            assert!(check_name(good).is_ok());
        }
        for bad in ["", ".", "..", "a/b", "a b", "-x", "é", &"x".repeat(65)] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_program_can_be_replaced() {
        let mut t = words(&["./a", "{}"]);
        t.replace_program("./b").unwrap();
        assert_eq!(t.words(), ["./b", "{}"]);
        assert!(words(&["a | b"]).replace_program("x").is_err());
    }
}
