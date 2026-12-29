//! Model selection for delegated tasks. A catalog lookup must neither send a
//! user prompt nor attach to the protocol session of an interactive agent.
use super::*;
use crate::client::{AcpSessionConfigKind, AcpSessionConfigOption, AcpSessionModelOption};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpDelegationModels {
    pub client_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_model_id: Option<String>,
    pub current_model_id: Option<String>,
    pub available_models: Vec<AcpSessionModelOption>,
    /// Older hosts reject modelId on discovery. A different model can expose
    /// levels even when the initial model has none.
    pub supports_thought_level_query: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thought_level: Option<AcpSessionConfigOption>,
}

impl AcpDelegationModels {
    /// Model discovery and effort discovery are separate tool calls. Showing
    /// the startup model's levels next to other models invites wrong choices.
    pub(in crate::client) fn tool_catalog(
        self,
        requested_model: Option<&str>,
    ) -> serde_json::Value {
        let mut result = json!({
            "default_model_id": self.default_model_id,
            "current_model_id": self.current_model_id,
        });
        if let Some(id) = requested_model {
            result["model_id"] = json!(id);
            result["thought_level"] = json!(self.thought_level);
        } else {
            result["available_models"] = json!(self.available_models);
            result["thought_level_query"] =
                json!("Repeat this lookup with model_id to get that model's effort options.");
        }
        result
    }
}

fn thought_level(options: &AcpSessionOptions) -> Option<&AcpSessionConfigOption> {
    let mut selects = options.config_options.iter().filter(|option|
        matches!(&option.kind, AcpSessionConfigKind::Select { options, .. } if !options.is_empty())
    );
    selects
        .clone()
        .find(|o| o.category.as_deref() == Some("thought_level"))
        .or_else(|| {
            selects.find(|o| {
                o.category.is_none()
                    && matches!(
                        o.id.as_str(),
                        "thought_level" | "reasoning_effort" | "effort"
                    )
            })
        })
}

impl AcpClientService {
    pub async fn set_client_default_model(
        &self,
        client_id: &str,
        model_id: Option<&str>,
    ) -> OpenBitFunResult<()> {
        if client_id.starts_with(fleet::PREFIX) {
            return Err(OpenBitFunError::validation(
                "Change the default on the device that owns this ACP client",
            ));
        }
        if model_id.is_some_and(|id| id.trim().is_empty()) {
            return Err(OpenBitFunError::validation(
                "A non-empty ACP model id or null is required",
            ));
        }
        // Patch the original JSON to preserve unknown keys and legacy settings.
        // Selection is checked against the actual project's live catalog at dispatch.
        self.config_service
            .update_config(CONFIG_PATH, |document: &mut serde_json::Value| {
                let config = parse_config_value(document.clone())?;
                let client = config.acp_clients.get(client_id).ok_or_else(|| {
                    OpenBitFunError::NotFound(format!("ACP client is not configured: {client_id}"))
                })?;
                if client.subagent.default_model_id.as_deref() == model_id {
                    return Ok(false);
                }
                *document = config_document(document.take());
                let subagent = &mut document["acpClients"][client_id]["subagent"];
                match model_id {
                    Some(id) => subagent["defaultModelId"] = json!(id),
                    None => {
                        if let Some(fields) = subagent.as_object_mut() {
                            fields.remove("defaultModelId");
                        }
                    }
                }
                Ok(true)
            })
            .await?;
        Ok(())
    }

    /// Fetch the current config at dispatch, including after a settings change
    /// while an existing ACP process is still warm.
    pub(super) async fn local_delegation_default(
        &self,
        client_id: &str,
    ) -> OpenBitFunResult<Option<String>> {
        let client = self
            .load_configs()
            .await?
            .remove(client_id)
            .filter(AcpClientConfig::can_query_delegation_models)
            .ok_or_else(|| {
                OpenBitFunError::tool(format!(
                    "ACP client '{client_id}' is not enabled for delegation"
                ))
            })?;
        Ok(client.subagent.default_model_id)
    }

