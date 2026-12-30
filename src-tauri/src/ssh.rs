// Conexiones SSH: autenticación, verificación del servidor (como known_hosts), terminal y túneles.
use russh::client::{self, Handle, Msg};
use russh::keys::{Algorithm, HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate};
use russh::{Channel, ChannelMsg, Disconnect, MethodKind, Preferred};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use crate::dialogs::{self, Dialog, Icon};
use crate::store::{self, Session};
use crate::{crypto, emit, state, stats, status};

pub enum Input {
    Data(Vec<u8>),
    Resize(u32, u32),
    Close,
}

pub struct Conn {
    pub session_id: String,
    pub handle: Arc<Handle<Client>>,
    pub input: mpsc::UnboundedSender<Input>,
    pub sudo: AtomicBool,
    pub sftp: tokio::sync::Mutex<Option<Arc<russh_sftp::client::SftpSession>>>,
    pub edits: Mutex<HashMap<String, crate::sftp::Edit>>,
    pub tasks: Mutex<Vec<tokio::task::AbortHandle>>,
}

impl Conn {
    pub fn add_task(&self, h: tokio::task::AbortHandle) {
        self.tasks.lock().unwrap().push(h);
    }
    pub fn write(&self, data: &[u8]) {
        let _ = self.input.send(Input::Data(data.to_vec()));
    }
}

/// Convierte bytes en texto aunque un carácter quede partido entre dos paquetes.
#[derive(Default)]
pub struct Utf8Dec {
    pending: Vec<u8>,
}
impl Utf8Dec {
    pub fn decode(&mut self, data: &[u8]) -> String {
        let mut buf = std::mem::take(&mut self.pending);
        buf.extend_from_slice(data);
        let mut out = String::with_capacity(buf.len());
        let mut rest: &[u8] = &buf;
        loop {
            match std::str::from_utf8(rest) {
                Ok(s) => {
                    out.push_str(s);
                    break;
                }
                Err(e) => {
                    let (good, bad) = rest.split_at(e.valid_up_to());
                    out.push_str(std::str::from_utf8(good).unwrap_or_default());
                    match e.error_len() {
                        Some(n) => {
                            out.push('\u{FFFD}');
                            rest = &bad[n..];
                        }
                        None => {
                            if bad.len() < 4 {
                                self.pending = bad.to_vec();
                            } else {
                                out.push('\u{FFFD}');
                            }
                            break;
                        }
                    }
                }
            }
        }
        out
    }
}

// ---------- Manejador de la conexión ----------

pub struct Client {
    host: String,
    port: u16,
    remote_tunnels: Arc<Mutex<HashMap<u32, (String, u16)>>>,
}

impl client::Handler for Client {
    type Error = anyhow::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let pk: PublicKey = match key {
            PublicKeyOrCertificate::PublicKey { key, .. } => key.clone(),
            PublicKeyOrCertificate::Certificate(c) => PublicKey::from(c.public_key().clone()),
        };
        let fp = pk.fingerprint(HashAlg::Sha256).to_string();
        Ok(verify_host(&self.host, self.port, &fp).await)
    }

    // Túnel remoto: el servidor recibió una conexión en su puerto y la reenvía a este equipo.
    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: Channel<Msg>,
        _connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        let target = self.remote_tunnels.lock().unwrap().get(&connected_port).cloned();
        let Some((host, port)) = target else {
            return Ok(()); // se rechaza al soltar "reply"
        };
        reply.accept().await;
        tokio::spawn(async move {
            if let Ok(mut sock) = TcpStream::connect((host.as_str(), port)).await {
                let _ = sock.set_nodelay(true);
                let mut stream = channel.into_stream();
                let _ = tokio::io::copy_bidirectional(&mut sock, &mut stream).await;
            }
        });
        Ok(())
    }
}

// ---------- Verificación del servidor ----------

async fn verify_host(host: &str, port: u16, fp: &str) -> bool {
    let id = format!("[{host}]:{port}");
    let known = store::read_json(&store::known_hosts_file(), json!({}));
    match known.get(&id).and_then(|v| v.as_str()) {
        Some(saved) if saved == fp => true,
        Some(saved) => replace_host_key(&id, saved, fp).await,
        None => {
            let r = dialogs::ask(Dialog {
                title: "Servidor desconocido".into(),
                message: format!("Primera conexión a {id}"),
                detail: format!("Huella: {fp}\n\n¿Confías en este servidor?"),
                buttons: vec!["Confiar y conectar".into(), "Cancelar".into()],
                default_id: 1,
                cancel_id: 1,
                icon: Icon::None,
                timeout_ms: None,
            })
            .await;
            r == 0 && save_host_key(&id, fp)
        }
    }
}

