//! A real ACP subprocess invokes the injected HTTP MCP endpoint. Use an isolated
//! process for the product coordinator, workspace catalog and permission manager.
use super::*;
use crate::client::execution::tests::Journal;
use openbitfun_core::agentic::{
    coordination::{set_global_scheduler, ConversationCoordinator},
    events::{EventQueue, EventRouter},
    execution::model_requests::ProductModelRequests,
    persistence::PersistenceManager,
    session::{SessionContextStore, SessionManager},
    system::assemble_agentic_system,
    tools::{registry::ToolRegistry, ToolPipeline, ToolStateManager},
};
use openbitfun_core::product_runtime::{
    core_permission_request_manager, list_pending_external_permissions,
    reply_external_permission_request, CoreRuntimeServicesProvider, ExternalPermissionDecision,
};
use openbitfun_core::runtime_ownership::CoreRuntimeOwnership;
use openbitfun_core::service::{
    config::initialize_global_config, token_usage::TokenUsageService, workspace,
};

const AGENT: &str = r#"
import json, os, sys, http.client, urllib.parse

def send(**args):
    print(json.dumps(dict(jsonrpc='2.0', **args)), flush=True)

def mcp(method, **params):
    url = urllib.parse.urlsplit(server['url'])
    assert url.hostname == '127.0.0.1'
    conn = http.client.HTTPConnection(url.hostname, url.port, timeout=15)
    headers = {h['name']:h['value'] for h in server['headers']}
    headers['Content-Type'] = 'application/json'
    conn.request('POST', url.path, json.dumps(dict(jsonrpc='2.0',id=1,method=method,params=params)), headers)
    result = json.load(conn.getresponse())
    conn.close()
    return result['result']

def call(name, **arguments):
    result = mcp('tools/call',name=name,arguments=arguments)
    assert not result.get('isError'), result
    return result['content'][0]['text']

