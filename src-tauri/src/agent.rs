// Herramientas que un agente (Cursor, Codex, Claude…) puede usar por MCP.
// Reglas:
//  - Solo ve sesiones marcadas "Permitir agentes" (y consolas locales si el usuario lo activó).
//  - Cada acción se aprueba (en el agente o en un aviso de la app) mostrando el texto exacto,
//    salvo que el usuario haya elegido "Permitir todo en esta pestaña".
//  - Nunca recibe contraseñas, frases de paso ni claves.
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tauri::Manager;

use crate::dialogs::{self, Dialog, Icon};
use crate::{local, mcp_settings, sftp, ssh, state, store};

const MAX_CMD: usize = 2000; // un comando debe caber completo en el aviso de aprobación
const MAX_OUT: usize = 30000;
const MAX_FILE: u64 = 512 * 1024;
const HUMAN_MS: u128 = 1500; // nadie lee y responde una pregunta en menos de esto

const KEYS: [(&str, &str); 12] = [
    ("enter", "\r"),
    ("tab", "\t"),
    ("esc", "\x1b"),
    ("space", " "),
    ("ctrl+c", "\x03"),
    ("ctrl+d", "\x04"),
    ("ctrl+z", "\x1a"),
    ("up", "\x1b[A"),
    ("down", "\x1b[B"),
    ("right", "\x1b[C"),
    ("left", "\x1b[D"),
    ("", ""),
];
fn keys() -> impl Iterator<Item = &'static (&'static str, &'static str)> {
    KEYS.iter().filter(|k| !k.0.is_empty())
}

const REJECTED: &str = "El usuario rechazó la solicitud o no respondió a tiempo. No la repitas sin consultarle.";
const REJECTED_HINT: &str = " Si el usuario no vio ninguna pregunta, su agente rechaza estas solicitudes automáticamente: \
puede elegir \"Aprobar en Mi Terminal\" en el panel MCP de la app.";

// ---------- Contexto de la llamada ----------

pub struct ElicitErr {
    pub code: &'static str,
    pub msg: String,
}
pub type ElicitFut = Pin<Box<dyn Future<Output = Result<Value, ElicitErr>> + Send>>;
pub type Elicit = Arc<dyn Fn(String, Value, u64) -> ElicitFut + Send + Sync>;

#[derive(Clone, Default)]
pub struct CallCtx {
    pub client: String,
    pub elicit: Option<Elicit>,
}

#[derive(Default, Clone, Copy)]
struct Perm {
    read: bool,
    all: bool,
}

static PERMS: LazyLock<Mutex<HashMap<String, Perm>>> = LazyLock::new(Default::default);
static BUSY: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);
static PLAIN: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default); // agentes que no muestran formularios con campos
static QUEUE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(()); // un aviso a la vez
static WAITS: LazyLock<Mutex<HashMap<String, tokio::sync::oneshot::Sender<Value>>>> = LazyLock::new(Default::default);

fn perm(id: &str) -> Perm {
    PERMS.lock().unwrap().get(id).copied().unwrap_or_default()
}
fn set_read(id: &str) {
    PERMS.lock().unwrap().entry(id.into()).or_default().read = true;
}

// Solo para pruebas automáticas en desarrollo; la versión instalada lo ignora.
pub fn test_mode() -> bool {
    cfg!(debug_assertions) && std::env::var("MI_TERMINAL_TEST").as_deref() == Ok("1")
}
fn test_approval_ms() -> Option<u64> {
    if test_mode() {
        std::env::var("MI_TERMINAL_TEST_APPROVAL_MS").ok().and_then(|v| v.parse().ok()).filter(|v| *v > 0)
    } else {
        None
    }
}
fn auto_approve() -> bool {
    test_mode() && test_approval_ms().is_none()
}
fn approval_ms() -> u64 {
    test_approval_ms().unwrap_or(120_000)
}

// ---------- Registro ----------

/// Fecha ISO 8601 en UTC, como la versión anterior.
pub fn iso_now() -> String {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // Algoritmo de días civiles (Howard Hinnant).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60,
        d.subsec_millis()
    )
}

/// Registro de lo que pidieron los agentes: %APPDATA%\mi-terminal\agent-log.jsonl
pub fn log(entry: Value) {
    let file = store::data_dir().join("agent-log.jsonl");
    if std::fs::metadata(&file).map(|m| m.len() > 2 * 1024 * 1024).unwrap_or(false) {
        let _ = std::fs::rename(&file, store::data_dir().join("agent-log.jsonl.old"));
    }
    let mut m = Map::new();
    m.insert("fecha".into(), Value::String(iso_now()));
    if let Value::Object(e) = entry {
        m.extend(e);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&file) {
        use std::io::Write;
        let _ = writeln!(f, "{}", Value::Object(m));
    }
}

// ---------- Pedidos a la interfaz ----------

