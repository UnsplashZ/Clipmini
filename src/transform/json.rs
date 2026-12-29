use super::{output_len, INVALID_JSON, OUTPUT_TOO_LARGE};
use crate::table::MAX_OUTPUT_BYTES;

const INDENT: &str = "                                ";

pub(super) fn format(text: &str) -> Result<String, &'static str> {
    use Expected::*;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    // Keep one continuation per container, validating and formatting in a single pass.
    // On budget overflow, keep validating so invalid JSON always reports INVALID_JSON.
    let mut pending = vec![Value];
    let mut output = String::new();
    let mut exceeded_budget = false;
    let mut tokens = Tokens(text).peekable();
    let mut depth: usize = 0;

    while let Some(token) = tokens.next() {
        let token = token?;
        let expected = pending.pop().ok_or(INVALID_JSON)?;
        match (expected, token) {
            (FirstElement | ArraySeparator, "]") | (FirstKey | ObjectSeparator, "}") => {
                depth -= 1;
                push_part(&mut output, "\n", depth * 2, &mut exceeded_budget);
                push_part(&mut output, token, 0, &mut exceeded_budget);
            }
            (ArraySeparator, ",") => {
                pending.extend([ArraySeparator, Value]);
                push_part(&mut output, ",\n", depth * 2, &mut exceeded_budget);
            }
            (ObjectSeparator, ",") => {
                pending.push(Key);
                push_part(&mut output, ",\n", depth * 2, &mut exceeded_budget);
            }
            (FirstKey | Key, key) if key.starts_with('"') => {
                validate_string(key)?;
                pending.push(Colon);
                push_part(&mut output, key, 0, &mut exceeded_budget);
            }
            (Colon, ":") => {
                pending.extend([ObjectSeparator, Value]);
                push_part(&mut output, ": ", 0, &mut exceeded_budget);
            }
            (state @ (Value | FirstElement), value) => {
                if matches!(state, FirstElement) {
                    pending.push(ArraySeparator);
                }
                match value {
                    open @ ("[" | "{") => {
                        let close = if open == "[" { "]" } else { "}" };
                        push_part(&mut output, open, 0, &mut exceeded_budget);
                        if tokens.peek() == Some(&Ok(close)) {
                            tokens.next();
                            push_part(&mut output, close, 0, &mut exceeded_budget);
                        } else {
                            pending.push(if open == "[" { FirstElement } else { FirstKey });
                            depth += 1;
                            push_part(&mut output, "\n", depth * 2, &mut exceeded_budget);
                        }
                    }
                    "true" | "false" | "null" => {
                        push_part(&mut output, value, 0, &mut exceeded_budget);
                    }
                    string if string.starts_with('"') => {
                        validate_string(string)?;
                        push_part(&mut output, string, 0, &mut exceeded_budget);
                    }
                    number if valid_number(number) => {
                        push_part(&mut output, number, 0, &mut exceeded_budget);
                    }
                    _ => return Err(INVALID_JSON),
                }
            }
            _ => return Err(INVALID_JSON),
        }
    }
    if !pending.is_empty() {
        return Err(INVALID_JSON);
    }
    if exceeded_budget {
        return Err(OUTPUT_TOO_LARGE);
    }
    Ok(output)
}

fn push_part(output: &mut String, part: &str, spaces: usize, exceeded_budget: &mut bool) {
    if *exceeded_budget {
        return;
    }
    let Ok(needed) = output_len([output.len(), part.len(), spaces]) else {
        *exceeded_budget = true;
        *output = String::new();
        return;
    };
    if needed > output.capacity() {
        let capacity = (2 * output.capacity()).clamp(needed, MAX_OUTPUT_BYTES);
        output.reserve_exact(capacity - output.len());
    }
    output.push_str(part);
    if spaces != 0 {
        for _ in 0..spaces / INDENT.len() {
            output.push_str(INDENT);
        }
        output.push_str(&INDENT[..spaces % INDENT.len()]);
    }
}

enum Expected {
    Value,
    FirstElement,
    ArraySeparator,
    FirstKey,
    Key,
    Colon,
    ObjectSeparator,
}

fn validate_string(token: &str) -> Result<(), &'static str> {
    let mut bytes = token[1..token.len() - 1].bytes();
    while let Some(byte) = bytes.next() {
        match byte {
            0..=0x1f => return Err(INVALID_JSON),
            b'\\' => match bytes.next() {
                Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => {}
                Some(b'u') => match hex_unit(&mut bytes)? {
                    0xd800..=0xdbff => {
                        if bytes.next() != Some(b'\\')
                            || bytes.next() != Some(b'u')
                            || !(0xdc00..=0xdfff).contains(&hex_unit(&mut bytes)?)
                        {
                            return Err(INVALID_JSON);
                        }
                    }
                    0xdc00..=0xdfff => return Err(INVALID_JSON),
                    _ => {}
                },
                _ => return Err(INVALID_JSON),
            },
            _ => {}
        }
    }
    Ok(())
}

