//! Incremental SSE line parser and readable JSON stream formatter for live progress modals.
//!
//! Neither type alters the raw model response returned to callers: `SseParser` extracts `data:`
//! frames safely across arbitrary TCP chunk boundaries, and `JsonStreamFormatter` turns streamed
//! JSON-schema tokens (such as tailored résumé fields) into readable indented text on the fly.

/// Incremental Server-Sent Events parser that safely buffers partial lines and multi-byte UTF-8
/// sequences split across HTTP chunks.
#[derive(Default)]
pub(crate) struct SseParser {
    buf: Vec<u8>,
}

impl SseParser {
    /// Feed raw HTTP bytes and return any complete `data:` payloads found so far.
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let mut line = self.buf.drain(..=pos).collect::<Vec<u8>>();
            if line.ends_with(b"\n") {
                line.pop();
            }
            if line.ends_with(b"\r") {
                line.pop();
            }
            if let Some(payload) = parse_data_line(&line) {
                out.push(payload);
            }
        }
        out
    }

    /// Flush any trailing unterminated line at EOF.
    pub(crate) fn finish(&mut self) -> Vec<String> {
        if self.buf.is_empty() {
            return Vec::new();
        }
        let mut line = std::mem::take(&mut self.buf);
        if line.ends_with(b"\r") {
            line.pop();
        }
        parse_data_line(&line).into_iter().collect()
    }
}

