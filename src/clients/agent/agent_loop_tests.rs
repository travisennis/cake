use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::clients::Agent;
use crate::clients::agent::invocation::TurnMode;
use crate::clients::tools::{
    SandboxPolicy, ToolContext, ToolError, ToolResult, default_tool_registry, test_tool_entry,
};
use crate::config::model::{ApiType, ModelConfig, ResolvedModelConfig};
use crate::types::{ConversationItem, Role, SessionRecord};

const CONTROLLED_TOOL: &str = "Controlled";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn test_config() -> ResolvedModelConfig {
    ResolvedModelConfig {
        model_config: ModelConfig {
            model: "test/model".to_string(),
            api_type: ApiType::ChatCompletions,
            stream: true,
            base_url: "http://offline.invalid".to_string(),
            api_key_env: "CAKE_TEST_UNUSED_KEY".to_string(),
            provider: None,
            provider_headers: None,
            temperature: None,
            top_p: None,
            top_k: None,
            max_output_tokens: None,
            context_window: None,
            reasoning_effort: None,
            reasoning_summary: None,
            reasoning_max_tokens: None,
            providers: Vec::new(),
            supports_images: false,
        },
        api_key: String::new(),
        proxy: None,
    }
}

struct BatchFixture {
    _temp: tempfile::TempDir,
    agent: Agent,
    control: BatchControl,
    persisted: Arc<Mutex<Vec<SessionRecord>>>,
}

struct BatchControl {
    started: mpsc::UnboundedReceiver<String>,
    finished: mpsc::UnboundedReceiver<String>,
    releases: HashMap<String, oneshot::Sender<String>>,
    dispatches: Arc<Mutex<HashMap<String, usize>>>,
}

impl BatchControl {
    fn drain(receiver: &mut mpsc::UnboundedReceiver<String>) -> Vec<String> {
        let mut ids = Vec::new();
        while let Ok(id) = receiver.try_recv() {
            ids.push(id);
        }
        ids.sort();
        ids
    }

    fn drain_started(&mut self) -> Vec<String> {
        Self::drain(&mut self.started)
    }

    fn drain_finished(&mut self) -> Vec<String> {
        Self::drain(&mut self.finished)
    }

    fn release(&mut self, call_id: &str, output: &str) -> anyhow::Result<()> {
        let sender = self
            .releases
            .remove(call_id)
            .ok_or_else(|| anyhow::anyhow!("no release sender for {call_id}"))?;
        sender
            .send(output.to_string())
            .map_err(|error| anyhow::anyhow!("release receiver closed for {call_id}: {error}"))
    }

    fn dispatch_counts(&self) -> HashMap<String, usize> {
        lock(&self.dispatches).clone()
    }
}

