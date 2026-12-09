pub(crate) const ESCAPES: &[(char, char)] = &[
    ('"', '"'),
    ('\'', '\''),
    ('n', '\n'),
    ('t', '\t'),
    ('r', '\r'),
    ('\\', '\\'),
    ('0', '\0'),
];

pub(crate) fn is_escape(c: char) -> bool {
    ESCAPES.iter().any(|&(escaped, _)| escaped == c)
}

fn unescape(c: char) -> char {
    ESCAPES
        .iter()
        .find_map(|&(escaped, decoded)| (escaped == c).then_some(decoded))
        .unwrap_or(c)
}

pub(crate) fn decode_escapes(chars: &[char]) -> String {
    let mut out = String::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '\\' || i + 1 >= chars.len() {
            out.push(chars[i]);
            i += 1;
            continue;
        }

        match chars[i + 1] {
            'x' => {
                if let Some((decoded, next)) = decode_hex_escape(chars, i) {
                    out.push(decoded);
                    i = next;
                } else {
                    out.push(chars[i]);
                    i += 1;
                }
            }
            'u' => {
                if let Some((decoded, next)) = decode_unicode_escape(chars, i) {
                    out.push(decoded);
                    i = next;
                } else {
                    out.push(chars[i]);
                    i += 1;
                }
            }
            escaped => {
                out.push(unescape(escaped));
                i += 2;
            }
        }
    }
    out
}

fn decode_hex_escape(chars: &[char], start: usize) -> Option<(char, usize)> {
    let high = *chars.get(start + 2)?;
    let low = *chars.get(start + 3)?;
    let value = high.to_digit(16)? * 16 + low.to_digit(16)?;
    Some((char::from_u32(value)?, start + 4))
}

fn decode_unicode_escape(chars: &[char], start: usize) -> Option<(char, usize)> {
    if *chars.get(start + 2)? != '{' {
        return None;
    }

    let mut value = 0u32;
    let mut digits = 0usize;
    let mut index = start + 3;
    loop {
        let c = *chars.get(index)?;
        if c == '}' {
            break;
        }
        if digits == 6 {
            return None;
        }
        value = value * 16 + c.to_digit(16)?;
        digits += 1;
        index += 1;
    }
    if digits == 0 {
        return None;
    }
    Some((char::from_u32(value)?, index + 1))
}

pub(crate) fn split_suffix(text: &str) -> (&str, Option<&str>) {
    let radix = literal_radix(text);
    let bytes = text.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'_'
            && bytes.get(i + 1).is_some_and(u8::is_ascii_alphabetic)
            && !(bytes[i + 1] as char).is_digit(radix)
        {
            return (&text[..i], Some(&text[i + 1..]));
        }
    }
    (text, None)
}

fn literal_radix(text: &str) -> u32 {
    if text.starts_with("0x") || text.starts_with("0X") {
        16
    } else if text.starts_with("0b") || text.starts_with("0B") {
        2
    } else if text.starts_with("0o") || text.starts_with("0O") {
        8
    } else {
        10
    }
}

pub(crate) fn normalize_integer(text: &str) -> String {
    let (digits, radix) =
        if let Some(rest) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
            (rest, 16)
        } else if let Some(rest) = text.strip_prefix("0b").or_else(|| text.strip_prefix("0B")) {
            (rest, 2)
        } else if let Some(rest) = text.strip_prefix("0o").or_else(|| text.strip_prefix("0O")) {
            (rest, 8)
        } else {
            (text, 10)
        };
    let digits: String = digits.chars().filter(|&c| c != '_').collect();
    match u128::from_str_radix(&digits, radix) {
        Ok(value) => value.to_string(),
        Err(_) => text.to_string(),
    }
}

pub(crate) fn raw_string_inner(text: &str) -> Option<String> {
    let rest = text.strip_prefix('r')?;
    let hashes = rest.bytes().take_while(|&byte| byte == b'#').count();
    let rest = rest[hashes..].strip_prefix('"')?;
    let closing = format!("\"{}", "#".repeat(hashes));
    let inner = rest.strip_suffix(&closing)?;
    Some(inner.to_string())
}

pub(crate) fn strip_digit_separators(value: &str) -> String {
    value.chars().filter(|&c| c != '_').collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_escape_set_accepted_by_the_lexer_is_exactly_what_decoding_handles() {
        for &(escaped, decoded) in ESCAPES {
            assert!(is_escape(escaped), "{escaped:?}");
            assert_eq!(unescape(escaped), decoded, "{escaped:?}");
        }
        let decoded = decode_escapes(&['\\', 'n', 'a']);
        assert_eq!(decoded, "\na");
    }

    #[test]
    fn a_trailing_backslash_passes_through_as_text() {
        assert_eq!(decode_escapes(&['a', '\\']), "a\\");
    }

    #[test]
    fn hex_and_unicode_escapes_decode() {
        assert_eq!(decode_escapes(&['\\', 'x', '4', '1']), "A");
        assert_eq!(decode_escapes(&['\\', 'u', '{', '4', '1', '}']), "A");
        assert_eq!(
            decode_escapes(&['\\', 'u', '{', '1', 'F', '6', '0', '0', '}']),
            "😀"
        );
    }

    #[test]
    fn malformed_hex_and_unicode_escapes_pass_through() {
        assert_eq!(decode_escapes(&['\\', 'x', '4']), "\\x4");
        assert_eq!(decode_escapes(&['\\', 'u', '{', '}']), "\\u{}");
        assert_eq!(
            decode_escapes(&['\\', 'u', '{', '1', '1', '0', '0', '0', '0', '}']),
            "\\u{110000}"
        );
    }

    #[test]
    fn suffixes_split_at_the_underscore_before_a_letter() {
        assert_eq!(split_suffix("1_000_000_i64"), ("1_000_000", Some("i64")));
        assert_eq!(split_suffix("42"), ("42", None));
        assert_eq!(split_suffix("1_000_000"), ("1_000_000", None));
    }

    #[test]
    fn radix_digit_separators_are_not_mistaken_for_suffixes() {
        assert_eq!(split_suffix("0xff_ff"), ("0xff_ff", None));
        assert_eq!(split_suffix("0xff_u8"), ("0xff", Some("u8")));
        assert_eq!(split_suffix("0b1010_0101"), ("0b1010_0101", None));
        assert_eq!(split_suffix("0o7_5_5"), ("0o7_5_5", None));
    }

    #[test]
    fn radix_integers_normalize_to_decimal() {
        assert_eq!(normalize_integer("0xff"), "255");
        assert_eq!(normalize_integer("0XFF"), "255");
        assert_eq!(normalize_integer("0b1010"), "10");
        assert_eq!(normalize_integer("0o755"), "493");
        assert_eq!(normalize_integer("0x_ff"), "255");
        assert_eq!(normalize_integer("42"), "42");
    }

    #[test]
    fn raw_string_inner_strips_the_prefix_and_matching_hashes() {
        assert_eq!(raw_string_inner("r\"a\\nb\"").as_deref(), Some("a\\nb"));
        assert_eq!(
            raw_string_inner("r#\"he said \"hi\"\"#").as_deref(),
            Some("he said \"hi\"")
        );
        assert_eq!(raw_string_inner("\"not raw\""), None);
    }

    #[test]
    fn separators_are_stripped_but_the_rest_survives() {
        assert_eq!(strip_digit_separators("1_0.2_5"), "10.25");
    }
}
