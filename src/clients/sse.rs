//! Incremental Server-Sent Events decoding for provider responses.
//!
//! Provider streams can split an SSE line across arbitrary transport chunks.
//! [`SseDecoder`] buffers partial lines for LF, CRLF, and CR line endings and
//! dispatches complete `data` payloads as they arrive, preserving multi-byte
//! UTF-8 text inside a line.

/// Whether a response advertises an SSE body.
pub(super) fn is_event_stream_response(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media_type| media_type.trim().eq_ignore_ascii_case("text/event-stream"))
}

/// Incremental decoder for the provider subset of the SSE framing rules.
///
/// It recognizes `data:` fields, joins multi-line payloads with `\n`, ignores
/// comments and event names, and dispatches a payload at a blank line or at
/// end of stream.
#[derive(Default)]
pub(super) struct SseDecoder {
    pending: Vec<u8>,
    data: Vec<String>,
    skip_lf: bool,
}

impl SseDecoder {
    /// Feed one transport chunk into the decoder.
    ///
    /// # Errors
    ///
    /// Returns an error from `on_event`.
    pub(super) fn push(
        &mut self,
        chunk: &[u8],
        on_event: &mut impl FnMut(&str) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let mut line = std::mem::take(&mut self.pending);
        let mut start = 0;
        for (index, &byte) in chunk.iter().enumerate() {
            if std::mem::take(&mut self.skip_lf) && byte == b'\n' {
                start = index + 1;
                continue;
            }
            if matches!(byte, b'\r' | b'\n') {
                line.extend_from_slice(&chunk[start..index]);
                self.process_line(&line, on_event)?;
                line.clear();
                self.skip_lf = byte == b'\r';
                start = index + 1;
            }
        }
        line.extend_from_slice(&chunk[start..]);
        self.pending = line;
        Ok(())
    }

    /// Flush a final unterminated line and any pending payload.
    ///
    /// # Errors
    ///
    /// Returns an error from `on_event`.
    pub(super) fn finish(
        &mut self,
        on_event: &mut impl FnMut(&str) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        if !self.pending.is_empty() {
            let line = std::mem::take(&mut self.pending);
            self.process_line(&line, on_event)?;
        }
        self.dispatch(on_event)
    }

    fn process_line(
        &mut self,
        line: &[u8],
        on_event: &mut impl FnMut(&str) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        if line.is_empty() {
            return self.dispatch(on_event);
        }
        let Some(value) = line.strip_prefix(b"data:") else {
            return Ok(());
        };
        let value = value.strip_prefix(b" ").unwrap_or(value);
        self.data.push(String::from_utf8_lossy(value).into_owned());
        Ok(())
    }

    fn dispatch(
        &mut self,
        on_event: &mut impl FnMut(&str) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        if self.data.is_empty() {
            return Ok(());
        }
        let event = self.data.join("\n");
        self.data.clear();
        on_event(&event)
    }
}
