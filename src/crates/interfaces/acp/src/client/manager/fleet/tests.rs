use super::*;
use openbitfun_core::service::config::ConfigManagerSettings;

const CLIENT: &str = "fleet:laptop/demo";

#[test]
fn legacy_http_messages_need_no_stdio_fields() {
    let mut opened = json!(Opened {
        token: "link".into(),
        permission_mode: Default::default(),
        readonly: false,
        workspace_stdio: true,
        workspace_extension: Some(true),
        supports_set_mode: true,
    });
    assert_eq!(
        opened.as_object_mut().unwrap().remove("workspaceStdio"),
        Some(json!(true))
    );
    assert_eq!(
        opened.as_object_mut().unwrap().remove("supportsSetMode"),
        Some(json!(true))
    );
    assert_eq!(
        opened.as_object_mut().unwrap().remove("workspaceExtension"),
        Some(json!(true))
    );
    let legacy_opened = serde_json::from_value::<Opened>(opened).unwrap();
    assert!(legacy_opened.workspace_extension.is_none());
    assert!(!legacy_opened.workspace_stdio);
    assert!(!legacy_opened.supports_set_mode);
    let legacy = json!({
        "op":"write", "token":"link", "seq":1,
        "frame":{"jsonrpc":"2.0","id":1,"method":"session/new","params":{}}
    });
    let parsed: Request = serde_json::from_value(legacy.clone()).unwrap();
    assert!(matches!(parsed, Request::Write { stdio: false, .. }));
    // The previous release rejects even a false-valued unknown field.
    assert_eq!(json!(parsed), legacy);
}

#[test]
fn workspace_follows_the_session_host_and_connection() {
    let key = workspace_key("desktop", "session");
    assert_eq!(key, workspace_key("desktop", "session"));
    assert_ne!(key, workspace_key("other", "session"));
    assert_ne!(key, workspace_key("desktop", "other"));
    assert_ne!(key, workspace_key("desktops", "ession"));
}

async fn service(root: &Path, clients: Value) -> OpenBitFunResult<Arc<AcpClientService>> {
    let paths = Arc::new(PathManager::with_user_root_for_tests(root.to_owned()));
    let config = ConfigService::with_settings(ConfigManagerSettings {
        path_manager: Some(paths.clone()),
        ..Default::default()
    })
    .await?;
    config
        .set_config(CONFIG_PATH, json!({"acpClients":clients}))
        .await?;
    let service = AcpClientService::new(Arc::new(config), paths)?;
    *service.local_requirement_probes.write().await = Some(vec![]);
    Ok(service)
}

struct Pair {
    owner: Arc<AcpClientService>,
    online: AtomicBool,
    requests: std::sync::Mutex<Vec<Value>>,
    close: tokio::sync::Notify,
    waiting: tokio::sync::Notify,
}

impl FleetAcpPeers for Pair {
    fn self_device_id(&self) -> Option<String> {
        Some("session-host".into())
    }

    fn devices(&self) -> Vec<FleetAcpDevice> {
        vec![FleetAcpDevice {
            id: "laptop".into(),
            name: "Office".into(),
            online: self.online.load(Ordering::Relaxed),
        }]
    }

    fn call<'a>(
        &'a self,
        device_id: &'a str,
        args: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
        Box::pin(async move {
            assert_eq!(device_id, "laptop");
            let request = args["request"].clone();
            let first = {
                let mut calls = self.requests.lock().unwrap();
                let first = !calls.contains(&request);
                calls.push(request.clone());
                first
            };
            let result = self.owner.handle_fleet_acp(args).await?;
            // Lose the first initialize receipt in each direction. The
            // handshake must still complete with the original process.
            if first
                && (request["seq"] == 1
                    || (request["op"] == "read" && request["after"] == 0)
                    || request["op"] == "workspaceReply")
            {
                return Err("Test link lost a reply".into());
            }
            if request.pointer("/frame/params/prompt/0/text") == Some(&json!("wait")) {
                self.waiting.notify_one();
            }
            if request["op"] == "close" {
                self.close.notify_one();
            }
            Ok(result)
        })
    }
}

async fn paired(root: &Path, demo: Value) -> OpenBitFunResult<(Arc<AcpClientService>, Arc<Pair>)> {
    let service_host = service(
        &root.join("host"),
        json!({
            "demo":{"command":"local-only", "name":"Demo"}
        }),
    )
    .await?;
    let owner = service(
        &root.join("peer"),
        json!({
            "demo":demo,
            "disabled":{"command":"secret", "enabled":false},
            "fleet:other/id":{"command":"nested"}
        }),
    )
    .await?;
    Ok(connect_pair(service_host, owner))
}

fn connect_pair(
    service_host: Arc<AcpClientService>,
    owner: Arc<AcpClientService>,
) -> (Arc<AcpClientService>, Arc<Pair>) {
    let pair = Arc::new(Pair {
        owner,
        online: AtomicBool::new(true),
        requests: Default::default(),
        close: Default::default(),
        waiting: Default::default(),
    });
    service_host.set_fleet_peers(pair.clone());
    (service_host, pair)
}

