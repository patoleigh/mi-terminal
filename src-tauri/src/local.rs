// Consolas locales de este equipo: CMD, PowerShell, Git Bash y distribuciones WSL.
// La interfaz solo elige un identificador de esta lista; nunca envía una ruta ni un comando.
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde_json::json;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use crate::ssh::Utf8Dec;
use crate::{emit, state};

#[derive(Clone)]
pub struct Shell {
    pub id: String,
    pub name: String,
    file: PathBuf,
    args: Vec<String>,
}

pub struct LocalPty {
    pub name: String,
    input: mpsc::Sender<Vec<u8>>,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
}

impl LocalPty {
    pub fn write(&self, data: &[u8]) {
        let _ = self.input.send(data.to_vec());
    }
    pub fn resize(&self, cols: u16, rows: u16) {
        if let Some(m) = self.master.lock().unwrap().as_ref() {
            let _ = m.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
        }
    }
    pub fn kill(&self) {
        let _ = self.child.lock().unwrap().kill();
    }
}

fn sys_root() -> PathBuf {
    std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("C:/Windows"))
}
fn system32(parts: &[&str]) -> PathBuf {
    let mut p = sys_root().join("System32");
    for x in parts {
        p.push(x);
    }
    p
}

// wsl.exe escribe en UTF-16; se piden solo los nombres de las distribuciones.
async fn wsl_distros() -> Vec<String> {
    let wsl = system32(&["wsl.exe"]);
    if !wsl.exists() {
        return vec![];
    }
    let mut cmd = tokio::process::Command::new(&wsl);
    cmd.args(["--list", "--quiet"]).kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(4), cmd.output()).await else { return vec![] };
    if !out.status.success() {
        return vec![];
    }
    let units: Vec<u16> = out.stdout.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    String::from_utf16_lossy(&units)
        .lines()
        .map(|l| l.replace('\0', "").trim().to_string())
        .filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c)) && !n.starts_with("docker-desktop"))
        .collect()
}

pub async fn list_shells() -> Vec<Shell> {
    let mut shells = vec![
        Shell {
            id: "powershell".into(),
            name: "PowerShell".into(),
            file: system32(&["WindowsPowerShell", "v1.0", "powershell.exe"]),
            args: vec!["-NoLogo".into()],
        },
        Shell { id: "cmd".into(), name: "CMD".into(), file: system32(&["cmd.exe"]), args: vec![] },
    ];
    let pf = std::env::var_os("ProgramFiles").map(PathBuf::from);
    if let Some(pwsh) = pf.as_ref().map(|p| p.join("PowerShell").join("7").join("pwsh.exe")).filter(|p| p.exists()) {
        shells.insert(0, Shell { id: "pwsh".into(), name: "PowerShell 7".into(), file: pwsh, args: vec!["-NoLogo".into()] });
    }
    let bash = [
        pf.as_ref().map(|p| p.join("Git").join("bin").join("bash.exe")),
        std::env::var_os("LOCALAPPDATA").map(|l| PathBuf::from(l).join("Programs").join("Git").join("bin").join("bash.exe")),
    ]
    .into_iter()
    .flatten()
    .find(|p| p.exists());
    if let Some(b) = bash {
        shells.push(Shell { id: "gitbash".into(), name: "Git Bash".into(), file: b, args: vec!["--login".into(), "-i".into()] });
    }
    let wsl = system32(&["wsl.exe"]);
    for d in wsl_distros().await {
        shells.push(Shell {
            id: format!("wsl:{d}"),
            name: format!("{d} (WSL)"),
            file: wsl.clone(),
            args: vec!["-d".into(), d.clone(), "--cd".into(), "~".into()],
        });
    }
    shells.into_iter().filter(|s| s.file.exists()).collect()
}

/// Abre la consola elegida en una pseudo-terminal (ConPTY), en la carpeta del usuario.
pub async fn open(conn_id: String, shell_id: String, cols: u32, rows: u32) -> Result<(), String> {
    {
        let st = state();
        if crate::ssh::get(&conn_id).is_some() || st.locals.lock().unwrap().contains_key(&conn_id) || conn_id.is_empty() {
            return Err("Pestaña no válida".into());
        }
    }
    let shell = list_shells().await.into_iter().find(|s| s.id == shell_id).ok_or("Esa consola no está disponible en este equipo.")?;
    let size = |n: u32, def: u16| if n > 0 && n < 1000 { n as u16 } else { def };
    let pair = native_pty_system()
        .openpty(PtySize { rows: size(rows, 24), cols: size(cols, 80), pixel_width: 0, pixel_height: 0 })
        .map_err(|e| e.to_string())?;
    let mut cmd = CommandBuilder::new(&shell.file);
    cmd.args(&shell.args);
    if let Some(home) = std::env::var_os("USERPROFILE") {
        cmd.cwd(home);
    }
    let child = pair.slave.spawn_command(cmd).map_err(|e| e.to_string())?;
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
    let mut writer = pair.master.take_writer().map_err(|e| e.to_string())?;

    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let p = Arc::new(LocalPty { name: shell.name.clone(), input: tx, master: Mutex::new(Some(pair.master)), child: Mutex::new(child) });
    state().locals.lock().unwrap().insert(conn_id.clone(), p.clone());

    std::thread::spawn(move || {
        while let Ok(b) = rx.recv() {
            if writer.write_all(&b).and_then(|_| writer.flush()).is_err() {
                break;
            }
        }
    });
    {
        let id = conn_id.clone();
        std::thread::spawn(move || {
            let mut dec = Utf8Dec::default();
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => crate::send_data(&id, dec.decode(&buf[..n])),
                }
            }
        });
    }
    // Cuando la consola termina se cierra la pseudo-terminal y se avisa a la interfaz.
    {
        let id = conn_id.clone();
        let p = p.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(200));
            let done = !matches!(p.child.lock().unwrap().try_wait(), Ok(None));
            if done {
                std::thread::sleep(Duration::from_millis(150)); // deja llegar la última salida
                p.master.lock().unwrap().take();
                let current = {
                    let mut l = state().locals.lock().unwrap();
                    if l.get(&id).is_some_and(|x| Arc::ptr_eq(x, &p)) {
                        l.remove(&id);
                        true
                    } else {
                        false
                    }
                };
                if current {
                    crate::forget_tab(&id);
                    emit("ssh:closed", json!([id]));
                }
                break;
            }
        });
    }
    Ok(())
}

pub fn close(conn_id: &str) {
    let p = state().locals.lock().unwrap().remove(conn_id);
    if let Some(p) = p {
        crate::forget_tab(conn_id);
        p.kill();
    }
}

pub fn get(conn_id: &str) -> Option<Arc<LocalPty>> {
    state().locals.lock().unwrap().get(conn_id).cloned()
}
