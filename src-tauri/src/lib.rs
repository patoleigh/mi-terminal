// Mi Terminal: proceso principal. Ventana, sesiones guardadas, SSH, SFTP, túneles, consolas
// locales y acceso de agentes por MCP. La interfaz (HTML + xterm.js) solo usa los comandos
// de esta lista.
mod agent;
mod crypto;
mod dialogs;
mod local;
mod mcp;
mod sftp;
mod ssh;
mod stats;
mod store;

use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Instant;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder};

pub struct State {
    pub conns: Mutex<HashMap<String, Arc<ssh::Conn>>>,
    pub locals: Mutex<HashMap<String, Arc<local::LocalPty>>>,
    pub activity: Mutex<HashMap<String, Instant>>, // última vez que cada pestaña escribió algo
    pub dropped: Mutex<Vec<PathBuf>>,              // archivos que el usuario soltó en la ventana
    pub mcp: Mutex<(Option<mcp::Server>, String)>, // servidor y último error
}

static STATE: LazyLock<State> = LazyLock::new(|| State {
    conns: Mutex::new(HashMap::new()),
    locals: Mutex::new(HashMap::new()),
    activity: Mutex::new(HashMap::new()),
    dropped: Mutex::new(Vec::new()),
    mcp: Mutex::new((None, String::new())),
});
static APP: OnceLock<AppHandle> = OnceLock::new();

pub fn state() -> &'static State {
    &STATE
}
pub fn app() -> &'static AppHandle {
    APP.get().expect("app sin iniciar")
}

pub fn emit(channel: &str, payload: Value) {
    if let Some(a) = APP.get() {
        let _ = a.emit_to("main", channel, payload);
    }
}

pub fn send_data(conn_id: &str, text: String) {
    if text.is_empty() {
        return;
    }
    state().activity.lock().unwrap().insert(conn_id.to_string(), Instant::now());
    emit("ssh:data", json!([conn_id, text]));
}

pub fn status(conn_id: &str, msg: &str) {
    emit("ssh:status", json!([conn_id, msg]));
}

pub fn forget_tab(conn_id: &str) {
    state().activity.lock().unwrap().remove(conn_id);
    agent::forget(conn_id);
}

pub fn remove_conn_if_current(id: &str, conn: &Arc<ssh::Conn>) -> bool {
    let mut m = state().conns.lock().unwrap();
    if m.get(id).is_some_and(|c| Arc::ptr_eq(c, conn)) {
        m.remove(id);
        true
    } else {
        false
    }
}

type R<T> = Result<T, String>;

// ---------- Sesiones ----------

#[tauri::command]
fn sessions_list() -> Vec<Value> {
    store::load_sessions().iter().map(|s| s.public()).collect()
}

#[tauri::command]
fn sessions_save(input: Value) -> R<Value> {
    store::save_session(&input)
}

#[tauri::command]
fn sessions_delete(id: String) -> R<()> {
    let list: Vec<store::Session> = store::load_sessions().into_iter().filter(|s| s.id != id).collect();
    store::write_sessions(&list)
}

