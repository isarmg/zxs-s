use std::fmt;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NameError {
    Rule(&'static str),
    Character(char),
}

impl fmt::Display for NameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid_name: ")?;
        match self {
            Self::Rule(reason) => f.write_str(reason),
            Self::Character(c) => write!(f, "名称含不支持的字符 U+{:04X}", u32::from(*c)),
        }
    }
}

impl std::error::Error for NameError {}

/// # Errors
/// Returns the first character outside the supported alphabet.
pub fn validate_tag(value: &str) -> Result<(), NameError> {
    validate_characters(value, "")
}

fn validate_characters(value: &str, extra_symbols: &str) -> Result<(), NameError> {
    for c in value.chars() {
        let ascii = c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.' | '(' | ')');
        let kana = matches!(c, 'ぁ'..='ゖ' | 'ァ'..='ヺ' | '々' | 'ー' | '・');
        if !(ascii || kana || matches!(c, '\u{4E00}'..='\u{9FFF}') || extra_symbols.contains(c)) {
            return Err(NameError::Character(c));
        }
    }
    Ok(())
}

/// # Errors
/// Rejects unrepresentable, reserved or overlong filesystem names.
pub fn validate_component(value: &str) -> Result<(), NameError> {
    if !(1..=255).contains(&value.len()) {
        return Err(NameError::Rule("名称必须为 1 至 255 个 UTF-8 字节"));
    }
    if value.starts_with(' ') || value.ends_with([' ', '.']) {
        return Err(NameError::Rule("名称首尾不能有空格，末尾不能有句点"));
    }
    validate_characters(value, "!#$%&'+,;=@[]^`{}~")?;
    let stem = value
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    let device = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"]
        .iter()
        .any(|n| stem.eq_ignore_ascii_case(n))
        || stem.as_bytes().split_last().is_some_and(|(digit, prefix)| {
            (b'1'..=b'9').contains(digit)
                && (prefix.eq_ignore_ascii_case(b"COM") || prefix.eq_ignore_ascii_case(b"LPT"))
        });
    if device || value.eq_ignore_ascii_case(".zxs") {
        return Err(NameError::Rule("名称为系统保留名"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{validate_component, validate_tag};

    #[test]
    fn accepts_only_the_specified_letters_symbols_and_endpoints() {
        for name in [
            "A-z_09 (1).txt",
            "a !#$%&'()+,-.;=@[]^_`{}~b.txt",
            "一鿿",
            "ぁゖァヺ",
            "資料々・カレー",
            "が.txt",
            ".profile",
            "COM0",
            "lpt10.txt",
        ] {
            assert!(validate_component(name).is_ok(), "{name}");
        }
        for name in [
            "",
            ".",
            "..",
            " a",
            "a ",
            "a.",
            "a/b",
            "a\\b",
            "a<b",
            "a>b",
            "a:b",
            "a\"b",
            "a|b",
            "a?b",
            "a*b",
            "a\0",
            "a\n",
            "a\u{7F}",
            "a\u{200B}",
            "Ａ９",
            "😀",
            "a\u{301}",
            "か\u{3099}",
            "é",
            "㐀",
            "\u{A000}",
            "\u{3040}",
            "\u{3097}",
            "\u{30A0}",
            "\u{30FD}",
            "，",
            ".ZxS",
        ] {
            assert!(validate_component(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn checks_encoded_length_and_windows_device_stems() {
        assert!(validate_component(&"界".repeat(85)).is_ok());
        assert!(validate_component(&format!("{}a", "界".repeat(85))).is_err());
        for stem in ["con", "PrN", "AUX", "NuL", "conin$", "CONOUT$"] {
            for suffix in ["", ".txt", " .txt", ".a.b"] {
                assert!(validate_component(&format!("{stem}{suffix}")).is_err());
            }
        }
        for prefix in ["com", "LpT"] {
            for digit in 1..=9 {
                assert!(validate_component(&format!("{prefix}{digit}.txt")).is_err());
            }
        }
        assert!(validate_tag(" AUX ").is_ok());
        assert!(validate_tag("a,b+c").is_err());
        assert!(validate_tag("タグ😀").is_err());
    }
}