/// Pide algo a la interfaz (abrir una pestaña, leer su texto) y espera la respuesta.
pub async fn renderer(op: &str, payload: Value, timeout_ms: u64) -> Result<Value, String> {
    if crate::app().get_webview_window("main").is_none() {
        return Err("La ventana de la app no está disponible.".into());
    }
    let req_id = uuid::Uuid::new_v4().to_string();
    let (tx, rx) = tokio::sync::oneshot::channel();
    WAITS.lock().unwrap().insert(req_id.clone(), tx);
    crate::emit("agent:req", json!([req_id, op, payload]));
    let r = tokio::time::timeout(Duration::from_millis(timeout_ms), rx).await;
    WAITS.lock().unwrap().remove(&req_id);
    match r {
        Ok(Ok(res)) => {
            if res.is_null() || (res.get("error").is_some() && res.get("ok").is_none()) {
                Err(res.get("error").and_then(|e| e.as_str()).unwrap_or("Sin respuesta").to_string())
            } else {
                Ok(res)
            }
        }
        _ => Err("La app no respondió a tiempo.".into()),
    }
}

pub fn respond(req_id: &str, res: Value) {
    if let Some(tx) = WAITS.lock().unwrap().remove(req_id) {
        let _ = tx.send(res);
    }
}

// ---------- Qué puede ver el agente ----------

fn allowed_sessions() -> Vec<store::Session> {
    store::load_sessions().into_iter().filter(|s| s.allow_agents).collect()
}

struct Tab {
    tab: String,
    tipo: &'static str,
    nombre: String,
    destino: String,
}
impl Tab {
    fn json(&self) -> Value {
        json!({ "tab": self.tab, "tipo": self.tipo, "nombre": self.nombre, "destino": self.destino, "conectada": true })
    }
}

fn tab_info(id: &str) -> Option<Tab> {
    if let Some(c) = ssh::get(id) {
        let s = allowed_sessions().into_iter().find(|x| x.id == c.session_id)?;
        return Some(Tab { tab: id.into(), tipo: "ssh", nombre: s.name, destino: format!("{}@{}:{}", s.username, s.host, s.port) });
    }
    if let Some(p) = local::get(id) {
        if mcp_settings().allow_local {
            return Some(Tab { tab: id.into(), tipo: "local", nombre: p.name.clone(), destino: "este equipo".into() });
        }
    }
    None
}

fn get_tab(id: &Value, ssh_only: bool) -> Result<Tab, String> {
    let t = id.as_str().and_then(tab_info).ok_or("Esa pestaña no existe o no está habilitada para agentes. Usa list_tabs.")?;
    if ssh_only && t.tipo != "ssh" {
        return Err("Esta herramienta solo funciona en pestañas SSH.".into());
    }
    Ok(t)
}

// ---------- Aprobación del usuario ----------

fn grant_all(id: &str) {
    let mut p = PERMS.lock().unwrap();
    let e = p.entry(id.into()).or_default();
    e.read = true;
    e.all = true;
    drop(p);
    crate::emit("agent:perm", json!([id, true]));
}

// Pregunta dentro del agente (Codex, Claude, Cursor…). Devuelve None si el agente no la
// mostró, para usar entonces el aviso de la app.
async fn ask_in_agent(ctx: &CallCtx, elicit: &Elicit, message: &str, detail: &str, conn_id: Option<&str>) -> Option<bool> {
    let client = ctx.client.clone();
    let mut plain_only = PLAIN.lock().unwrap().contains(&client);
    let text = format!("Mi Terminal: {message}\n\n{detail}");
    let all_field = json!({
        "permitir_todo": {
            "type": "boolean",
            "title": "Permitir todo en esta pestaña",
            "description": "No volver a preguntar en esta pestaña de Mi Terminal hasta que se cierre.",
            "default": false
        }
    });
    let ask = |props: Value| {
        let (elicit, text, message) = (elicit.clone(), text.clone(), message.to_string());
        async move {
            let form = props.as_object().map(|m| !m.is_empty()).unwrap_or(false);
            let t0 = Instant::now();
            let r = elicit(text, json!({ "type": "object", "properties": props, "required": [] }), approval_ms()).await;
            let ms = t0.elapsed().as_millis();
            match &r {
                Ok(v) => log(json!({ "aprobacion": "agente", "solicitud": message, "respuesta": v.get("action").cloned().unwrap_or(Value::Null), "ms": ms as u64, "formulario": form })),
                Err(e) => log(json!({ "aprobacion": "agente", "solicitud": message, "respuesta": format!("sin respuesta ({})", e.code) })),
            }
            (r, ms)
        }
    };
    let accepted = |v: &Value| v.get("action").and_then(|a| a.as_str()) == Some("accept");

    let (mut r, mut ms) = ask(if conn_id.is_some() && !plain_only { all_field } else { json!({}) }).await;
    // Una respuesta instantánea no la dio una persona: el agente contestó solo, sin mostrar la
    // pregunta. Vale para rechazos y, sobre todo, para aceptaciones: nunca cuenta como aprobación
    // y se pasa al aviso de la app. Algunos agentes rechazan al instante los formularios con
    // campos: se reintenta sin ellos.
    if let Ok(v) = &r {
        if ms < HUMAN_MS && !accepted(v) && conn_id.is_some() && !plain_only {
            plain_only = true;
            {
                let mut p = PLAIN.lock().unwrap();
                if p.len() > 200 {
                    p.clear();
                }
                p.insert(client.clone());
            }
            (r, ms) = ask(json!({})).await;
        }
    }
    let _ = plain_only;
    match r {
        Err(e) => {
            if e.code == "client" {
                None
            } else {
                Some(false)
            }
        }
        Ok(v) => {
            if ms < HUMAN_MS {
                return None;
            }
            if !accepted(&v) {
                return Some(false);
            }
            if let Some(id) = conn_id {
                if v.pointer("/content/permitir_todo") == Some(&Value::Bool(true)) {
                    grant_all(id);
                }
            }
            Some(true)
        }
    }
}

