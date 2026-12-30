// Almacenamiento: carpeta de datos, JSON con escritura segura y sesiones guardadas.
// Usa la misma carpeta y el mismo formato que la versión anterior (%APPDATA%\mi-terminal),
// así las sesiones, huellas y ajustes siguen funcionando.
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::crypto;

static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
static CUSTOM_DIR: OnceLock<bool> = OnceLock::new();

/// Se respeta --user-data-dir para poder probar con datos aparte.
pub fn init_data_dir() {
    let args: Vec<String> = std::env::args().collect();
    let mut custom = None;
    for (i, a) in args.iter().enumerate() {
        if let Some(v) = a.strip_prefix("--user-data-dir=") {
            custom = Some(PathBuf::from(v));
        } else if a == "--user-data-dir" {
            custom = args.get(i + 1).map(PathBuf::from);
        }
    }
    let _ = CUSTOM_DIR.set(custom.is_some());
    let dir = custom.unwrap_or_else(|| {
        let appdata = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        appdata.join("mi-terminal")
    });
    let _ = std::fs::create_dir_all(&dir);
    let _ = DATA_DIR.set(dir);
}

pub fn data_dir() -> PathBuf {
    DATA_DIR.get().cloned().expect("carpeta de datos sin iniciar")
}
pub fn custom_data_dir() -> bool {
    *CUSTOM_DIR.get().unwrap_or(&false)
}

pub fn sessions_file() -> PathBuf {
    data_dir().join("sessions.json")
}
pub fn known_hosts_file() -> PathBuf {
    data_dir().join("known_hosts.json")
}
pub fn settings_file() -> PathBuf {
    data_dir().join("settings.json")
}

pub fn read_json(file: &Path, fallback: Value) -> Value {
    std::fs::read(file)
        .ok()
        .and_then(|b| {
            // Un BOM al inicio (archivo editado a mano) no debe dejar la app sin sesiones.
            let b = b.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&b);
            serde_json::from_slice(b).ok()
        })
        .unwrap_or(fallback)
}

// Se escribe en un archivo aparte y luego se reemplaza: si el PC se apaga a mitad, no se pierde nada.
pub fn write_json(file: &Path, data: &Value) -> Result<(), String> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = file.with_extension(format!("json.{}.tmp", std::process::id()));
    let text = serde_json::to_string_pretty(data).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, file).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })
}

pub fn read_settings() -> Map<String, Value> {
    match read_json(&settings_file(), json!({})) {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}
pub fn write_settings(m: Map<String, Value>) -> Result<(), String> {
    write_json(&settings_file(), &Value::Object(m))
}

// ---------- Sesiones ----------

#[derive(Clone, Debug)]
pub struct Tunnel {
    pub remote: bool,
    pub src_port: u16,
    pub dst_host: String,
    pub dst_port: u16,
}

#[derive(Clone, Debug)]
pub struct Session {
    pub id: String,
    pub name: String,
    pub folder: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth_type: String,
    pub key_path: String,
    pub tunnels: Vec<Value>,
    pub sftp_sudo: bool,
    pub allow_agents: bool,
    pub password: Option<String>,
    pub passphrase: Option<String>,
}

fn s(v: &Value, k: &str) -> String {
    match v.get(k) {
        Some(Value::String(x)) => x.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}
fn num(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(x)) => x.trim().parse().ok(),
        _ => None,
    }
}
fn opt_secret(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(|x| x.as_str()).filter(|x| !x.is_empty()).map(String::from)
}

impl Session {
    pub fn from_value(v: &Value) -> Option<Session> {
        let id = s(v, "id");
        if id.is_empty() {
            return None;
        }
        let port = num(v.get("port")).filter(|p| *p >= 1.0 && *p <= 65535.0).map(|p| p as u16).unwrap_or(22);
        let auth_type = match s(v, "authType").as_str() {
            "" => "password".to_string(),
            x => x.to_string(),
        };
        Some(Session {
            id,
            name: s(v, "name"),
            folder: s(v, "folder"),
            host: s(v, "host"),
            port,
            username: s(v, "username"),
            auth_type,
            key_path: s(v, "keyPath"),
            tunnels: v.get("tunnels").and_then(|t| t.as_array()).cloned().unwrap_or_default(),
            sftp_sudo: v.get("sftpSudo").and_then(|x| x.as_bool()).unwrap_or(false),
            allow_agents: v.get("allowAgents").and_then(|x| x.as_bool()).unwrap_or(false),
            password: opt_secret(v, "password"),
            passphrase: opt_secret(v, "passphrase"),
        })
    }

