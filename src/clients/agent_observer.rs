use std::sync::Arc;

use crate::types::{ConversationItem, ReplaySafety, SessionRecord, StreamRecord};

type StreamingCallback = Arc<dyn Fn(&str) -> anyhow::Result<()> + Send + Sync>;
type PersistCallback = Box<dyn FnMut(&SessionRecord) -> anyhow::Result<()> + Send + Sync>;
type ProgressCallback = Box<dyn Fn(&str) + Send + Sync>;

/// A cloneable handle to the live stream-json callback.
///
/// Provider parsing holds this handle while the observer itself remains
/// available for usage settlement. Transient records use it without entering
/// the persistence fan-out.
#[derive(Clone)]
pub(super) struct StreamSink {
    callback: StreamingCallback,
}

impl StreamSink {
    /// Serialize and emit one live stream record.
    ///
    /// # Errors
    ///
    /// Returns a serialization or downstream sink error.
    pub(super) fn emit(&self, record: &StreamRecord) -> anyhow::Result<()> {
        let json = serde_json::to_string(record)?;
        (self.callback)(&json)
    }
}

/// Shared check that a durable writer can still persist a record.
///
/// The runner calls this before every provider attempt, including retries and
/// every summary batch, so a terminal append failure stops spending immediately.
pub(super) type HealthCallback = Arc<dyn Fn() -> anyhow::Result<()> + Send + Sync>;

#[derive(Default)]
pub(super) struct AgentObserver {
    streaming: Option<StreamingCallback>,
    persist: Option<PersistCallback>,
    progress: Option<ProgressCallback>,
    health: Option<HealthCallback>,
}

impl AgentObserver {
    pub(super) fn set_fallible_streaming_json(
        &mut self,
        callback: impl Fn(&str) -> anyhow::Result<()> + Send + Sync + 'static,
    ) {
        self.streaming = Some(Arc::new(callback));
    }

    pub(super) fn set_persist_callback(
        &mut self,
        callback: impl FnMut(&SessionRecord) -> anyhow::Result<()> + Send + Sync + 'static,
    ) {
        self.persist = Some(Box::new(callback));
    }

    pub(super) fn set_progress(&mut self, callback: impl Fn(&str) + Send + Sync + 'static) {
        self.progress = Some(Box::new(callback));
    }

    pub(super) fn set_health_callback(
        &mut self,
        callback: impl Fn() -> anyhow::Result<()> + Send + Sync + 'static,
    ) {
        self.health = Some(Arc::new(callback));
    }

    pub(super) fn health_callback(&self) -> Option<HealthCallback> {
        self.health.clone()
    }

    pub(super) fn streaming_sink(&self) -> Option<StreamSink> {
        self.streaming.as_ref().map(|callback| StreamSink {
            callback: Arc::clone(callback),
        })
    }

    pub(super) fn ensure_healthy(&self) -> anyhow::Result<()> {
        if let Some(callback) = &self.health {
            callback()?;
        }
        Ok(())
    }

    pub(super) fn report_progress(&self, message: &str) {
        if let Some(callback) = &self.progress {
            callback(message);
        }
    }

    /// Whether any sink consumes a conversation item.
    pub(super) const fn is_active(&self) -> bool {
        self.streaming.is_some() || self.persist.is_some()
    }

    pub(super) fn stream_record(&mut self, record: StreamRecord) -> anyhow::Result<()> {
        self.stream_record_with_status(record).1
    }

    /// Persist and stream a record, reporting whether a sink recorded it.
    ///
    /// `stream_record` drops the status. The task boundary needs it because a
    /// stream failure after a successful append must still close the durable
    /// task with a terminal record.
    pub(super) fn stream_record_with_status(
        &mut self,
        record: StreamRecord,
    ) -> (bool, anyhow::Result<()>) {
        if !self.is_active() {
            return (true, Ok(()));
        }
        let stream_json = self.streaming.as_ref().and_then(|_| {
            serde_json::to_string(&record)
                .inspect_err(|e| tracing::warn!("Stream serialization failed: {e}"))
                .ok()
        });
        let session_record = SessionRecord::from(record);
        let recorded = if let Some(ref mut callback) = self.persist {
            match callback(&session_record) {
                Ok(()) => true,
                Err(error) => return (false, Err(error)),
            }
        } else {
            false
        };
        let result = self.emit_stream_record(stream_json);
        (recorded || result.is_ok(), result)
    }

    fn emit_stream_record(&self, stream_json: Option<String>) -> anyhow::Result<()> {
        if let Some(ref callback) = self.streaming
            && let Some(json) = stream_json
        {
            callback(&json)?;
        }
        Ok(())
    }

    /// Stream an audit record whose persistence is owned by another path.
    ///
    /// Usage settlement writes its session record separately and has always
    /// treated a persistence failure as a warning rather than a failed task.
    /// Streaming the same record keeps that behavior: a serialization or sink
    /// error is logged and never changes the provider-attempt outcome.
    pub(super) fn stream_audit_record(&self, record: &StreamRecord) {
        let stream_json = self.streaming.as_ref().and_then(|_| {
            serde_json::to_string(record)
                .inspect_err(
                    |error| tracing::warn!(target: "cake", %error, "Stream serialization failed"),
                )
                .ok()
        });
        if let Err(error) = self.emit_stream_record(stream_json) {
            tracing::warn!(target: "cake", %error, "Failed to stream per-attempt usage");
        }
    }

    pub(super) fn persist_record(&mut self, record: &SessionRecord) -> anyhow::Result<()> {
        if let Some(ref mut callback) = self.persist {
            callback(record)?;
        }
        Ok(())
    }

    pub(super) fn stream_item(&mut self, item: &ConversationItem) -> anyhow::Result<()> {
        self.stream_record(StreamRecord::from_conversation_item(item))
    }

    pub(super) fn stream_item_with_replay(
        &mut self,
        item: &ConversationItem,
        replay: Option<ReplaySafety>,
    ) -> anyhow::Result<()> {
        self.stream_record(StreamRecord::from_conversation_item_with_replay(
            item, replay,
        ))
    }
}
