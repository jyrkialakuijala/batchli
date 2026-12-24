//! FNV-1a. It names things and detects accidental damage. It gives no protection against deliberate collisions.

pub fn hash64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3))
}

pub fn hash128(bytes: &[u8]) -> u128 {
    let mut h = Hash128::default();
    h.update(bytes);
    h.0
}

/// The 128-bit hash, computed piece by piece.
pub struct Hash128(pub u128);

impl Default for Hash128 {
    fn default() -> Self {
        Hash128(0x6c62_272e_07bb_0142_62b8_2175_6295_c58d)
    }
}

impl Hash128 {
    pub fn update(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ u128::from(b)).wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
        }
    }
}

/// The key of an item: from its text and, for repeated lines, its occurrence number. Not from its position.
pub fn item_key(text: &str, occurrence: u32) -> String {
    let mut h = Hash128::default();
    h.update(text.as_bytes());
    h.update(&[0]);
    h.update(&occurrence.to_le_bytes());
    format!("{:032x}", h.0)
}

/// The seed of an item. It is the same in every version of a program.
pub fn item_seed(key: &str) -> u64 {
    hash64(key.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash64_matches_published_values() {
        assert_eq!(hash64(b""), 0xcbf29ce484222325);
        assert_eq!(hash64(b"a"), 0xaf63dc4c8601ec8c);
        assert_eq!(hash64(b"foobar"), 0x85944171f73967e8);
    }

    #[test]
    fn hash128_matches_published_values() {
        assert_eq!(hash128(b""), 0x6c62272e07bb014262b821756295c58d);
        assert_eq!(hash128(b"a"), 0xd228cb696f1a8caf78912b704e4a8964);
    }

    #[test]
    fn pieces_give_the_same_hash() {
        let mut h = Hash128::default();
        h.update(b"foo");
        h.update(b"bar");
        assert_eq!(h.0, hash128(b"foobar"));
    }

    #[test]
    fn item_keys_depend_on_text_and_occurrence() {
        assert_eq!(item_key("a", 0), item_key("a", 0));
        assert_ne!(item_key("a", 0), item_key("a", 1));
        assert_ne!(item_key("a", 0), item_key("b", 0));
        assert_eq!(item_key("a", 0).len(), 32);
    }

    #[test]
    fn seeds_follow_keys() {
        assert_eq!(item_seed(&item_key("7", 0)), item_seed(&item_key("7", 0)));
        assert_ne!(item_seed(&item_key("7", 0)), item_seed(&item_key("8", 0)));
    }
}
