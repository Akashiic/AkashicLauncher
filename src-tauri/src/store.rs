//! Gravação segura do settings.json (perfis, preferências).
//!
//! Grava ao lado, confirma no disco e troca; a versão anterior fica em
//! `settings.json.bak`. Um arquivo corrompido (queda de energia) volta do backup em
//! vez de zerar os perfis do jogador.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

fn sibling(file: &Path, suffix: &str) -> PathBuf {
    let mut name = file.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    file.with_file_name(name)
}

enum Read {
    Missing,
    Broken,
    Good(Value),
}

/// Lê o arquivo; antivírus e backup em nuvem podem travá-lo por um instante.
fn read(file: &Path) -> Result<Read, String> {
    let mut tries = 0;
    let raw = loop {
        match std::fs::read(file) {
            Ok(b) => break b,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Read::Missing),
            Err(e) if tries >= 5 => return Err(format!("não deu para ler {}: {e}", file.display())),
            Err(_) => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(60));
            }
        }
    };
    let text = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw);
    Ok(match serde_json::from_slice::<Value>(text) {
        Ok(v) if v.is_object() => Read::Good(v),
        _ => Read::Broken,
    })
}

pub fn load(file: &Path) -> Result<Option<Value>, String> {
    let main = read(file)?;
    if let Read::Good(v) = main {
        return Ok(Some(v));
    }
    if matches!(main, Read::Broken) {
        // guarda o arquivo estragado: ainda dá para recuperar algo à mão
        eprintln!("[configurações] {} está corrompido", file.display());
        let _ = std::fs::rename(file, sibling(file, ".corrompido"));
    }
    Ok(match read(&sibling(file, ".bak"))? {
        Read::Good(v) => Some(v),
        _ => None,
    })
}

pub fn save(file: &Path, data: &Value) -> Result<(), String> {
    if !data.is_object() {
        return Err("configurações inválidas".into());
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_vec_pretty(data).map_err(|e| e.to_string())?;
    // só uma versão boa vira backup
    if matches!(read(file), Ok(Read::Good(_))) {
        let _ = std::fs::copy(file, sibling(file, ".bak"));
    }
    let tmp = sibling(file, ".tmp");
    crate::game::net::write_synced(&tmp, &json).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, file).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn arquivo_corrompido_volta_do_backup() {
        let dir = std::env::temp_dir().join(format!("forbidden-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("settings.json");
        assert_eq!(load(&file), Ok(None), "primeira abertura");
        save(&file, &json!({ "perfis": 1 })).unwrap();
        save(&file, &json!({ "perfis": 2 })).unwrap();
        assert_eq!(load(&file), Ok(Some(json!({ "perfis": 2 }))));
        // queda de energia: o arquivo ficou cheio de zeros
        std::fs::write(&file, [0u8; 64]).unwrap();
        assert_eq!(load(&file), Ok(Some(json!({ "perfis": 1 }))));
        // gravar de novo não troca o backup bom por lixo
        std::fs::write(&file, "{ pela met").unwrap();
        save(&file, &json!({ "perfis": 3 })).unwrap();
        std::fs::remove_file(&file).unwrap();
        assert_eq!(load(&file), Ok(Some(json!({ "perfis": 1 }))));
        assert!(save(&file, &json!(null)).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn falha_de_leitura_nao_parece_primeira_abertura() {
        // uma pasta no lugar do arquivo: existe, mas não dá para ler
        let dir = std::env::temp_dir().join(format!("forbidden-config-ilegivel-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("settings.json")).unwrap();
        assert!(load(&dir.join("settings.json")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
