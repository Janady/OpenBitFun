//! A loopback MCP server for one agent process. Only the session host can
//! answer workspace requests. No loopback address or HTTP credential goes to it.

use super::WorkspaceCall;
use agent_client_protocol::schema::{HttpHeader, McpServer, McpServerHttp};
use axum::{
    extract::{DefaultBodyLimit, FromRequest, Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::sync::{oneshot, Notify};
use tokio_util::sync::CancellationToken;

const NAME: &str = "openbitfun_workspace";
const HEADER: &str = "x-openbitfun-workspace";
const MAX_PENDING: usize = 16;
const CLOSED: &str = "Workspace tool connection closed.";

pub(super) struct Endpoint {
    url: String,
    state: Arc<Server>,
}

// HTTP tasks hold this state, never the Endpoint that owns their lifetime.
struct Server {
    key: String,
    queue: Mutex<Queue>,
    ready: Notify,
    stop: CancellationToken,
}

#[derive(Default)]
struct Queue {
    turn: Option<String>,
    completed: u64,
    pending: VecDeque<Pending>,
}

struct Pending {
    call: WorkspaceCall,
    answer: Option<oneshot::Sender<Value>>,
}

impl Queue {
    fn discard_expired(&mut self) {
        self.pending.retain_mut(|item| {
            let valid = item.call.method == "tools/list"
                || (item.call.turn.is_some() && item.call.turn == self.turn);
            if valid && item.answer.as_ref().is_some_and(|tx| !tx.is_closed()) {
                return true;
            }
            // An unpolled request never received an id. An already delivered
            // one needs an acknowledgement even if the poll response was lost.
            // Keep only its position: an absent turn can never authorize work.
            if item.call.id == 0 {
                return false;
            }
            item.answer = None;
            item.call.turn = None;
            item.call.params = Value::Null;
            true
        });
    }
}

struct Waiter<'a> {
    server: &'a Server,
    receiver: oneshot::Receiver<Value>,
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        // Hyper drops the handler on disconnect, including while awaiting an
        // answer. Free the queue slot before another request can start.
        let mut queue = self.server.queue();
        self.receiver.close();
        queue.discard_expired();
    }
}

impl Server {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn enqueue(
        &self,
        method: &str,
        params: Value,
        turn: Option<String>,
    ) -> Result<Waiter<'_>, &'static str> {
        let mut queue = self.queue();
        if self.stop.is_cancelled() {
            return Err(CLOSED);
        }
        if queue.pending.len() >= MAX_PENDING {
            return Err("Workspace tool queue is full.");
        }
        let turn = match method {
            "tools/list" => None,
            "tools/call" if turn.is_some() && turn == queue.turn => turn,
            "tools/call" => return Err("No active workspace turn."),
            _ => return Err("Unknown workspace method."),
        };
        let (answer, receiver) = oneshot::channel();
        queue.pending.push_back(Pending {
            call: WorkspaceCall {
                id: 0,
                turn,
                method: method.into(),
                params,
            },
            answer: Some(answer),
        });
        self.ready.notify_waiters();
        Ok(Waiter {
            server: self,
            receiver,
        })
    }
}

