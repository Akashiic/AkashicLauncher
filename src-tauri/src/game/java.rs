//! Java 21 (Azul Zulu), o único que o launcher usa: o runtime empacotado com o
//! launcher, se houver; senão baixa da Azul no primeiro uso, confere o SHA-256
//! fixado aqui e extrai. O Forge 1.7.10 abre nele por causa do lwjgl3ify (forge.rs).

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use tokio::fs;

use super::net::Net;
use super::progress::Progress;
use super::zipremote;

/// Versão maior exigida (vale também para o Java personalizado).
pub const MAJOR: u32 = 21;
pub const LABEL: &str = "Java 21 (Zulu 21.0.13.1)";
const RUNTIME_DIR: &str = "zulu-21";
/// Pastas de Java 8 que versões antigas do launcher baixavam: apagadas depois da troca.
const OLD_RUNTIMES: &[&str] = &["zulu-8u512"];

struct Package {
    url: &'static str,
    sha256: &'static str,
    zip: bool,
}

/// Pacotes JRE oficiais (metadados da Azul, hashes fixados). No Mac com Apple
/// Silicon continua o Java x64 via Rosetta: o JInput do 1.7.10 só tem nativos x64.
fn package() -> Option<Package> {
    if cfg!(target_os = "windows") {
        Some(Package {
            url: "https://cdn.azul.com/zulu/bin/zulu21.54.201-ca-jre21.0.13.1-win_x64.zip",
            sha256: "888995f738298e22c34c3e4bf72230573360e4b63a19455ec76c0bf59235a972",
            zip: true,
        })
    } else if cfg!(target_os = "macos") {
        Some(Package {
            url: "https://cdn.azul.com/zulu/bin/zulu21.54.201-ca-jre21.0.13.1-macosx_x64.tar.gz",
            sha256: "e6b4c7cd15ace6ae2a1e6f724c41e444b1f7ce4831f5b0cf10f26727556d8ee5",
            zip: false,
        })
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some(Package {
            url: "https://cdn.azul.com/zulu/bin/zulu21.54.201-ca-jre21.0.13.1-linux_x64.tar.gz",
            sha256: "f38eaca721b30cf779c745999b8320aa4ac5660c261a6b87bd7b953d1b59f63b",
            zip: false,
        })
    } else {
        None
    }
}

fn exe_name() -> &'static str {
    if cfg!(windows) {
        "javaw.exe"
    } else {
        "java"
    }
}

/// Procura `bin/java(w.exe)` dentro de um runtime extraído (o layout muda por sistema).
pub fn find_java(root: &Path) -> Option<PathBuf> {
    fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        if depth > 5 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                if p.file_name().is_some_and(|n| n == "bin") {
                    let exe = p.join(exe_name());
                    if exe.is_file() {
                        out.push(exe);
                    }
                }
                walk(&p, depth + 1, out);
            }
        }
    }
    let mut found = Vec::new();
    walk(root, 0, &mut found);
    // no macOS prefere o binário dentro de Contents/Home
    found.sort_by_key(|p| (!p.to_string_lossy().contains("Contents/Home"), p.components().count()));
    found.into_iter().next()
}

/// "21.0.13.1" → 21; "1.8.0_512" → 8.
fn parse_major(version: &str) -> Option<u32> {
    let mut parts = version.trim().trim_matches('"').split(|c: char| !c.is_ascii_digit());
    match parts.next()?.parse().ok()? {
        1 => parts.next()?.parse().ok(),
        n => Some(n),
    }
}