fn save_host_key(id: &str, fp: &str) -> bool {
    let mut known = store::read_json(&store::known_hosts_file(), json!({}));
    if !known.is_object() {
        known = json!({});
    }
    known.as_object_mut().unwrap().insert(id.into(), Value::String(fp.into()));
    store::write_json(&store::known_hosts_file(), &known).is_ok()
}

// La huella cambió: se puede aceptar la nueva desde el mismo aviso, con doble confirmación.
// "Cancelar" es siempre la opción por defecto (Enter o Esc por accidente no cambian nada).
async fn replace_host_key(id: &str, saved: &str, fp: &str) -> bool {
    let first = dialogs::ask(Dialog {
        title: "La clave del servidor cambió".into(),
        message: format!("La huella de {id} no coincide con la guardada."),
        detail: format!(
            "Guardada: {saved}\nRecibida: {fp}\n\n\
             Puede ser una reinstalación del servidor (por ejemplo, una instancia EC2 recreada o \
             restaurada desde una imagen) o un intento de suplantación.\n\n\
             Acepta la huella nueva solo si sabes por qué cambió."
        ),
        buttons: vec!["Cancelar".into(), "Aceptar la huella nueva…".into()],
        default_id: 0,
        cancel_id: 0,
        icon: Icon::Error,
        timeout_ms: None,
    })
    .await;
    if first != 1 {
        return false;
    }
    let second = dialogs::ask(Dialog {
        title: "Confirmar huella nueva".into(),
        message: format!("¿Reemplazar la huella guardada de {id}?"),
        detail: format!(
            "Nueva huella: {fp}\n\n\
             Si no fue una reinstalación, alguien podría estar interceptando la conexión y \
             leer lo que escribas, incluidas contraseñas."
        ),
        buttons: vec!["Cancelar".into(), "Reemplazar y conectar".into()],
        default_id: 0,
        cancel_id: 0,
        icon: Icon::Warning,
        timeout_ms: None,
    })
    .await;
    second == 1 && save_host_key(id, fp)
}

/// Olvida la huella guardada de una sesión: la próxima conexión la pregunta como servidor nuevo.
pub fn forget_host(session_id: &str) -> Result<bool, String> {
    let s = store::find_session(session_id).ok_or("Sesión no encontrada")?;
    let id = format!("[{}]:{}", s.host, s.port);
    let mut known = store::read_json(&store::known_hosts_file(), json!({}));
    let Some(m) = known.as_object_mut() else { return Ok(false) };
    if m.remove(&id).is_none() {
        return Ok(false);
    }
    store::write_json(&store::known_hosts_file(), &known)?;
    Ok(true)
}

// ---------- Claves privadas ----------

fn is_encrypted_key(text: &str) -> bool {
    let t = text.trim_start();
    if t.starts_with("PuTTY-User-Key-File-") {
        return t
            .lines()
            .find_map(|l| l.strip_prefix("Encryption:"))
            .map(|v| v.trim() != "none")
            .unwrap_or(false);
    }
    if t.contains("ENCRYPTED") {
        return true;
    }
    PrivateKey::from_openssh(t).map(|k| k.is_encrypted()).unwrap_or(false)
}