async fn approve(ctx: &CallCtx, message: &str, detail: &str, conn_id: Option<&str>) -> bool {
    let _turn = QUEUE.lock().await;
    if let Some(id) = conn_id {
        if perm(id).all {
            return true;
        }
    }
    if auto_approve() {
        return true;
    }
    if let Some(elicit) = &ctx.elicit {
        if mcp_settings().approval != "app" {
            if let Some(answer) = ask_in_agent(ctx, elicit, message, detail, conn_id).await {
                return answer;
            }
        }
    }
    let Some(win) = crate::app().get_webview_window("main") else { return false };
    if win.is_minimized().unwrap_or(false) {
        let _ = win.unminimize();
    }
    dialogs::flash(true);
    let mut buttons = vec!["Rechazar".to_string(), "Permitir".to_string()];
    if conn_id.is_some() {
        buttons.push("Permitir todo en esta pestaña".into());
    }
    let r = dialogs::ask(Dialog {
        title: "Solicitud de un agente (MCP)".into(),
        message: message.into(),
        detail: detail.into(),
        buttons,
        default_id: 0, // Enter o Esc por accidente = rechazar
        cancel_id: 0,
        icon: Icon::Warning,
        timeout_ms: Some(approval_ms()),
    })
    .await;
    dialogs::flash(false);
    let answer = ["rechazar", "permitir", "permitir todo"][r.min(2)];
    log(json!({ "aprobacion": "app", "solicitud": message, "respuesta": answer }));
    if let (Some(id), 2) = (conn_id, r) {
        grant_all(id);
    }
    r > 0
}

async fn must(ctx: &CallCtx, message: &str, detail: &str, conn_id: Option<&str>) -> Result<(), String> {
    if approve(ctx, message, detail, conn_id).await {
        return Ok(());
    }
    let in_agent = ctx.elicit.is_some() && mcp_settings().approval != "app";
    Err(format!("{REJECTED}{}", if in_agent { REJECTED_HINT } else { "" }))
}

// ---------- Utilidades ----------

fn tail(text: &str) -> String {
    let n = text.chars().count();
    if n > MAX_OUT {
        let cut: String = text.chars().skip(n - MAX_OUT).collect();
        format!("… (salida recortada)\n{cut}")
    } else {
        text.to_string()
    }
}

fn s<'a>(args: &'a Value, name: &str, max: usize) -> Result<&'a str, String> {
    let v = args.get(name).and_then(|v| v.as_str()).filter(|v| !v.trim().is_empty()).ok_or(format!("Falta \"{name}\"."))?;
    if v.chars().count() > max {
        return Err(format!("\"{name}\" es demasiado largo (máximo {max} caracteres)."));
    }
    Ok(v)
}

fn int(args: &Value, name: &str) -> Option<i64> {
    args.get(name).and_then(|v| v.as_f64()).filter(|f| f.fract() == 0.0).map(|f| f as i64)
}

fn write_tab(id: &str, data: &str) {
    if let Some(p) = local::get(id) {
        p.write(data.as_bytes());
    } else if let Some(c) = ssh::get(id) {
        c.write(data.as_bytes());
    }
}

fn last_data(id: &str) -> Option<Instant> {
    state().activity.lock().unwrap().get(id).copied()
}

fn is_prompt(line: &str) -> bool {
    let t = line.trim_end();
    t.ends_with(['$', '#', '>', '%'])
}

// Espera a que el comando termine: la consola deja de escribir y vuelve a mostrar su indicador.
async fn wait_quiet(id: &str, mark: &Value, timeout: Duration) -> Result<(String, &'static str), String> {
    let start = Instant::now();
    let read = || renderer("read", json!({ "connId": id, "mark": mark, "keep": true }), 15000);
    loop {
        tokio::time::sleep(Duration::from_millis(400)).await;
        if tab_info(id).is_none() {
            return Ok((String::new(), "La pestaña se cerró o se desconectó."));
        }
        let since = last_data(id).map(|t| t.max(start)).unwrap_or(start);
        let idle = since.elapsed();
        if idle >= Duration::from_millis(1200) {
            let text = read().await?.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string();
            let last = text.trim_end().split('\n').next_back().unwrap_or("").to_string();
            if is_prompt(&last) {
                return Ok((text, "Terminó: la consola espera el siguiente comando."));
            }
            if idle >= Duration::from_secs(6) {
                return Ok((text, "Sin salida nueva hace unos segundos: puede seguir en ejecución o esperar una respuesta. Revisa con read_tab."));
            }
        }
        if start.elapsed() > timeout {
            let text = read().await?.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string();
            return Ok((text, "Se agotó el tiempo de espera y el comando sigue en ejecución. Revisa con read_tab."));
        }
    }
}

