// Servidor MCP local para agentes (Cursor, Codex, Claude…).
// Transporte "Streamable HTTP" con respuestas JSON (o SSE cuando hay que preguntar al usuario
// dentro del agente). Escucha solo en 127.0.0.1 y exige un token.
use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

use crate::agent::{self, CallCtx, Elicit, ElicitErr};

const PROTOCOLS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_BODY: usize = 6 * 1024 * 1024;

pub struct Server {
    task: tokio::task::JoinHandle<()>,
}
impl Server {
    pub fn stop(self) {
        self.task.abort();
    }
}

// Preguntas enviadas al cliente que esperan respuesta.
static PENDING: LazyLock<Mutex<HashMap<String, oneshot::Sender<Value>>>> = LazyLock::new(Default::default);

fn same_token(a: &str, b: &str) -> bool {
    let (x, y) = (Sha256::digest(a.as_bytes()), Sha256::digest(b.as_bytes()));
    x.iter().zip(y.iter()).fold(0u8, |acc, (p, q)| acc | (p ^ q)) == 0
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn json_reply(status: StatusCode, body: Option<&Value>, extra: &[(&str, String)]) -> Response<Body> {
    let mut r = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store");
    for (k, v) in extra {
        r = r.header(*k, v);
    }
    r.body(Body::from(body.map(|b| b.to_string()).unwrap_or_default())).unwrap()
}

async fn rpc(msg: Value, ctx: CallCtx) -> Option<Value> {
    let method = msg.get("method")?.as_str()?.to_string();
    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    let is_notification = id.is_null();
    let params = msg.get("params").cloned().unwrap_or(json!({}));
    let ok = |result: Value| if is_notification { None } else { Some(json!({ "jsonrpc": "2.0", "id": id, "result": result })) };

    match method.as_str() {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(|v| v.as_str()).unwrap_or("");
            let version = if PROTOCOLS.contains(&asked) { asked } else { PROTOCOLS[0] };
            ok(json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "mi-terminal", "version": crate::app().package_info().version.to_string() },
                "instructions": "Controla la app Mi Terminal del usuario. Solo ves las sesiones y pestañas que el usuario habilitó. Cada acción puede requerir que el usuario la apruebe en la app; si la rechaza, no insistas."
            }))
        }
        "ping" => ok(json!({})),
        "tools/list" => ok(json!({ "tools": agent::list() })),
        "tools/call" => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if !agent::exists(&name) {
                return if is_notification { None } else { Some(rpc_error(id, -32602, &format!("Herramienta desconocida: {name}"))) };
            }
            let args = params.get("arguments").filter(|a| a.is_object()).cloned().unwrap_or(json!({}));
            match agent::call(&name, args, ctx).await {
                Ok(out) => {
                    let text = match out {
                        Value::String(s) => s,
                        other => serde_json::to_string_pretty(&other).unwrap_or_default(),
                    };
                    ok(json!({ "content": [{ "type": "text", "text": text }] }))
                }
                Err(e) => ok(json!({ "content": [{ "type": "text", "text": format!("Error: {e}") }], "isError": true })),
            }
        }
        _ if is_notification => None, // notifications/initialized, cancelaciones, etc.
        _ => Some(rpc_error(id, -32601, &format!("Método no soportado: {method}"))),
    }
}

fn sse_event(v: &Value) -> Bytes {
    Bytes::from(format!("event: message\ndata: {v}\n\n"))
}

