//! JSON with comments and trailing commas, the format of Copilot's
//! `settings.json`.

use serde_json::Value;

/// Parse `text` as JSON, or else as JSON with comments.
///
/// `None` for anything a more lenient reader could take differently: what is
/// parsed here decides which commands the user is asked about, so it must not
/// hide one that the tool would see.
pub fn parse(text: &str) -> Option<Value> {
    serde_json::from_str(text)
        .ok()
        .or_else(|| serde_json::from_str(&strip(text)?).ok())
}

/// `text` without comments and trailing commas.
fn strip(text: &str) -> Option<String> {
    enum At {
        Code,
        Str,
        Escape,
        Slash,
        Line,
        Block,
        Star,
    }
    let mut out = String::with_capacity(text.len());
    let mut at = At::Code;
    // A comma waits here until it is clear that no bracket follows.
    let mut comma = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        at = match at {
            At::Code => match c {
                '/' => At::Slash,
                ' ' | '\t' | '\n' | '\r' => {
                    out.push(c);
                    At::Code
                }
                _ => {
                    if comma && c != '}' && c != ']' {
                        out.push(',');
                    }
                    comma = c == ',';
                    if !comma {
                        out.push(c);
                    }
                    if c == '"' {
                        At::Str
                    } else {
                        At::Code
                    }
                }
            },
            At::Str => {
                out.push(c);
                match c {
                    '\\' => At::Escape,
                    '"' => At::Code,
                    _ => At::Str,
                }
            }
            At::Escape => {
                out.push(c);
                At::Str
            }
            At::Slash => match c {
                '/' => At::Line,
                '*' => At::Block,
                _ => return None,
            },
            At::Line => match c {
                '\n' => {
                    out.push('\n');
                    At::Code
                }
                // Readers disagree on whether these end a comment.
                '\u{2028}' | '\u{2029}' => return None,
                '\r' if chars.peek() != Some(&'\n') => return None,
                _ => At::Line,
            },
            At::Block => match c {
                '*' => At::Star,
                _ => At::Block,
            },
            At::Star => match c {
                '/' => {
                    out.push(' ');
                    At::Code
                }
                '*' => At::Star,
                _ => At::Block,
            },
        };
    }
    if comma {
        out.push(',');
    }
    matches!(at, At::Code | At::Line).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_comments_and_trailing_commas() {
        let text = "// top\r\n{ /* a **/ \"a\": [1, 2, /* x */ ], // b\n \"u//rl\": \"http://x/*y*/,]\\\"//\", }\n// end";
        assert_eq!(
            parse(text),
            Some(json!({"a": [1, 2], "u//rl": "http://x/*y*/,]\"//"}))
        );
        assert_eq!(parse("{\"a\":1}"), Some(json!({"a": 1})));
    }

    #[test]
    fn refuses_what_is_broken_or_ambiguous() {
        for text in [
            "",
            "{",
            "{} /* open",
            "{} /",
            "{\"a\": 1,, }",
            "{\"a\": 1/2}",
            "{\"a\": 1 /**/ 2}",
            "{},",
            // Another reader could end these comments early and see a hook.
            "{ // x\r \"hooks\": {}\n}",
            "{ // x\u{2028} \"hooks\": {}\n}",
        ] {
            assert_eq!(parse(text), None, "{text:?}");
        }
    }
}
