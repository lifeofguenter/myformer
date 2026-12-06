//! mysqlsh's default dialect: a field ends at a tab, a row at a newline, and
//! a backslash, a tab, a newline and a few control characters inside a value
//! are written as a backslash sequence. A raw tab or newline is therefore
//! always a separator, and a row is found without parsing its values.

use std::borrow::Cow;
use std::io::{self, BufRead};

use memchr::{memchr, memchr_iter};

/// The field that stands for NULL.
pub const NULL: &[u8] = b"\\N";

/// Appends `value` to `out` as mysqlsh writes it.
pub fn escape_into(value: &[u8], out: &mut Vec<u8>) {
    for &b in value {
        let escaped: &[u8] = match b {
            b'\\' => b"\\\\",
            b'\t' => b"\\t",
            b'\n' => b"\\n",
            b'\r' => b"\\r",
            0 => b"\\0",
            0x08 => b"\\b",
            0x1a => b"\\Z",
            _ => {
                out.push(b);
                continue;
            }
        };
        out.extend_from_slice(escaped);
    }
}

/// The value of a field that is not NULL, as LOAD DATA reads it.
pub fn unescape(field: &[u8]) -> Cow<'_, [u8]> {
    if memchr(b'\\', field).is_none() {
        return Cow::Borrowed(field);
    }
    let mut out = Vec::with_capacity(field.len());
    let mut i = 0;
    while i < field.len() {
        let b = field[i];
        if b == b'\\' && i + 1 < field.len() {
            out.push(match field[i + 1] {
                b'0' => 0,
                b'b' => 0x08,
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'Z' => 0x1a,
                other => other,
            });
            i += 2;
        } else {
            out.push(b);
            i += 1;
        }
    }
    Cow::Owned(out)
}

fn truncated() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "last row has no line end")
}

/// Calls `f` with every row of `r`, without its newline.
pub fn for_each_line<R: BufRead + ?Sized>(
    r: &mut R,
    mut f: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut carry: Vec<u8> = Vec::new();
    loop {
        let buf = r.fill_buf()?;
        if buf.is_empty() {
            return if carry.is_empty() {
                Ok(())
            } else {
                Err(truncated())
            };
        }
        let len = buf.len();
        let mut pos = 0;
        if !carry.is_empty() {
            match memchr(b'\n', buf) {
                Some(i) => {
                    carry.extend_from_slice(&buf[..i]);
                    f(&carry)?;
                    carry.clear();
                    pos = i + 1;
                }
                None => {
                    carry.extend_from_slice(buf);
                    r.consume(len);
                    continue;
                }
            }
        }
        let rest = &buf[pos..];
        let mut start = 0;
        for i in memchr_iter(b'\n', rest) {
            f(&rest[start..i])?;
            start = i + 1;
        }
        carry.extend_from_slice(&rest[start..]);
        r.consume(len);
    }
}

/// Reads past the first `n` rows of `r`.
pub fn skip_lines<R: BufRead + ?Sized>(r: &mut R, n: u64) -> io::Result<()> {
    let mut left = n;
    while left > 0 {
        let buf = r.fill_buf()?;
        if buf.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "fewer rows than counted",
            ));
        }
        let mut used = buf.len();
        for i in memchr_iter(b'\n', buf) {
            left -= 1;
            if left == 0 {
                used = i + 1;
                break;
            }
        }
        r.consume(used);
    }
    Ok(())
}

/// The rows in `r` and their bytes, newlines included.
pub fn count_lines<R: BufRead + ?Sized>(r: &mut R) -> io::Result<(u64, u64)> {
    let (mut rows, mut bytes, mut last) = (0u64, 0u64, b'\n');
    loop {
        let buf = r.fill_buf()?;
        if buf.is_empty() {
            break;
        }
        rows += memchr_iter(b'\n', buf).count() as u64;
        bytes += buf.len() as u64;
        last = buf[buf.len() - 1];
        let len = buf.len();
        r.consume(len);
    }
    if last != b'\n' {
        return Err(truncated());
    }
    Ok((rows, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;

    #[test]
    fn escape_round_trips_every_special_byte() {
        let value = b"a\\b\tc\nd\re\0f\x08g\x1ah'i\"";
        let mut out = Vec::new();
        escape_into(value, &mut out);
        assert_eq!(out, b"a\\\\b\\tc\\nd\\re\\0f\\bg\\Zh'i\"");
        assert_eq!(unescape(&out).as_ref(), value);
    }

    #[test]
    fn unescape_borrows_plain_values_and_keeps_unknown_sequences() {
        assert!(matches!(unescape(b"plain"), Cow::Borrowed(_)));
        assert_eq!(unescape(b"\\x\\").as_ref(), b"x\\");
    }

    fn lines_of(data: &[u8], cap: usize) -> io::Result<Vec<Vec<u8>>> {
        let mut r = BufReader::with_capacity(cap, data);
        let mut out = Vec::new();
        for_each_line(&mut r, |l| {
            out.push(l.to_vec());
            Ok(())
        })?;
        Ok(out)
    }

    #[test]
    fn lines_span_buffer_boundaries() {
        let data = b"one\ttwo\nthree\n\nfour long line\n";
        for cap in [1, 2, 3, 5, 8, 64] {
            assert_eq!(
                lines_of(data, cap).unwrap(),
                vec![
                    b"one\ttwo".to_vec(),
                    b"three".to_vec(),
                    b"".to_vec(),
                    b"four long line".to_vec()
                ],
                "capacity {cap}"
            );
        }
        assert!(lines_of(b"", 4).unwrap().is_empty());
    }

    #[test]
    fn a_row_without_its_newline_is_an_error() {
        assert!(lines_of(b"a\nb", 4).is_err());
        assert!(count_lines(&mut BufReader::new(&b"a\nb"[..])).is_err());
    }

    #[test]
    fn skip_and_count() {
        let data = b"1\n22\n333\n4444\n";
        for cap in [1, 3, 64] {
            let mut r = BufReader::with_capacity(cap, &data[..]);
            skip_lines(&mut r, 2).unwrap();
            assert_eq!(count_lines(&mut r).unwrap(), (2, 9));
        }
        let mut r = BufReader::new(&data[..]);
        assert!(skip_lines(&mut r, 5).is_err());
        let mut r = BufReader::new(&data[..]);
        skip_lines(&mut r, 0).unwrap();
        assert_eq!(count_lines(&mut r).unwrap(), (4, 14));
    }
}