    pub fn to_value(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "folder": self.folder,
            "host": self.host,
            "port": self.port,
            "username": self.username,
            "authType": self.auth_type,
            "keyPath": self.key_path,
            "tunnels": self.tunnels,
            "sftpSudo": self.sftp_sudo,
            "allowAgents": self.allow_agents,
            "password": self.password,
            "passphrase": self.passphrase,
        })
    }

    /// La interfaz nunca recibe secretos, solo si existen.
    pub fn public(&self) -> Value {
        let mut v = self.to_value();
        let m = v.as_object_mut().unwrap();
        m.remove("password");
        m.remove("passphrase");
        m.insert("hasPassword".into(), json!(self.password.is_some()));
        m.insert("hasPassphrase".into(), json!(self.passphrase.is_some()));
        v
    }

    pub fn tunnels(&self) -> Vec<Tunnel> {
        self.tunnels
            .iter()
            .filter_map(|t| {
                let src = num(t.get("srcPort"))?;
                let dst = num(t.get("dstPort"))?;
                if !(1.0..=65535.0).contains(&src) || !(1.0..=65535.0).contains(&dst) {
                    return None;
                }
                Some(Tunnel {
                    remote: s(t, "type") == "R",
                    src_port: src as u16,
                    dst_host: s(t, "dstHost"),
                    dst_port: dst as u16,
                })
            })
            .collect()
    }
}

pub fn load_sessions() -> Vec<Session> {
    match read_json(&sessions_file(), json!([])) {
        Value::Array(list) => list.iter().filter_map(Session::from_value).collect(),
        _ => Vec::new(),
    }
}

pub fn write_sessions(list: &[Session]) -> Result<(), String> {
    write_json(&sessions_file(), &Value::Array(list.iter().map(|s| s.to_value()).collect()))
}

pub fn find_session(id: &str) -> Option<Session> {
    load_sessions().into_iter().find(|s| s.id == id)
}

/// Crea o actualiza una sesión. Contraseñas: ausente = conservar, "" = borrar, texto = reemplazar.
pub fn save_session(input: &Value) -> Result<Value, String> {
    let mut list = load_sessions();
    let in_id = s(input, "id");
    let idx = if in_id.is_empty() { None } else { list.iter().position(|x| x.id == in_id) };
    let prev = idx.map(|i| list[i].clone());

    let host = s(input, "host");
    let name = match s(input, "name") {
        n if n.is_empty() => host.clone(),
        n => n,
    };
    let secret = |k: &str, prev: Option<String>| -> Result<Option<String>, String> {
        match input.get(k) {
            None | Some(Value::Null) => Ok(prev),
            Some(Value::String(t)) => crypto::encrypt(t),
            Some(_) => Ok(prev),
        }
    };
    let auth_type = match s(input, "authType") {
        a if a.is_empty() => "password".to_string(),
        a => a,
    };
    let mut sess = Session {
        id: if in_id.is_empty() { uuid::Uuid::new_v4().to_string() } else { in_id },
        name,
        folder: s(input, "folder"),
        host,
        port: num(input.get("port")).filter(|p| *p >= 1.0 && *p <= 65535.0).map(|p| p as u16).unwrap_or(22),
        username: s(input, "username"),
        auth_type,
        key_path: s(input, "keyPath"),
        tunnels: input.get("tunnels").and_then(|t| t.as_array()).cloned().unwrap_or_default(),
        sftp_sudo: input
            .get("sftpSudo")
            .and_then(|x| x.as_bool())
            .unwrap_or_else(|| prev.as_ref().map(|p| p.sftp_sudo).unwrap_or(false)),
        // Solo las sesiones marcadas quedan al alcance de los agentes (MCP).
        allow_agents: input
            .get("allowAgents")
            .and_then(|x| x.as_bool())
            .unwrap_or_else(|| prev.as_ref().map(|p| p.allow_agents).unwrap_or(false)),
        password: secret("password", prev.as_ref().and_then(|p| p.password.clone()))?,
        passphrase: secret("passphrase", prev.as_ref().and_then(|p| p.passphrase.clone()))?,
    };
    // No guardar secretos que el tipo de autenticación elegido no usa.
    if sess.auth_type != "password" {
        sess.password = None;
    }
    if sess.auth_type != "key" {
        sess.passphrase = None;
    }
    let public = sess.public();
    match idx {
        Some(i) => list[i] = sess,
        None => list.push(sess),
    }
    write_sessions(&list)?;
    Ok(public)
}

pub fn set_sftp_sudo(session_id: &str, on: bool) {
    let mut list = load_sessions();
    if let Some(x) = list.iter_mut().find(|x| x.id == session_id) {
        x.sftp_sudo = on;
        let _ = write_sessions(&list);
    }
}
