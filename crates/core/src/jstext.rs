//! JavaScript string semantics reproduced where results must match JS
//! behavior: limits are counted in UTF-16 code units and `trim`/`\s`
//! use the ECMAScript white-space set (which differs from Rust's `char::is_whitespace`:
//! it includes U+FEFF and excludes U+0085).

/// Length as JavaScript's `String.prototype.length` reports it.
#[must_use]
pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// ECMAScript `WhiteSpace` or `LineTerminator`.
#[must_use]
pub fn is_space(c: char) -> bool {
    matches!(
        c,
        '\u{9}'
            | '\u{a}'
            | '\u{b}'
            | '\u{c}'
            | '\u{d}'
            | ' '
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

/// `String.prototype.trim`.
#[must_use]
pub fn trim(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// JavaScript truthiness of an optional JSON value (`undefined` is `None`).
#[must_use]
pub fn truthy(value: Option<&serde_json::Value>) -> bool {
    use serde_json::Value;
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

/// `/^#[0-9a-f]{6}$/i`
#[must_use]
pub fn is_hex_color(text: &str) -> bool {
    text.len() == 7 && text.starts_with('#') && text.bytes().skip(1).all(|b| b.is_ascii_hexdigit())
}

/// `/^[a-zA-Z0-9_-]{1,64}$/`
#[must_use]
pub fn is_region_id(text: &str) -> bool {
    (1..=64).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_matches_ecmascript() {
        assert_eq!(trim("\u{feff} a \u{3000}"), "a");
        assert_eq!(trim("\u{85}a"), "\u{85}a");
    }

    #[test]
    fn utf16_counts_surrogate_pairs_twice() {
        assert_eq!(utf16_len("a😀"), 3);
    }

    #[test]
    fn ids_and_colors() {
        assert!(is_region_id("r_1-a"));
        assert!(!is_region_id("a b"));
        assert!(!is_region_id(""));
        assert!(is_hex_color("#FFeeDD"));
        assert!(!is_hex_color("#12"));
    }
}
