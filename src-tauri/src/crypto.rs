// Cifrado de contraseñas y del token MCP con el almacén de Windows (DPAPI).
// Formato compatible con la versión anterior (safeStorage de Electron): una clave AES-256
// protegida con DPAPI en "Local State" y cada secreto como "v10" + nonce + AES-GCM, en base64.
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::{json, Value};
use std::sync::Mutex;

use crate::store;

static KEY: Mutex<Option<[u8; 32]>> = Mutex::new(None);

#[cfg(windows)]
fn dpapi(data: &[u8], protect: bool) -> Result<Vec<u8>, String> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    unsafe {
        let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
        let mut out = CRYPT_INTEGER_BLOB::default();
        let r = if protect {
            CryptProtectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        } else {
            CryptUnprotectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        };
        r.map_err(|e| format!("El cifrado del sistema no está disponible: {e}"))?;
        let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(out.pbData as _)));
        Ok(v)
    }
}

#[cfg(not(windows))]
fn dpapi(_data: &[u8], _protect: bool) -> Result<Vec<u8>, String> {
    Err("El cifrado del sistema solo está disponible en Windows.".into())
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("generador aleatorio del sistema");
    b
}

fn key() -> Result<[u8; 32], String> {
    let mut guard = KEY.lock().unwrap();
    if let Some(k) = *guard {
        return Ok(k);
    }
    let file = store::data_dir().join("Local State");
    let mut state = store::read_json(&file, json!({}));
    let saved = state
        .pointer("/os_crypt/encrypted_key")
        .and_then(|v| v.as_str())
        .and_then(|b| B64.decode(b).ok());
    let k: [u8; 32] = match saved {
        Some(blob) if blob.starts_with(b"DPAPI") => {
            let raw = dpapi(&blob[5..], false)?;
            raw.try_into().map_err(|_| "La clave de cifrado guardada no es válida.".to_string())?
        }
        _ => {
            // Primera vez (instalación nueva): se crea la clave y se guarda protegida.
            let k = random_bytes::<32>();
            let mut blob = b"DPAPI".to_vec();
            blob.extend(dpapi(&k, true)?);
            if !state.is_object() {
                state = json!({});
            }
            let m = state.as_object_mut().unwrap();
            let oc = m.entry("os_crypt").or_insert_with(|| json!({}));
            if !oc.is_object() {
                *oc = json!({});
            }
            oc.as_object_mut().unwrap().insert("encrypted_key".into(), Value::String(B64.encode(blob)));
            store::write_json(&file, &state)?;
            k
        }
    };
    *guard = Some(k);
    Ok(k)
}

/// "" → None (sin secreto). Devuelve el texto cifrado en base64.
pub fn encrypt(text: &str) -> Result<Option<String>, String> {
    if text.is_empty() {
        return Ok(None);
    }
    let cipher = Aes256Gcm::new_from_slice(&key()?).map_err(|e| e.to_string())?;
    let nonce = random_bytes::<12>();
    let ct = cipher
        .encrypt(Nonce::from_slice(&nonce), text.as_bytes())
        .map_err(|_| "No se pudo cifrar.".to_string())?;
    let mut out = b"v10".to_vec();
    out.extend_from_slice(&nonce);
    out.extend(ct);
    Ok(Some(B64.encode(out)))
}

pub fn decrypt(b64: Option<&str>) -> Result<String, String> {
    let Some(b64) = b64.filter(|s| !s.is_empty()) else { return Ok(String::new()) };
    let raw = B64.decode(b64).map_err(|_| "Secreto guardado dañado.".to_string())?;
    let plain = if raw.starts_with(b"v10") && raw.len() > 3 + 12 + 16 {
        let cipher = Aes256Gcm::new_from_slice(&key()?).map_err(|e| e.to_string())?;
        cipher
            .decrypt(Nonce::from_slice(&raw[3..15]), &raw[15..])
            .map_err(|_| "No se pudo descifrar un secreto guardado (¿se creó en otro usuario de Windows?).".to_string())?
    } else {
        dpapi(&raw, false)?
    };
    String::from_utf8(plain).map_err(|_| "Secreto guardado dañado.".to_string())
}
