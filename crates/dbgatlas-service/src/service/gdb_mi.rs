use std::borrow::Cow;
use std::fmt::Write;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Record<'a> {
    Result {
        token: u64,
        class: &'a str,
        fields: &'a str,
    },
    Async {
        kind: u8,
        class: &'a str,
        fields: &'a str,
    },
    Stream(Cow<'a, str>),
    Other,
}

pub(super) fn parse(line: &str) -> Record<'_> {
    let line = line.trim_end_matches(['\r', '\n']);
    let token_len = line.bytes().take_while(u8::is_ascii_digit).count();
    let Some(kind) = line.as_bytes().get(token_len).copied() else {
        return Record::Other;
    };
    if !matches!(kind, b'^' | b'*' | b'=' | b'~' | b'&' | b'@') {
        return Record::Other;
    }
    let body = &line[token_len + 1..];
    let (class, fields) = body.split_once(',').unwrap_or((body, ""));
    match kind {
        b'^' => match line[..token_len].parse() {
            Ok(token) => Record::Result {
                token,
                class,
                fields,
            },
            Err(_) => Record::Other,
        },
        b'*' | b'=' => Record::Async {
            kind,
            class,
            fields,
        },
        b'~' | b'&' | b'@' if token_len == 0 => {
            decode_string(body).map_or(Record::Other, Record::Stream)
        }
        _ => Record::Other,
    }
}

/// Locate a result without confusing nested frame and list members with fields
/// on the surrounding record.
pub(super) fn field<'a>(fields: &'a str, name: &str) -> Option<&'a str> {
    let mut start = 0;
    let mut depth = 0u32;
    let mut quoted = false;
    let mut escaped = false;
    for (index, byte) in fields.bytes().chain(std::iter::once(b',')).enumerate() {
        if quoted {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = false;
            }
            continue;
        }
        match byte {
            b'"' => quoted = true,
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                let item = &fields[start..index];
                if let Some((key, value)) = item.split_once('=') {
                    if key == name {
                        return Some(value);
                    }
                }
                start = index + 1;
            }
            _ => {}
        }
    }
    None
}

pub(super) fn string_field<'a>(fields: &'a str, name: &str) -> Option<Cow<'a, str>> {
    decode_string(field(fields, name)?)
}

fn decode_string(text: &str) -> Option<Cow<'_, str>> {
    let body = text.strip_prefix('"')?.strip_suffix('"')?;
    if !body.contains('\\') {
        return Some(Cow::Borrowed(body));
    }
    let mut output = Vec::with_capacity(body.len());
    let mut bytes = body.bytes().peekable();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            output.push(byte);
            continue;
        }
        let value = match bytes.next()? {
            escape @ b'0'..=b'7' => {
                let mut value = escape - b'0';
                for _ in 0..2 {
                    match bytes.peek() {
                        Some(b'0'..=b'7') => {
                            value = value.wrapping_mul(8) + (bytes.next()? - b'0');
                        }
                        _ => break,
                    }
                }
                value
            }
            b'x' => {
                let mut value = (bytes.next()? as char).to_digit(16)? as u8;
                if let Some(next) = bytes.peek().and_then(|b| (*b as char).to_digit(16)) {
                    value = value * 16 + next as u8;
                    bytes.next();
                }
                value
            }
            b'a' => 7,
            b'b' => 8,
            b't' => b'\t',
            b'n' => b'\n',
            b'v' => 11,
            b'f' => 12,
            b'r' => b'\r',
            other => other,
        };
        output.push(value);
    }
    Some(Cow::Owned(String::from_utf8_lossy(&output).into_owned()))
}

/// GDB/MI uses a C string, including octal escapes for bytes outside ASCII.
pub(super) fn quote(text: &str) -> String {
    let mut output = String::with_capacity(text.len() + 2);
    output.push('"');
    for byte in text.bytes() {
        match byte {
            b'"' | b'\\' => {
                output.push('\\');
                output.push(byte as char);
            }
            b' '..=b'~' => output.push(byte as char),
            _ => write!(output, "\\{byte:03o}").expect("formatting to String"),
        }
    }
    output.push('"');
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tokenized_results_and_top_level_stop_fields() {
        let Record::Async {
            kind,
            class,
            fields,
        } = parse(
            r#"7*stopped,reason="signal-received",frame={args=[{name="pid",value="1"}],func="wait,a"},thread-id="3",signal-name="SIGINT""#,
        )
        else {
            panic!("expected a stop")
        };
        assert_eq!((kind, class), (b'*', "stopped"));
        assert_eq!(string_field(fields, "thread-id").as_deref(), Some("3"));
        assert_eq!(
            string_field(fields, "signal-name").as_deref(),
            Some("SIGINT")
        );
        assert_eq!(field(fields, "name"), None);
        assert_eq!(
            parse("42^running"),
            Record::Result {
                token: 42,
                class: "running",
                fields: ""
            }
        );
        assert_eq!(parse("^done"), Record::Other);
        assert_eq!(parse("程序输出"), Record::Other);
    }

    #[test]
    fn mi_quoting_has_one_wire_line_and_preserves_bytes() {
        let text = "path\\名称\"\t\nwith\u{7} control";
        let encoded = quote(text);
        assert!(!encoded.contains('\n'));
        assert_eq!(decode_string(&encoded).as_deref(), Some(text));
        assert_eq!(
            parse(r#"~"hello\n""#),
            Record::Stream(Cow::Borrowed("hello\n"))
        );
    }
}
