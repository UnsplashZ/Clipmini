use objc2::rc::autoreleasepool;
use objc2_foundation::{NSData, NSJSONReadingOptions, NSJSONSerialization};

use super::{output_len, INVALID_JSON};

const INDENT: &str = "                                ";

pub(super) fn format(text: &str) -> Result<String, &'static str> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut bytes = 0;
    layout(text, |part| {
        bytes = output_len([bytes, part.len()])?;
        Ok(())
    })?;
    autoreleasepool(|_| {
        NSJSONSerialization::JSONObjectWithData_options_error(
            &NSData::with_bytes(text.as_bytes()),
            NSJSONReadingOptions::FragmentsAllowed,
        )
        .map(|_| ())
        .map_err(|_| INVALID_JSON)
    })?;
    let mut output = String::with_capacity(bytes);
    layout(text, |part| {
        output.push_str(part);
        Ok(())
    })?;
    Ok(output)
}

fn layout(
    text: &str,
    mut write: impl FnMut(&str) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    // Foundation validates the data. Formatting its source tokens keeps number
    // precision, key order, duplicate keys, and the original string escapes.
    let mut tokens = Tokens(text).peekable();
    let mut depth: usize = 0;
    while let Some(token) = tokens.next() {
        match token? {
            open @ ("[" | "{") => {
                write(open)?;
                let expected_close = if open == "[" { "]" } else { "}" };
                if tokens.peek() == Some(&Ok(expected_close)) {
                    tokens.next();
                    write(expected_close)?;
                } else {
                    depth += 1;
                    newline(&mut write, depth)?;
                }
            }
            close @ ("]" | "}") => {
                depth = depth.checked_sub(1).ok_or(INVALID_JSON)?;
                newline(&mut write, depth)?;
                write(close)?;
            }
            "," => {
                if matches!(tokens.peek(), Some(Ok("]" | "}"))) {
                    return Err(INVALID_JSON);
                }
                write(",")?;
                newline(&mut write, depth)?;
            }
            ":" => write(": ")?,
            token => write(token)?,
        }
    }
    if depth != 0 {
        return Err(INVALID_JSON);
    }
    Ok(())
}

fn newline(
    write: &mut impl FnMut(&str) -> Result<(), &'static str>,
    depth: usize,
) -> Result<(), &'static str> {
    write("\n")?;
    let spaces = depth * 2;
    for _ in 0..spaces / INDENT.len() {
        write(INDENT)?;
    }
    write(&INDENT[..spaces % INDENT.len()])
}

struct Tokens<'a>(&'a str);

fn is_json_whitespace(character: char) -> bool {
    matches!(character, ' ' | '\r' | '\n' | '\t')
}

fn is_punctuation(character: char) -> bool {
    matches!(character, '[' | ']' | '{' | '}' | ':' | ',' | '"')
}

impl<'a> Iterator for Tokens<'a> {
    type Item = Result<&'a str, &'static str>;

    fn next(&mut self) -> Option<Self::Item> {
        self.0 = self.0.trim_start_matches(is_json_whitespace);
        let first = self.0.chars().next()?;
        let end = if first == '"' {
            let mut escaped = false;
            let closing = self.0.as_bytes()[1..].iter().position(|&byte| {
                if escaped {
                    escaped = false;
                    false
                } else {
                    escaped = byte == b'\\';
                    byte == b'"'
                }
            });
            let Some(closing) = closing else {
                self.0 = "";
                return Some(Err(INVALID_JSON));
            };
            closing + 2
        } else if is_punctuation(first) {
            1
        } else {
            self.0
                .find(|character| is_json_whitespace(character) || is_punctuation(character))
                .unwrap_or(self.0.len())
        };
        let (token, rest) = self.0.split_at(end);
        self.0 = rest;
        Some(Ok(token))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pretty_prints_nested_json_without_rewriting_values() {
        let text = r#"{"value":123456789012345678901234567890,"value":-0,"array":[[],{},true,"\u4e2d\""]}"#;
        assert_eq!(
            format(text).unwrap(),
            "{\n  \"value\": 123456789012345678901234567890,\n  \"value\": -0,\n  \"array\": [\n    [],\n    {},\n    true,\n    \"\\u4e2d\\\"\"\n  ]\n}"
        );
        assert_eq!(format("  null ").unwrap(), "null");
    }

    #[test]
    fn reports_invalid_json() {
        for text in [
            "",
            "[1,]",
            r#"{"value":}"#,
            r#"{"a":[1,2}"#,
            "true false",
            "\"\\x\"",
        ] {
            assert_eq!(format(text), Err(INVALID_JSON), "{text:?}");
        }
    }
}
