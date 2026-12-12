/// Returns the alphabetical directory bucket (`A`..=`Z`, or `_` for non-ASCII-alpha).
pub fn alpha_bucket(value: &str) -> char {
    match value.trim().chars().next() {
        Some(ch) if ch.is_ascii_alphabetic() => ch.to_ascii_uppercase(),
        _ => '_',
    }
}

/// Sanitizes a single path component for cross-platform (Linux/macOS/SMB) safety.
pub fn sanitize_segment(raw: &str, asciify: bool) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = false;

    for ch in raw.chars() {
        if ch.is_control() {
            continue;
        }
        let mapped = match ch {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => Some('_'),
            c if c.is_whitespace() => Some(' '),
            c if asciify => ascii_fold(c),
            c => Some(c),
        };
        if let Some(c) = mapped {
            if c == ' ' {
                if !prev_space && !out.is_empty() {
                    out.push(' ');
                    prev_space = true;
                }
            } else {
                out.push(c);
                prev_space = false;
            }
        }
    }

    let trimmed = out.trim_matches(|c: char| c == ' ' || c == '.');
    if trimmed.is_empty() {
        "_".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Minimal deterministic ASCII folding for common punctuation and Latin characters.
/// Expanded Unicode transliteration arrives when the path renderer crate is wired in Slice 2.
fn ascii_fold(ch: char) -> Option<char> {
    if ch.is_ascii() {
        return Some(ch);
    }
    match ch {
        'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' => Some('A'),
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => Some('a'),
        'Ç' => Some('C'),
        'ç' => Some('c'),
        'È' | 'É' | 'Ê' | 'Ë' => Some('E'),
        'è' | 'é' | 'ê' | 'ë' => Some('e'),
        'Ì' | 'Í' | 'Î' | 'Ï' => Some('I'),
        'ì' | 'í' | 'î' | 'ï' => Some('i'),
        'Ñ' => Some('N'),
        'ñ' => Some('n'),
        'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' => Some('O'),
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' => Some('o'),
        'Ù' | 'Ú' | 'Û' | 'Ü' => Some('U'),
        'ù' | 'ú' | 'û' | 'ü' => Some('u'),
        'Ý' | 'Ÿ' => Some('Y'),
        'ý' | 'ÿ' => Some('y'),
        '–' | '—' | '−' => Some('-'),
        '‘' | '’' => Some('\''),
        '“' | '”' => Some('"'),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alpha_bucket_matches_nas_convention() {
        assert_eq!(alpha_bucket("Bach"), 'B');
        assert_eq!(alpha_bucket("  tyranny"), 'T');
        assert_eq!(alpha_bucket("2001: A Space Odyssey"), '_');
        assert_eq!(alpha_bucket("...And You Will Know Us"), '_');
        assert_eq!(alpha_bucket(""), '_');
    }

    #[test]
    fn sanitize_segment_handles_separators_and_asciify() {
        assert_eq!(
            sanitize_segment("AC/DC: Back in Black?", false),
            "AC_DC_ Back in Black_"
        );
        assert_eq!(
            sanitize_segment("Víkingur Ólafsson — Bach...", true),
            "Vikingur Olafsson - Bach"
        );
        assert_eq!(sanitize_segment("   ...  ", false), "_");
    }
}