#[tauri::command]
async fn pick_key(window: tauri::WebviewWindow) -> Option<String> {
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default();
    tokio::task::spawn_blocking(move || {
        rfd::FileDialog::new()
            .set_title("Elegir clave privada")
            .set_directory(home.join(".ssh"))
            .set_parent(&window)
            .pick_file()
            .map(|p| p.to_string_lossy().to_string())
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command]
fn hosts_forget(session_id: String) -> R<bool> {
    ssh::forget_host(&session_id)
}

#[tauri::command]
fn clipboard_read() -> String {
    arboard::Clipboard::new().and_then(|mut c| c.get_text()).unwrap_or_default()
}

#[tauri::command]
fn clipboard_write(text: String) {
    if let Ok(mut c) = arboard::Clipboard::new() {
        let _ = c.set_text(text);
    }
}

// ---------- SSH y consolas locales ----------
// Las consolas locales usan los mismos canales: para la interfaz son una pestaña más.

#[tauri::command]
async fn ssh_connect(conn_id: String, session_id: String, password: Option<String>, cols: u32, rows: u32) -> R<Value> {
    ssh::connect(conn_id, session_id, password, cols, rows).await
}

// Sin "async": se atienden en orden, así las teclas nunca llegan desordenadas.
#[tauri::command]
fn ssh_write(id: String, data: String) {
    if let Some(p) = local::get(&id) {
        return p.write(data.as_bytes());
    }
    if let Some(c) = ssh::get(&id) {
        c.write(data.as_bytes());
    }
}

#[tauri::command]
fn ssh_resize(id: String, cols: u32, rows: u32) {
    let (cols, rows) = (cols.clamp(1, 1000), rows.clamp(1, 1000));
    if let Some(p) = local::get(&id) {
        return p.resize(cols as u16, rows as u16);
    }
    if let Some(c) = ssh::get(&id) {
        let _ = c.input.send(ssh::Input::Resize(cols, rows));
    }
}

#[tauri::command]
fn ssh_disconnect(id: String) {
    if local::get(&id).is_some() {
        return local::close(&id);
    }
    if let Some(c) = ssh::get(&id) {
        let _ = c.input.send(ssh::Input::Close);
    }
}

#[tauri::command]
async fn local_shells() -> Vec<Value> {
    local::list_shells().await.into_iter().map(|s| json!({ "id": s.id, "name": s.name })).collect()
}

#[tauri::command]
async fn local_open(conn_id: String, shell_id: String, cols: u32, rows: u32) -> R<Value> {
    local::open(conn_id, shell_id, cols, rows).await?;
    Ok(json!({ "ok": true }))
}

// ---------- SFTP ----------

#[tauri::command]
async fn sftp_home(id: String) -> R<String> {
    sftp::home(&id).await
}

#[tauri::command]
async fn sftp_list(id: String, dir: String) -> R<Value> {
    sftp::list(&id, dir).await
}

#[tauri::command]
async fn sftp_download(window: tauri::WebviewWindow, id: String, remote: String) -> R<Value> {
    ssh::get(&id).ok_or("Sin conexión")?;
    let name = sftp::safe_name(&sftp::rbasename(&remote));
    let downloads = std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join("Downloads")).unwrap_or_default();
    let n = name.clone();
    let target = tokio::task::spawn_blocking(move || {
        rfd::FileDialog::new().set_title("Guardar archivo").set_directory(downloads).set_file_name(n).set_parent(&window).save_file()
    })
    .await
    .map_err(|e| e.to_string())?;
    let Some(target) = target else { return Ok(Value::Bool(false)) };
    sftp::get_file(&id, &remote, &target, &name, true).await?;
    Ok(Value::String(target.to_string_lossy().to_string()))
}

#[tauri::command]
async fn sftp_upload(window: tauri::WebviewWindow, id: String, dir: String) -> R<usize> {
    let files = tokio::task::spawn_blocking(move || rfd::FileDialog::new().set_title("Subir archivos").set_parent(&window).pick_files())
        .await
        .map_err(|e| e.to_string())?;
    match files {
        Some(f) => sftp::upload_paths(&id, &dir, f).await,
        None => Ok(0),
    }
}

// Archivos arrastrados a la ventana. Solo se suben los que el usuario soltó de verdad (la
// ventana los informa directamente al proceso principal, no la interfaz).
#[tauri::command]
async fn sftp_upload_dropped(id: String, dir: String) -> R<usize> {
    let paths: Vec<PathBuf> = std::mem::take(&mut *state().dropped.lock().unwrap());
    let files: Vec<PathBuf> = paths.into_iter().filter(|p| p.is_absolute() && p.is_file()).collect();
    sftp::upload_paths(&id, &dir, files).await
}

#[tauri::command]
async fn sftp_mkdir(id: String, path: String) -> R<()> {
    sftp::mkdir(&id, path).await
}

#[tauri::command]
async fn sftp_remove(id: String, path: String, is_dir: bool) -> R<()> {
    sftp::remove(&id, path, is_dir).await
}

#[tauri::command]
async fn sftp_rename(id: String, from: String, to: String) -> R<()> {
    sftp::rename(&id, from, to).await
}

#[tauri::command]
async fn sftp_set_sudo(id: String, on: bool) -> R<bool> {
    sftp::set_sudo(&id, on).await
}

#[tauri::command]
async fn sftp_edit(id: String, remote: String) -> R<String> {
    sftp::edit(&id, remote).await
}

#[tauri::command]
fn editor_get() -> String {
    sftp::editor_name(sftp::get_editor())
}

#[tauri::command]
async fn editor_choose(window: tauri::WebviewWindow) -> R<String> {
    let pf = std::env::var_os("ProgramFiles").map(PathBuf::from).unwrap_or_default();
    let r = tokio::task::spawn_blocking(move || {
        rfd::FileDialog::new().set_title("Elegir editor").set_directory(pf).add_filter("Programas", &["exe"]).set_parent(&window).pick_file()
    })
    .await
    .map_err(|e| e.to_string())?;
    if let Some(p) = r {
        sftp::set_editor(&p.to_string_lossy())?;
    }
    Ok(sftp::editor_name(sftp::get_editor()))
}

#[tauri::command]
fn editor_use_system() -> R<String> {
    sftp::set_editor("system")?;
    Ok(sftp::editor_name(sftp::get_editor()))
}

// ---------- Agentes por MCP (Cursor, Codex, Claude…) ----------
// Apagado por defecto. Al activarlo, la app escucha en 127.0.0.1 y exige un token.

const MCP_PORT: u16 = 47821;

pub struct McpSettings {
    pub enabled: bool,
    pub allow_local: bool,
    pub approval: String, // "agent" = la pregunta aparece dentro del agente; "app" = aviso de Mi Terminal
    pub port: u16,
    pub token: Option<String>,
}

pub fn mcp_settings() -> McpSettings {
    let st = store::read_settings();
    let m = st.get("mcp").cloned().unwrap_or(json!({}));
    let port = m.get("port").and_then(|p| p.as_u64()).filter(|p| (1024..=65535).contains(p)).map(|p| p as u16).unwrap_or(MCP_PORT);
    McpSettings {
        enabled: m.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false),
        allow_local: m.get("allowLocal").and_then(|v| v.as_bool()).unwrap_or(false),
        approval: if m.get("approval").and_then(|v| v.as_str()) == Some("app") { "app".into() } else { "agent".into() },
        port,
        token: m.get("token").and_then(|v| v.as_str()).map(String::from),
    }
}

