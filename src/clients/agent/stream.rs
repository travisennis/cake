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
    ids: Vec<Option<String>>,
}

impl MessageDeltaSink {
    pub(super) const fn new(sink: StreamSink, task_id: String) -> Self {
        Self {
            sink,
            task_id,
            ids: Vec::new(),
        }
    }
}

impl ProviderStreamSink for MessageDeltaSink {
    fn text_delta(&mut self, id: Option<&str>, delta: &str) -> anyhow::Result<()> {
        if delta.is_empty() {
            return Ok(());
        }
        let id = id.map(str::to_owned);
        if !self.ids.contains(&id) {
            self.ids.push(id.clone());
        }
        self.sink
            .emit(&StreamRecord::MessageDelta(MessageDeltaData {
                task_id: self.task_id.clone(),
                delta: delta.to_string(),
                id,
                timestamp: Timestamp::now(),
            }))
    }

    fn abort(&mut self) -> anyhow::Result<()> {
        let ids = std::mem::take(&mut self.ids);
        let timestamp = Timestamp::now();
        for id in ids {
            self.sink
                .emit(&StreamRecord::MessageAborted(MessageAbortedData {
                    task_id: self.task_id.clone(),
                    id,
                    timestamp,
                }))?;
        }
        Ok(())
    }
}

impl MessageDeltaSink {
    pub(super) fn take_ids(&mut self) -> Vec<Option<String>> {
        std::mem::take(&mut self.ids)
    }
}
