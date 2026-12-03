//! Provider streaming callbacks shared by the API backends.
//!
//! The sink receives normalized text deltas while an SSE body is decoded. It
//! never persists them; the completed provider turn remains the durable unit.

/// Receives normalized text deltas from one provider attempt.
///
/// Both backend parsers decode their wire format before calling the sink, so
/// the callback sees assistant text rather than raw SSE fields.
pub(super) trait ProviderStreamSink: Send {
    /// Emit one assistant text delta for the provider output item `id`.
    ///
    /// # Errors
    ///
    /// Returns an error when the downstream stream sink fails, including a
    /// closed stdout consumer.
    fn text_delta(&mut self, id: Option<&str>, delta: &str) -> anyhow::Result<()>;

    /// Retract the current partial message after a failed or discarded attempt.
    ///
    /// Implementations must make this a no-op when no delta was emitted.
    ///
    /// # Errors
    ///
    /// Returns an error when the downstream stream sink fails.
    fn abort(&mut self) -> anyhow::Result<()>;
}