impl BatchFixture {
    fn new(call_ids: &[&str]) -> anyhow::Result<Self> {
        let temp = tempfile::tempdir()?;
        let mut receivers = HashMap::new();
        let mut releases = HashMap::new();
        for call_id in call_ids {
            let (sender, receiver) = oneshot::channel();
            receivers.insert((*call_id).to_string(), receiver);
            releases.insert((*call_id).to_string(), sender);
        }
        let receivers = Arc::new(Mutex::new(receivers));
        let dispatches = Arc::new(Mutex::new(HashMap::new()));
        let (started_sender, started) = mpsc::unbounded_channel();
        let (finished_sender, finished) = mpsc::unbounded_channel();

        let tool_dispatches = Arc::clone(&dispatches);
        let entry = test_tool_entry(CONTROLLED_TOOL, move |_context, scope, _arguments| {
            let call_id = scope.tool_call_id().to_string();
            {
                let mut counts = lock(&tool_dispatches);
                *counts.entry(call_id.clone()).or_insert(0) += 1;
            }
            let receiver = lock(&receivers).remove(&call_id);
            let started_sender = started_sender.clone();
            let finished_sender = finished_sender.clone();
            async move {
                started_sender.send(call_id.clone()).map_err(|error| {
                    ToolError::new(format!("started signal receiver closed: {error}"))
                })?;
                let receiver = receiver
                    .ok_or_else(|| ToolError::new(format!("unexpected dispatch for {call_id}")))?;
                let output = receiver.await.map_err(|error| {
                    ToolError::new(format!("release sender closed for {call_id}: {error}"))
                })?;
                finished_sender.send(call_id).map_err(|error| {
                    ToolError::new(format!("finished signal receiver closed: {error}"))
                })?;
                Ok(ToolResult {
                    output,
                    images: Vec::new(),
                    compensation_events: Vec::new(),
                    permission_denials: Vec::new(),
                })
            }
        });

        let mut tools = default_tool_registry();
        tools.retain_enabled_tools(&[]);
        tools.push_entry(entry);

        let persisted = Arc::new(Mutex::new(Vec::new()));
        let persisted_writer = Arc::clone(&persisted);
        let mut agent = Agent::new(
            test_config(),
            &[(Role::System, "test system prompt".to_string())],
        )
        .with_session_id(Uuid::from_u128(258))
        .with_task_id(Uuid::from_u128(259))
        .with_tool_context(Arc::new(ToolContext::new(
            temp.path().to_path_buf(),
            &[],
            &[],
            &[],
            SandboxPolicy::ReadOnly,
        )))
        .with_persist_callback(move |record| {
            lock(&persisted_writer).push(record.clone());
            Ok(())
        });
        agent.tools = tools;

        Ok(Self {
            _temp: temp,
            agent,
            control: BatchControl {
                started,
                finished,
                releases,
                dispatches,
            },
            persisted,
        })
    }

    fn seed_calls(&mut self, call_ids: &[&str]) -> anyhow::Result<Vec<(String, String, String)>> {
        let items = call_ids
            .iter()
            .map(|call_id| ConversationItem::FunctionCall {
                id: format!("item-{call_id}"),
                call_id: (*call_id).to_string(),
                name: CONTROLLED_TOOL.to_string(),
                arguments: "{}".to_string(),
                timestamp: None,
            })
            .collect();
        self.agent.process_completed_turn(items, TurnMode::Normal)
    }
}

fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

fn sorted(ids: &[&str]) -> Vec<String> {
    let mut sorted: Vec<String> = ids.iter().map(|id| (*id).to_string()).collect();
    sorted.sort();
    sorted
}

fn history_outputs(history: &[ConversationItem]) -> Vec<(String, String)> {
    history
        .iter()
        .filter_map(|item| match item {
            ConversationItem::FunctionCallOutput {
                call_id, output, ..
            } => Some((call_id.clone(), output.to_string())),
            ConversationItem::Message { .. }
            | ConversationItem::FunctionCall { .. }
            | ConversationItem::Reasoning { .. } => None,
        })
        .collect()
}

