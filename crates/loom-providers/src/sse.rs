/// Incremental decoder for Server-Sent Events.
///
/// The decoder is tolerant of arbitrary byte-chunk boundaries, including
/// splits inside a line or inside a multibyte UTF-8 sequence. It only emits
/// the `data` payloads (multiple `data:` lines within one event are joined
/// with `\n`); `event:`, `id:`, `retry:` and comment lines are ignored.
pub struct SseDecoder {
    buffer: Vec<u8>,
    data_lines: Vec<Vec<u8>>,
}

impl Default for SseDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl SseDecoder {
    pub fn new() -> Self {
        Self {
            buffer: Vec::new(),
            data_lines: Vec::new(),
        }
    }

    /// Feed raw bytes; returns complete event `data` payloads.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();
        self.scan_lines(false, &mut events);
        events
    }

    /// Flush at EOF: if the buffer holds a final event without a trailing
    /// blank line, return it.
    pub fn finish(&mut self) -> Vec<String> {
        let mut events = Vec::new();
        self.scan_lines(true, &mut events);
        if !self.buffer.is_empty() {
            let remaining = std::mem::take(&mut self.buffer);
            self.process_line(&remaining, &mut events);
        }
        if !self.data_lines.is_empty() {
            self.flush_event(&mut events);
        }
        events
    }

    /// Consume complete lines terminated by CR, LF, or CRLF. A trailing CR at
    /// a chunk boundary is left buffered until the next byte arrives (or EOF)
    /// so a CRLF split across chunks is not mistaken for two line endings.
    fn scan_lines(&mut self, eof: bool, events: &mut Vec<String>) {
        let mut start = 0;
        loop {
            let Some(rel) = self.buffer[start..]
                .iter()
                .position(|&b| b == b'\n' || b == b'\r')
            else {
                break;
            };
            let line_end = start + rel;
            let terminator = self.buffer[line_end];
            let next_start = if terminator == b'\r' {
                if line_end + 1 >= self.buffer.len() {
                    if !eof {
                        break;
                    }
                    line_end + 1
                } else if self.buffer[line_end + 1] == b'\n' {
                    line_end + 2
                } else {
                    line_end + 1
                }
            } else {
                line_end + 1
            };
            let line = self.buffer[start..line_end].to_vec();
            self.process_line(&line, events);
            start = next_start;
        }
        if start > 0 {
            self.buffer.drain(..start);
        }
    }

    fn process_line(&mut self, line: &[u8], events: &mut Vec<String>) {
        if line.is_empty() {
            if !self.data_lines.is_empty() {
                self.flush_event(events);
            }
            return;
        }
        if let Some(payload) = line.strip_prefix(b"data:") {
            let payload = payload.strip_prefix(b" ").unwrap_or(payload);
            self.data_lines.push(payload.to_vec());
        }
        // Other fields (`event:`, `id:`, `retry:`) and comments (`:`) are ignored.
    }

    fn flush_event(&mut self, events: &mut Vec<String>) {
        let mut bytes = Vec::new();
        for (i, line) in self.data_lines.iter().enumerate() {
            if i > 0 {
                bytes.push(b'\n');
            }
            bytes.extend_from_slice(line);
        }
        self.data_lines.clear();
        events.push(String::from_utf8_lossy(&bytes).into_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::SseDecoder;

    #[test]
    fn decodes_chunk_split_mid_line() {
        let mut decoder = SseDecoder::new();
        assert!(decoder.push(b"data: hel").is_empty());
        assert_eq!(decoder.push(b"lo\n\n"), vec!["hello".to_string()]);
    }

    #[test]
    fn joins_multiline_data_and_ignores_other_fields() {
        let mut decoder = SseDecoder::new();
        let body =
            "event: message\r\nid: 1\r\n: comment\r\ndata: one\r\ndata: two\r\n\r\ndata: three\n\n";
        assert_eq!(
            decoder.push(body.as_bytes()),
            vec!["one\ntwo".to_string(), "three".to_string()]
        );
    }

    #[test]
    fn handles_crlf_split_across_chunks() {
        let mut decoder = SseDecoder::new();
        assert!(decoder.push(b"data: x\r").is_empty());
        assert!(decoder.push(b"\n\r").is_empty());
        assert_eq!(decoder.push(b"\n"), vec!["x".to_string()]);
    }

    #[test]
    fn decodes_bare_cr_line_terminators() {
        let mut decoder = SseDecoder::new();
        // A trailing CR stays buffered until the next chunk disambiguates it
        // from CRLF, so the final event flushes at EOF.
        assert_eq!(decoder.push(b"data: a\r\rdata: b\r"), vec!["a".to_string()]);
        assert_eq!(decoder.finish(), vec!["b".to_string()]);
        let mut trailing = SseDecoder::new();
        assert!(trailing.push(b"data: tail\r").is_empty());
        assert_eq!(trailing.finish(), vec!["tail".to_string()]);
    }

    #[test]
    fn handles_multibyte_utf8_split_across_chunks() {
        let mut decoder = SseDecoder::new();
        let payload = "data: 你好世界\n\n".as_bytes();
        // Split every single byte to exercise inside-character boundaries.
        let mut events = Vec::new();
        for chunk in payload.chunks(1) {
            events.extend(decoder.push(chunk));
        }
        assert_eq!(events, vec!["你好世界".to_string()]);
    }

    #[test]
    fn finish_returns_trailing_event_without_blank_line() {
        let mut decoder = SseDecoder::new();
        assert!(decoder.push(b"data: tail\n").is_empty());
        assert_eq!(decoder.finish(), vec!["tail".to_string()]);
    }

    #[test]
    fn finish_handles_partial_line() {
        let mut decoder = SseDecoder::new();
        assert!(decoder.push(b"data: partial").is_empty());
        assert_eq!(decoder.finish(), vec!["partial".to_string()]);
        assert!(decoder.finish().is_empty());
    }

    #[test]
    fn emits_multiple_events_from_one_chunk() {
        let mut decoder = SseDecoder::new();
        let body = "data: a\n\ndata: b\n\n";
        assert_eq!(decoder.push(body.as_bytes()), vec!["a", "b"]);
    }
}
