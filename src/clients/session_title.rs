use anyhow::{Context, ensure};
use std::io::BufReader;
use std::path::PathBuf;
use std::time::Duration;
use uuid::Uuid;

use crate::clients::{agent_runner::AgentRunner, backend::Backend, provider_edge::TurnRequest};

use crate::clients::termination::{self, IntendedLimits, TurnEvidence};
use crate::config::{
    DataDir, ResolvedModelConfig,
    session_jsonl::SessionHeader,
    session_metadata::{self, TitleLease, TitleSource},
    settings::LoadedSettings,
};
use crate::types::{ConversationItem, Role, Usage};

/// A saved generated title plus the provider usage that produced it.
#[derive(Debug, Clone)]
pub struct GeneratedTitle {
    pub title: String,
    pub usage: Vec<Usage>,
}

pub struct Job {
    config: ResolvedModelConfig,
    path: PathBuf,
    id: Uuid,
}

pub(super) struct Pending(tokio::task::JoinHandle<()>);

impl Drop for Pending {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Job {
    pub fn prepare(
        settings: &LoadedSettings,
        current: &ResolvedModelConfig,
        new_session: bool,
        data: &DataDir,
        id: Uuid,
    ) -> Option<Self> {
        if settings.sessions.generate_titles != Some(true) || !new_session {
            return None;
        }
        if is_subagent_session(data, id) {
            return None;
        }
        let config = match settings.sessions.title_model.as_deref() {
            None => current.clone(),
            Some(name) => resolve(settings, name).ok()?,
        };
        Some(Self::new(config, data, id))
    }

    pub fn new(config: ResolvedModelConfig, data: &DataDir, id: Uuid) -> Self {
        Self {
            config,
            path: data.session_path(id),
            id,
        }
    }

    pub(super) fn start(self, item: &ConversationItem) -> Option<Pending> {
        let ConversationItem::Message { content, .. } = item else {
            return None;
        };
        let prompt: String = content.chars().take(2000).collect();
        let lease = match self.acquire_lease(&prompt, true) {
            Ok(lease) => lease,
            Err(error) => {
                tracing::debug!(%error, "Session title unavailable");
                return None;
            },
        };
        Some(Pending(tokio::spawn(async move {
            if self.generate_locked(prompt, lease).await.is_err() {
                tracing::debug!("Session title unavailable");
            }
        })))
    }

    pub async fn generate(self, prompt: String) -> anyhow::Result<GeneratedTitle> {
        let lease = self.acquire_lease(&prompt, true)?;
        self.generate_locked(prompt, lease).await
    }

    pub async fn generate_if_untitled(self, prompt: String) -> anyhow::Result<GeneratedTitle> {
        let lease = self.acquire_lease(&prompt, false)?;
        self.generate_locked(prompt, lease).await
    }

    fn acquire_lease(&self, prompt: &str, allow_generated: bool) -> anyhow::Result<TitleLease> {
        ensure!(!prompt.trim().is_empty(), "Session has no text prompt");
        let title_source = session_metadata::read(&self.path, self.id).map(|m| m.title_source);
        ensure!(
            title_source != Some(TitleSource::Manual),
            "Session has a manual title"
        );
        ensure!(
            allow_generated || title_source != Some(TitleSource::Generated),
            "Session already has a generated title"
        );
        let lease = session_metadata::lock_title_job(&self.path)?;
        if !allow_generated {
            ensure!(
                !session_metadata::read(&self.path, self.id)
                    .is_some_and(|m| m.title_source == TitleSource::Generated),
                "Session already has a generated title"
            );
        }
        Ok(lease)
    }

    async fn generate_locked(
        mut self,
        prompt: String,
        _lease: TitleLease,
    ) -> anyhow::Result<GeneratedTitle> {
        let model = &mut self.config.model_config;
        model.max_output_tokens = Some(model.max_output_tokens.unwrap_or(256).min(256));
        let runner = AgentRunner::new(Backend::from_api_type(model.api_type), &self.config);
        let history = [
            message(
                Role::System,
                include_str!("../prompts/session-title.txt").to_owned(),
            ),
            message(Role::User, prompt),
        ];
        let request = TurnRequest::new(
            &self.config,
            &history,
            &[],
            None,
            None,
            self.config.model_config.stream,
        );
        let mut state = runner.new_attempt_state(Uuid::new_v4(), Uuid::new_v4(), 1, None);
        let mut usage = Vec::new();
        let turn = tokio::time::timeout(
            Duration::from_secs(15),
            runner.complete_turn(
                &request,
                &mut state,
                None,
                |_| {},
                |s| usage.push(s.usage.usage),
                None,
            ),
        )
        .await??;
        let verdict = termination::classify(
            IntendedLimits {
                output_cap: self.config.model_config.max_output_tokens,
                context_window: self.config.model_config.context_window,
            },
            TurnEvidence::Response {
                termination: turn.termination.as_ref(),
                usage: turn.usage,
            },
        );
        ensure!(
            verdict.accepts_complete_output(),
            "Incomplete title response"
        );
        let title = turn
            .items
            .iter()
            .find_map(|item| match item {
                ConversationItem::Message {
                    role: Role::Assistant,
                    content,
                    ..
                } => Some(content.trim()),
                _ => None,
            })
            .context("No title in provider response")?;
        let title = title.to_owned();
        session_metadata::save(
            &self.path,
            self.id,
            &title,
            TitleSource::Generated,
            usage.clone(),
        )?;
        Ok(GeneratedTitle { title, usage })
    }
}

fn is_subagent_session(data: &DataDir, id: Uuid) -> bool {
    let Ok(file) = session_metadata::open_regular(&data.session_path(id)) else {
        return false;
    };
    let mut reader = BufReader::new(file);
    SessionHeader::read(&mut reader).is_ok_and(|header| header.lineage.is_child())
}

pub fn resolve(settings: &LoadedSettings, name: &str) -> anyhow::Result<ResolvedModelConfig> {
    let definition = settings
        .models
        .get(name)
        .with_context(|| format!("Unknown title model '{name}'"))?;
    Ok(ResolvedModelConfig::resolve(definition.to_model_config())?
        .with_proxy(settings.proxy.clone()))
}

const fn message(role: Role, content: String) -> ConversationItem {
    ConversationItem::Message {
        role,
        content,
        id: None,
        status: None,
        timestamp: None,
        images: Vec::new(),
    }
}