// Pregunta al usuario dentro del propio agente ("elicitation"). La petición viaja por la
// respuesta en curso (SSE) y el cliente contesta con otro POST.
fn elicit_via(sse: Arc<dyn Fn(Bytes) -> bool + Send + Sync>, closed: mpsc::UnboundedSender<Bytes>) -> Elicit {
    Arc::new(move |message: String, schema: Value, timeout_ms: u64| {
        let sse = sse.clone();
        let closed = closed.clone();
        Box::pin(async move {
            let id = format!("mt-{}", uuid::Uuid::new_v4());
            let (tx, rx) = oneshot::channel();
            PENDING.lock().unwrap().insert(id.clone(), tx);
            sse(sse_event(&json!({ "jsonrpc": "2.0", "id": id, "method": "elicitation/create", "params": { "message": message, "requestedSchema": schema } })));
            let r = tokio::select! {
                m = rx => match m {
                    Ok(m) => match m.get("error") {
                        Some(e) => Err(ElicitErr { code: "client", msg: e.get("message").and_then(|x| x.as_str()).unwrap_or("El agente no pudo preguntar.").into() }),
                        None => Ok(m.get("result").cloned().unwrap_or(json!({}))),
                    },
                    Err(_) => Err(ElicitErr { code: "closed", msg: "El agente cerró la conexión.".into() }),
                },
                _ = tokio::time::sleep(Duration::from_millis(timeout_ms)) => {
                    sse(sse_event(&json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": id, "reason": "Sin respuesta a tiempo" } })));
                    Err(ElicitErr { code: "timeout", msg: "Sin respuesta a tiempo.".into() })
                }
                _ = closed.closed() => Err(ElicitErr { code: "closed", msg: "El agente cerró la conexión.".into() }),
            };
            PENDING.lock().unwrap().remove(&id);
            r
        }) as agent::ElicitFut
    })
}

fn header_str(h: &HeaderMap, name: &str) -> String {
    h.get(name).and_then(|v| v.to_str().ok()).unwrap_or("").to_string()
}

async fn handle(req: Request<Body>, port: u16) -> Response<Body> {
    let (parts, body) = req.into_parts();
    let h = &parts.headers;
    // Una página web abierta en el navegador no debe poder hablar con este servidor:
    // los navegadores envían "Origin" y, con DNS rebinding, un "Host" distinto.
    let host = header_str(h, "host").to_lowercase();
    if host != format!("127.0.0.1:{port}") && host != format!("localhost:{port}") {
        return json_reply(StatusCode::FORBIDDEN, Some(&json!({ "error": "Host no permitido" })), &[]);
    }
    if h.contains_key(header::ORIGIN) {
        return json_reply(StatusCode::FORBIDDEN, Some(&json!({ "error": "Origen no permitido" })), &[]);
    }
    if parts.uri.path() != "/mcp" {
        return json_reply(StatusCode::NOT_FOUND, Some(&json!({ "error": "No encontrado" })), &[]);
    }
    let auth = header_str(h, "authorization");
    let token = crate::mcp_token();
    let given = auth.strip_prefix("Bearer ").map(|t| t.trim());
    if token.is_empty() || !given.is_some_and(|g| same_token(g, &token)) {
        return json_reply(StatusCode::UNAUTHORIZED, Some(&json!({ "error": "Token inválido o ausente" })), &[]);
    }
    if parts.method != Method::POST {
        return json_reply(StatusCode::METHOD_NOT_ALLOWED, Some(&json!({ "error": "Solo se admite POST" })), &[("allow", "POST".into())]);
    }

    let msg: Value = match axum::body::to_bytes(body, MAX_BODY).await.ok().and_then(|b| serde_json::from_slice(&b).ok()) {
        Some(m) => m,
        None => return json_reply(StatusCode::BAD_REQUEST, Some(&rpc_error(Value::Null, -32700, "JSON inválido")), &[]),
    };

    if let Value::Array(list) = msg {
        let mut out = Vec::new();
        for m in list {
            if let Some(r) = rpc(m, CallCtx::default()).await {
                out.push(r);
            }
        }
        return if out.is_empty() { json_reply(StatusCode::ACCEPTED, None, &[]) } else { json_reply(StatusCode::OK, Some(&Value::Array(out)), &[]) };
    }

    // Respuesta del cliente a una pregunta nuestra.
    if msg.is_object() && msg.get("method").is_none() && msg.get("id").is_some() && (msg.get("result").is_some() || msg.get("error").is_some()) {
        let id = match &msg["id"] {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        if let Some(tx) = PENDING.lock().unwrap().remove(&id) {
            let _ = tx.send(msg);
        }
        return json_reply(StatusCode::ACCEPTED, None, &[]);
    }

    // El identificador de sesión recuerda si el cliente sabe mostrar preguntas al usuario.
    let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("").to_string();
    let mut extra = Vec::new();
    if method == "initialize" {
        let can_ask = msg.pointer("/params/capabilities/elicitation").is_some_and(|v| !v.is_null() && v != &Value::Bool(false));
        extra.push(("mcp-session-id", format!("mt1{}-{}", if can_ask { 'e' } else { 'n' }, uuid::Uuid::new_v4())));
    }
    let session = header_str(h, "mcp-session-id");
    let can_elicit = method == "tools/call" && session.starts_with("mt1e-") && header_str(h, "accept").contains("text/event-stream");
    let client: String = session.chars().take(80).collect();

    // La respuesta pasa a ser un flujo SSE solo si hay que preguntar algo al usuario.
    let (tx, rx) = mpsc::unbounded_channel::<Bytes>();
    let streaming = Arc::new(AtomicBool::new(false));
    let (first_tx, first_rx) = oneshot::channel::<()>();
    let first_tx = Arc::new(Mutex::new(Some(first_tx)));
    let keepalive: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>> = Arc::new(Mutex::new(None));
    let sse: Arc<dyn Fn(Bytes) -> bool + Send + Sync> = {
        let (tx, streaming, first_tx, keepalive) = (tx.clone(), streaming.clone(), first_tx.clone(), keepalive.clone());
        Arc::new(move |b: Bytes| {
            if !streaming.swap(true, Ordering::SeqCst) {
                if let Some(f) = first_tx.lock().unwrap().take() {
                    let _ = f.send(());
                }
                let ping = tx.clone();
                *keepalive.lock().unwrap() = Some(tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(Duration::from_secs(15)).await;
                        if ping.send(Bytes::from_static(b": espera\n\n")).is_err() {
                            break;
                        }
                    }
                }));
            }
            tx.send(b).is_ok()
        })
    };
    let ctx = CallCtx { client, elicit: if can_elicit { Some(elicit_via(sse.clone(), tx.clone())) } else { None } };
    drop(tx);
    let mut task = tokio::spawn(rpc(msg, ctx));

    let finished = tokio::select! {
        out = &mut task => Some(out.ok().flatten()),
        _ = first_rx => None,
    };
    if let Some(out) = finished {
        if !streaming.load(Ordering::SeqCst) {
            return match out {
                Some(v) => json_reply(StatusCode::OK, Some(&v), &extra),
                None => json_reply(StatusCode::ACCEPTED, None, &extra),
            };
        }
        if let Some(v) = out {
            sse(sse_event(&v));
        }
        if let Some(k) = keepalive.lock().unwrap().take() {
            k.abort();
        }
    } else {
        let (sse, keepalive) = (sse.clone(), keepalive.clone());
        tokio::spawn(async move {
            if let Ok(Some(v)) = task.await {
                sse(sse_event(&v));
            }
            if let Some(k) = keepalive.lock().unwrap().take() {
                k.abort();
            }
        });
    }
    drop(sse);
    let stream = futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|b| (Ok::<Bytes, std::convert::Infallible>(b), rx)) });
    let mut r = Response::new(Body::from_stream(stream));
    let hs = r.headers_mut();
    hs.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    hs.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

pub async fn start(port: u16) -> Result<Server, String> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::AddrInUse {
            format!("El puerto {port} está ocupado por otro programa.")
        } else {
            e.to_string()
        }
    })?;
    let app = axum::Router::new().fallback(move |req: Request<Body>| handle(req, port));
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(Server { task })
}