// ---------- Herramientas ----------

fn obj(properties: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": properties, "required": required, "additionalProperties": false })
}

pub fn list() -> Vec<Value> {
    let tab = json!({ "type": "string", "description": "Identificador de la pestaña (de list_tabs u open_session)." });
    let key_names: Vec<&str> = keys().map(|k| k.0).collect();
    vec![
        json!({ "name": "list_sessions", "description": "Lista las sesiones SSH guardadas que el usuario habilitó para agentes. No incluye contraseñas ni claves.", "inputSchema": obj(json!({}), &[]) }),
        json!({ "name": "list_consoles", "description": "Lista las consolas locales del equipo del usuario (PowerShell, CMD, WSL…) que se pueden abrir con open_console.", "inputSchema": obj(json!({}), &[]) }),
        json!({ "name": "list_tabs", "description": "Lista las pestañas abiertas en Mi Terminal que el agente puede usar.", "inputSchema": obj(json!({}), &[]) }),
        json!({ "name": "open_session", "description": "Abre una pestaña conectada a una sesión SSH guardada. El usuario debe aprobarlo y, si hace falta, escribe la contraseña en la app.", "inputSchema": obj(json!({ "session_id": { "type": "string", "description": "id de list_sessions" } }), &["session_id"]) }),
        json!({ "name": "open_console", "description": "Abre una consola local del equipo del usuario en una pestaña nueva.", "inputSchema": obj(json!({ "console_id": { "type": "string", "description": "id de list_consoles" } }), &["console_id"]) }),
        json!({ "name": "read_tab", "description": "Devuelve el texto que se ve en una pestaña (las últimas líneas).", "inputSchema": obj(json!({ "tab": tab, "lines": { "type": "integer", "description": "Cuántas líneas (por defecto 200, máximo 2000)." } }), &["tab"]) }),
        json!({ "name": "run_command", "description": "Escribe un comando en una pestaña, pulsa Enter y devuelve la salida. El usuario lo ve en pantalla y debe aprobarlo. Para programas interactivos o que no terminan, usa después read_tab y send_keys.", "inputSchema": obj(json!({
            "tab": tab,
            "command": { "type": "string", "description": format!("Comando a ejecutar (máximo {MAX_CMD} caracteres).") },
            "timeout_seconds": { "type": "integer", "description": "Espera máxima (por defecto 60, máximo 600)." }
        }), &["tab", "command"]) }),
        json!({ "name": "send_keys", "description": format!("Envía teclas o un texto corto a una pestaña sin pulsar Enter automáticamente: sirve para responder preguntas, salir de un programa o interrumpirlo. Teclas: {}.", key_names.join(", ")), "inputSchema": obj(json!({
            "tab": tab,
            "text": { "type": "string", "description": "Texto a escribir antes de las teclas (máximo 200 caracteres)." },
            "keys": { "type": "array", "items": { "type": "string", "enum": key_names }, "description": "Teclas en orden." }
        }), &["tab"]) }),
        json!({ "name": "create_session", "description": "Crea una sesión SSH guardada (queda habilitada para agentes). No se pueden indicar contraseñas: la app se las pide al usuario al conectar.", "inputSchema": obj(json!({
            "name": { "type": "string" },
            "host": { "type": "string" },
            "username": { "type": "string" },
            "port": { "type": "integer" },
            "folder": { "type": "string", "description": "Carpeta para agruparla (opcional)." },
            "auth": { "type": "string", "enum": ["password", "key", "agent"], "description": "Por defecto \"key\"." },
            "key_path": { "type": "string", "description": "Ruta en el equipo del usuario a la clave privada (si auth es \"key\")." }
        }), &["name", "host", "username"]) }),
        json!({ "name": "sftp_list", "description": "Lista una carpeta del servidor de una pestaña SSH.", "inputSchema": obj(json!({ "tab": tab, "path": { "type": "string", "description": "Carpeta (por defecto, la carpeta personal)." } }), &["tab"]) }),
        json!({ "name": "sftp_read", "description": format!("Lee un archivo de texto del servidor (máximo {} KB).", MAX_FILE / 1024), "inputSchema": obj(json!({ "tab": tab, "path": { "type": "string" } }), &["tab", "path"]) }),
        json!({ "name": "sftp_write", "description": format!("Crea o reemplaza un archivo de texto en el servidor (máximo {} KB).", MAX_FILE / 1024), "inputSchema": obj(json!({ "tab": tab, "path": { "type": "string" }, "content": { "type": "string" } }), &["tab", "path", "content"]) }),
        json!({ "name": "sftp_upload", "description": "Sube un archivo del equipo del usuario al servidor.", "inputSchema": obj(json!({
            "tab": tab,
            "local_path": { "type": "string", "description": "Ruta absoluta en el equipo del usuario." },
            "remote_path": { "type": "string", "description": "Ruta completa de destino en el servidor." }
        }), &["tab", "local_path", "remote_path"]) }),
        json!({ "name": "sftp_download", "description": "Descarga un archivo del servidor al equipo del usuario. No reemplaza archivos existentes ni descarga tipos ejecutables.", "inputSchema": obj(json!({
            "tab": tab,
            "remote_path": { "type": "string" },
            "local_path": { "type": "string", "description": "Ruta absoluta de destino en el equipo del usuario." }
        }), &["tab", "remote_path", "local_path"]) }),
    ]
}

