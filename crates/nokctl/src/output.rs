//! Making text from a node safe to print.

/// Longer text is cut.
const MAX_CHARS: usize = 16 * 1024;

/// Escapes characters that could control the terminal, start a new line, or
/// hide or reorder text.
pub fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (i, c) in text.chars().enumerate() {
        if i == MAX_CHARS {
            out.push_str("...");
            break;
        }
        if (c.is_control() && c != '\t') || is_invisible(c) {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

/// Unicode characters that change direction, break lines or have no width.
fn is_invisible(c: char) -> bool {
    matches!(c,
        '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}'
        | '\u{e0000}'..='\u{e007f}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_text_is_unchanged() {
        for text in ["", "plain text", "tab\there", "한국어 로그 é"] {
            assert_eq!(printable(text), text);
        }
    }

    #[test]
    fn dangerous_characters_are_escaped() {
        assert_eq!(printable("\x1b[31mred"), "\\u{1b}[31mred");
        assert_eq!(printable("a\r\nb"), "a\\u{d}\\u{a}b");
        // C1 control, delete, bell, right-to-left override, zero width space.
        for c in ['\u{9b}', '\u{7f}', '\u{7}', '\u{202e}', '\u{200b}'] {
            assert!(!printable(&format!("a{c}b")).contains(c), "{c:?}");
        }
    }

    #[test]
    fn long_text_is_cut() {
        let out = printable(&"가".repeat(MAX_CHARS + 1));
        assert_eq!(out.chars().count(), MAX_CHARS + 3);
        assert!(out.ends_with("..."));
    }
}