for line in sys.stdin:
    row = json.loads(line)
    method = row['method']
    params = row['params']
    try:
        if method == 'initialize':
            result = dict(protocolVersion=1,agentCapabilities=dict(mcpCapabilities=dict(http=True)))
        elif method == 'session/new':
            server, = params['mcpServers']
            assert server['name'] == 'openbitfun_workspace'
            assert not os.path.exists('source.txt')
            mcp('initialize')
            names = {t['name'] for t in mcp('tools/list')['tools']}
            assert {'Read','LS','Grep','Edit','Write','ExecCommand'} <= names, names
            result = dict(sessionId='remote')
        elif method == 'session/prompt':
            assert 'openbitfun_workspace' in params['prompt'][0]['text']
            assert 'source.txt' in call('LS',path='.')
            contents = call('Read',file_path='source.txt')
            assert 'unique_source_marker' in contents, contents
            assert 'source.txt' in call('Grep',pattern='unique_source_marker')
            call('Edit',file_path='source.txt',old_string='unique_source_marker',new_string='updated_on_host')
            assert not os.path.exists('source.txt')
            call('ExecCommand',cmd="grep -q updated_on_host source.txt && printf 'passed' >> check.log")
            assert not os.path.exists('check.log')
            forbidden = mcp('tools/call',name='Read',arguments=dict(file_path='../outside.txt'))
            assert forbidden['isError'], forbidden
            assert 'private_marker' not in str(forbidden)
            send(method='session/update',params=dict(sessionId='remote',update=dict(
                sessionUpdate='agent_message_chunk',content=dict(type='text',text='edited'))))
            result = dict(stopReason='end_turn')
        else:
            result = {}
        send(id=row['id'],result=result)
    except Exception as error:
        send(id=row['id'],error=dict(code=-32603,message='MCP fixture: '+repr(error)))
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn edits_the_session_project() -> OpenBitFunResult<()> {
    const CHILD: &str = "OBF_FLEET_ACP_FIXTURE";
    let root = tempfile::tempdir()?;
    if std::env::var_os(CHILD).is_none() {
        let test = format!(
            "{}::edits_the_session_project",
            module_path!().split_once("::").unwrap().1
        );
        let output =
            openbitfun_core::util::process_manager::create_tokio_command(std::env::current_exe()?)
                .args(["--exact", &test, "--nocapture"])
                .env(CHILD, "1")
                .env("OPENBITFUN_E2E_STORAGE_GUARD", "1")
                .env("OPENBITFUN_USER_ROOT", root.path().join("user"))
                .env("OPENBITFUN_HOME", root.path().join("home"))
                .output()
                .await?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    initialize_global_config().await?;
    let project = root.path().join("project");
    tokio::fs::create_dir(&project).await?;
    let project = tokio::fs::canonicalize(project).await?;
    tokio::fs::write(project.join("source.txt"), "unique_source_marker\n").await?;
    tokio::fs::write(root.path().join("outside.txt"), "private_marker").await?;
    let user = root.path().join("host");
    let ws = Arc::new(workspace::WorkspaceService::new_isolated_for_tests(user.clone()).await);
    workspace::set_global_workspace_service(ws.clone());
    ws.register_local_workspace_record(project.clone()).await?;
    let paths = Arc::new(PathManager::with_user_root_for_tests(user));
    let sessions = Arc::new(SessionManager::new(
        Arc::new(SessionContextStore::new()),
        Arc::new(PersistenceManager::new(paths.clone())?),
        Default::default(),
    ));
    let events = Arc::new(EventQueue::new(Default::default()));
    let pipeline = ToolPipeline::new(
        Arc::new(RwLock::new(ToolRegistry::new())),
        Arc::new(ToolStateManager::new(events.clone())),
        None,
    )
    .with_permission_request_manager(core_permission_request_manager().unwrap());
    let system = assemble_agentic_system(
        sessions,
        Arc::new(pipeline),
        events,
        Arc::new(EventRouter::new()),
        Arc::new(CoreRuntimeOwnership::embedded(&paths, "test")),
        Arc::new(ProductModelRequests),
        Arc::new(TokenUsageService::new(paths).await?),
    )
    .await;
    let _terminal = openbitfun_core::service::terminal::TerminalApi::new(Default::default()).await;
    system
        .coordinator
        .set_terminal_port(CoreRuntimeServicesProvider::terminal_port());
    ConversationCoordinator::set_global(system.coordinator.clone());
    set_global_scheduler(system.scheduler.clone());

    let (host, pair) = paired(
        root.path(),
        json!({"command":"python3", "args":["-I","-u","-c",AGENT]}),
    )
    .await?;
    host.configure_execution_journal(Arc::new(Journal::default()))
        .map_err(OpenBitFunError::service)?;
    let session = "test-project";
    let prompt = "Update source.txt";
    host.admit_dialog_turn(session, "turn", CLIENT, prompt, prompt, None, None)
        .await
        .map_err(OpenBitFunError::service)?;
    let mut answer = String::new();
    let permission = async {
        loop {
            for (id, _, _, _) in list_pending_external_permissions(session).unwrap() {
                reply_external_permission_request(&id, ExternalPermissionDecision::Once)
                    .await
                    .unwrap();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let stream = host.prompt_agent_stream(
        CLIENT,
        prompt.into(),
        Some(project.display().to_string()),
        None,
        session.into(),
        Some("turn"),
        None,
        Some(30),
        |event| {
            if let AcpClientStreamEvent::AgentText(text) = event {
                answer.push_str(&text);
            }
            Ok(())
        },
    );
    tokio::select! {
        result = stream => result?,
        () = permission => unreachable!(),
        () = tokio::time::sleep(Duration::from_secs(40)) => panic!("Workspace turn stalled"),
    }
    assert_eq!(answer, "edited");
    assert_eq!(
        tokio::fs::read_to_string(project.join("source.txt"))
            .await?
            .trim(),
        "updated_on_host"
    );
    // The relay deliberately lost the first acknowledgement of each tool
    // result. A duplicate command would have appended a second marker.
    assert_eq!(
        tokio::fs::read_to_string(project.join("check.log")).await?,
        "passed"
    );
    host.release_openbitfun_session(session).await;
    let requests = pair.requests.lock().unwrap();
    assert!(requests.iter().any(|r| r["op"] == "workspaceReply"));
    assert!(!json!(*requests)
        .to_string()
        .contains("x-openbitfun-workspace"));
    Ok(())
}