fn text_of(v: &Value) -> String {
    v.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string()
}

fn is_abs(p: &str) -> bool {
    Path::new(p).is_absolute()
}

/// Normaliza "C:\a\..\b" sin tocar el disco (como path.resolve).
fn resolve(p: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for c in Path::new(p).components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

async fn run_tool(name: &str, a: &Value, ctx: &CallCtx) -> Result<Value, String> {
    match name {
        "list_sessions" => {
            let all = store::load_sessions();
            let list: Vec<Value> = all
                .iter()
                .filter(|s| s.allow_agents)
                .map(|s| json!({ "id": s.id, "nombre": s.name, "carpeta": s.folder, "host": s.host, "puerto": s.port, "usuario": s.username, "autenticacion": s.auth_type }))
                .collect();
            let others = all.len() - list.len();
            Ok(json!({ "sesiones": list, "nota": format!("{others} sesiones más no están habilitadas para agentes. El usuario las habilita editando la sesión.") }))
        }
        "list_consoles" => {
            if !mcp_settings().allow_local {
                return Ok(json!({ "consolas": [], "nota": "El usuario no habilitó las consolas locales para agentes." }));
            }
            let list: Vec<Value> = local::list_shells().await.into_iter().map(|s| json!({ "id": s.id, "nombre": s.name })).collect();
            Ok(json!({ "consolas": list }))
        }
        "list_tabs" => {
            let mut ids: Vec<String> = state().conns.lock().unwrap().keys().cloned().collect();
            ids.extend(state().locals.lock().unwrap().keys().cloned());
            ids.sort();
            let tabs: Vec<Value> = ids
                .iter()
                .filter_map(|id| tab_info(id))
                .map(|t| {
                    let mut v = t.json();
                    let p = if perm(&t.tab).all { "todo permitido" } else { "cada acción pide aprobación" };
                    v.as_object_mut().unwrap().insert("permiso".into(), json!(p));
                    v
                })
                .collect();
            Ok(json!({ "pestañas": tabs }))
        }
        "open_session" => {
            let id = a.get("session_id").and_then(|v| v.as_str()).unwrap_or("");
            let s = allowed_sessions().into_iter().find(|x| x.id == id).ok_or("Sesión no encontrada o no habilitada para agentes. Usa list_sessions.")?;
            must(ctx, &format!("Un agente quiere conectarse a \"{}\"", s.name), &format!("{}@{}:{}", s.username, s.host, s.port), None).await?;
            let r = renderer("open", json!({ "sessionId": s.id }), 5 * 60_000).await?;
            if r.get("ok") != Some(&Value::Bool(true)) {
                return Err(r.get("error").and_then(|e| e.as_str()).unwrap_or("No se pudo conectar.").to_string());
            }
            let tab = r.get("connId").and_then(|v| v.as_str()).unwrap_or("").to_string();
            set_read(&tab);
            Ok(json!({ "tab": tab, "nombre": s.name, "estado": "conectada" }))
        }
        "open_console" => {
            if !mcp_settings().allow_local {
                return Err("El usuario no habilitó las consolas locales para agentes.".into());
            }
            let id = a.get("console_id").and_then(|v| v.as_str()).unwrap_or("");
            let sh = local::list_shells().await.into_iter().find(|x| x.id == id).ok_or("Consola no disponible. Usa list_consoles.")?;
            must(ctx, &format!("Un agente quiere abrir una consola local: {}", sh.name), "Los comandos que ejecute ahí corren en este equipo, con tu usuario.", None).await?;
            let r = renderer("open", json!({ "shell": { "id": sh.id, "name": sh.name } }), 60_000).await?;
            if r.get("ok") != Some(&Value::Bool(true)) {
                return Err(r.get("error").and_then(|e| e.as_str()).unwrap_or("No se pudo abrir la consola.").to_string());
            }
            let tab = r.get("connId").and_then(|v| v.as_str()).unwrap_or("").to_string();
            set_read(&tab);
            Ok(json!({ "tab": tab, "nombre": sh.name, "estado": "abierta" }))
        }
        "read_tab" => {
            let t = get_tab(a.get("tab").unwrap_or(&Value::Null), false)?;
            let p = perm(&t.tab);
            if !p.read && !p.all {
                must(ctx, &format!("Un agente quiere leer la pestaña \"{}\"", t.nombre), "Podrá leer lo que se muestra en esta pestaña mientras siga abierta.", Some(&t.tab)).await?;
                set_read(&t.tab);
            }
            let n = int(a, "lines").unwrap_or(200).clamp(1, 2000);
            let text = text_of(&renderer("read", json!({ "connId": t.tab, "lines": n }), 15000).await?);
            let out = tail(&text);
            Ok(Value::String(if out.is_empty() { "(pestaña vacía)".into() } else { out }))
        }
        "run_command" => {
            let t = get_tab(a.get("tab").unwrap_or(&Value::Null), false)?;
            let cmd = s(a, "command", MAX_CMD)?.replace("\r\n", "\n").replace('\r', "\n");
            let cmd = cmd.trim_end_matches('\n').to_string();
            if cmd.chars().any(|c| matches!(c as u32, 0x00..=0x08 | 0x0b..=0x1f | 0x7f)) {
                return Err("El comando contiene caracteres de control. Para teclas especiales usa send_keys.".into());
            }
            if !BUSY.lock().unwrap().insert(t.tab.clone()) {
                return Err("Ya hay un comando del agente en curso en esta pestaña.".into());
            }
            struct Done(String);
            impl Drop for Done {
                fn drop(&mut self) {
                    BUSY.lock().unwrap().remove(&self.0);
                }
            }
            let _done = Done(t.tab.clone());
            must(ctx, &format!("Un agente quiere ejecutar un comando en \"{}\" ({})", t.nombre, t.destino), &cmd, Some(&t.tab)).await?;
            get_tab(&json!(t.tab), false)?; // pudo cerrarse mientras se esperaba la aprobación
            set_read(&t.tab);
            let mark = renderer("mark", json!({ "connId": t.tab }), 15000).await?.get("mark").cloned().unwrap_or(Value::Null);
            write_tab(&t.tab, &format!("{}\r", cmd.replace('\n', "\r")));
            let secs = int(a, "timeout_seconds").unwrap_or(60).clamp(1, 600) as u64;
            let (text, st) = wait_quiet(&t.tab, &mark, Duration::from_secs(secs)).await?;
            let _ = renderer("unmark", json!({ "connId": t.tab, "mark": mark }), 15000).await;
            Ok(Value::String(format!("{}\n\n[{st}]", tail(&text))))
        }
        "send_keys" => {
            let t = get_tab(a.get("tab").unwrap_or(&Value::Null), false)?;
            let text = match a.get("text") {
                None | Some(Value::Null) => "",
                Some(Value::String(x)) => x.as_str(),
                Some(_) => return Err("\"text\" debe ser texto simple de hasta 200 caracteres.".into()),
            };
            if text.chars().count() > 200 || text.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7f) {
                return Err("\"text\" debe ser texto simple de hasta 200 caracteres.".into());
            }
            let list: Vec<String> = match a.get("keys") {
                None | Some(Value::Null) => vec![],
                Some(Value::Array(k)) if k.len() <= 20 => {
                    let mut v = Vec::new();
                    for x in k {
                        match x.as_str().filter(|n| keys().any(|k| k.0 == *n)) {
                            Some(n) => v.push(n.to_string()),
                            None => return Err("\"keys\" contiene teclas no admitidas.".into()),
                        }
                    }
                    v
                }
                Some(_) => return Err("\"keys\" contiene teclas no admitidas.".into()),
            };
            if text.is_empty() && list.is_empty() {
                return Err("Indica \"text\" o \"keys\".".into());
            }
            let mut detail = Vec::new();
            if !text.is_empty() {
                detail.push(format!("Texto: {text}"));
            }
            if !list.is_empty() {
                detail.push(format!("Teclas: {}", list.join(", ")));
            }
            must(ctx, &format!("Un agente quiere enviar teclas a \"{}\" ({})", t.nombre, t.destino), &detail.join("\n"), Some(&t.tab)).await?;
            get_tab(&json!(t.tab), false)?;
            set_read(&t.tab);
            let seq: String = list.iter().map(|n| keys().find(|k| k.0 == n).map(|k| k.1).unwrap_or("")).collect();
            write_tab(&t.tab, &format!("{text}{seq}"));
            tokio::time::sleep(Duration::from_secs(1)).await;
            let out = text_of(&renderer("read", json!({ "connId": t.tab, "lines": 40 }), 15000).await?);
            Ok(Value::String(tail(&out)))
        }
        "create_session" => {
            let name = s(a, "name", 80)?.trim().to_string();
            let host = s(a, "host", 255)?.trim().to_string();
            let username = s(a, "username", 64)?.trim().to_string();
            if !host.chars().all(|c| c.is_ascii_alphanumeric() || "._:-".contains(c)) {
                return Err("\"host\" no es un nombre o IP válido.".into());
            }
            if !username.chars().all(|c| c.is_ascii_alphanumeric() || "._@-".contains(c)) {
                return Err("\"username\" no es válido.".into());
            }
            let port = match a.get("port") {
                None => 22,
                Some(_) => match int(a, "port") {
                    Some(p) if (1..=65535).contains(&p) => p,
                    _ => return Err("\"port\" no es válido.".into()),
                },
            };
            let auth = match a.get("auth") {
                None => "key",
                Some(Value::String(x)) if ["password", "key", "agent"].contains(&x.as_str()) => x.as_str(),
                Some(_) => return Err("\"auth\" no es válido.".into()),
            };
            let folder = if a.get("folder").is_none() { String::new() } else { s(a, "folder", 80)?.trim().to_string() };
            let key_path = if auth == "key" && a.get("key_path").is_some() { s(a, "key_path", 400)?.trim().to_string() } else { String::new() };
            let auth_text = match auth {
                "password" => "contraseña".to_string(),
                "key" => format!("clave privada{}", if key_path.is_empty() { String::new() } else { format!(" ({key_path})") }),
                _ => "agente SSH".into(),
            };
            let folder_text = if folder.is_empty() { String::new() } else { format!("\nCarpeta: {folder}") };
            must(
                ctx,
                &format!("Un agente quiere crear la sesión \"{name}\""),
                &format!("{username}@{host}:{port}\nAutenticación: {auth_text}{folder_text}\n\nQuedará habilitada para agentes."),
                None,
            )
            .await?;
            let saved = store::save_session(&json!({ "name": name, "folder": folder, "host": host, "port": port, "username": username, "authType": auth, "keyPath": key_path, "tunnels": [], "allowAgents": true }))?;
            crate::emit("sessions:changed", json!([]));
            Ok(json!({ "id": saved["id"], "nombre": saved["name"], "nota": "Sesión creada. Ábrela con open_session." }))
        }
        "sftp_list" => {
            let t = get_tab(a.get("tab").unwrap_or(&Value::Null), true)?;
            let target = if a.get("path").is_none() { ".".to_string() } else { s(a, "path", 1000)?.to_string() };
            must(ctx, &format!("Un agente quiere listar una carpeta en \"{}\"", t.nombre), &target, Some(&t.tab)).await?;
            let (_c, sf) = sftp::get_sftp(&t.tab).await?;
            let real = sf.canonicalize(target).await.map_err(sftp::err)?;
            let dir = sf.read_dir(real.clone()).await.map_err(sftp::err)?;
            let mut items: Vec<(String, Value)> = dir
                .map(|e| {
                    let ft = e.file_type();
                    let tipo = if ft.is_dir() { "carpeta" } else if ft.is_symlink() { "enlace" } else { "archivo" };
                    let n = e.file_name();
                    (n.clone(), json!({ "nombre": n, "tipo": tipo, "bytes": e.metadata().size.unwrap_or(0) }))
                })
                .collect();
            items.sort_by(|x, y| x.0.to_lowercase().cmp(&y.0.to_lowercase()));
            Ok(json!({ "carpeta": real, "elementos": items.into_iter().map(|x| x.1).collect::<Vec<_>>() }))
        }
        "sftp_read" => {
            let t = get_tab(a.get("tab").unwrap_or(&Value::Null), true)?;
            let file = s(a, "path", 1000)?.to_string();
            must(ctx, &format!("Un agente quiere leer un archivo en \"{}\"", t.nombre), &file, Some(&t.tab)).await?;
            let (_c, sf) = sftp::get_sftp(&t.tab).await?;
            let st = sf.metadata(file.clone()).await.map_err(sftp::err)?;
            if st.is_dir() {
                return Err("Es una carpeta. Usa sftp_list.".into());
            }
            let size = st.size.unwrap_or(0);
            if size > MAX_FILE {
                return Err(format!("El archivo pesa {size} bytes: es demasiado grande. Usa sftp_download."));
            }
            let buf = sf.read(file).await.map_err(sftp::err)?;
            if buf.contains(&0) {
                return Err("El archivo es binario. Usa sftp_download.".into());
            }
            Ok(Value::String(String::from_utf8_lossy(&buf).to_string()))
        }
        "sftp_write" => {
            let t = get_tab(a.get("tab").unwrap_or(&Value::Null), true)?;
            let file = s(a, "path", 1000)?.to_string();
            let content = a.get("content").and_then(|c| c.as_str()).ok_or("Falta \"content\".")?;
            let bytes = content.len() as u64;
            if bytes > MAX_FILE {
                return Err("El contenido es demasiado grande. Usa sftp_upload.".into());
            }
            let (_c, sf) = sftp::get_sftp(&t.tab).await?;
            let exists = sf.metadata(file.clone()).await.ok();
            if exists.as_ref().is_some_and(|x| x.is_dir()) {
                return Err("Esa ruta es una carpeta.".into());
            }
            let preview = if content.chars().count() > 1200 { format!("{}\n… (continúa)", content.chars().take(1200).collect::<String>()) } else { content.to_string() };
            must(
                ctx,
                &format!("Un agente quiere {} un archivo en \"{}\"", if exists.is_some() { "REEMPLAZAR" } else { "crear" }, t.nombre),
                &format!("{file}\n{bytes} bytes\n\nContenido:\n{preview}"),
                Some(&t.tab),
            )
            .await?;
            let tmp = std::env::temp_dir().join(format!("mi-terminal-agent-{}", sftp::hex(&crate::crypto::random_bytes::<8>())));
            std::fs::write(&tmp, content).map_err(|e| e.to_string())?;
            let r = sftp::put_file(&t.tab, &tmp, &file, &sftp::rbasename(&file), false).await;
            let _ = std::fs::remove_file(&tmp);
            r?;
            Ok(Value::String(format!("Archivo guardado: {file} ({bytes} bytes).")))
        }
        "sftp_upload" => {
            let t = get_tab(a.get("tab").unwrap_or(&Value::Null), true)?;
            let lp = s(a, "local_path", 1000)?.to_string();
            let remote = s(a, "remote_path", 1000)?.to_string();
            if !is_abs(&lp) {
                return Err("\"local_path\" debe ser una ruta absoluta.".into());
            }
            let local = resolve(&lp);
            let meta = std::fs::metadata(&local).ok().filter(|m| m.is_file()).ok_or("El archivo local no existe.")?;
            must(
                ctx,
                &format!("Un agente quiere subir un archivo a \"{}\"", t.nombre),
                &format!("Desde este equipo: {}\nAl servidor: {remote}\n{} bytes", local.display(), meta.len()),
                Some(&t.tab),
            )
            .await?;
            let name = local.file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
            sftp::put_file(&t.tab, &local, &remote, &name, true).await?;
            Ok(Value::String(format!("Archivo subido: {remote} ({} bytes).", meta.len())))
        }
        "sftp_download" => {
            let t = get_tab(a.get("tab").unwrap_or(&Value::Null), true)?;
            let remote = s(a, "remote_path", 1000)?.to_string();
            let lp = s(a, "local_path", 1000)?.to_string();
            if !is_abs(&lp) {
                return Err("\"local_path\" debe ser una ruta absoluta.".into());
            }
            let local = resolve(&lp);
            let name = local.file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
            if sftp::is_runnable(&name) {
                return Err("No se descargan archivos de tipo ejecutable o sin extensión.".into());
            }
            if local.exists() {
                return Err("Ya existe un archivo con ese nombre en el equipo. Elige otro.".into());
            }
            if !local.parent().is_some_and(|p| p.is_dir()) {
                return Err("La carpeta de destino no existe.".into());
            }
            must(ctx, &format!("Un agente quiere descargar un archivo desde \"{}\"", t.nombre), &format!("Del servidor: {remote}\nA este equipo: {}", local.display()), Some(&t.tab)).await?;
            sftp::get_file(&t.tab, &remote, &local, &name, false).await?;
            Ok(Value::String(format!("Archivo descargado: {}", local.display())))
        }
        _ => Err(format!("Herramienta desconocida: {name}")),
    }
}