#[tokio::test]
async fn catalog_is_passive_redacted_and_fails_closed() -> OpenBitFunResult<()> {
    let temp = tempfile::tempdir()?;
    let (host, pair) = paired(
        temp.path(),
        json!({
            "name":"Demo", "command":"private-command", "args":["secret"], "env":{"KEY":"secret"}
        }),
    )
    .await?;
    let rows = host.mode_catalog_sources(None).await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].id, "acp:demo");
    assert_eq!(rows[1].id, format!("acp:{CLIENT}"));
    assert_eq!(rows[1].name, "Demo · Office");
    assert_eq!(rows[1].status_hint.as_deref(), Some("fleet_acp"));
    assert!(rows[1].description.is_empty());
    let catalog = pair
        .owner
        .handle_fleet_acp(json!({"request":{"op":"catalog"}}))
        .await
        .unwrap();
    assert_eq!(catalog, json!([{"id":"demo", "name":"Demo"}]));
    let record = host
        .create_flow_session_record(temp.path(), "workspace", "/private", CLIENT, None)
        .await?;
    assert!(!record.session_id.contains([':', '/', '\\']));
    let saved = host
        .session_persistence
        .manager
        .load_session_metadata(temp.path(), &record.session_id)
        .await?
        .unwrap();
    assert_eq!(saved.agent_type, format!("acp:{CLIENT}"));
    assert_eq!(saved.custom_metadata.unwrap()["acpClientId"], CLIENT);
    let options = host
        .observe_session_options(
            CLIENT,
            &record.session_id,
            Some("/private"),
            Some(temp.path()),
        )
        .await?;
    assert!(options.agent_disconnected);
    assert!(host.mode_catalog_sources(Some("ssh")).await.is_empty());
    assert!(host
        .start_client_for_session(CLIENT, "s", Some("/private"), Some("ssh"))
        .await
        .is_err());
    pair.online.store(false, Ordering::Relaxed);
    assert_eq!(host.mode_catalog_sources(None).await.len(), 1);
    let error = host
        .start_client_for_session(CLIENT, "s", None, None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("offline"));
    for id in [
        "fleet:",
        "fleet:laptop/",
        "fleet:/demo",
        "fleet:laptop/fleet:x/demo",
        "fleet:missing/demo",
    ] {
        assert!(host.fleet_target(id).is_err());
    }
    assert_eq!(
        *pair.requests.lock().unwrap(),
        vec![json!({"op":"catalog"})]
    );
    assert!(host.clients.is_empty());
    Ok(())
}

