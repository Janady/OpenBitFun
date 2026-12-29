//! Shared desktop and CLI requests for ACP delegation model discovery and settings.
use openbitfun_core::service::workspace::{WorkspaceInfo, WorkspaceKind, WorkspaceService};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GetAcpDelegationModelsRequest {
    pub client_id: String,
    /// Omitted only when discovering models from device settings.
    pub workspace_id: Option<String>,
    /// Probe the options this model actually exposes after switching.
    pub model_id: Option<String>,
}

impl GetAcpDelegationModelsRequest {
    pub async fn workspace_path(
        &self,
        service: &WorkspaceService,
    ) -> Result<Option<String>, String> {
        let Some(id) = self.workspace_id.as_deref() else {
            return Ok(None);
        };
        let workspace = service
            .require_workspace(id)
            .await
            .map_err(|e| e.to_string())?;
        delegation_root(workspace).map(Some)
    }
}

fn delegation_root(workspace: WorkspaceInfo) -> Result<String, String> {
    if workspace.workspace_kind == WorkspaceKind::Remote {
        return Err("ACP delegation is unavailable in SSH and container workspaces.".into());
    }
    if !workspace.root_path.is_absolute() {
        return Err("ACP delegation requires an absolute workspace path.".into());
    }
    workspace
        .root_path
        .into_os_string()
        .into_string()
        .map_err(|_| "The ACP workspace path is not valid UTF-8.".into())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetAcpClientDefaultModelRequest {
    pub client_id: String,
    /// Require the field even though its value may be null to clear the default.
    #[serde(deserialize_with = "Option::<String>::deserialize")]
    pub model_id: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json};

    #[test]
    fn clearing_a_default_requires_an_explicit_null() {
        let parse = from_value::<SetAcpClientDefaultModelRequest>;
        assert!(parse(json!({"clientId":"demo"})).is_err());
        assert!(parse(json!({"clientId":"demo","modelId":false})).is_err());
        assert!(parse(json!({"clientId":"demo","modelId":null}))
            .unwrap()
            .model_id
            .is_none());
        let set = parse(json!({"clientId":"demo","modelId":"vendor/model"})).unwrap();
        assert_eq!(set.model_id.as_deref(), Some("vendor/model"));
    }

    #[tokio::test]
    async fn discovery_uses_only_the_owners_local_workspace() {
        let root = tempfile::tempdir().unwrap();
        let service = WorkspaceService::new_isolated_for_tests(root.path().join("user")).await;
        let parse = from_value::<GetAcpDelegationModelsRequest>;
        assert!(parse(json!({"clientId":"demo","workspacePath":"/caller/path"})).is_err());
        let mut request = parse(json!({"clientId":"demo"})).unwrap();
        assert_eq!(request.workspace_path(&service).await.unwrap(), None);
        for id in ["", "unknown"] {
            request.workspace_id = Some(id.into());
            assert!(request.workspace_path(&service).await.is_err());
        }

        let project = root.path().join("project");
        tokio::fs::create_dir(&project).await.unwrap();
        let mut workspace = service
            .register_local_workspace_record(project)
            .await
            .unwrap();
        request.workspace_id = Some(workspace.id.clone());
        assert_eq!(
            request.workspace_path(&service).await.unwrap().as_deref(),
            workspace.root_path.to_str()
        );
        workspace.workspace_kind = WorkspaceKind::Remote;
        assert!(delegation_root(workspace.clone()).is_err());
        workspace.workspace_kind = WorkspaceKind::Normal;
        workspace.root_path = "relative".into();
        assert!(delegation_root(workspace).is_err());
    }
}
