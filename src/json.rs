//! Reads the JSON that Tailscale answers with. Only what that needs: no numbers as numbers.

use std::collections::HashMap;

/// The deepest value. The answers of Tailscale have less than ten.
const MAX_DEPTH: u32 = 64;

#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    /// `null`, `true`, `false` or a number, as it is written.
    Plain(String),
    Text(String),
    List(Vec<Json>),
    Map(HashMap<String, Json>),
}

impl Json {
    /// `None` when `text` is not one JSON value.
    pub fn parse(text: &str) -> Option<Self> {
        let mut rest = text;
        let value = value(&mut rest, 0, &mut 65_536)?;
        rest.trim_start_matches([' ', '\t', '\n', '\r'])
            .is_empty()
            .then_some(value)
    }

    pub fn get(&self, key: &str) -> Option<&Self> {
        match self {
            Self::Map(entries) => entries.get(key),
            _ => None,
        }
    }

    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }
}

fn skip(rest: &mut &str, token: char) -> Option<()> {
    *rest = rest
        .trim_start_matches([' ', '\t', '\n', '\r'])
        .strip_prefix(token)?;
    Some(())
}

fn value(rest: &mut &str, depth: u32, remaining: &mut usize) -> Option<Json> {
    *remaining = remaining.checked_sub(1)?;
    if depth > MAX_DEPTH {
        return None;
    }
    *rest = rest.trim_start_matches([' ', '\t', '\n', '\r']);
    match rest.chars().next()? {
        '"' => text(rest).map(Json::Text),
        '[' => {
            skip(rest, '[')?;
            let mut items = Vec::new();
            if skip(rest, ']').is_some() {
                return Some(Json::List(items));
            }
            loop {
                items.push(value(rest, depth + 1, remaining)?);
                if skip(rest, ',').is_none() {
                    skip(rest, ']')?;
                    return Some(Json::List(items));
                }
            }
        }
        '{' => {
            skip(rest, '{')?;
            let mut entries = HashMap::new();
            if skip(rest, '}').is_some() {
                return Some(Json::Map(entries));
            }
            loop {
                *rest = rest.trim_start_matches([' ', '\t', '\n', '\r']);
                let key = text(rest)?;
                skip(rest, ':')?;
                if entries
                    .insert(key, value(rest, depth + 1, remaining)?)
                    .is_some()
                {
                    return None;
                }
                if skip(rest, ',').is_none() {
                    skip(rest, '}')?;
                    return Some(Json::Map(entries));
                }
            }
        }
        _ => {
            let end = rest.find(|c: char| !c.is_ascii_alphanumeric() && !"+-.".contains(c));
            let (plain, after) = rest.split_at(end.unwrap_or(rest.len()));
            *rest = after;
            (matches!(plain, "true" | "false" | "null") || number(plain))
                .then(|| Json::Plain(plain.to_owned()))
        }
    }
}

fn number(token: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let mut mantissa = token.strip_prefix('-').unwrap_or(token);
    if let Some((before, exponent)) = mantissa.split_once(['e', 'E']) {
        if !digits(exponent.strip_prefix(['+', '-']).unwrap_or(exponent)) {
            return false;
        }
        mantissa = before;
    }
    let integer = if let Some((before, fraction)) = mantissa.split_once('.') {
        if !digits(fraction) {
            return false;
        }
        before
    } else {
        mantissa
    };
    digits(integer) && (integer == "0" || !integer.starts_with('0'))
}

fn text(rest: &mut &str) -> Option<String> {
    let mut chars = rest.strip_prefix('"')?.chars();
    let mut out = String::new();
    loop {
        match chars.next()? {
            '"' => {
                *rest = chars.as_str();
                return Some(out);
            }
            '\\' => out.push(match chars.next()? {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'b' => '\u{8}',
                'f' => '\u{c}',
                'u' => {
                    let mut unit = || {
                        let hex = chars.as_str().get(..4)?;
                        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                            return None;
                        }
                        chars.nth(3)?;
                        u16::from_str_radix(hex, 16).ok()
                    };
                    let first = unit()?;
                    if (0xd800..0xdc00).contains(&first) {
                        chars.next().filter(|c| *c == '\\')?;
                        chars.next().filter(|c| *c == 'u')?;
                        let hex = chars.as_str().get(..4)?;
                        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                            return None;
                        }
                        chars.nth(3)?;
                        let second = u16::from_str_radix(hex, 16).ok()?;
                        char::decode_utf16([first, second]).next()?.ok()?
                    } else {
                        char::from_u32(u32::from(first))?
                    }
                }
                c @ ('"' | '\\' | '/') => c,
                _ => return None,
            }),
            c if c < ' ' => return None,
            c => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_values() {
        let json = r#" {"a": [1, -2.5e3, null], "b": {"c": "x\"\u00e4\ud83d\ude00\n"}, "d": []} "#;
        let json = Json::parse(json).unwrap();
        let text = json.get("b").and_then(|b| b.get("c")).and_then(Json::text);
        assert_eq!(text, Some("x\"\u{e4}\u{1f600}\n"));
        let Some(Json::List(items)) = json.get("a") else {
            panic!("{json:?}");
        };
        assert_eq!(items[1], Json::Plain("-2.5e3".into()));
        assert_eq!(json.get("d"), Some(&Json::List(Vec::new())));
    }

    #[test]
    fn refuses_what_is_not_json() {
        let deep = "[".repeat(100_000);
        for text in [
            "",
            "{",
            "{\"a\"}",
            "[1,]",
            "\"a",
            "{} {}",
            r#""\u12""#,
            r#""\ud800x""#,
            "truth",
            "01",
            "1e",
            "1.",
            "-.1",
            "+0",
            "null\u{a0}",
            "\"a\n\"",
            r#""\u+041""#,
            r#"{"Tags":null,"T\u0061gs":["tag:server"]}"#,
            &deep,
        ] {
            assert_eq!(Json::parse(text), None, "{:.20}", text);
        }
    }
}
