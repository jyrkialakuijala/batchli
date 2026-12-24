//! Sizes and times as people and agents write them. Inside the program there are only bytes and seconds.

/// `4G` and `4GiB` are 4 * 1024^3 bytes and `4GB` is 4e9 bytes, as in GNU coreutils. A plain number is bytes.
pub fn parse_bytes(text: &str) -> Result<u64, String> {
    let error = || format!("{text:?} is not a size. Write for example 500M or 20G");
    let split = text.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let value: f64 = number.parse().map_err(|_| error())?;
    let unit = unit.to_ascii_lowercase();
    let (letter, base) = match unit.strip_suffix("ib") {
        Some(letter) if !letter.is_empty() => (letter, 1024f64),
        _ => match unit.strip_suffix('b') {
            Some(letter) if !letter.is_empty() => (letter, 1000f64),
            Some(_) => ("", 1f64),
            None => (unit.as_str(), 1024f64),
        },
    };
    let power = match letter {
        "" => 0,
        "k" => 1,
        "m" => 2,
        "g" => 3,
        "t" => 4,
        _ => return Err(error()),
    };
    let bytes = value * base.powi(power);
    if !(bytes < 1e18) {
        return Err(error());
    }
    Ok(bytes as u64)
}

/// `90`, `90s`, `10m`, `1.5h`, `2d` or `1h30m`, in seconds. A plain number is seconds.
pub fn parse_seconds(text: &str) -> Result<f64, String> {
    let error = || format!("{text:?} is not a time. Write for example 90s, 10m or 2h; a plain number is seconds");
    if let Ok(value) = text.parse::<f64>() {
        let plain = text.bytes().all(|b| b.is_ascii_digit() || b == b'.');
        return if plain && value < 1e10 { Ok(value) } else { Err(error()) };
    }
    let (mut total, mut rest) = (0f64, text);
    if rest.is_empty() {
        return Err(error());
    }
    while !rest.is_empty() {
        let split = rest.find(|c: char| !c.is_ascii_digit() && c != '.').ok_or_else(error)?;
        let value: f64 = rest[..split].parse().map_err(|_| error())?;
        let factor = match rest.as_bytes()[split] {
            b's' => 1.0,
            b'm' => 60.0,
            b'h' => 3600.0,
            b'd' => 86400.0,
            _ => return Err(error()),
        };
        total += value * factor;
        rest = &rest[split + 1..];
    }
    if total < 1e10 { Ok(total) } else { Err(error()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        for (text, bytes) in [
            ("0", 0),
            ("1000", 1000),
            ("5b", 5),
            ("1k", 1024),
            ("1K", 1024),
            ("4G", 4 << 30),
            ("4g", 4 << 30),
            ("4GiB", 4 << 30),
            ("4GB", 4_000_000_000),
            ("1.5G", 3 << 29),
            ("2T", 2 << 40),
            ("500M", 500 << 20),
        ] {
            assert_eq!(parse_bytes(text), Ok(bytes), "{text}");
        }
    }

    #[test]
    fn bad_sizes_are_refused_with_an_example() {
        for text in ["", "G", "x", "-1G", "1X", "1Gx", "1e9", "4 G", "1..2G", "99999999T", "é", "4gé"] {
            assert!(parse_bytes(text).unwrap_err().contains("20G"), "{text}");
        }
    }

    #[test]
    fn times() {
        for (text, seconds) in [
            ("90", 90.0),
            ("0.5", 0.5),
            ("90s", 90.0),
            ("10m", 600.0),
            ("1.5h", 5400.0),
            ("1h30m", 5400.0),
            ("2d", 172800.0),
        ] {
            assert_eq!(parse_seconds(text), Ok(seconds), "{text}");
        }
    }

    #[test]
    fn bad_times_are_refused() {
        for text in ["", "m", "10x", "-5", "+5", "0:10:00", "10 m", "inf", "nan", "NaN", "1h30", "1e3", "99999999999", "5é"] {
            assert!(parse_seconds(text).is_err(), "{text}");
        }
    }
}