fn persisted_outputs(records: &Arc<Mutex<Vec<SessionRecord>>>) -> Vec<(String, String)> {
    lock(records)
        .iter()
        .filter_map(|record| match record {
            SessionRecord::FunctionCallOutput(data) => {
                Some((data.call_id.clone(), data.output.clone()))
            },
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn tool_batch_records_one_result_per_dispatch_in_issue_order() -> anyhow::Result<()> {
    let issue_order = ["call-a", "call-b", "call-c"];
    let mut fixture = BatchFixture::new(&issue_order)?;
    let calls = fixture.seed_calls(&issue_order)?;
    {
        let mut turn = std::pin::pin!(fixture.agent.execute_tool_turn(calls, 0));
        assert!(
            poll_once(turn.as_mut()).is_pending(),
            "tool turn completed before any tool was released"
        );
        assert_eq!(
            fixture.control.drain_started(),
            sorted(&issue_order),
            "tool batch did not dispatch every issued call"
        );

        fixture.control.release("call-c", "result-c")?;
        assert!(
            poll_once(turn.as_mut()).is_pending(),
            "tool turn completed before all results were available"
        );
        fixture.control.release("call-a", "result-a")?;
        assert!(
            poll_once(turn.as_mut()).is_pending(),
            "tool turn completed before all results were available"
        );
        fixture.control.release("call-b", "result-b")?;
        match poll_once(turn.as_mut()) {
            Poll::Ready(Ok(())) => {},
            Poll::Ready(Err(error)) => anyhow::bail!("tool turn failed: {error}"),
            Poll::Pending => anyhow::bail!("tool turn remained pending after every tool finished"),
        }
    }

    let expected = vec![
        ("call-a".to_string(), "result-a".to_string()),
        ("call-b".to_string(), "result-b".to_string()),
        ("call-c".to_string(), "result-c".to_string()),
    ];
    assert_eq!(
        history_outputs(fixture.agent.conversation.history()),
        expected,
        "conversation outputs did not pair each call in issue order"
    );
    assert_eq!(
        persisted_outputs(&fixture.persisted),
        expected,
        "persisted outputs did not pair each call in issue order"
    );
    let counts = fixture.control.dispatch_counts();
    assert_eq!(counts.len(), issue_order.len());
    assert!(
        issue_order
            .iter()
            .all(|call_id| counts.get(*call_id) == Some(&1)),
        "a tool call was not dispatched exactly once: {counts:?}"
    );
    Ok(())
}

#[tokio::test]
async fn interrupted_tool_batch_repairs_each_open_call_once_in_issue_order() -> anyhow::Result<()> {
    let issue_order = ["call-a", "call-b", "call-c"];
    let mut fixture = BatchFixture::new(&issue_order)?;
    let calls = fixture.seed_calls(&issue_order)?;
    {
        let mut turn = std::pin::pin!(fixture.agent.execute_tool_turn(calls, 0));
        assert!(
            poll_once(turn.as_mut()).is_pending(),
            "tool turn completed before any tool was released"
        );
        assert_eq!(
            fixture.control.drain_started(),
            sorted(&issue_order),
            "tool batch did not dispatch every issued call"
        );
        fixture.control.release("call-b", "finished-b")?;
        assert!(
            poll_once(turn.as_mut()).is_pending(),
            "tool turn completed while two tools were still pending"
        );
        assert_eq!(
            fixture.control.drain_finished(),
            vec!["call-b".to_string()],
            "the released tool did not finish before interruption"
        );
    }

    assert!(
        history_outputs(fixture.agent.conversation.history()).is_empty(),
        "an interrupted batch recorded a result before commitment"
    );
    assert!(
        persisted_outputs(&fixture.persisted).is_empty(),
        "an interrupted batch persisted a result before commitment"
    );

    fixture.agent.repair_unfinished_tool_calls()?;
    let repaired = history_outputs(fixture.agent.conversation.history());
    let repaired_ids: Vec<&str> = repaired
        .iter()
        .map(|(call_id, _)| call_id.as_str())
        .collect();
    assert_eq!(
        repaired_ids, issue_order,
        "repairs did not pair every open call once in issue order"
    );
    let persisted = persisted_outputs(&fixture.persisted);
    let persisted_ids: Vec<&str> = persisted
        .iter()
        .map(|(call_id, _)| call_id.as_str())
        .collect();
    assert_eq!(persisted_ids, issue_order);
    let counts = fixture.control.dispatch_counts();
    assert_eq!(counts.len(), issue_order.len());
    assert!(
        issue_order
            .iter()
            .all(|call_id| counts.get(*call_id) == Some(&1)),
        "repairing an interrupted batch reran a tool: {counts:?}"
    );
    assert!(
        fixture.control.drain_started().is_empty(),
        "repairing an interrupted batch dispatched a tool again"
    );

    let history_len = fixture.agent.conversation.history().len();
    let record_len = lock(&fixture.persisted).len();
    fixture.agent.repair_unfinished_tool_calls()?;
    assert_eq!(
        fixture.agent.conversation.history().len(),
        history_len,
        "repeated repair appended duplicate conversation outputs"
    );
    assert_eq!(
        lock(&fixture.persisted).len(),
        record_len,
        "repeated repair persisted duplicate outputs"
    );
    Ok(())
}
