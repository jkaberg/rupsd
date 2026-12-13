//! Escaping, tokenising and the bounded line reader.
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

/// Longest value, in characters, that is sent.
pub const MAX_VALUE: usize = 255;

/// A value as the protocol quotes it: control characters removed, cut to
/// [`MAX_VALUE`] characters, backslash and double quote escaped, the
/// whole in double quotes.
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(MAX_VALUE) + 2);
    out.push('"');
    for c in s.chars().filter(|c| !c.is_control()).take(MAX_VALUE) {
        if c == '\\' || c == '"' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// A name that is sent unquoted: nothing that would split or end it.
pub fn token_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.chars()
            .all(|c| !c.is_control() && !c.is_whitespace() && c != '"' && c != '\\')
}

/// Split a line into words. Double quotes group a word; a backslash makes
/// the next character literal. `Err` for an unterminated quote or a
/// trailing backslash.
pub fn tokenize(line: &str) -> Result<Vec<String>, ()> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut quoted = false;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                cur.push(chars.next().ok_or(())?);
                have = true;
            }
            '"' => {
                quoted = !quoted;
                have = true;
            }
            c if c.is_whitespace() && !quoted => {
                if have {
                    out.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            c => {
                cur.push(c);
                have = true;
            }
        }
    }
    if quoted {
        return Err(());
    }
    if have {
        out.push(cur);
    }
    Ok(out)
}

/// Why no line came.
#[derive(Debug, PartialEq, Eq)]
pub enum LineError {
    TooLong,
    Closed,
    Io,
}

/// Read one line of at most `max` bytes (the line end not counted) into
/// `buf`, which is cleared first. Bytes are never buffered past `max`.
pub async fn read_line<R: AsyncBufRead + Unpin>(
    r: &mut R,
    buf: &mut Vec<u8>,
    max: usize,
) -> Result<(), LineError> {
    buf.clear();
    loop {
        let avail = r.fill_buf().await.map_err(|_| LineError::Io)?;
        if avail.is_empty() {
            return Err(LineError::Closed);
        }
        match avail.iter().position(|b| *b == b'\n') {
            Some(i) => {
                let too_long = buf.len() + i > max;
                if !too_long {
                    buf.extend_from_slice(&avail[..i]);
                }
                r.consume(i + 1);
                if too_long {
                    return Err(LineError::TooLong);
                }
                if buf.last() == Some(&b'\r') {
                    buf.pop();
                }
                return Ok(());
            }
            None => {
                let n = avail.len();
                if buf.len() + n > max.saturating_add(1) {
                    return Err(LineError::TooLong);
                }
                buf.extend_from_slice(avail);
                r.consume(n);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_escapes_strips_and_caps() {
        assert_eq!(quote("plain"), "\"plain\"");
        assert_eq!(quote("a\"b\\c"), "\"a\\\"b\\\\c\"");
        assert_eq!(quote("a\u{0}\u{1b}b\r\nc\u{85}d"), "\"abcd\"");
        let q = quote(&"é".repeat(400));
        assert_eq!(q.chars().count(), MAX_VALUE + 2);
        // The cap counts the characters kept, not the escapes.
        assert_eq!(quote(&"\"".repeat(300)).chars().count(), MAX_VALUE * 2 + 2);
    }

    #[test]
    fn tokens() {
        assert_eq!(
            tokenize("GET VAR  ups x").unwrap(),
            ["GET", "VAR", "ups", "x"]
        );
        assert_eq!(tokenize("A \"b c\" \"\"").unwrap(), ["A", "b c", ""]);
        assert_eq!(tokenize("A b\\ c \\\"").unwrap(), ["A", "b c", "\""]);
        assert!(tokenize("A \"b").is_err());
        assert!(tokenize("A b\\").is_err());
        assert!(tokenize("   ").unwrap().is_empty());
        assert!(token_ok("ups.model"));
        assert!(!token_ok("a b"));
        assert!(!token_ok(""));
    }

    #[tokio::test]
    async fn lines_are_bounded() {
        let mut buf = Vec::new();
        let mut r = &b"ab\r\ncd\nxxxxxxxxxx\nok\n"[..];
        assert_eq!(read_line(&mut r, &mut buf, 8).await, Ok(()));
        assert_eq!(buf, b"ab");
        assert_eq!(read_line(&mut r, &mut buf, 8).await, Ok(()));
        assert_eq!(buf, b"cd");
        assert_eq!(
            read_line(&mut r, &mut buf, 8).await,
            Err(LineError::TooLong)
        );
        assert_eq!(read_line(&mut r, &mut buf, 8).await, Ok(()));
        assert_eq!(buf, b"ok");
        assert_eq!(read_line(&mut r, &mut buf, 8).await, Err(LineError::Closed));
        let mut r = &b"no end"[..];
        assert_eq!(read_line(&mut r, &mut buf, 8).await, Err(LineError::Closed));
    }
}
