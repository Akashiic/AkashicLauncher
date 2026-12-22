//! Modo compatibilidade: opções de mods que uma placa sem OpenGL 3.3 não aguenta.
//! (Desligar os mods que exigem OpenGL 3.3 fica em `modpack::set_compat`.)

use std::path::Path;

use anyhow::{Context, Result};

const OPENBLOCKS: &str = "config/OpenBlocks.cfg";
/// Existe enquanto a opção está trocada por nós (e não pelo jogador).
const MARK: &str = ".forbidden/compat-openblocks";
const ON: &str = "B:useAdvancedRenderer=true";
const OFF: &str = "B:useAdvancedRenderer=false";

/// O guia do OpenBlocks tem um desenho "avançado" com shader de OpenGL 3.2: sem ele a
/// placa falha ao compilar e alguns drivers fecham o jogo. O próprio mod oferece o
/// desenho simples; no modo compatibilidade usamos esse. Devolve se mudou algo.
pub fn set_openblocks(instance: &Path, on: bool) -> Result<bool> {
    let (cfg, mark) = (instance.join(OPENBLOCKS), instance.join(MARK));
    let read = || std::fs::read_to_string(&cfg);
    if on {
        let text = match read() {
            Ok(t) if t.contains(OFF) => return Ok(false),
            Ok(t) if t.contains(ON) => t.replace(ON, OFF),
            // o Forge completa o resto do arquivo ao abrir
            Ok(t) => format!("{t}\nguide {{\n    {OFF}\n}}\n"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => format!("guide {{\n    {OFF}\n}}\n"),
            Err(e) => return Err(e).context("lendo a configuração do OpenBlocks"),
        };
        for p in [&cfg, &mark] {
            if let Some(dir) = p.parent() {
                std::fs::create_dir_all(dir)?;
            }
        }
        std::fs::write(&mark, "")?;
        std::fs::write(&cfg, text).context("ajustando o OpenBlocks")?;
        return Ok(true);
    }
    if !mark.exists() {
        return Ok(false);
    }
    if let Ok(t) = read() {
        std::fs::write(&cfg, t.replace(OFF, ON)).context("restaurando o OpenBlocks")?;
    }
    std::fs::remove_file(&mark)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guia_do_openblocks_no_modo_compatibilidade() {
        let dir = std::env::temp_dir().join(format!("forbidden-compat-ob-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = dir.join(OPENBLOCKS);
        let read = || std::fs::read_to_string(&cfg).unwrap();

        // sem o arquivo ainda
        assert!(set_openblocks(&dir, true).unwrap());
        assert!(read().contains(OFF));

        // liga e desliga sem perder o resto do arquivo
        let original = "guide {\n    D:renderDistanceSq=65536.0\n    B:useAdvancedRenderer=true\n}\n";
        std::fs::write(&cfg, original).unwrap();
        assert!(set_openblocks(&dir, true).unwrap());
        assert_eq!(read(), original.replace(ON, OFF));
        assert!(!set_openblocks(&dir, true).unwrap());
        assert!(set_openblocks(&dir, false).unwrap());
        assert_eq!(read(), original);

        // escolha do próprio jogador não é desfeita
        std::fs::write(&cfg, original.replace(ON, OFF)).unwrap();
        assert!(!set_openblocks(&dir, true).unwrap());
        assert!(!set_openblocks(&dir, false).unwrap());
        assert!(read().contains(OFF));
        let _ = std::fs::remove_dir_all(dir);
    }
}