    // Erase the future at the MCP boundary. Opening an ACP session can
    // itself bind the delegation service that calls this method.
    pub fn delegation_models<'a>(
        self: &'a Arc<Self>,
        client_id: &'a str,
        workspace: Option<&'a str>,
    ) -> futures::future::BoxFuture<'a, OpenBitFunResult<AcpDelegationModels>> {
        self.delegation_models_for(client_id, workspace, None)
    }

    pub fn delegation_models_for<'a>(
        self: &'a Arc<Self>,
        client_id: &'a str,
        workspace: Option<&'a str>,
        model_id: Option<&str>,
    ) -> futures::future::BoxFuture<'a, OpenBitFunResult<AcpDelegationModels>> {
        let model_id = model_id.map(str::to_owned);
        Box::pin(async move {
            let cwd = match workspace {
                Some(path) if Path::new(path).is_absolute() => path.to_owned(),
                Some(_) => {
                    return Err(OpenBitFunError::validation(
                        "An absolute local workspace path is required",
                    ))
                }
                None => {
                    tokio::fs::create_dir_all(&self.model_probe_dir).await?;
                    self.model_probe_dir.to_string_lossy().into_owned()
                }
            };
            let service = self.clone();
            let client_id = client_id.to_owned();
            // Finish cleanup even when the picker closes during initialization.
            tokio::spawn(async move {
                let id = format!("acp-models-{}", uuid::Uuid::new_v4());
                let result = tokio::time::timeout(
                    CLIENT_STARTUP_TIMEOUT,
                    service.probe_delegation_models(&client_id, cwd, &id, model_id.as_deref()),
                )
                .await;
                service.release_openbitfun_session(&id).await;
                result.map_err(|_| startup_timeout_error(&client_id, "model discovery"))?
            })
            .await
            .map_err(|err| {
                OpenBitFunError::service(format!("ACP model discovery interrupted: {err}"))
            })?
        })
    }

    async fn probe_delegation_models(
        self: &Arc<Self>,
        client_id: &str,
        cwd: String,
        id: &str,
        model_id: Option<&str>,
    ) -> OpenBitFunResult<AcpDelegationModels> {
        let fleet = client_id.starts_with(fleet::PREFIX);
        let local_default = if fleet {
            None
        } else {
            self.local_delegation_default(client_id).await?
        };
        let mut resolved = self
            .resolve_or_create_client_session(
                client_id,
                Some(cwd),
                None,
                id,
                fleet::Role::ModelDiscovery,
            )
            .await?;
        let (mut session, _, _) = self
            .prepare_prompt_session(&mut resolved, id, None, None, None)
            .await?;
        if let Some(model_id) = model_id {
            session.switch_delegated_model(model_id, None).await?;
        } else {
            drain_pending_session_metadata_updates(&mut session, false).await?;
        }
        let options = session.publish_metadata();
        let default_model_id = match &resolved.client.launch {
            StartClientConfig::Fleet(target) => target.default_model_id.get().cloned(),
            _ => local_default,
        };
        Ok(AcpDelegationModels {
            client_id: client_id.to_owned(),
            default_model_id,
            supports_thought_level_query: true,
            thought_level: thought_level(&options).cloned(),
            available_models: options.available_models,
            current_model_id: options.current_model_id,
        })
    }
}

impl AcpRemoteSession {
    pub(super) async fn switch_delegated_model(
        &mut self,
        id: &str,
        deadline: Option<tokio::time::Instant>,
    ) -> OpenBitFunResult<()> {
        drain_pending_session_metadata_updates(self, false).await?;
        let options = self.publish_metadata();
        if !options.available_models.iter().any(|m| m.id == id) {
            return Err(OpenBitFunError::tool(format!(
                "ACP model '{id}' is unavailable. Check this agent's available models before delegating."
            )));
        }
        if options.current_model_id.as_deref() == Some(id) {
            return Ok(());
        }
        let limit = tokio::time::Instant::now() + CLIENT_STARTUP_TIMEOUT;
        tokio::time::timeout_at(deadline.unwrap_or(limit).min(limit), self.select_model(id))
            .await
            .map_err(|_| {
                OpenBitFunError::OutcomeUnknown(format!(
                    "ACP did not confirm selection of model '{id}'. No task was submitted."
                ))
            })??;
        // The legacy model setter returns no options. Its notifications can
        // contain the new effort picker. Config setters return a full snapshot.
        if self.legacy_model_selected {
            drain_pending_session_metadata_updates(self, false).await?;
        }
        if self.publish_metadata().current_model_id.as_deref() != Some(id) {
            return Err(OpenBitFunError::tool(format!(
                "The ACP agent did not select model '{id}'"
            )));
        }
        Ok(())
    }

