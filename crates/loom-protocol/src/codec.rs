use std::io;

use thiserror::Error;

/// Default maximum frame payload size (4 MiB), applied before the line
/// terminator is stripped. A larger line is a protocol violation and the
/// connection is closed.
pub const DEFAULT_MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum FrameError {
    #[error("frame exceeds maximum size of {limit} bytes")]
    TooLarge { limit: usize },
    #[error("i/o error: {0}")]
    Io(#[from] io::Error),
    #[error("frame is not valid UTF-8")]
    InvalidUtf8,
}

/// Strips one trailing LF and then one optional CR so CRLF input is accepted
/// without treating CR as part of the payload.
pub fn strip_line_ending(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

/// True when a line carries nothing but optional line ending and ASCII
/// whitespace; the transport skips such lines.
pub fn is_blank(line: &[u8]) -> bool {
    strip_line_ending(line)
        .iter()
        .all(|byte| byte.is_ascii_whitespace())
}

/// Validates a complete frame's bytes as UTF-8 and returns the payload without
/// its line ending.
pub fn parse_frame_bytes(bytes: &[u8]) -> Result<&str, FrameError> {
    let content = strip_line_ending(bytes);
    std::str::from_utf8(content).map_err(|_| FrameError::InvalidUtf8)
}

#[cfg(feature = "io")]
fn finish_frame(
    line: &mut Vec<u8>,
    limit: usize,
    at_newline: bool,
) -> Result<Option<Vec<u8>>, FrameError> {
    if at_newline && line.last() == Some(&b'\r') {
        line.pop();
    }
    if line.len() > limit {
        return Err(FrameError::TooLarge { limit });
    }
    if is_blank(line) {
        return Ok(None);
    }
    Ok(Some(std::mem::take(line)))
}

/// Reads one LF-delimited frame from an async buffered reader, skipping blank
/// lines. Returns `Ok(None)` on clean EOF. The accumulator is bounded by
/// `limit + 1` bytes (the extra byte allows a trailing CR), so an oversize
/// line fails with [`FrameError::TooLarge`] before it is fully buffered.
#[cfg(feature = "io")]
pub async fn read_frame<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    limit: usize,
) -> Result<Option<Vec<u8>>, FrameError> {
    use tokio::io::AsyncBufReadExt as _;

    let mut line = Vec::new();
    loop {
        let mut done = false;
        let consume;
        {
            let available = reader.fill_buf().await.map_err(FrameError::Io)?;
            if available.is_empty() {
                // EOF: deliver a trailing unterminated frame, or None if the
                // buffer is empty or whitespace-only.
                if line.is_empty() {
                    return Ok(None);
                }
                return finish_frame(&mut line, limit, false);
            }
            match available.iter().position(|&byte| byte == b'\n') {
                Some(position) => {
                    line.extend_from_slice(&available[..position]);
                    consume = position + 1;
                    done = true;
                }
                None => {
                    line.extend_from_slice(available);
                    consume = available.len();
                }
            }
        }
        reader.consume(consume);
        if done {
            return match finish_frame(&mut line, limit, true)? {
                Some(frame) => Ok(Some(frame)),
                None => {
                    line.clear();
                    continue;
                }
            };
        }
        if line.len() > limit.saturating_add(1) {
            return Err(FrameError::TooLarge { limit });
        }
    }
}

/// Writes one JSON line followed by a single LF and flushes the writer.
#[cfg(feature = "io")]
pub async fn write_frame<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    line: &str,
) -> io::Result<()> {
    use tokio::io::AsyncWriteExt as _;

    writer.write_all(line.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_lf_and_crlf_only() {
        assert_eq!(strip_line_ending(b"abc\n"), b"abc");
        assert_eq!(strip_line_ending(b"abc\r\n"), b"abc");
        assert_eq!(strip_line_ending(b"abc"), b"abc");
        assert_eq!(strip_line_ending(b"abc\n\n"), b"abc\n");
        assert_eq!(strip_line_ending(b""), b"");
    }

    #[test]
    fn blank_detection() {
        assert!(is_blank(b""));
        assert!(is_blank(b"\n"));
        assert!(is_blank(b"\r\n"));
        assert!(is_blank(b"   \t \r\n"));
        assert!(!is_blank(b" {}\n"));
        assert!(!is_blank(b"{}"));
    }

    #[test]
    fn utf8_validation() {
        assert_eq!(parse_frame_bytes(b"{\"a\":1}\r\n").unwrap(), "{\"a\":1}");
        assert!(matches!(
            parse_frame_bytes(&[0xff, 0xfe, b'\n']),
            Err(FrameError::InvalidUtf8)
        ));
        // U+2028 is not a frame delimiter and must survive intact.
        let line = "\"a\u{2028}b\"".as_bytes();
        assert_eq!(parse_frame_bytes(line).unwrap(), "\"a\u{2028}b\"");
    }
}

#[cfg(all(test, feature = "io"))]
mod io_tests {
    use super::*;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn reads_frames_and_skips_blank_lines() {
        let input = b"\n\r\n  \n{\"a\":1}\r\n{\"b\":2}\n\n{\"c\":3}";
        let mut reader = BufReader::new(&input[..]);
        assert_eq!(
            read_frame(&mut reader, 64).await.unwrap().unwrap(),
            b"{\"a\":1}"
        );
        assert_eq!(
            read_frame(&mut reader, 64).await.unwrap().unwrap(),
            b"{\"b\":2}"
        );
        assert_eq!(
            read_frame(&mut reader, 64).await.unwrap().unwrap(),
            b"{\"c\":3}"
        );
        assert_eq!(read_frame(&mut reader, 64).await.unwrap(), None);
    }

    #[tokio::test]
    async fn handles_split_reads_and_preserves_u2028() {
        let payload = "{\"s\":\"line\u{2028}sep\\ninside\"}";
        let mut bytes = payload.as_bytes().to_vec();
        bytes.push(b'\n');
        let mut reader = BufReader::with_capacity(3, &bytes[..]);
        let frame = read_frame(&mut reader, 128).await.unwrap().unwrap();
        assert_eq!(frame, payload.as_bytes());
    }

    #[tokio::test]
    async fn size_limit_is_exact_and_bounded() {
        let mut input = vec![b'x'; 5];
        input.push(b'\n');
        let mut reader = BufReader::new(&input[..]);
        assert_eq!(read_frame(&mut reader, 5).await.unwrap().unwrap().len(), 5);

        // A trailing CR is not counted against the payload budget.
        let mut crlf = vec![b'x'; 5];
        crlf.extend_from_slice(b"\r\n");
        let mut reader = BufReader::new(&crlf[..]);
        assert_eq!(read_frame(&mut reader, 5).await.unwrap().unwrap().len(), 5);

        let mut too_big = vec![b'x'; 6];
        too_big.push(b'\n');
        let mut reader = BufReader::new(&too_big[..]);
        assert!(matches!(
            read_frame(&mut reader, 5).await,
            Err(FrameError::TooLarge { limit: 5 })
        ));
    }

    #[tokio::test]
    async fn oversize_line_fails_without_buffering_whole_line() {
        let mut input = vec![b'a'; 512 * 1024];
        input.push(b'\n');
        let mut reader = BufReader::with_capacity(64, &input[..]);
        assert!(matches!(
            read_frame(&mut reader, 16).await,
            Err(FrameError::TooLarge { limit: 16 })
        ));
        let remaining = reader.into_inner().len();
        assert!(
            remaining > input.len() - 1024,
            "read_frame buffered too much before failing: {remaining} bytes left"
        );
    }

    #[tokio::test]
    async fn write_frame_appends_lf() {
        let mut out = Vec::new();
        write_frame(&mut out, "{\"a\":1}").await.unwrap();
        assert_eq!(out, b"{\"a\":1}\n");
    }
}
