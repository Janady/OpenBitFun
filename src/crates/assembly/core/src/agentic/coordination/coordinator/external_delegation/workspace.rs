//! Workspace tools for a host-admitted external turn. The caller controls tool
//! input only. The host owns the workspace, session, policy and permission UI.
use super::*;
use crate::agentic::tools::{
    file_permissions::file_permission_intents, framework::PermissionIntent,
    implementations::exec_command::owns_active_local_exec_session, registry::ToolRegistry,
    tool_context_runtime::build_tool_use_context_for_execution_context, ToolPathOperation,
    ToolPathPolicy,
};
use openbitfun_runtime_ports::{PermissionConstraintLayer, PermissionEffect, PermissionRule};
use serde_json::{json, Value};

const READ_TOOLS: &[&str] = &["LS", "Glob", "Grep", "Read"];
const MUTATING_TOOLS: &[&str] = &["Write", "Edit", "ExecCommand", "WriteStdin", "ExecControl"];

fn tool_names(readonly: bool) -> impl Iterator<Item = &'static str> {
    READ_TOOLS
        .iter()
        .chain(if readonly { &[][..] } else { MUTATING_TOOLS })
        .copied()
}

// Never publish this snapshot to plugin or MCP registration. Its tools retain
// the normal product decorators (including file snapshots).
fn builtins() -> Arc<RwLock<ToolRegistry>> {
    static BUILTINS: OnceLock<Arc<RwLock<ToolRegistry>>> = OnceLock::new();
    BUILTINS
        .get_or_init(|| Arc::new(RwLock::new(ToolRegistry::new())))
        .clone()
}

fn workspace_schema(mut schema: Value) -> Value {
    if let Some(properties) = schema["properties"].as_object_mut() {
        properties.remove("source_artifact");
        if let Some(payload) = properties.get_mut("payload") {
            payload["description"] =
                json!("+++ relative/path followed by a newline and the complete file contents.");
        }
        for key in ["file_path", "path", "workdir"] {
            if let Some(path) = properties.get_mut(key) {
                path["description"] =
                    json!("Path inside the session workspace. Use . for the root.");
            }
        }
    }
    schema
}

fn check_path(context: &ToolUseContext, path: &str) -> OpenBitFunResult<()> {
    if path.trim().is_empty()
        || path.contains("://")
        || Path::new(path)
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Err(OpenBitFunError::validation(
            "Expected a workspace path".to_string(),
        ));
    }
    let resolved = context.resolve_tool_path(path)?;
    // A dangling symlink has no canonical target yet. Treating it like a
    // missing filename would let a write create its target outside the root.
    if resolved.is_runtime_artifact()
        || Path::new(&resolved.resolved_path)
            .ancestors()
            .take_while(|path| !path.exists())
            .any(Path::is_symlink)
    {
        return Err(OpenBitFunError::validation(
            "Invalid workspace target".to_string(),
        ));
    }
    context.enforce_path_operation(ToolPathOperation::Read, &resolved)
}

fn check_workspace_call(
    name: &str,
    args: &Value,
    context: &ToolUseContext,
) -> OpenBitFunResult<Vec<PermissionIntent>> {
    let string = |key: &str| args.get(key).and_then(Value::as_str);
    let path = match name {
        "WriteStdin" | "ExecControl" => {
            let id = args["session_id"]
                .as_i64()
                .and_then(|v| i32::try_from(v).ok());
            if let (Some(port), Some(id), Some(parent)) =
                (context.terminal_port(), id, context.session_id.as_deref())
            {
                if owns_active_local_exec_session(port, id, parent) {
                    return Ok(Vec::new());
                }
            }
            return Err(OpenBitFunError::validation(
                "Expected a running command from this session".to_string(),
            ));
        }
        "Read" | "Edit" => string("file_path"),
        "Write" if args.get("source_artifact").is_none() => string("payload")
            .and_then(|v| v.lines().next())
            .and_then(|line| line.strip_prefix("+++ ")),
        "ExecCommand" => Some(string("workdir").unwrap_or(".")),
        "LS" | "Grep" | "Glob" => Some(string("path").unwrap_or(".")),
        _ => None,
    }
    .ok_or_else(|| OpenBitFunError::validation("A workspace path is required".to_string()))?;
    check_path(context, path)?;
    if name == "Glob" {
        let pattern = string("pattern").unwrap_or_default();
        if Path::new(pattern).is_absolute() || pattern.contains('\\') {
            return Err(OpenBitFunError::validation(
                "Expected a relative glob pattern".to_string(),
            ));
        }
        // Glob can move its walk root to a static prefix of the pattern.
        check_path(context, &Path::new(path).join(pattern).to_string_lossy())?;
    }
    if matches!(name, "Glob" | "Grep" | "LS") {
        return file_permission_intents("read", [path], context);
    }
    Ok(Vec::new())
}

impl ExternalDelegationTurn {
    /// The restricted built-in catalog is independent of active plugin routes.
    pub async fn workspace_tools(readonly: bool) -> OpenBitFunResult<Value> {
        let registry = builtins();
        let registry = registry.read().await;
        let mut tools = Vec::new();
        for name in tool_names(readonly) {
            let Some(tool) = registry.get_tool(name) else {
                continue;
            };
            tools.push(json!({
                "name": name,
                "description": tool.short_description(),
                "inputSchema": workspace_schema(tool.input_schema()),
            }));
        }
        Ok(Value::Array(tools))
    }