fn save_mcp_settings(change: Value) -> R<()> {
    let mut st = store::read_settings();
    let cur = mcp_settings();
    let mut m = json!({ "enabled": cur.enabled, "allowLocal": cur.allow_local, "approval": cur.approval, "port": cur.port });
    if let Some(t) = cur.token {
        m["token"] = json!(t);
    }
    if let (Some(o), Some(c)) = (m.as_object_mut(), change.as_object()) {
        for (k, v) in c {
            o.insert(k.clone(), v.clone());
        }
    }
    st.insert("mcp".into(), m);
    store::write_settings(st)
}

pub fn mcp_token() -> String {
    if agent::test_mode() {
        return std::env::var("MI_TERMINAL_TEST_TOKEN").unwrap_or_default();
    }
    crypto::decrypt(mcp_settings().token.as_deref()).unwrap_or_default()
}

fn new_token() -> R<String> {
    let t = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(crypto::random_bytes::<32>());
    crypto::encrypt(&t)?.ok_or("No se pudo cifrar el token".into())
}

async fn apply_mcp() {
    let old = state().mcp.lock().unwrap().0.take();
    if let Some(s) = old {
        s.stop();
    }
    state().mcp.lock().unwrap().1.clear();
    let st = mcp_settings();
    if !st.enabled {
        // Al apagarlo se pierden los permisos dados a los agentes.
        let mut ids: Vec<String> = state().conns.lock().unwrap().keys().cloned().collect();
        ids.extend(state().locals.lock().unwrap().keys().cloned());
        for id in ids {
            agent::revoke(&id);
        }
        return;
    }
    if !agent::test_mode() && st.token.is_none() {
        match new_token() {
            Ok(t) => {
                let _ = save_mcp_settings(json!({ "token": t }));
            }
            Err(e) => {
                state().mcp.lock().unwrap().1 = e;
                return;
            }
        }
    }
    match mcp::start(st.port).await {
        Ok(s) => state().mcp.lock().unwrap().0 = Some(s),
        Err(e) => state().mcp.lock().unwrap().1 = e,
    }
}