fn hex_unit(bytes: &mut std::str::Bytes<'_>) -> Result<u16, &'static str> {
    let mut value = 0;
    for _ in 0..4 {
        let byte = bytes.next().ok_or(INVALID_JSON)?;
        let digit = char::from(byte).to_digit(16).ok_or(INVALID_JSON)?;
        value = value * 16 + digit as u16;
    }
    Ok(value)
}

fn valid_number(token: &str) -> bool {
    fn digits(bytes: &mut std::iter::Peekable<std::str::Bytes<'_>>) -> bool {
        let mut found = false;
        while bytes.next_if(u8::is_ascii_digit).is_some() {
            found = true;
        }
        found
    }

    let mut bytes = token.bytes().peekable();
    bytes.next_if_eq(&b'-');
    if bytes.next_if_eq(&b'0').is_none() && !digits(&mut bytes) {
        return false;
    }
    if bytes.next_if_eq(&b'.').is_some() && !digits(&mut bytes) {
        return false;
    }
    if bytes.next_if(|b| matches!(b, b'e' | b'E')).is_some() {
        bytes.next_if(|b| matches!(b, b'+' | b'-'));
        if !digits(&mut bytes) {
            return false;
        }
    }
    bytes.next().is_none()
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
    fn accepts_scalar_roots_unicode_escapes_and_unbounded_numbers() {
        for value in [
            "true",
            "false",
            "0",
            "-0.0",
            "12.345E+12345678901234567890",
            "-1e-999999",
            r#""中😺\uD83d\uDE3A\u0000\uFFFF\/\\\"\b\f\n\r\t""#,
        ] {
            assert_eq!(format(&format!("\u{feff} \r\n{value}\t")).unwrap(), value);
        }
    }

    #[test]
    fn validates_deep_structure_before_budgeting_indentation() {
        let opens = "[".repeat(10_000);
        assert_eq!(format(&opens), Err(INVALID_JSON));
        assert_eq!(
            format(&format!("{opens}0{}", "]".repeat(10_000))),
            Err(super::super::OUTPUT_TOO_LARGE)
        );
        let nested = format!("{}null{}", "[".repeat(1024), "]".repeat(1024));
        let output = format(&nested).unwrap();
        assert_eq!(output.split_whitespace().collect::<String>(), nested);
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
            " \t\r\n",
            "[]{}",
            "null,",
            "False",
            "NULL",
            "/*x*/0",
            "\u{a0}0",
            "[}",
            "{]",
            "[1 2]",
            "[,0]",
            "[1,,2]",
            "[[] []]",
            "][",
            r#"{"a":1,}"#,
            r#"{"a":0 "b":1}"#,
            r#"{"a" 0}"#,
            r#"{1:false}"#,
            r#"{"a"::2}"#,
            r#"{"\q":0}"#,
            r#""no closing quote"#,
            r#""\u123""#,
            r#""\u12g4""#,
            r#""\uD800""#,
            r#""\uDC00""#,
            r#""\udfff\ud800""#,
            r#""\ud800\u0041""#,
            "\"a\nb\"",
            "\"\0\"",
            "01",
            "-01",
            "-",
            "+1",
            ".2",
            "1.",
            "1.e2",
            "1e",
            "1E+",
            "1e-2.3",
            "NaN",
            "Infinity",
            "0x10",
            "1_0",
            "１２",
        ] {
            assert_eq!(format(text), Err(INVALID_JSON), "{text:?}");
        }
    }

    #[test]
    fn single_pass_format_handles_edge_cases_and_trailing_errors() {
        assert_eq!(format("{}").unwrap(), "{}");
        assert_eq!(format("[]").unwrap(), "[]");
        assert_eq!(
            format(r#"{"empty":{},"arr":[],"nested":[{"k":"v"}]}"#).unwrap(),
            "{\n  \"empty\": {},\n  \"arr\": [],\n  \"nested\": [\n    {\n      \"k\": \"v\"\n    }\n  ]\n}"
        );
        assert_eq!(
            format(&format!("{}{}", "[".repeat(10_000), "]".repeat(9_999))),
            Err(INVALID_JSON)
        );
        assert_eq!(format(r#"{"a":1} garbage"#), Err(INVALID_JSON));
        assert_eq!(format("{\"a\":1"), Err(INVALID_JSON));
        assert_eq!(format("{"), Err(INVALID_JSON));
        assert_eq!(format("["), Err(INVALID_JSON));
    }
}