/// Versão maior de um Java qualquer: pelo arquivo `release` da instalação ou, sem
/// ele, perguntando ao próprio Java (`java -version`).
pub async fn major_version(java: &Path) -> Option<u32> {
    if let Some(home) = java.parent().and_then(Path::parent) {
        if let Ok(text) = fs::read_to_string(home.join("release")).await {
            if let Some(m) = text.lines().find_map(|l| l.strip_prefix("JAVA_VERSION=")).and_then(parse_major) {
                return Some(m);
            }
        }
    }
    // o javaw.exe não escreve nada: pergunta ao java.exe ao lado dele
    let console = java.with_file_name(if cfg!(windows) { "java.exe" } else { "java" });
    let mut cmd = tokio::process::Command::new(if console.is_file() { &console } else { java });
    cmd.arg("-version").stdin(std::process::Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let out = tokio::time::timeout(std::time::Duration::from_secs(10), cmd.output()).await.ok()?.ok()?;
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    text.split_once("version \"").and_then(|(_, v)| parse_major(v))
}

/// Apaga o Java 8 que versões antigas do launcher deixaram em `runtime/`.
pub async fn remove_old_runtimes(runtime_root: &Path) -> bool {
    let mut removed = false;
    for name in OLD_RUNTIMES {
        let dir = runtime_root.join(name);
        if fs::metadata(&dir).await.is_ok() {
            removed |= fs::remove_dir_all(&dir).await.is_ok();
        }
    }
    removed
}

/// Arquivos que todo Java precisa ter (para instalações sem a lista completa).
fn has_essentials(java: &Path) -> bool {
    let Some(home) = java.parent().and_then(Path::parent) else { return false };
    let jvm = if cfg!(windows) {
        "bin/server/jvm.dll"
    } else if cfg!(target_os = "macos") {
        "lib/server/libjvm.dylib"
    } else {
        "lib/server/libjvm.so"
    };
    ["lib/modules", "lib/jvm.cfg", jvm].iter().all(|f| std::fs::metadata(home.join(f)).is_ok_and(|m| m.is_file() && m.len() > 0))
}

/// Uma linha por arquivo do Java extraído: `crc32 tamanho caminho`.
fn manifest(dir: &Path) -> Result<String> {
    fn walk(root: &Path, dir: &Path, out: &mut String) -> Result<()> {
        for e in std::fs::read_dir(dir)? {
            let e = e?;
            // links simbólicos (Linux/macOS) apontam para arquivos que já estão na lista
            let kind = e.file_type()?;
            if kind.is_dir() {
                walk(root, &e.path(), out)?;
            } else if kind.is_file() {
                let rel = e.path().strip_prefix(root)?.to_string_lossy().replace('\\', "/");
                out.push_str(&format!("{:08x} {} {rel}\n", zipremote::crc32_file(&e.path())?, e.metadata()?.len()));
            }
        }
        Ok(())
    }
    let mut out = String::new();
    walk(dir, dir, &mut out)?;
    Ok(out)
}

/// O Java instalado em `dest` está inteiro? O antivírus às vezes apaga uma DLL dele e o jogo
/// deixa de abrir. Rápido: confere os tamanhos. `deep`: confere também o CRC-32.
/// `marker` traz o endereço do pacote e, a partir da segunda linha, a lista de arquivos.
fn intact(dest: &Path, marker: &str, url: &str, deep: bool) -> Option<PathBuf> {
    let mut lines = marker.lines();
    if lines.next()?.trim() != url {
        return None;
    }
    let ok = lines.filter(|l| !l.is_empty()).all(|l| {
        let mut p = l.splitn(3, ' ');
        let (Some(crc), Some(size), Some(rel)) = (p.next(), p.next(), p.next()) else { return false };
        let path = dest.join(rel);
        std::fs::metadata(&path).is_ok_and(|m| m.is_file() && size.parse() == Ok(m.len()))
            && (!deep || zipremote::crc32_file(&path).is_ok_and(|c| u32::from_str_radix(crc, 16) == Ok(c)))
    });
    find_java(dest).filter(|java| ok && has_essentials(java))
}

fn marker_of(runtime_root: &Path) -> PathBuf {
    runtime_root.join(RUNTIME_DIR).join(".forbidden-ok")
}

/// Para "Verificar arquivos": há um Java baixado pelo launcher, e ele está estragado?
pub fn is_damaged(runtime_root: &Path) -> bool {
    let Some(pkg) = package() else { return false };
    std::fs::read_to_string(marker_of(runtime_root)).is_ok_and(|m| intact(&runtime_root.join(RUNTIME_DIR), &m, pkg.url, true).is_none())
}

/// O Java instalado não vale mais: o próximo `ensure` baixa de novo.
pub async fn discard(runtime_root: &Path) {
    let _ = fs::remove_file(marker_of(runtime_root)).await;
}

/// Garante o Java 21 e devolve o caminho do executável.
pub async fn ensure(net: &Net, prog: &Progress, runtime_root: &Path, cache: &Path, bundled: Option<&Path>) -> Result<PathBuf> {
    // 1) runtime que veio no instalador
    if let Some(b) = bundled {
        if let Some(exe) = find_java(&b.join(RUNTIME_DIR)) {
            return Ok(exe);
        }
    }
    let Some(pkg) = package() else {
        bail!("este sistema não tem um pacote do Java 21; escolha um Java 21 instalado nas configurações");
    };
    let dest = runtime_root.join(RUNTIME_DIR);
    let marker = marker_of(runtime_root);
    // 2) já baixado antes, e inteiro
    if let Ok(text) = fs::read_to_string(&marker).await {
        if let Some(exe) = intact(&dest, &text, pkg.url, false) {
            return Ok(exe);
        }
    }
    // 3) baixa, confere e extrai
    let name = pkg.url.rsplit('/').next().unwrap_or("jre");
    let archive = cache.join(name);
    prog.set_current(name);
    // o tamanho da Azul é aproximado: a garantia é o SHA-256
    net.fetch_resumable(pkg.url, &archive, None, Some(pkg.sha256), prog)
        .await
        .context("baixando o Java 21 (Azul Zulu)")?;
    prog.set_current("Extraindo o Java");
    let tmp = runtime_root.join(".extract-java");
    let _ = fs::remove_dir_all(&tmp).await;
    fs::create_dir_all(&tmp).await?;
    let (a, t, zip) = (archive.clone(), tmp.clone(), pkg.zip);
    tokio::task::spawn_blocking(move || -> Result<()> {
        let f = std::fs::File::open(&a)?;
        if zip {
            zip::ZipArchive::new(f)?.extract(&t)?;
        } else {
            tar::Archive::new(flate2::read::GzDecoder::new(f)).unpack(&t)?;
        }
        Ok(())
    })
    .await?
    .context("extraindo o Java")?;
    // o pacote vem com uma pasta raiz (zulu21...-win_x64): ela vira runtime/zulu-21
    let mut entries = std::fs::read_dir(&tmp)?.flatten().map(|e| e.path()).collect::<Vec<_>>();
    let inner = if entries.len() == 1 && entries[0].is_dir() { entries.remove(0) } else { tmp.clone() };
    let _ = fs::remove_dir_all(&dest).await;
    fs::rename(&inner, &dest).await.context("instalando o Java")?;
    let _ = fs::remove_dir_all(&tmp).await;
    let _ = fs::remove_file(&archive).await;
    let exe = find_java(&dest).context("executável do Java não encontrado no pacote")?;
    if !has_essentials(&exe) {
        bail!("o Java foi extraído incompleto; veja se o antivírus está bloqueando a pasta {} e tente de novo", dest.display());
    }
    let dir = dest.clone();
    let files = tokio::task::spawn_blocking(move || manifest(&dir)).await??;
    fs::write(&marker, format!("{}\n{files}", pkg.url)).await?;
    Ok(exe)
}

// ---- Intel HD 2000/3000 (driver de 2011-2016) no Windows 10 ----
//
// O driver antigo da Intel não entrega OpenGL acelerado a programas que se
// declaram compatíveis com o Windows 10 (ou 8.1) no manifesto do .exe: o
// Minecraft quebra com "Pixel format not accelerated" já no Display.create
// vanilla. O Java declara isso desde o 8u60, e o 21 também. Aqui fazemos uma cópia do javaw.exe com essas duas
// linhas do manifesto viradas comentário XML do MESMO tamanho: nada muda na
// estrutura do .exe, só o que o Windows (e o driver) enxergam.

const WIN81: &str = "<supportedOS Id=\"{1f676c76-80e1-4239-95bb-83d0f6d0da78}\"></supportedOS>";
const WIN10: &str = "<supportedOS Id=\"{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}\"></supportedOS>";

/// A mesma linha virada comentário XML, com o mesmo número de bytes.
fn commented(line: &str) -> Vec<u8> {
    let mut out = b"<!--".to_vec();
    out.extend(std::iter::repeat_n(b' ', line.len() - 7));
    out.extend_from_slice(b"-->");
    out
}

fn find_all(hay: &[u8], needle: &[u8]) -> Vec<usize> {
    hay.windows(needle.len()).enumerate().filter(|(_, w)| *w == needle).map(|(i, _)| i).collect()
}

/// Bytes do .exe sem as declarações de Windows 8.1/10 (None se não havia a do Windows 10).
pub fn without_win10_manifest(exe: &[u8]) -> Option<Vec<u8>> {
    let mut out = exe.to_vec();
    let w10 = find_all(&out, WIN10.as_bytes());
    if w10.len() != 1 {
        return None;
    }
    for line in [WIN10, WIN81] {
        let at = find_all(&out, line.as_bytes());
        if at.len() > 1 {
            return None;
        }
        if let Some(&i) = at.first() {
            out[i..i + line.len()].copy_from_slice(&commented(line));
        }
    }
    Some(out)
}

/// Cópia do java(w).exe para placas Intel antigas, ao lado do original (o Java acha
/// as próprias bibliotecas pela pasta). Devolve o original se não há o que mudar.
pub fn legacy_gl_java(java: &Path) -> Result<PathBuf> {
    let bytes = std::fs::read(java).with_context(|| format!("lendo {}", java.display()))?;
    let Some(patched) = without_win10_manifest(&bytes) else { return Ok(java.to_path_buf()) };
    let stem = java.file_stem().and_then(|s| s.to_str()).unwrap_or("javaw");
    let ext = java.extension().and_then(|s| s.to_str()).map(|e| format!(".{e}")).unwrap_or_default();
    let target = java.with_file_name(format!("{stem}-intelhd{ext}"));
    if std::fs::read(&target).ok().as_deref() != Some(&patched[..]) {
        let tmp = target.with_extension("tmp");
        std::fs::write(&tmp, &patched)?;
        std::fs::rename(&tmp, &target)?;
    }
    Ok(target)
}

#[cfg(test)]
mod intelhd_tests {
    use super::*;

    fn exe(manifest_lines: &[&str]) -> Vec<u8> {
        let mut b = b"MZ\x90\x00 header ... <assembly><compatibility><application>".to_vec();
        for l in manifest_lines {
            b.extend_from_slice(l.as_bytes());
        }
        b.extend_from_slice(b"</application></compatibility></assembly> resto do PE");
        b
    }

    #[test]
    fn tira_windows_10_e_81_sem_mudar_o_tamanho() {
        let w7 = "<supportedOS Id=\"{35138b9a-5d96-4fbd-8e2d-a2440225f93a}\"></supportedOS>";
        let original = exe(&[w7, WIN81, WIN10]);
        let out = without_win10_manifest(&original).unwrap();
        assert_eq!(out.len(), original.len());
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains(w7), "Windows 7 continua");
        assert!(!text.contains("8e0f7a12") && !text.contains("1f676c76"));
        assert_eq!(text.matches("<!--").count(), 2);
        assert!(text.contains("<!--") && text.contains("-->"));
        // sem a declaração do Windows 10: nada a fazer
        assert!(without_win10_manifest(&exe(&[w7])).is_none());
    }

    /// No Windows de verdade (job da CI): a cópia do java.exe do runner ainda roda.
    #[cfg(windows)]
    #[test]
    fn copia_roda_no_windows() {
        let Ok(home) = std::env::var("JAVA_HOME_21_X64") else { return };
        let java = std::path::Path::new(&home).join("bin").join("java.exe");
        let copy = legacy_gl_java(&java).unwrap();
        assert_ne!(copy, java, "o Java 21 do runner declara Windows 10: precisava de cópia");
        let out = std::process::Command::new(&copy).arg("-version").output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        println!("{} -version: {}", copy.display(), String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or(""));
        let _ = std::fs::remove_file(copy);
    }

    /// Com o javaw.exe real (FORBIDDEN_TEST_JAVAW): só o manifesto muda.
    #[test]
    fn javaw_real() {
        let Ok(path) = std::env::var("FORBIDDEN_TEST_JAVAW") else { return };
        let original = std::fs::read(&path).unwrap();
        let out = without_win10_manifest(&original).expect("javaw.exe sem a declaração do Windows 10");
        let diff = original.iter().zip(&out).filter(|(a, b)| a != b).count();
        assert!(diff > 0 && diff <= WIN10.len() + WIN81.len(), "{diff} bytes diferentes");
        println!("javaw real: {diff} bytes do manifesto viraram comentário");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versao_maior_do_java() {
        for (v, m) in [("\"21.0.13.1\"", Some(21)), ("21", Some(21)), ("21-ea", Some(21)), ("1.8.0_512", Some(8)), ("17.0.9\" 2023-10-17", Some(17)), ("", None), ("abc", None)] {
            assert_eq!(parse_major(v), m, "{v}");
        }
    }

    #[test]
    fn java_estragado_pelo_antivirus_e_percebido() {
        let root = std::env::temp_dir().join(format!("forbidden-jre-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let jvm = if cfg!(windows) { "bin/server/jvm.dll" } else if cfg!(target_os = "macos") { "lib/server/libjvm.dylib" } else { "lib/server/libjvm.so" };
        let exe = format!("bin/{}", exe_name());
        for f in [exe.as_str(), jvm, "lib/modules", "lib/jvm.cfg", "lib/net.dll"] {
            std::fs::create_dir_all(root.join(f).parent().unwrap()).unwrap();
            std::fs::write(root.join(f), f).unwrap();
        }
        let url = "https://exemplo/java.zip";
        let full = format!("{url}\n{}", manifest(&root).unwrap());
        assert!(intact(&root, &full, url, true).is_some());
        assert!(intact(&root, &full, "outro pacote", false).is_none());
        // mesmo tamanho, conteúdo trocado: só a conferência completa vê
        std::fs::write(root.join("lib/net.dll"), "lib/net.dlX").unwrap();
        assert!(intact(&root, &full, url, false).is_some() && intact(&root, &full, url, true).is_none());
        std::fs::remove_file(root.join("lib/net.dll")).unwrap();
        assert!(intact(&root, &full, url, false).is_none());
        // instalado por uma versão antiga do launcher (sem a lista): vale o essencial
        assert!(intact(&root, url, url, true).is_some());
        std::fs::remove_file(root.join(jvm)).unwrap();
        assert!(intact(&root, url, url, false).is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn le_a_versao_da_instalacao_e_apaga_so_o_java_8_antigo() {
        let root = std::env::temp_dir().join(format!("forbidden-java-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (dir, version) in [("zulu-8u512", "1.8.0_512"), ("zulu-21", "21.0.13.1")] {
            std::fs::create_dir_all(root.join(dir).join("bin")).unwrap();
            std::fs::write(root.join(dir).join("release"), format!("IMPLEMENTOR=\"Azul\"\nJAVA_VERSION=\"{version}\"\n")).unwrap();
        }
        assert_eq!(major_version(&root.join("zulu-8u512/bin/java")).await, Some(8));
        assert_eq!(major_version(&root.join("zulu-21/bin/java")).await, Some(MAJOR));
        assert_eq!(major_version(&root.join("nada/bin/java")).await, None);
        assert!(remove_old_runtimes(&root).await);
        assert!(!root.join("zulu-8u512").exists() && root.join("zulu-21").exists());
        assert!(!remove_old_runtimes(&root).await);
        let _ = std::fs::remove_dir_all(root);
    }
}