fn mcp_url() -> String {
    format!("http://127.0.0.1:{}/mcp", mcp_settings().port)
}

fn mcp_state() -> Value {
    let st = mcp_settings();
    let g = state().mcp.lock().unwrap();
    json!({ "enabled": st.enabled, "allowLocal": st.allow_local, "approval": st.approval, "running": g.0.is_some(), "error": g.1, "url": mcp_url() })
}

#[tauri::command]
fn mcp_get() -> Value {
    mcp_state()
}

#[tauri::command]
async fn mcp_set(change: Value) -> R<Value> {
    let b = |k: &str| change.get(k).and_then(|v| v.as_bool()).unwrap_or(false);
    let approval = if change.get("approval").and_then(|v| v.as_str()) == Some("app") { "app" } else { "agent" };
    save_mcp_settings(json!({ "enabled": b("enabled"), "allowLocal": b("allowLocal"), "approval": approval }))?;
    apply_mcp().await;
    Ok(mcp_state())
}

// Token nuevo: las configuraciones copiadas antes dejan de funcionar.
#[tauri::command]
fn mcp_new_token() -> R<Value> {
    save_mcp_settings(json!({ "token": new_token()? }))?;
    Ok(mcp_state())
}

// El token va directo al portapapeles; la interfaz nunca lo recibe.
#[tauri::command]
fn mcp_copy(kind: String) -> R<bool> {
    let url = mcp_url();
    let token = mcp_token();
    if token.is_empty() {
        return Err("Activa primero el acceso de agentes.".into());
    }
    let auth = format!("Bearer {token}");
    let text = match kind.as_str() {
        "claude" => format!("claude mcp add --transport http mi-terminal {url} --header \"Authorization: {auth}\""),
        "cursor" => serde_json::to_string_pretty(&json!({ "mcpServers": { "mi-terminal": { "url": url, "headers": { "Authorization": auth } } } })).unwrap(),
        "codex" => format!("[mcp_servers.mi-terminal]\nurl = \"{url}\"\nhttp_headers = {{ \"Authorization\" = \"{auth}\" }}\n"),
        "token" => token,
        _ => return Err("Opción no válida".into()),
    };
    let mut c = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    c.set_text(text).map_err(|e| e.to_string())?;
    Ok(true)
}

#[tauri::command]
fn agent_respond(req_id: String, res: Value) {
    agent::respond(&req_id, res);
}

#[tauri::command]
fn agent_revoke(id: String) {
    agent::revoke(&id);
}

#[tauri::command]
fn agent_grant(id: String) -> bool {
    mcp_settings().enabled && agent::grant(&id)
}

// ---------- Ventana ----------

fn shutdown() {
    let conns: Vec<Arc<ssh::Conn>> = state().conns.lock().unwrap().values().cloned().collect();
    for c in conns {
        let _ = c.input.send(ssh::Input::Close);
    }
    let ids: Vec<String> = state().locals.lock().unwrap().keys().cloned().collect();
    for id in ids {
        local::close(&id);
    }
    if let Some(s) = state().mcp.lock().unwrap().0.take() {
        s.stop();
    }
    let _ = std::fs::remove_dir_all(sftp::edit_base());
}

