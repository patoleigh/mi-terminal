// Estadísticas del servidor (CPU, RAM, red, uptime, usuarios, discos).
// Se leen por un canal SSH aparte, sin terminal, con comandos de solo lectura.
use russh::client::Handle;
use russh::ChannelMsg;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Instant;

use crate::ssh::{Client, Utf8Dec};

const VIRTUAL_IF: [&str; 10] = ["lo", "docker", "veth", "br-", "virbr", "cni", "flannel", "cali", "vxlan", "kube"];

// Cada bloque termina en "@@E". Funciona en Ubuntu x86_64 y ARM sin instalar nada.
pub const SCRIPT: &str = r#"export LC_ALL=C
while :; do
  echo "@@H $(hostname)"
  head -n1 /proc/stat | sed 's/^/@@C /'
  grep -E '^(MemTotal|MemAvailable):' /proc/meminfo | sed 's/^/@@M /'
  awk 'NR>2 { gsub(":", " "); print "@@N", $1, $2, $10 }' /proc/net/dev
  echo "@@U $(cut -d' ' -f1 /proc/uptime)"
  echo "@@W $(who 2>/dev/null | awk '{print $1}' | sort | uniq -c | tr -s ' ' | tr '\n' ',')"
  df -P -x tmpfs -x devtmpfs -x squashfs -x overlay -x efivarfs 2>/dev/null | awk 'NR>1 { print "@@D", $6, $5 }'
  echo "@@E"
  sleep 2
done"#;

#[derive(Clone, Copy)]
pub struct Raw {
    t: Instant,
    cpu: Option<(f64, f64)>, // (idle, total)
    rx: f64,
    tx: f64,
}

/// Convierte un bloque de texto en datos. "prev" es la muestra anterior, para calcular CPU y red.
pub fn parse_block(block: &str, prev: Option<Raw>) -> (Value, Raw) {
    let mut host = String::new();
    let (mut mem_total, mut mem_avail, mut uptime) = (0f64, 0f64, 0f64);
    let mut users: Vec<Value> = Vec::new();
    let mut disks: Vec<Value> = Vec::new();
    let mut raw = Raw { t: Instant::now(), cpu: None, rx: 0.0, tx: 0.0 };

    for line in block.lines() {
        let mut it = line.split_whitespace();
        let Some(tag) = it.next() else { continue };
        let p: Vec<&str> = it.collect();
        let n = |i: usize| p.get(i).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0);
        match tag {
            "@@H" => host = p.join(" "),
            "@@C" => {
                // cpu user nice system idle iowait irq softirq steal
                let v: Vec<f64> = (1..9).map(n).collect();
                raw.cpu = Some((v[3] + v[4], v.iter().sum()));
            }
            "@@M" => match p.first() {
                Some(&"MemTotal:") => mem_total = n(1) * 1024.0,
                Some(&"MemAvailable:") => mem_avail = n(1) * 1024.0,
                _ => {}
            },
            "@@N" => {
                // Solo interfaces físicas: las virtuales (Docker, puentes, VPN internas) duplicarían el tráfico.
                if let Some(name) = p.first() {
                    if !VIRTUAL_IF.iter().any(|v| name.starts_with(v)) {
                        raw.rx += n(1);
                        raw.tx += n(2);
                    }
                }
            }
            "@@U" => uptime = n(0),
            "@@W" => {
                for part in p.join(" ").split(',') {
                    let mut f = part.split_whitespace();
                    if let (Some(count), Some(name)) = (f.next(), f.next()) {
                        users.push(json!({ "name": name, "count": count.parse::<f64>().unwrap_or(0.0) }));
                    }
                }
            }
            "@@D" => {
                if let Some(mount) = p.first() {
                    let pct = p.get(1).map(|x| x.trim_end_matches('%')).and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
                    disks.push(json!({ "mount": mount, "pct": pct }));
                }
            }
            _ => {}
        }
    }

    let (mut cpu, mut up, mut down) = (Value::Null, Value::Null, Value::Null);
    if let Some(prev) = prev {
        let dt = raw.t.duration_since(prev.t).as_secs_f64();
        if let (Some((idle, total)), Some((pidle, ptotal))) = (raw.cpu, prev.cpu) {
            let d_total = total - ptotal;
            if d_total > 0.0 {
                cpu = json!((1.0 - (idle - pidle) / d_total).clamp(0.0, 1.0) * 100.0);
            }
        }
        if dt > 0.0 {
            // bits por segundo; si un contador se reinicia, se informa 0
            down = json!((((raw.rx - prev.rx) * 8.0) / dt).max(0.0));
            up = json!((((raw.tx - prev.tx) * 8.0) / dt).max(0.0));
        }
    }
    let out = json!({
        "host": host,
        "memTotal": mem_total,
        "memUsed": (mem_total - mem_avail).max(0.0),
        "uptime": uptime,
        "users": users,
        "disks": disks,
        "cpu": cpu,
        "up": up,
        "down": down,
    });
    (out, raw)
}

/// Abre el canal y envía cada muestra a la interfaz. Si el servidor no lo permite, no hace nada.
pub async fn run(conn_id: String, handle: Arc<Handle<Client>>) {
    let Ok(mut ch) = handle.channel_open_session().await else { return };
    if ch.exec(false, SCRIPT).await.is_err() {
        return;
    }
    let mut dec = Utf8Dec::default();
    let mut buf = String::new();
    let mut prev = None;
    while let Some(msg) = ch.wait().await {
        match msg {
            ChannelMsg::Data { data } => {
                buf.push_str(&dec.decode(&data));
                while let Some(i) = buf.find("@@E") {
                    let block: String = buf[..i].to_string();
                    buf.drain(..i + 3);
                    let (out, raw) = parse_block(&block, prev);
                    prev = Some(raw);
                    crate::emit("ssh:stats", json!([conn_id, out]));
                }
                if buf.len() > 65536 {
                    buf.clear();
                }
            }
            ChannelMsg::Close | ChannelMsg::Eof => break,
            _ => {}
        }
    }
}