    pub(super) async fn switch_delegated_thought_level(
        &mut self,
        model_id: &str,
        level: &str,
        deadline: Option<tokio::time::Instant>,
    ) -> OpenBitFunResult<()> {
        let snapshot = self.publish_metadata();
        let Some(option) = thought_level(&snapshot).filter(|o| {
            matches!(&o.kind, AcpSessionConfigKind::Select { options, .. }
                if options.iter().any(|item| item.value == level))
        }) else {
            return Err(OpenBitFunError::tool(format!(
                "ACP model '{model_id}' does not offer thought level '{level}'. No task was submitted."
            )));
        };
        let confirms_level = |option: &AcpSessionConfigOption| matches!(&option.kind, AcpSessionConfigKind::Select { current_value, .. } if current_value == level);
        if confirms_level(option) {
            return Ok(());
        }
        let limit = tokio::time::Instant::now() + CLIENT_STARTUP_TIMEOUT;
        tokio::time::timeout_at(
            deadline.unwrap_or(limit).min(limit),
            self.apply_config_option(
                option.id.clone(),
                SessionConfigOptionValue::value_id(level.to_owned()),
            ),
        )
        .await
        .map_err(|_| {
            OpenBitFunError::OutcomeUnknown(format!(
                "ACP did not confirm thought level '{level}'. No task was submitted."
            ))
        })??;
        let updated = self.publish_metadata();
        if updated.current_model_id.as_deref() != Some(model_id)
            || !thought_level(&updated).is_some_and(confirms_level)
        {
            return Err(OpenBitFunError::tool(format!(
                "ACP did not confirm model '{model_id}' with thought level '{level}'. No task was submitted."
            )));
        }
        Ok(())
    }

    /// The protocol lock spans selection and submission. No other prompt can
    /// change the model between checking it and sending the task.
    pub(super) async fn run_string_prompt(
        &mut self,
        prompt: String,
        stop: watch::Receiver<()>,
        deadline: Option<tokio::time::Instant>,
        selection: Option<&AcpModelSelection>,
    ) -> OpenBitFunResult<String> {
        if let Some(selection) = selection {
            self.switch_delegated_model(&selection.model_id, deadline)
                .await?;
            if let Some(level) = &selection.thought_level {
                self.switch_delegated_thought_level(&selection.model_id, level, deadline)
                    .await?;
            }
        }
        if stop.has_changed().unwrap_or(true) {
            return Err(OpenBitFunError::cancelled(
                "ACP prompt cancelled before submission",
            ));
        }
        if deadline.is_some_and(|end| tokio::time::Instant::now() >= end) {
            return Err(OpenBitFunError::tool(
                "ACP prompt timed out before submission",
            ));
        }
        let active = self
            .active
            .as_ref()
            .ok_or_else(|| OpenBitFunError::service("ACP session was not initialized"))?;
        let mut turn = AcpPrompt::start(active, prompt, None, deadline, stop);
        read_turn_to_string(self, &mut turn).await
    }
}

/// Scheduled children can be aborted while waiting for model selection or
/// permission. Retire their temporary connections even on task cancellation.
pub(super) struct DelegatedSessionGuard {
    service: Arc<AcpClientService>,
    pub(super) id: String,
}

impl DelegatedSessionGuard {
    pub(super) fn new(service: &Arc<AcpClientService>, id: String) -> Self {
        Self {
            service: service.clone(),
            id,
        }
    }

    fn release(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        if self.id.is_empty() {
            return None;
        }
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let id = std::mem::take(&mut self.id);
        let service = self.service.clone();
        Some(runtime.spawn(async move {
            service.release_openbitfun_session(&id).await;
            service.forget_session_recovery(&id);
        }))
    }

    pub(super) async fn close(mut self) {
        // The runtime keeps releasing the session if the waiter is aborted.
        if let Some(release) = self.release() {
            if let Err(error) = release.await {
                warn!("ACP delegation cleanup interrupted: {error}");
            }
        }
    }
}

impl Drop for DelegatedSessionGuard {
    fn drop(&mut self) {
        drop(self.release());
    }
}
