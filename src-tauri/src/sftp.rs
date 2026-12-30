// SFTP: explorador, subidas y descargas con progreso, modo sudo y edición remota (como WinSCP).
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::FileAttributes;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::ssh::{self, Conn};
use crate::{emit, store};

// Con "sudo", el servidor ejecuta sftp-server como root (igual que la opción de WinSCP).
// Requiere sudo sin contraseña, que es lo normal en EC2 con el usuario ubuntu.
const SUDO_SFTP: &str = "sudo -n sh -c 'for p in /usr/lib/openssh/sftp-server /usr/libexec/openssh/sftp-server \
/usr/lib/ssh/sftp-server /usr/libexec/sftp-server; do [ -x \"$p\" ] && exec \"$p\"; done; \
echo sftp-server no encontrado >&2; exit 127'";

const CHUNK: usize = 256 * 1024;

pub struct Edit {
    task: tokio::task::AbortHandle,
    local: PathBuf,
}

pub fn err(e: russh_sftp::client::error::Error) -> String {
    match e {
        russh_sftp::client::error::Error::Status(s) if !s.error_message.is_empty() => s.error_message,
        russh_sftp::client::error::Error::Status(s) => s.status_code.to_string(),
        other => other.to_string(),
    }
}

fn conn(id: &str) -> Result<Arc<Conn>, String> {
    ssh::get(id).ok_or_else(|| "Sin conexión".to_string())
}

async fn open(c: &Conn) -> Result<SftpSession, String> {
    let sudo = c.sudo.load(Ordering::SeqCst);
    let ch = c.handle.channel_open_session().await.map_err(|e| e.to_string())?;
    // SFTP normal se abre como "subsystem"; con sudo, se ejecuta sftp-server con sudo en su lugar.
    let r = if sudo { ch.exec(false, SUDO_SFTP).await } else { ch.request_subsystem(false, "sftp").await };
    r.map_err(|e| e.to_string())?;
    match tokio::time::timeout(Duration::from_secs(20), SftpSession::new(ch.into_stream())).await {
        Ok(Ok(s)) => Ok(s),
        _ if sudo => Err("No se pudo abrir SFTP con sudo: el usuario necesita sudo sin contraseña en el servidor.".into()),
        Ok(Err(e)) => Err(err(e)),
        Err(_) => Err("El servidor no respondió al abrir SFTP.".into()),
    }
}

/// Una sola apertura aunque lleguen varias operaciones a la vez.
pub async fn get_sftp(id: &str) -> Result<(Arc<Conn>, Arc<SftpSession>), String> {
    let c = conn(id)?;
    let mut slot = c.sftp.lock().await;
    if let Some(s) = slot.as_ref() {
        return Ok((c.clone(), s.clone()));
    }
    let s = Arc::new(open(&c).await?);
    *slot = Some(s.clone());
    drop(slot);
    Ok((c, s))
}

/// Si el canal SFTP se cayó, la próxima operación abre uno nuevo.
async fn run<T, F, Fut>(id: &str, f: F) -> Result<T, String>
where
    F: FnOnce(Arc<Conn>, Arc<SftpSession>) -> Fut,
    Fut: std::future::Future<Output = Result<T, russh_sftp::client::error::Error>>,
{
    let (c, s) = get_sftp(id).await?;
    match f(c.clone(), s.clone()).await {
        Ok(v) => Ok(v),
        Err(e) => {
            if !matches!(e, russh_sftp::client::error::Error::Status(_)) {
                let mut slot = c.sftp.lock().await;
                if slot.as_ref().is_some_and(|x| Arc::ptr_eq(x, &s)) {
                    *slot = None;
                }
            }
            Err(err(e))
        }
    }
}