/// Lee la clave privada: OpenSSH, PEM o PuTTY (.ppk v2 y v3), siempre en memoria.
async fn load_private_key(key_path: String, passphrase: String) -> Result<PrivateKey, String> {
    tokio::task::spawn_blocking(move || {
        if key_path.is_empty() {
            return Err("La sesión no tiene archivo de clave. Edítala y elige uno.".to_string());
        }
        let text = std::fs::read_to_string(&key_path).map_err(|_| format!("No se pudo leer el archivo de clave: {key_path}"))?;
        let t = text.trim();
        let looks_pub = (t.starts_with("ssh-") || t.starts_with("ecdsa-sha2-")) && t.split_whitespace().nth(1).is_some_and(|b| b.starts_with("AAAA"));
        if looks_pub {
            return Err("Elegiste la clave pública (.pub). Elige el archivo de la clave privada.".into());
        }
        let pass = if passphrase.is_empty() { None } else { Some(passphrase.as_str()) };
        let protected = "La clave está protegida: falta la frase de paso o es incorrecta (passphrase)".to_string();
        match russh::keys::decode_secret_key(&text, pass) {
            Ok(k) if k.is_encrypted() => Err(protected),
            Ok(k) => Ok(k),
            Err(_) if is_encrypted_key(&text) => Err(protected),
            Err(_) => Err("No se reconoce el formato de la clave. Usa una clave OpenSSH (id_rsa, id_ed25519) o PuTTY (.ppk).".into()),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

// ---------- Errores ----------

fn auth_failed(s: &Session) -> String {
    if s.auth_type == "password" {
        "El servidor rechazó la contraseña. Si es un servidor AWS EC2, normalmente solo acepta clave privada: edita la sesión y elige \"Clave privada\". (authentication methods failed)".into()
    } else {
        "El servidor rechazó la clave. Revisa que sea la clave correcta para este servidor y usuario. (authentication methods failed)".into()
    }
}

fn io_error(e: &std::io::Error, s: &Session) -> String {
    use std::io::ErrorKind::*;
    match (e.kind(), e.raw_os_error()) {
        (ConnectionRefused, _) | (_, Some(10061)) => {
            format!("{}:{} rechazó la conexión. ¿El puerto es correcto y el servicio SSH está activo?", s.host, s.port)
        }
        (TimedOut, _) | (_, Some(10060)) => timeout_msg(s),
        (_, Some(11001)) | (_, Some(11004)) => format!("No se encontró el host \"{}\".", s.host),
        _ => e.to_string(),
    }
}

fn timeout_msg(s: &Session) -> String {
    format!("No hubo respuesta de {}:{}. Revisa la IP, tu red o el firewall / Security Group.", s.host, s.port)
}

fn ssh_error(e: &anyhow::Error, s: &Session) -> String {
    if let Some(re) = e.downcast_ref::<russh::Error>() {
        match re {
            russh::Error::UnknownKey => return "Conexión cancelada: no se confió en la huella del servidor.".into(),
            russh::Error::IO(io) => return io_error(io, s),
            russh::Error::ConnectionTimeout | russh::Error::KeepaliveTimeout | russh::Error::InactivityTimeout => return timeout_msg(s),
            russh::Error::NoCommonAlgo { .. } => return format!("El servidor no ofrece algoritmos seguros en común ({re})."),
            _ => {}
        }
    }
    if let Some(io) = e.downcast_ref::<std::io::Error>() {
        return io_error(io, s);
    }
    e.to_string()
}

// ---------- Autenticación ----------

fn asks_password(p: &str) -> bool {
    let p = p.to_lowercase();
    p.contains("password") || p.contains("contrase")
}

async fn authenticate(h: &mut Handle<Client>, s: &Session, key: Option<PrivateKey>, secret: &str) -> Result<(), String> {
    let e = |err: russh::Error| err.to_string();
    let user = s.username.clone();
    let ok = match s.auth_type.as_str() {
        "key" => {
            let key = Arc::new(key.ok_or("Falta la clave")?);
            let hash = h.best_supported_rsa_hash().await.map_err(e)?.flatten();
            h.authenticate_publickey(user, PrivateKeyWithHashAlg::new(key, hash)).await.map_err(e)?.success()
        }
        "agent" => {
            let pipe = std::env::var("SSH_AUTH_SOCK")
                .ok()
                .filter(|p| p.starts_with(r"\\.\pipe\"))
                .unwrap_or_else(|| r"\\.\pipe\openssh-ssh-agent".into());
            let mut agent = russh::keys::agent::client::AgentClient::connect_named_pipe(&pipe)
                .await
                .map_err(|_| "No se pudo conectar con el agente SSH. Revisa que el servicio \"OpenSSH Authentication Agent\" esté activo y tenga tu clave.".to_string())?;
            let ids = agent.request_identities().await.map_err(|err| err.to_string())?;
            let mut ok = false;
            for id in ids {
                if let russh::keys::agent::AgentIdentity::PublicKey { key, .. } = id {
                    let hash = h.best_supported_rsa_hash().await.map_err(e)?.flatten();
                    if let Ok(r) = h.authenticate_publickey_with(user.clone(), key, hash, &mut agent).await {
                        if r.success() {
                            ok = true;
                            break;
                        }
                    }
                }
            }
            ok
        }
        _ => {
            let r = h.authenticate_password(user.clone(), secret).await.map_err(e)?;
            match r {
                russh::client::AuthResult::Success => true,
                russh::client::AuthResult::Failure { remaining_methods, .. } => {
                    if remaining_methods.contains(&MethodKind::KeyboardInteractive) {
                        keyboard_interactive(h, &user, secret).await.map_err(e)?
                    } else {
                        false
                    }
                }
            }
        }
    };
    if ok {
        Ok(())
    } else {
        Err(auth_failed(s))
    }
}

// La contraseña solo se entrega si el servidor pide exactamente una contraseña
// (no a otras preguntas, como un código de verificación).
async fn keyboard_interactive(h: &mut Handle<Client>, user: &str, secret: &str) -> Result<bool, russh::Error> {
    use russh::client::KeyboardInteractiveAuthResponse as R;
    let mut r = h.authenticate_keyboard_interactive_start(user, None::<String>).await?;
    for _ in 0..6 {
        match r {
            R::Success => return Ok(true),
            R::Failure { .. } => return Ok(false),
            R::InfoRequest { prompts, .. } => {
                let one = prompts.len() == 1 && !prompts[0].echo && asks_password(&prompts[0].prompt);
                let answers = if one && !secret.is_empty() { vec![secret.to_string()] } else { prompts.iter().map(|_| String::new()).collect() };
                r = h.authenticate_keyboard_interactive_respond(answers).await?;
            }
        }
    }
    Ok(false)
}

// ---------- Conexión ----------

fn config() -> Arc<client::Config> {
    let mut cfg = client::Config::default();
    cfg.keepalive_interval = Some(Duration::from_secs(15));
    cfg.keepalive_max = 3;
    // Sin esto, TCP agrupa las teclas y espera confirmaciones: se nota como lag al escribir.
    cfg.nodelay = true;
    // Sin firmas de servidor con SHA-1 (ssh-rsa, obsoleto). Ubuntu 16.04 en adelante no lo necesita.
    let keys: Vec<Algorithm> = Preferred::DEFAULT.key.iter().filter(|a| !matches!(a, Algorithm::Rsa { hash: None })).cloned().collect();
    cfg.preferred.key = Cow::Owned(keys);
    Arc::new(cfg)
}

pub async fn connect(conn_id: String, session_id: String, password: Option<String>, cols: u32, rows: u32) -> Result<Value, String> {
    let s = store::find_session(&session_id).ok_or("Sesión no encontrada")?;
    // La clave se prepara antes (abrir un .ppk v3 puede tardar un momento).
    let key = if s.auth_type == "key" {
        let pass = match &password {
            Some(p) => p.clone(),
            None => crypto::decrypt(s.passphrase.as_deref())?,
        };
        Some(load_private_key(s.key_path.clone(), pass).await?)
    } else {
        None
    };
    let secret = if s.auth_type == "password" {
        match &password {
            Some(p) => p.clone(),
            None => crypto::decrypt(s.password.as_deref())?,
        }
    } else {
        String::new()
    };

    let tcp = tokio::time::timeout(Duration::from_secs(20), TcpStream::connect((s.host.as_str(), s.port)))
        .await
        .map_err(|_| timeout_msg(&s))?
        .map_err(|e| io_error(&e, &s))?;
    let _ = tcp.set_nodelay(true);

    let remote_tunnels = Arc::new(Mutex::new(HashMap::new()));
    let handler = Client { host: s.host.clone(), port: s.port, remote_tunnels: remote_tunnels.clone() };
    // La verificación de la huella puede esperar al usuario: el límite es amplio.
    let mut handle = tokio::time::timeout(Duration::from_secs(600), client::connect_stream(config(), tcp, handler))
        .await
        .map_err(|_| timeout_msg(&s))?
        .map_err(|e| ssh_error(&e, &s))?;
    tokio::time::timeout(Duration::from_secs(60), authenticate(&mut handle, &s, key, &secret))
        .await
        .map_err(|_| timeout_msg(&s))??;

    let handle = Arc::new(handle);
    let ch = handle.channel_open_session().await.map_err(|e| e.to_string())?;
    ch.request_pty(false, "xterm-256color", cols.clamp(1, 1000), rows.clamp(1, 1000), 0, 0, &[])
        .await
        .map_err(|e| e.to_string())?;
    ch.request_shell(false).await.map_err(|e| e.to_string())?;

    let (tx, mut rx) = mpsc::unbounded_channel::<Input>();
    let conn = Arc::new(Conn {
        session_id: s.id.clone(),
        handle: handle.clone(),
        input: tx,
        sudo: AtomicBool::new(s.sftp_sudo),
        sftp: tokio::sync::Mutex::new(None),
        edits: Mutex::new(HashMap::new()),
        tasks: Mutex::new(Vec::new()),
    });
    if let Some(old) = state().conns.lock().unwrap().insert(conn_id.clone(), conn.clone()) {
        let _ = old.input.send(Input::Close);
    }

    let (mut reader, writer) = ch.split();
    // Escritura en su propia tarea: un pegado grande no frena la lectura.
    let writer_task = tokio::spawn(async move {
        while let Some(i) = rx.recv().await {
            match i {
                Input::Data(b) => {
                    if writer.data(&b[..]).await.is_err() {
                        break;
                    }
                }
                Input::Resize(c, r) => {
                    let _ = writer.window_change(c, r, 0, 0).await;
                }
                Input::Close => {
                    let _ = writer.close().await;
                    break;
                }
            }
        }
    });
    {
        let id = conn_id.clone();
        let conn = conn.clone();
        tokio::spawn(async move {
            let (mut out, mut err) = (Utf8Dec::default(), Utf8Dec::default());
            let mut writer_task = writer_task;
            loop {
                tokio::select! {
                    m = reader.wait() => match m {
                        Some(ChannelMsg::Data { data }) => crate::send_data(&id, out.decode(&data)),
                        Some(ChannelMsg::ExtendedData { data, .. }) => crate::send_data(&id, err.decode(&data)),
                        Some(ChannelMsg::Close) | None => break,
                        _ => {}
                    },
                    _ = &mut writer_task => break,
                }
            }
            writer_task.abort();
            let _ = conn.handle.disconnect(Disconnect::ByApplication, "", "es").await;
            if crate::remove_conn_if_current(&id, &conn) {
                cleanup(&id, &conn);
                emit("ssh:closed", json!([id]));
            }
        });
    }

    start_tunnels(&conn_id, &conn, &s, remote_tunnels);
    let h = tokio::spawn(stats::run(conn_id.clone(), handle.clone())).abort_handle();
    conn.add_task(h);
    Ok(json!({ "ok": true }))
}

pub fn cleanup(conn_id: &str, conn: &Arc<Conn>) {
    for t in conn.tasks.lock().unwrap().drain(..) {
        t.abort();
    }
    crate::sftp::stop_edits(conn_id, conn);
    crate::forget_tab(conn_id);
}

fn start_tunnels(conn_id: &str, conn: &Arc<Conn>, s: &Session, remote: Arc<Mutex<HashMap<u32, (String, u16)>>>) {
    for t in s.tunnels() {
        let label = format!("{} {} → {}:{}", if t.remote { "remoto" } else { "local" }, t.src_port, t.dst_host, t.dst_port);
        let id = conn_id.to_string();
        let handle = conn.handle.clone();
        let remote = remote.clone();
        let task = tokio::spawn(async move {
            if t.remote {
                // El servidor escucha en su puerto y lo reenvía a dstHost:dstPort desde este equipo.
                match handle.tcpip_forward("127.0.0.1", t.src_port as u32).await {
                    Ok(_) => {
                        remote.lock().unwrap().insert(t.src_port as u32, (t.dst_host.clone(), t.dst_port));
                        status(&id, &format!("Túnel {label} activo"));
                    }
                    Err(e) => status(&id, &format!("Túnel {label} falló: {e}")),
                }
                return;
            }
            // Este equipo escucha en 127.0.0.1:src y lo reenvía a dstHost:dstPort desde el servidor.
            let listener = match TcpListener::bind(("127.0.0.1", t.src_port)).await {
                Ok(l) => l,
                Err(e) => return status(&id, &format!("Túnel {label} falló: {e}")),
            };
            status(&id, &format!("Túnel {label} activo"));
            loop {
                let Ok((mut sock, peer)) = listener.accept().await else { continue };
                let handle = handle.clone();
                let (host, port) = (t.dst_host.clone(), t.dst_port);
                tokio::spawn(async move {
                    let _ = sock.set_nodelay(true);
                    if let Ok(ch) = handle.channel_open_direct_tcpip(host, port as u32, "127.0.0.1", peer.port() as u32).await {
                        let mut stream = ch.into_stream();
                        let _ = tokio::io::copy_bidirectional(&mut sock, &mut stream).await;
                    }
                });
            }
        });
        conn.add_task(task.abort_handle());
    }
}

pub fn get(conn_id: &str) -> Option<Arc<Conn>> {
    state().conns.lock().unwrap().get(conn_id).cloned()
}