fn parse_data_line(line: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(line);
    let payload = text.strip_prefix("data:")?;
    let trimmed = payload.strip_prefix(' ').unwrap_or(payload).trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Container {
    Object { expect_key: bool },
    Array { first: bool },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StringState {
    Outside,
    Inside { is_key: bool },
    Escape { is_key: bool },
    Unicode { is_key: bool, count: u8, acc: u16 },
}

/// Formats streamed JSON tokens incrementally into readable key/value prose for live display.
pub(crate) struct JsonStreamFormatter {
    stack: Vec<Container>,
    string: StringState,
    at_line_start: bool,
    pending_key_colon: bool,
}

impl Default for JsonStreamFormatter {
    fn default() -> Self {
        Self {
            stack: Vec::new(),
            string: StringState::Outside,
            at_line_start: true,
            pending_key_colon: false,
        }
    }
}

impl JsonStreamFormatter {
    /// Feed the next JSON text delta and return human-readable display text to append to the modal.
    pub(crate) fn push(&mut self, chunk: &str) -> String {
        let mut out = String::with_capacity(chunk.len());
        for ch in chunk.chars() {
            self.step(ch, &mut out);
        }
        out
    }

    fn indent_level(&self) -> usize {
        self.stack.len().saturating_sub(1).min(4)
    }

    fn push_newline(&mut self, out: &mut String) {
        if !self.at_line_start {
            out.push('\n');
            self.at_line_start = true;
        }
    }

    fn ensure_indent(&mut self, out: &mut String) {
        if self.at_line_start {
            for _ in 0..self.indent_level() {
                out.push_str("  ");
            }
            self.at_line_start = false;
        }
    }

    fn step(&mut self, ch: char, out: &mut String) {
        match self.string {
            StringState::Inside { is_key } => {
                if ch == '"' {
                    self.string = StringState::Outside;
                    if is_key {
                        self.pending_key_colon = true;
                    }
                } else if ch == '\\' {
                    self.string = StringState::Escape { is_key };
                } else {
                    self.emit_str_char(ch, is_key, out);
                }
                return;
            }
            StringState::Escape { is_key } => {
                match ch {
                    'n' => {
                        self.push_newline(out);
                        self.ensure_indent(out);
                    }
                    't' => out.push_str("  "),
                    'r' => {}
                    'u' => {
                        self.string = StringState::Unicode {
                            is_key,
                            count: 0,
                            acc: 0,
                        };
                        return;
                    }
                    other => self.emit_str_char(other, is_key, out),
                }
                self.string = StringState::Inside { is_key };
                return;
            }
            StringState::Unicode { is_key, count, acc } => {
                if let Some(digit) = ch.to_digit(16) {
                    let next_acc = (acc << 4) | (digit as u16);
                    if count == 3 {
                        if let Some(decoded) = char::from_u32(u32::from(next_acc)) {
                            self.emit_str_char(decoded, is_key, out);
                        }
                        self.string = StringState::Inside { is_key };
                    } else {
                        self.string = StringState::Unicode {
                            is_key,
                            count: count + 1,
                            acc: next_acc,
                        };
                    }
                } else {
                    self.string = StringState::Inside { is_key };
                }
                return;
            }
            StringState::Outside => {}
        }

        match ch {
            '{' => {
                if let Some(Container::Array { first }) = self.stack.last_mut() {
                    let was_first = *first;
                    *first = false;
                    if !was_first {
                        self.push_newline(out);
                    }
                    self.push_newline(out);
                } else if self.pending_key_colon {
                    self.pending_key_colon = false;
                    self.push_newline(out);
                }
                self.stack.push(Container::Object { expect_key: true });
            }
            '}' => {
                self.stack.pop();
                self.pending_key_colon = false;
                self.push_newline(out);
            }
            '[' => {
                if self.pending_key_colon {
                    self.pending_key_colon = false;
                    self.push_newline(out);
                }
                self.stack.push(Container::Array { first: true });
            }
            ']' => {
                self.stack.pop();
                self.push_newline(out);
            }
            ':' => {
                if let Some(Container::Object { expect_key }) = self.stack.last_mut() {
                    *expect_key = false;
                }
                if self.pending_key_colon {
                    out.push_str(": ");
                    self.at_line_start = false;
                }
            }
            ',' => {
                self.pending_key_colon = false;
                if let Some(Container::Object { expect_key }) = self.stack.last_mut() {
                    *expect_key = true;
                }
                self.push_newline(out);
            }
            '"' => {
                let is_key = matches!(self.stack.last(), Some(Container::Object { expect_key: true }));
                if is_key {
                    self.push_newline(out);
                    self.ensure_indent(out);
                } else if let Some(Container::Array { first }) = self.stack.last_mut() {
                    let was_first = *first;
                    *first = false;
                    if !was_first {
                        self.push_newline(out);
                    }
                    self.ensure_indent(out);
                    out.push_str("• ");
                    self.at_line_start = false;
                } else {
                    self.pending_key_colon = false;
                    self.ensure_indent(out);
                }
                self.string = StringState::Inside { is_key };
            }
            c if c.is_whitespace() => {}
            other => {
                self.pending_key_colon = false;
                if let Some(Container::Array { first }) = self.stack.last_mut()
                    && self.at_line_start
                {
                    *first = false;
                    self.ensure_indent(out);
                    out.push_str("• ");
                    self.at_line_start = false;
                } else {
                    self.ensure_indent(out);
                }
                out.push(other);
                self.at_line_start = false;
            }
        }
    }

    fn emit_str_char(&mut self, ch: char, is_key: bool, out: &mut String) {
        if is_key && ch == '_' {
            out.push(' ');
        } else {
            out.push(ch);
        }
        self.at_line_start = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_parser_reassembles_split_lines_and_utf8() {
        let mut parser = SseParser::default();
        assert!(parser.feed(b"event: message\r\nda").is_empty());
        let first = parser.feed("ta: {\"delta\":\"r\u{00e9}".as_bytes());
        assert!(first.is_empty());
        let second = parser.feed(b"sum\xc3\xa9\"}\r\n\r\ndata: [DONE]\n");
        assert_eq!(second, vec!["{\"delta\":\"résumé\"}", "[DONE]"]);
        assert!(parser.finish().is_empty());
    }

    #[test]
    fn json_stream_formatter_makes_structured_resume_readable() {
        let mut fmt = JsonStreamFormatter::default();
        let raw = r#"{"written_language":"English","employer_needs":"Fast Rust backends","resume":{"headline":"Senior Engineer","skills":["Rust","SQLite"]}}"#;
        let mut rendered = String::new();
        // Feed 3 bytes at a time to exercise incremental chunk boundaries.
        for chunk in raw.as_bytes().chunks(3) {
            rendered.push_str(&fmt.push(std::str::from_utf8(chunk).unwrap()));
        }
        assert!(rendered.contains("written language: English"));
        assert!(rendered.contains("employer needs: Fast Rust backends"));
        assert!(rendered.contains("headline: Senior Engineer"));
        assert!(rendered.contains("• Rust"));
        assert!(rendered.contains("• SQLite"));
    }
}