pub fn rdirname(p: &str) -> String {
    let t = p.trim_end_matches('/');
    match t.rfind('/') {
        Some(0) => "/".into(),
        Some(i) => t[..i].into(),
        None => ".".into(),
    }
}
pub fn rbasename(p: &str) -> String {
    p.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string()
}
fn rjoin(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

// Un nombre del servidor puede traer caracteres que Windows no acepta (o "\", que crearía subcarpetas).
pub fn safe_name(n: &str) -> String {
    let mut s: String = n.chars().map(|c| if "<>:\"/\\|?*".contains(c) || (c as u32) < 0x20 { '_' } else { c }).collect();
    let trimmed = s.trim_end_matches(['.', ' ']).len();
    if trimmed < s.len() {
        s.truncate(trimmed);
        s.push('_');
    }
    if s.is_empty() {
        "archivo".into()
    } else {
        s
    }
}

struct Progress {
    id: String,
    name: String,
    last: Instant,
}
impl Progress {
    fn new(id: &str, name: &str) -> Self {
        Progress { id: id.into(), name: name.into(), last: Instant::now() - Duration::from_secs(1) }
    }
    fn step(&mut self, done: u64, total: u64, force: bool) {
        if force || self.last.elapsed() >= Duration::from_millis(100) {
            self.last = Instant::now();
            emit("sftp:progress", json!([self.id, self.name, done, total]));
        }
    }
}

async fn stat_or_none(s: &SftpSession, p: &str) -> Option<FileAttributes> {
    s.metadata(p).await.ok()
}

/// Sube un archivo. Con sudo, lo nuevo quedaría de root: se le da el dueño que ya tenía
/// el archivo o, si es nuevo, el de su carpeta (por ejemplo www-data).
pub async fn put_file(id: &str, local: &Path, remote: &str, name: &str, progress: bool) -> Result<(), String> {
    let mut src = tokio::fs::File::open(local).await.map_err(|e| format!("No se pudo leer {}: {e}", local.display()))?;
    let total = src.metadata().await.map(|m| m.len()).unwrap_or(0);
    let (id, remote, name) = (id.to_string(), remote.to_string(), name.to_string());
    run(&id.clone(), move |c, s| async move {
        let owner = if c.sudo.load(Ordering::SeqCst) {
            match stat_or_none(&s, &remote).await {
                Some(a) => Some(a),
                None => stat_or_none(&s, &rdirname(&remote)).await,
            }
        } else {
            None
        };
        let mut f = s.create(remote.clone()).await?;
        let mut prog = Progress::new(&id, &name);
        let mut buf = vec![0u8; CHUNK];
        let mut done = 0u64;
        loop {
            let n = src.read(&mut buf).await.map_err(|e| russh_sftp::client::error::Error::IO(e.to_string()))?;
            if n == 0 {
                break;
            }
            f.write_all(&buf[..n]).await.map_err(|e| russh_sftp::client::error::Error::IO(e.to_string()))?;
            done += n as u64;
            if progress {
                prog.step(done, total, false);
            }
        }
        f.shutdown().await.map_err(|e| russh_sftp::client::error::Error::IO(e.to_string()))?;
        if progress {
            prog.step(done, total, true);
        }
        if let Some(o) = owner {
            if let (Some(uid), Some(gid)) = (o.uid, o.gid) {
                let mut a = FileAttributes::empty();
                a.uid = Some(uid);
                a.gid = Some(gid);
                let _ = s.set_metadata(remote.clone(), a).await;
            }
        }
        Ok(())
    })
    .await
}

/// Descarga a un archivo local (se crea nuevo o se reemplaza).
pub async fn get_file(id: &str, remote: &str, local: &Path, name: &str, progress: bool) -> Result<(), String> {
    let (id, remote, name, local) = (id.to_string(), remote.to_string(), name.to_string(), local.to_path_buf());
    let tmp = local.with_extension(format!("{}.part", uuid::Uuid::new_v4().simple()));
    let tmp2 = tmp.clone();
    let r = run(&id.clone(), move |_c, s| async move {
        let io = |e: std::io::Error| russh_sftp::client::error::Error::IO(e.to_string());
        let total = s.metadata(remote.clone()).await.ok().and_then(|a| a.size).unwrap_or(0);
        let mut f = s.open(remote.clone()).await?;
        let mut dst = tokio::fs::File::create(&tmp2).await.map_err(io)?;
        let mut prog = Progress::new(&id, &name);
        let mut buf = vec![0u8; CHUNK];
        let mut done = 0u64;
        loop {
            let n = f.read(&mut buf).await.map_err(io)?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n]).await.map_err(io)?;
            done += n as u64;
            if progress {
                prog.step(done, total, false);
            }
        }
        dst.flush().await.map_err(io)?;
        if progress {
            prog.step(done, total, true);
        }
        Ok(())
    })
    .await;
    match r {
        Ok(()) => tokio::fs::rename(&tmp, &local).await.map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            e.to_string()
        }),
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            Err(e)
        }
    }
}