fn is_app_url(url: &tauri::Url) -> bool {
    matches!(url.scheme(), "tauri") || (url.scheme() == "http" && url.host_str() == Some("tauri.localhost"))
}

pub fn run() {
    // En la versión instalada no se permite abrir la ventana con depuración remota:
    // cualquiera que la lance así podría controlarla.
    if !cfg!(debug_assertions) {
        std::env::remove_var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS");
    }
    store::init_data_dir();
    // Copias temporales que hayan quedado de un cierre inesperado.
    let _ = std::fs::remove_dir_all(sftp::edit_base());

    let mut builder = tauri::Builder::default();
    // Una sola instancia: dos ventanas guardando sesiones a la vez podrían pisarse.
    if !store::custom_data_dir() {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
        }));
    }
    builder
        .setup(|app| {
            let _ = APP.set(app.handle().clone());
            let mut wb = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                .title("Mi Terminal")
                .inner_size(1280.0, 800.0)
                .min_inner_size(640.0, 400.0)
                .background_color(tauri::window::Color(0x1e, 0x1e, 0x1e, 0xff))
                // Ninguna ventana puede navegar fuera de la app ni abrir otras.
                .on_navigation(is_app_url)
                .on_new_window(|_url, _features| tauri::webview::NewWindowResponse::Deny);
            if store::custom_data_dir() {
                wb = wb.data_directory(store::data_dir().join("EBWebView"));
            }
            // Solo en desarrollo: permite que las pruebas automáticas controlen la ventana.
            if cfg!(debug_assertions) {
                if let Ok(port) = std::env::var("MI_TERMINAL_CDP_PORT") {
                    if port.chars().all(|c| c.is_ascii_digit()) {
                        wb = wb.additional_browser_args(&format!(
                            "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --remote-debugging-port={port}"
                        ));
                    }
                }
            } else {
                wb = wb.devtools(false);
            }
            let win = wb.build()?;
            let w2 = win.clone();
            win.on_window_event(move |e| {
                use tauri::{DragDropEvent, WindowEvent};
                if let WindowEvent::DragDrop(d) = e {
                    let scale = w2.scale_factor().unwrap_or(1.0);
                    match d {
                        DragDropEvent::Enter { position, .. } | DragDropEvent::Over { position } => {
                            emit("file:drag", json!([position.x / scale, position.y / scale]));
                        }
                        DragDropEvent::Drop { paths, position } => {
                            *state().dropped.lock().unwrap() = paths.clone();
                            emit("file:drop", json!([position.x / scale, position.y / scale, paths.len()]));
                        }
                        DragDropEvent::Leave => emit("file:leave", json!([])),
                        _ => {}
                    }
                }
            });
            tauri::async_runtime::spawn(apply_mcp());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            sessions_list,
            sessions_save,
            sessions_delete,
            pick_key,
            hosts_forget,
            clipboard_read,
            clipboard_write,
            ssh_connect,
            ssh_write,
            ssh_resize,
            ssh_disconnect,
            local_shells,
            local_open,
            sftp_home,
            sftp_list,
            sftp_download,
            sftp_upload,
            sftp_upload_dropped,
            sftp_mkdir,
            sftp_remove,
            sftp_rename,
            sftp_set_sudo,
            sftp_edit,
            editor_get,
            editor_choose,
            editor_use_system,
            mcp_get,
            mcp_set,
            mcp_new_token,
            mcp_copy,
            agent_respond,
            agent_revoke,
            agent_grant,
        ])
        .build(tauri::generate_context!())
        .expect("error al iniciar Mi Terminal")
        .run(|_app, e| {
            if let tauri::RunEvent::Exit = e {
                shutdown();
            }
        });
}
