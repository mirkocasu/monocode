//! Six-digit hex colours, the one spelling every saved colour setting uses.

/// `#RRGGBB` or `RRGGBB` as a colour, tolerating surrounding spaces; anything
/// else, including shorthand and the signs `from_str_radix` would let through,
/// is not a colour.
pub fn parse_hex(text: &str) -> Option<u32> {
    let text = text.trim();
    digits(text.strip_prefix('#').unwrap_or(text))
}

/// Exactly `#RRGGBB`, with nothing around it.
pub fn parse_hash_hex(text: &str) -> Option<u32> {
    digits(text.strip_prefix('#')?)
}

fn digits(digits: &str) -> Option<u32> {
    (digits.len() == 6 && digits.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| u32::from_str_radix(digits, 16).ok())
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_spelling_accepts_what_its_callers_always_did() {
        let cases: [(&str, Option<u32>, Option<u32>); 13] = [
            ("#3b82f6", Some(0x3b82f6), Some(0x3b82f6)),
            ("#3B82F6", Some(0x3b82f6), Some(0x3b82f6)),
            ("#000000", Some(0), Some(0)),
            ("3b82f6", Some(0x3b82f6), None),
            ("  #3b82f6 ", Some(0x3b82f6), None),
            ("#fff", None, None),
            ("fff", None, None),
            ("#3b82f", None, None),
            ("#3b82f6a", None, None),
            ("#+b82f6", None, None),
            ("#3b82g6", None, None),
            ("##3b82f6", None, None),
            ("", None, None),
        ];
        for (text, lenient, hash) in cases {
            assert_eq!(parse_hex(text), lenient, "{text:?}");
            assert_eq!(parse_hash_hex(text), hash, "{text:?}");
        }
    }
}