// ---------- Operaciones de la interfaz ----------

pub async fn set_sudo(id: &str, on: bool) -> Result<bool, String> {
    let c = conn(id)?;
    c.sudo.store(on, Ordering::SeqCst);
    // Se cierra el canal actual; la próxima operación abre uno nuevo con el modo elegido.
    if let Some(s) = c.sftp.lock().await.take() {
        let _ = s.close().await;
    }
    store::set_sftp_sudo(&c.session_id, on);
    Ok(on)
}

pub async fn home(id: &str) -> Result<String, String> {
    run(id, |_c, s| async move { s.canonicalize(".").await }).await
}

pub async fn list(id: &str, dir: String) -> Result<Value, String> {
    let items = run(id, |_c, s| async move { s.read_dir(dir).await }).await?;
    let mut v: Vec<(bool, String, Value)> = items
        .map(|e| {
            let m = e.metadata();
            let name = e.file_name();
            let is_dir = e.file_type().is_dir();
            let val = json!({
                "name": name,
                "isDir": is_dir,
                "isLink": e.file_type().is_symlink(),
                "size": m.size.unwrap_or(0),
                "mtime": m.mtime.unwrap_or(0) as u64 * 1000,
            });
            (is_dir, name, val)
        })
        .collect();
    v.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase())).then_with(|| a.1.cmp(&b.1)));
    Ok(Value::Array(v.into_iter().map(|x| x.2).collect()))
}

pub async fn mkdir(id: &str, p: String) -> Result<(), String> {
    run(id, |c, s| async move {
        let owner = if c.sudo.load(Ordering::SeqCst) { stat_or_none(&s, &rdirname(&p)).await } else { None };
        s.create_dir(p.clone()).await?;
        if let Some(o) = owner {
            if let (Some(uid), Some(gid)) = (o.uid, o.gid) {
                let mut a = FileAttributes::empty();
                a.uid = Some(uid);
                a.gid = Some(gid);
                let _ = s.set_metadata(p, a).await;
            }
        }
        Ok(())
    })
    .await
}

pub async fn remove(id: &str, p: String, is_dir: bool) -> Result<(), String> {
    run(id, |_c, s| async move { if is_dir { s.remove_dir(p).await } else { s.remove_file(p).await } }).await
}

pub async fn rename(id: &str, from: String, to: String) -> Result<(), String> {
    run(id, |_c, s| async move { s.rename(from, to).await }).await
}

pub async fn upload_paths(id: &str, dir: &str, paths: Vec<PathBuf>) -> Result<usize, String> {
    let n = paths.len();
    for p in paths {
        let name = p.file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
        put_file(id, &p, &rjoin(dir, &name), &name, true).await?;
    }
    Ok(n)
}

// ---------- Editar archivos remotos (como WinSCP) ----------
// Se descarga una copia temporal, se abre en el editor y cada vez que se guarda se sube sola.

pub fn edit_base() -> PathBuf {
    std::env::temp_dir().join("mi-terminal-edit")
}

fn vscode_paths() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(l) = std::env::var_os("LOCALAPPDATA") {
        v.push(PathBuf::from(l).join("Programs").join("Microsoft VS Code").join("Code.exe"));
    }
    if let Some(p) = std::env::var_os("ProgramFiles") {
        v.push(PathBuf::from(p).join("Microsoft VS Code").join("Code.exe"));
    }
    v
}

/// Editor: el elegido por el usuario, si no VS Code si está instalado, si no el predeterminado de Windows.
pub fn get_editor() -> Option<PathBuf> {
    let st = store::read_settings();
    match st.get("editor").and_then(|v| v.as_str()) {
        Some("system") => return None,
        Some(p) if Path::new(p).exists() => return Some(PathBuf::from(p)),
        _ => {}
    }
    vscode_paths().into_iter().find(|p| p.exists())
}