    async fn workspace_context(&self, name: &str) -> OpenBitFunResult<ToolExecutionContext> {
        // External sessions need not have a native Session object. If one is
        // resident, its workspace must agree with the host-provided scope.
        let session = self
            .coordinator
            .session_manager
            .session_workspace_binding(&self.parent);
        if session.as_ref().is_some_and(|s| {
            s.remote_connection_id.is_some()
                || s.remote_ssh_host.is_some()
                || s.workspace_path
                    .as_deref()
                    .is_some_and(|p| Path::new(p) != Path::new(&self.workspace))
        }) {
            return Err(OpenBitFunError::validation(
                "Workspace does not match the local session".to_string(),
            ));
        }
        let workspace = Some(WorkspaceBinding::new(
            session.and_then(|s| s.workspace_id),
            PathBuf::from(&self.workspace),
        ));
        let workspace_services =
            ConversationCoordinator::build_workspace_services(&workspace).await?;
        Ok(ToolExecutionContext {
            session_id: self.parent.clone(),
            dialog_turn_id: self.turn.clone(),
            round_id: uuid::Uuid::new_v4().to_string(),
            attempt_id: None,
            attempt_index: None,
            agent_type: "external".to_string(),
            workspace,
            model_client: None,
            primary_model_facts: PrimaryModelFacts::default(),
            context_vars: HashMap::new(),
            subagent_parent_info: None,
            permission_delegation: None,
            delegation_policy: DelegationPolicy::top_level(),
            deferred_tools: Vec::new(),
            loaded_deferred_tool_specs: Vec::new(),
            allowed_tools: vec![name.to_owned()],
            runtime_tool_restrictions: ToolRuntimeRestrictions {
                allowed_tool_names: BTreeSet::from([name.to_owned()]),
                path_policy: ToolPathPolicy {
                    read_roots: vec![self.workspace.clone()],
                    write_roots: vec![self.workspace.clone()],
                    edit_roots: vec![self.workspace.clone()],
                    delete_roots: vec![self.workspace.clone()],
                },
                ..Default::default()
            },
            steering_interrupt: None,
            workspace_services,
            terminal_port: self.coordinator.terminal_port(),
            remote_exec_port: None,
        })
    }

    async fn workspace_options(&self) -> OpenBitFunResult<ToolExecutionOptions> {
        let global: crate::service::config::types::GlobalConfig =
            GlobalConfigManager::get_service()
                .await?
                .get_config(None)
                .await?;
        let project = load_project_permission_config_local(Path::new(&self.workspace)).await?;
        let manager = &self.coordinator.session_manager;
        let mode = resolve_submission_permission_mode(
            manager.active_turn_permission_mode(&self.parent, &self.turn),
            manager.session_permission_mode(&self.parent),
            PermissionMode::from_config(&global.tool_permissions),
        );
        let scope = PermissionConstraintLayer::new(vec![PermissionRule::new(
            "external_directory",
            "*",
            PermissionEffect::Deny,
        )]);
        Ok(ToolExecutionOptions {
            allow_parallel: false,
            timeout_secs: global.ai.tool_execution_timeout_secs,
            permission_policy: resolve_effective_permission_policy(
                &global,
                Some(mode.mode),
                &project.rules,
                None,
                Some(&scope),
                None,
                &[],
            ),
            parent_cancellation_token: Some(self.cancellation.clone()),
            ..Default::default()
        })
    }

    pub async fn execute_workspace_tool(
        &self,
        name: &str,
        arguments: Value,
        readonly: bool,
    ) -> OpenBitFunResult<String> {
        if self.cancellation.is_cancelled() {
            return Err(OpenBitFunError::Cancelled(
                "External turn has ended".to_string(),
            ));
        }
        if !tool_names(readonly).any(|allowed| allowed == name) {
            return Err(OpenBitFunError::validation(
                "Workspace tool not allowed".to_string(),
            ));
        }
        let registry = builtins();
        let tool =
            registry.read().await.get_tool(name).ok_or_else(|| {
                OpenBitFunError::tool(format!("Workspace tool unavailable: {name}"))
            })?;
        let schema = workspace_schema(tool.input_schema());
        if !arguments
            .as_object()
            .is_some_and(|args| args.keys().all(|k| schema["properties"].get(k).is_some()))
        {
            return Err(OpenBitFunError::validation(format!(
                "Invalid arguments for {name}"
            )));
        }
        let context = self.workspace_context(name).await?;
        let call = ToolCall {
            tool_id: uuid::Uuid::new_v4().to_string(),
            tool_name: name.to_owned(),
            arguments,
            ..Default::default()
        };
        let initial = build_tool_use_context_for_execution_context(
            &context,
            Some(call.tool_id.clone()),
            None,
            self.cancellation.clone(),
            None,
        );
        check_workspace_call(name, &call.arguments, &initial)?;
        let options = self.workspace_options().await?;
        let pipeline = self
            .coordinator
            .tool_pipeline
            .with_restricted_builtins(registry, check_workspace_call);
        let result = pipeline
            .execute_tools(vec![call], context, options)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| OpenBitFunError::tool("No workspace tool result".to_string()))?
            .result;
        let output = result
            .result_for_assistant
            .unwrap_or_else(|| result.result.to_string());
        if result.is_error
            || matches!(
                result.result["category"].as_str(),
                Some("permission_denied" | "user_rejected" | "cancelled")
            )
        {
            return Err(OpenBitFunError::tool(output));
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests;
