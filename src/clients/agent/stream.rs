use crate::clients::agent_observer::StreamSink;
use crate::clients::provider_stream::ProviderStreamSink;
use crate::types::{MessageAbortedData, MessageDeltaData, StreamRecord, Timestamp};

/// Live stream-json projection of one provider turn's text deltas.
///
/// The sink is transient by construction: [`StreamSink::emit`] bypasses the
/// observer's persistence fan-out, so a provider delta can never create a
/// session record. The completed assistant message continues through the
/// ordinary durable path.
pub(super) struct MessageDeltaSink {
    sink: StreamSink,
    task_id: String,
    id: Option<String>,
    emitted: bool,
}

impl MessageDeltaSink {
    pub(super) const fn new(sink: StreamSink, task_id: String) -> Self {
        Self {
            sink,
            task_id,
            id: None,
            emitted: false,
        }
    }
}

impl ProviderStreamSink for MessageDeltaSink {
    fn text_delta(&mut self, id: Option<&str>, delta: &str) -> anyhow::Result<()> {
        if delta.is_empty() {
            return Ok(());
        }
        if self.id.as_deref() != id {
            self.id = id.map(str::to_owned);
        }
        self.emitted = true;
        self.sink
            .emit(&StreamRecord::MessageDelta(MessageDeltaData {
                task_id: self.task_id.clone(),
                delta: delta.to_string(),
                id: self.id.clone(),
                timestamp: Timestamp::now(),
            }))
    }

    fn abort(&mut self) -> anyhow::Result<()> {
        if !self.emitted {
            return Ok(());
        }
        self.emitted = false;
        self.sink
            .emit(&StreamRecord::MessageAborted(MessageAbortedData {
                task_id: self.task_id.clone(),
                id: self.id.take(),
                timestamp: Timestamp::now(),
            }))
    }
}