pub fn editor_name(p: Option<PathBuf>) -> String {
    match p {
        Some(p) => p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default(),
        None => "Predeterminado de Windows".into(),
    }
}

pub fn set_editor(v: &str) -> Result<(), String> {
    let mut st = store::read_settings();
    st.insert("editor".into(), Value::String(v.into()));
    store::write_settings(st)
}

// Tipos que Windows ejecuta (o que lanzan otro programa) al abrirlos con doble clic.
const RUNNABLE_EXT: &str = "exe com scr pif cpl msi msp mst msc bat cmd ps1 ps1xml psc1 psd1 psm1 vbs vbe js jse wsf wsh ws \
hta lnk url reg inf scf jar appref-ms application gadget chm hlp sct shb shs xbap settingcontent-ms \
library-ms search-ms searchconnector-ms diagcab appx appxbundle msix msixbundle py pyw pyz rb pl \
iso img vhd vhdx dll ocx sys drv lib job";

pub fn is_runnable(name: &str) -> bool {
    let ext = match name.rfind('.') {
        Some(i) if i > 0 => name[i + 1..].to_lowercase(),
        _ => String::new(),
    };
    ext.is_empty() || RUNNABLE_EXT.split(' ').any(|e| e == ext)
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

fn stop_edit(c: &Conn, remote: &str) {
    if let Some(e) = c.edits.lock().unwrap().remove(remote) {
        e.task.abort();
        if let Some(dir) = e.local.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

pub fn stop_edits(conn_id: &str, c: &Conn) {
    for (_, e) in c.edits.lock().unwrap().drain() {
        e.task.abort();
    }
    let _ = std::fs::remove_dir_all(edit_base().join(conn_id));
}

pub async fn edit(id: &str, remote: String) -> Result<String, String> {
    let c = conn(id)?;
    let name = safe_name(&rbasename(&remote));
    if let Some(prev) = c.edits.lock().unwrap().remove(&remote) {
        prev.task.abort();
    }
    let dir = edit_base().join(id).join(hex(&crate::crypto::random_bytes::<4>()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let local = dir.join(&name);
    get_file(id, &remote, &local, &name, true).await?;

    let editor = get_editor();
    // Con el programa predeterminado de Windows, un archivo .bat, .exe, .js, etc. se ejecutaría.
    // Un servidor comprometido podría aprovecharlo, así que esos tipos nunca se abren así.
    if editor.is_none() && is_runnable(&name) {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(format!(
            "\"{name}\" es de un tipo que Windows ejecutaría en vez de abrir. Por seguridad no se abre: elige un editor (botón Editor) o usa \"Descargar\"."
        ));
    }

    // Vigila el archivo: cada vez que cambia, espera un momento (el editor puede guardar en
    // varias escrituras) y lo sube.
    let watch = {
        let (id, remote, name, local) = (id.to_string(), remote.clone(), name.clone(), local.clone());
        tokio::spawn(async move {
            let mut last = mtime(&local);
            loop {
                tokio::time::sleep(Duration::from_millis(700)).await;
                let now = mtime(&local);
                if now.is_none() || now == last {
                    continue;
                }
                last = now;
                tokio::time::sleep(Duration::from_millis(400)).await;
                while mtime(&local) != last {
                    last = mtime(&local);
                    tokio::time::sleep(Duration::from_millis(400)).await;
                }
                let r = put_file(&id, &local, &remote, &name, true).await;
                emit("sftp:edited", json!([id, remote, r.err()]));
            }
        })
    };
    c.edits.lock().unwrap().insert(remote.clone(), Edit { task: watch.abort_handle(), local: local.clone() });

    match &editor {
        Some(exe) => {
            if let Err(e) = std::process::Command::new(exe).arg(&local).spawn() {
                stop_edit(&c, &remote);
                return Err(format!("No se pudo abrir el editor: {e}"));
            }
        }
        None => {
            if crate::dialogs::open_with_system(&local).is_err() {
                stop_edit(&c, &remote);
                return Err(format!("Windows no sabe con qué abrir \"{name}\". Elige un editor en el panel SFTP."));
            }
        }
    }
    Ok(editor_name(editor))
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}