// Registro de lo que pidió cada agente (sin contenidos de archivos).
fn brief(args: &Value) -> Value {
    let mut m = Map::new();
    if let Some(o) = args.as_object() {
        for (k, v) in o {
            let b = if k == "content" {
                json!(format!("({} caracteres)", v.as_str().map(|x| x.encode_utf16().count()).unwrap_or(0)))
            } else if let Some(x) = v.as_str() {
                json!(x.chars().take(300).collect::<String>())
            } else {
                v.clone()
            };
            m.insert(k.clone(), b);
        }
    }
    Value::Object(m)
}

pub fn exists(name: &str) -> bool {
    list().iter().any(|t| t["name"] == name)
}

pub async fn call(name: &str, args: Value, ctx: CallCtx) -> Result<Value, String> {
    let r = run_tool(name, &args, &ctx).await;
    let resultado = match &r {
        Ok(_) => "ok".to_string(),
        Err(e) => format!("error: {e}"),
    };
    log(json!({ "herramienta": name, "datos": brief(&args), "resultado": resultado }));
    r
}

// ---------- Permisos desde la app ----------

/// Al cerrarse o desconectarse una pestaña se pierden sus permisos.
pub fn forget(id: &str) {
    let had = PERMS.lock().unwrap().remove(id).map(|p| p.all).unwrap_or(false);
    if had {
        crate::emit("agent:perm", json!([id, false]));
    }
}

/// El usuario da permiso total desde la propia app (menú de la pestaña).
pub fn grant(id: &str) -> bool {
    if tab_info(id).is_none() {
        return false;
    }
    grant_all(id);
    true
}

pub fn revoke(id: &str) {
    if let Some(p) = PERMS.lock().unwrap().get_mut(id) {
        *p = Perm::default();
    }
    crate::emit("agent:perm", json!([id, false]));
}