impl Endpoint {
    pub(super) async fn bind() -> Result<Arc<Self>, String> {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|error| format!("Cannot start workspace MCP server: {error}"))?;
        let url = format!(
            "http://{}/mcp",
            listener.local_addr().map_err(|e| e.to_string())?
        );
        let state = Arc::new(Server {
            key: uuid::Uuid::new_v4().to_string(),
            queue: Mutex::default(),
            ready: Notify::new(),
            stop: CancellationToken::new(),
        });
        let app = Router::new()
            .route("/mcp", post(handle))
            .layer(DefaultBodyLimit::max(1024 * 1024))
            .with_state(state.clone());
        let shutdown = state.stop.clone();
        tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, app)
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await
            {
                log::warn!("Workspace MCP server stopped: {error}");
            }
        });
        Ok(Arc::new(Self { url, state }))
    }

    pub(super) fn server(&self) -> Value {
        json!(McpServer::Http(
            McpServerHttp::new(NAME, &self.url)
                .headers(vec![HttpHeader::new(HEADER, &self.state.key)])
        ))
    }

    pub(super) fn set_turn(&self, turn: Option<String>) {
        let mut queue = self.state.queue();
        queue.turn = turn.filter(|id| !id.trim().is_empty());
        queue.discard_expired();
    }

    pub(super) fn close(&self) {
        self.state.stop.cancel();
        self.state.queue().pending.clear();
        self.state.ready.notify_waiters();
    }

    pub(super) async fn poll(&self, after: u64) -> Result<Option<WorkspaceCall>, String> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let notified = self.state.ready.notified();
            {
                let mut queue = self.state.queue();
                if self.state.stop.is_cancelled() {
                    return Err(CLOSED.into());
                }
                if after != queue.completed {
                    return Err("Unexpected workspace tool cursor.".into());
                }
                if let Some(item) = queue.pending.front_mut() {
                    item.call.id = after
                        .checked_add(1)
                        .ok_or("Workspace tool cursor exhausted.")?;
                    return Ok(Some(item.call.clone()));
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Ok(None);
            }
        }
    }

    pub(super) async fn reply(&self, id: u64, result: Value) -> Result<(), String> {
        let mut queue = self.state.queue();
        if self.state.stop.is_cancelled() {
            return Err(CLOSED.into());
        }
        if id != 0 && id == queue.completed {
            return Ok(());
        }
        if id == 0 || queue.pending.front().is_none_or(|item| item.call.id != id) {
            return Err("Unexpected workspace tool reply.".into());
        }
        queue.completed = id;
        if let Some(answer) = queue.pending.pop_front().and_then(|item| item.answer) {
            let _ = answer.send(result);
        }
        Ok(())
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.close();
    }
}

async fn handle(State(state): State<Arc<Server>>, request: Request) -> Response {
    let headers = request.headers();
    if headers.contains_key("origin")
        || headers.get(HEADER).map(|v| v.as_bytes()) != Some(state.key.as_bytes())
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    // A delayed request body must not inherit a subsequent turn's authority.
    let turn = state.queue().turn.clone();
    let Json(mut request) = tokio::select! {
        _ = state.stop.cancelled() => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        parsed = Json::<Value>::from_request(request, &()) => match parsed {
            Ok(request) => request,
            Err(error) => return error.status().into_response(),
        },
    };
    if request["jsonrpc"] != "2.0" || !request["method"].is_string() {
        return rpc_error(Value::Null, -32600, "Invalid request");
    }
    let Some(id) = request.get("id").cloned() else {
        return StatusCode::ACCEPTED.into_response();
    };
    if !id.is_string() && !id.is_number() {
        return rpc_error(Value::Null, -32600, "Invalid request");
    }
    let params = request
        .get_mut("params")
        .map(Value::take)
        .unwrap_or_else(|| json!({}));
    let result = match request["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
            "serverInfo": {"name": NAME, "version": env!("CARGO_PKG_VERSION")}
        }),
        Some("ping") => json!({}),
        Some(method @ ("tools/list" | "tools/call")) => {
            let answer = match state.enqueue(method, params, turn) {
                Ok(mut waiter) => (&mut waiter.receiver)
                    .await
                    .map_err(|_| "Workspace request cancelled."),
                Err(error) => Err(error),
            };
            match answer {
                Ok(result) => result,
                Err(message) => return rpc_error(id, -32000, message),
            }
        }
        _ => return rpc_error(id, -32601, "Method not found"),
    };
    Json(json!({"jsonrpc":"2.0", "id":id, "result":result})).into_response()
}

fn rpc_error(id: Value, code: i32, message: &str) -> Response {
    Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})).into_response()
}

#[cfg(test)]
mod tests;