// An actual stdio agent with a model picker and a permission round trip.
// No provider, account, Node or second physical device is required.
#[cfg(unix)]
#[tokio::test]
async fn peer_agent_streams_with_its_own_model_cwd_and_permission_policy() -> OpenBitFunResult<()> {
    let script = r#"
while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -E 's/.*"id":([^,}]+).*/\1/')
    case "$line" in
        *'"method":"initialize"'*) result='{"protocolVersion":1,"agentCapabilities":{"mcpCapabilities":{"http":true}}}' ;;
        *'"method":"session/new"'*)
            case "$line" in *'"cwd":"'"$PWD"'"'*) ;; *) exit 22;; esac
            case "$line" in *'"name":"openbitfun_workspace"'*) ;; *) exit 25;; esac
            result='{"sessionId":"remote","models":{"currentModelId":"a","availableModels":[{"modelId":"a","name":"A"},{"modelId":"b","name":"B"}]},"modes":{"currentModeId":"ask","availableModes":[{"id":"ask","name":"Ask"},{"id":"plan","name":"Plan"}]}}' ;;
        *'"method":"session/set_model"'*'"modelId":"b"'*) model=b; result='{}' ;;
        *'"method":"session/set_mode"'*'"modeId":"plan"'*) mode=plan; result='{}' ;;
        *'"method":"session/prompt"'*'"text":"wait"'*) prompt_id=$id; continue ;;
        *'"method":"session/cancel"'*) id=$prompt_id; result='{"stopReason":"cancelled"}' ;;
        *'"method":"session/prompt"'*)
            prompt_id=$id
            printf '%s\n' '{"jsonrpc":"2.0","id":99,"method":"session/request_permission","params":{"sessionId":"remote","toolCall":{"toolCallId":"t","title":"Action"},"options":[{"optionId":"no","kind":"reject_once","name":"Reject"}]}}'
            continue ;;
        *'"optionId":"no"'*)
            [ "$model" = b ] || exit 23
            [ "$mode" = plan ] || exit 26
            id=$prompt_id
            printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"remote","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"remote model B"}}}}'
            result='{"stopReason":"end_turn"}' ;;
        *) exit 24 ;;
    esac
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#;
    let temp = tempfile::tempdir()?;
    let (host, pair) = paired(
        temp.path(),
        json!({
            "command":"/bin/sh","args":["-c",script],"permissionMode":"reject_once"
        }),
    )
    .await?;
    let cwd = Some("/session-host/private".to_owned());
    let session = "acp_test";
    let options = host
        .get_session_options(CLIENT, cwd.clone(), None, None, session.into())
        .await?;
    assert_eq!(options.current_model_id.as_deref(), Some("a"));
    assert_eq!(options.available_models.len(), 2);
    let running = pair
        .owner
        .list_clients()
        .await?
        .into_iter()
        .find(|c| c.id == "demo")
        .unwrap();
    assert_eq!(running.session_count, 1);
    assert_eq!(running.status, AcpClientStatus::Running);
    let options = host
        .set_session_model(
            SetAcpSessionModelRequest {
                client_id: CLIENT.into(),
                session_id: session.into(),
                model_id: "b".into(),
                workspace_path: cwd.clone(),
                workspace_id: None,
                remote_connection_id: None,
                remote_ssh_host: None,
            },
            None,
        )
        .await?;
    assert_eq!(options.current_model_id.as_deref(), Some("b"));
    let mode = &options.config_options[0];
    assert_eq!(mode.category.as_deref(), Some("mode"));
    let options = host
        .set_session_config_option(
            SetAcpSessionConfigOptionRequest {
                client_id: CLIENT.into(),
                session_id: session.into(),
                workspace_id: None,
                workspace_path: cwd.clone(),
                remote_connection_id: None,
                remote_ssh_host: None,
                config_id: mode.id.clone(),
                value: AcpSessionConfigValue::Select {
                    value: "plan".into(),
                },
            },
            None,
        )
        .await?;
    assert_eq!(json!(options.config_options[0])["currentValue"], "plan");
    assert_eq!(options.current_model_id.as_deref(), Some("b"));
    let text = host
        .prompt_agent(
            CLIENT,
            "test".into(),
            cwd.clone(),
            None,
            session.into(),
            None,
            Some(5),
        )
        .await?;
    assert_eq!(text, "remote model B");
    let (prompt, cancelled) = tokio::join!(
        host.prompt_agent(
            CLIENT,
            "wait".into(),
            cwd.clone(),
            None,
            session.into(),
            None,
            Some(5)
        ),
        async {
            tokio::time::timeout(Duration::from_secs(3), pair.waiting.notified())
                .await
                .unwrap();
            host.cancel_agent_session(CLIENT, cwd, session.into(), None)
                .await
        }
    );
    cancelled?;
    assert!(prompt.unwrap_err().to_string().contains("cancelled"));
    host.release_openbitfun_session(session).await;
    tokio::time::timeout(Duration::from_secs(3), pair.close.notified())
        .await
        .expect("agent process should be released");
    let calls = pair.requests.lock().unwrap();
    assert!(!json!(*calls).to_string().contains("/session-host/private"));
    assert_eq!(calls.iter().filter(|c| c["op"] == "open").count(), 1);
    assert_eq!(calls.iter().filter(|c| c["seq"] == 1).count(), 2);
    assert_eq!(
        calls
            .iter()
            .filter(|c| c["op"] == "read" && c["after"] == 0)
            .count(),
        2
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn old_host_without_stdio_does_not_start_an_empty_session() -> OpenBitFunResult<()> {
    let temp = tempfile::tempdir()?;
    let script = r#"
while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -E 's/.*"id":([^,}]+).*/\1/')
    printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{}}}\n' "$id"
done
"#;
    let (host, peer) = paired(
        temp.path(),
        json!({"command":"/bin/sh","args":["-c",script]}),
    )
    .await?;
    let error = host
        .get_session_options(
            CLIENT,
            Some(temp.path().display().to_string()),
            None,
            None,
            "incompatible".into(),
        )
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("fleet_acp_workspace_stdio_unavailable"),
        "{error}"
    );
    assert!(!peer
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|r| r["frame"]["method"] == "session/new"));
    tokio::time::timeout(Duration::from_secs(3), peer.close.notified())
        .await
        .expect("An unsupported agent should be released without closing the conversation");
    assert_eq!(peer.owner.fleet_owner.active_count("demo"), 0);
    Ok(())
}

#[cfg(unix)]
mod project;

#[tokio::test]
async fn legacy_pi_device_cannot_silently_accept_an_unwired_stdio_server() -> OpenBitFunResult<()> {
    let root = tempfile::tempdir()?;
    let (host, _pair) = paired(root.path(), json!({"command":"test"})).await?;
    let target = host.fleet_target("fleet:laptop/pi")?.unwrap();
    target.supports_stdio.set(true).unwrap();
    assert!(target.select_transport(false, false).is_err());
    target.workspace_extension.set(true).unwrap();
    target.select_transport(false, false)?;
    assert!(!target.workspace.stdio.load(Ordering::Acquire));
    Ok(())
}
