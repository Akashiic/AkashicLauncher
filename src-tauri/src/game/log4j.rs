//! Correção do log4j 2.0-beta9 (o do Minecraft 1.7.10) no Java 21.
//!
//! Ao registrar um erro, o log4j procura de qual .jar veio cada classe do stack trace.
//! Com o lwjgl3ify essa busca pode terminar em `NoClassDefFoundError`, mas o log4j só
//! trata `Exception`: um aviso inofensivo de um mod vira crash. Acontece no modo
//! compatibilidade: em placas com OpenGL 3.1 o shader do OpenBlocks não compila, ele
//! avisa no log, e o jogo fechava ali.
//!
//! O conserto troca, na classe `ThrowableProxy`, os tipos tratados por `Throwable`.
//! A classe corrigida vai num .jar próprio, antes do log4j no classpath; o arquivo
//! original da Mojang fica intacto.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

const CLASS: &str = "org/apache/logging/log4j/core/impl/ThrowableProxy.class";
const CAUGHT: [&[u8]; 2] = [b"java/lang/Exception", b"java/lang/ClassNotFoundException"];

/// Troca as exceções tratadas por `Throwable` na tabela de constantes da classe.
/// Nessa classe elas só aparecem nos `catch`, então nada mais muda.
fn patch(class: &[u8]) -> Result<Vec<u8>> {
    let short = |i: usize| class.get(i..i + 2).map(|b| u16::from_be_bytes([b[0], b[1]]) as usize).context("classe incompleta");
    if !class.starts_with(&[0xCA, 0xFE, 0xBA, 0xBE]) {
        bail!("não é uma classe Java");
    }
    let count = short(8)?;
    let mut out = class.get(..10).context("classe incompleta")?.to_vec();
    let (mut pos, mut index) = (10, 1);
    while index < count {
        let tag = *class.get(pos).context("classe incompleta")?;
        let size = match tag {
            1 => 3 + short(pos + 1)?,
            7 | 8 | 16 | 19 | 20 => 3,
            15 => 4,
            3 | 4 | 9..=12 | 17 | 18 => 5,
            5 | 6 => 9,
            _ => bail!("constante desconhecida ({tag})"),
        };
        let entry = class.get(pos..pos + size).context("classe incompleta")?;
        if tag == 1 && CAUGHT.contains(&&entry[3..]) {
            let name = b"java/lang/Throwable";
            out.push(1);
            out.extend((name.len() as u16).to_be_bytes());
            out.extend(name);
        } else {
            out.extend(entry);
        }
        pos += size;
        // long e double ocupam duas posições
        index += if matches!(tag, 5 | 6) { 2 } else { 1 };
    }
    out.extend(&class[pos..]);
    Ok(out)
}

fn write_fix(core: &Path) -> Result<PathBuf> {
    let mut class = Vec::new();
    zip::ZipArchive::new(std::fs::File::open(core)?)?.by_name(CLASS)?.read_to_end(&mut class)?;
    let fix = core.with_file_name("log4j-core-java21-fix.jar");
    let tmp = fix.with_extension("tmp");
    let mut z = zip::ZipWriter::new(std::fs::File::create(&tmp)?);
    z.start_file(CLASS, zip::write::SimpleFileOptions::default())?;
    z.write_all(&patch(&class)?)?;
    z.finish()?;
    std::fs::rename(&tmp, &fix)?;
    Ok(fix)
}

/// Põe a classe corrigida antes do log4j no classpath. Só mexe no 2.0-beta9; devolve se aplicou.
pub fn apply(classpath: &mut Vec<PathBuf>) -> Result<bool> {
    let Some(i) = classpath.iter().position(|p| p.file_name().is_some_and(|n| n == "log4j-core-2.0-beta9.jar")) else { return Ok(false) };
    let fix = write_fix(&classpath[i])?;
    classpath.insert(i, fix);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf8(s: &str) -> Vec<u8> {
        let mut v = vec![1];
        v.extend((s.len() as u16).to_be_bytes());
        v.extend(s.as_bytes());
        v
    }

    fn class(names: [&str; 3]) -> Vec<u8> {
        // cabeçalho, 7 posições (um long ocupa duas), resto da classe
        let mut v = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 50, 0, 7];
        v.extend(utf8(names[0]));
        v.extend([5, 0, 0, 0, 0, 0, 0, 0, 1]);
        v.extend(utf8(names[1]));
        v.extend([7, 0, 1]);
        v.extend(utf8(names[2]));
        v.extend(b"java/lang/Exception fora da tabela");
        v
    }

    #[test]
    fn troca_so_as_excecoes_tratadas() {
        let antes = class(["java/lang/Exception", "Ljava/lang/Exception;", "java/lang/ClassNotFoundException"]);
        let depois = class(["java/lang/Throwable", "Ljava/lang/Exception;", "java/lang/Throwable"]);
        assert_eq!(patch(&antes).unwrap(), depois);
        assert!(patch(b"PK").is_err());
        assert!(patch(&antes[..20]).is_err());
    }

    #[test]
    fn classe_corrigida_vem_antes_do_log4j() {
        let dir = std::env::temp_dir().join(format!("forbidden-log4j-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let core = dir.join("log4j-core-2.0-beta9.jar");
        let mut z = zip::ZipWriter::new(std::fs::File::create(&core).unwrap());
        z.start_file(CLASS, zip::write::SimpleFileOptions::default()).unwrap();
        z.write_all(&class(["java/lang/Exception", "a", "b"])).unwrap();
        z.finish().unwrap();
        let mut cp = vec![dir.join("a.jar"), core.clone()];
        assert!(apply(&mut cp).unwrap());
        assert_eq!(cp, [dir.join("a.jar"), dir.join("log4j-core-java21-fix.jar"), core]);
        // outra versão do log4j não é tocada
        let mut outro = vec![dir.join("log4j-core-2.17.1.jar")];
        assert!(!apply(&mut outro).unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }
}
