//! Settings manage this host's configurations. Mentions only expose runnable
//! delegation targets, including those published by other account devices.
use super::*;
use openbitfun_core::agentic::session_policy::SessionModeSource;

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GetAcpClientsRequest {
    pub for_delegation: bool,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum AcpClientListing {
    Configured(Vec<AcpClientInfo>),
    Delegation(Vec<AcpDelegate>),
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpDelegate {
    id: String,
    name: String,
    enabled: bool,
    tool_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    device_name: Option<String>,
    show_device: bool,
    supports_model_selection: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_model_id: Option<String>,
}

pub(super) struct CatalogAgent {
    pub source: SessionModeSource,
    pub subagent: bool,
    pub default_model_id: Option<String>,
}

impl AcpClientService {
    pub async fn client_listing(
        self: &Arc<Self>,
        request: GetAcpClientsRequest,
    ) -> OpenBitFunResult<AcpClientListing> {
        if !request.for_delegation {
            return self.list_clients().await.map(AcpClientListing::Configured);
        }
        let agents = self.catalog_agents().await?;
        let mut names = HashMap::new();
        let mut delegates = Vec::new();
        for agent in agents {
            let row = agent.source;
            if !agent.subagent || row.availability.as_deref() != Some("ready") {
                continue;
            }
            let Some(id) = row.client_id else { continue };
            let fleet = row.status_hint.as_deref() == Some("fleet_acp");
            if !fleet && id.starts_with(fleet::PREFIX) {
                continue;
            }
            *names.entry(row.name.clone()).or_insert(0) += 1;
            delegates.push(AcpDelegate {
                tool_name: if fleet {
                    openbitfun_agent_tools::FLEET_ACP_TOOL_NAME.into()
                } else {
                    AcpAgentTool::tool_name_for(&id)
                },
                id,
                name: row.name,
                enabled: true,
                status: row.status_hint.filter(|s| s == "running"),
                device_name: fleet.then_some(row.description),
                show_device: false,
                supports_model_selection: true,
                default_model_id: agent.default_model_id,
            });
        }
        for delegate in &mut delegates {
            delegate.show_device = names[&delegate.name] > 1;
        }
        Ok(AcpClientListing::Delegation(delegates))
    }

    pub(in crate::client) async fn delegation_targets(
        self: &Arc<Self>,
    ) -> OpenBitFunResult<serde_json::Value> {
        let AcpClientListing::Delegation(rows) = self
            .client_listing(GetAcpClientsRequest {
                for_delegation: true,
            })
            .await?
        else {
            return Err(OpenBitFunError::service(
                "ACP delegation catalog unavailable",
            ));
        };
        let agents = rows
            .into_iter()
            .map(|row| {
                json!({
                    "client":row.id, "name":row.name, "tool":row.tool_name,
                    "device_name":row.device_name, "default_model_id":row.default_model_id
                })
            })
            .collect::<Vec<_>>();
        Ok(json!({"agents":agents}))
    }

    pub(super) async fn catalog_agents(self: &Arc<Self>) -> OpenBitFunResult<Vec<CatalogAgent>> {
        let (local, peers) = tokio::join!(self.local_mode_sources(), self.fleet_mode_sources());
        let mut agents = match local {
            Ok(local) => local,
            Err(error) if peers.is_empty() => return Err(error),
            Err(error) => {
                warn!("Local ACP catalog unavailable: {error}");
                Vec::new()
            }
        };
        agents.extend(peers);
        Ok(agents)
    }
}
