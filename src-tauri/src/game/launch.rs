//! Monta a linha de comando do Minecraft 1.7.10 + Forge (no Java 21) e acompanha o processo:
//! logs em lotes para a interface, aviso quando a janela do jogo abre e quando fecha.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use super::forge::Forge;
use super::minecraft::Vanilla;
use super::progress::{Progress, Ticker};
use super::GameState;

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub username: String,
    pub uuid: String,
    /// "offline" | "microsoft"
    #[serde(rename = "type")]
    pub kind: String,
}

pub struct Spec<'a> {
    pub java: &'a Path,
    pub instance: &'a Path,
    pub mc_root: &'a Path,
    pub natives: &'a Path,
    pub vanilla: &'a Vanilla,
    pub forge: &'a Forge,
    pub account: &'a Account,
    /// token do Minecraft da conta Microsoft (None = offline)
    pub access_token: Option<&'a str>,
    pub memory_gb: u32,
    pub jvm_args: &'a [String],
}

/// Extrai os nativos antigos (JInput, Twitch) para a pasta da instância.
/// O LWJGL 3 extrai os próprios nativos do classpath.
pub fn extract_natives(natives: &[(PathBuf, Vec<String>)], dir: &Path) -> Result<()> {
    use std::io::Read;
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir)?;
    for (jar, exclude) in natives {
        let mut zip = zip::ZipArchive::new(std::fs::File::open(jar).with_context(|| format!("abrindo {}", jar.display()))?)?;
        for i in 0..zip.len() {
            let mut e = zip.by_index(i)?;
            let name = e.name().to_string();
            if !e.is_file() || exclude.iter().any(|x| name.starts_with(x.as_str())) || name.contains("..") {
                continue;
            }
            let target = dir.join(&name);
            if let Some(p) = target.parent() {
                std::fs::create_dir_all(p)?;
            }
            let mut buf = Vec::with_capacity(e.size() as usize);
            e.read_to_end(&mut buf)?;
            std::fs::write(&target, buf)?;
        }
    }
    Ok(())
}

fn has_flag(args: &[String], prefix: &str) -> bool {
    args.iter().any(|a| a.starts_with(prefix))
}

/// Linha de comando completa (executável + argumentos).
pub fn command_line(s: &Spec) -> Vec<String> {
    let sep = if cfg!(windows) { ";" } else { ":" };
    let cp: Vec<String> = s.forge.classpath.iter().chain([&s.vanilla.jar]).map(|p| p.to_string_lossy().into_owned()).collect();
    let (cp, natives) = (cp.join(sep), s.natives.to_string_lossy());

    // flags de Java 8 que não existem mais (CMS, MaxPermSize...) são ignoradas em
    // vez de impedir o jogo de abrir
    let mut args: Vec<String> = vec!["-XX:+IgnoreUnrecognizedVMOptions".into()];
    if !has_flag(s.jvm_args, "-Xms") {
        args.push("-Xms1G".into());
    }
    if !has_flag(s.jvm_args, "-Xmx") {
        args.push(format!("-Xmx{}G", s.memory_gb.max(1)));
    }
    args.extend(s.jvm_args.iter().cloned());
    // o que o lwjgl3ify pede para o Java 21: classpath, nativos, --add-opens...
    args.extend(s.forge.jvm_args.iter().map(|a| a.replace("${classpath}", &cp).replace("${natives_directory}", &natives)));
    args.push("-Dfml.ignoreInvalidMinecraftCertificates=true".into());
    args.push("-Dfml.ignorePatchDiscrepancies=true".into());
    args.push("-Dlog4j2.formatMsgNoLookups=true".into());
    if let Some(l) = &s.vanilla.logging_arg {
        args.push(l.clone());
    }
    args.push("-Dminecraft.launcher.brand=forbidden-launcher".into());
    args.push(format!("-Dminecraft.launcher.version={}", env!("CARGO_PKG_VERSION")));
    args.push(s.forge.main_class.clone());

    let uuid = s.account.uuid.replace('-', "");
    // conta Microsoft: token de verdade (entra em servidores originais);
    // offline: token aleatório (o 1.7.10 não valida no singleplayer/servidores offline)
    let token: String = match s.access_token {
        Some(t) => t.to_string(),
        None => {
            use rand::Rng;
            let mut r = rand::thread_rng();
            (0..32).map(|_| format!("{:x}", r.gen_range(0..16))).collect()
        }
    };
    let user_type = if s.access_token.is_some() { "msa" } else { "legacy" };
    let assets = s.mc_root.join("assets");
    for a in &s.forge.game_args {
        let v = match a.as_str() {
            "${auth_player_name}" => s.account.username.clone(),
            "${version_name}" => s.forge.id.clone(),
            "${game_directory}" => s.instance.to_string_lossy().into_owned(),
            "${assets_root}" | "${game_assets}" => assets.to_string_lossy().into_owned(),
            "${assets_index_name}" => s.vanilla.asset_index.clone(),
            "${auth_uuid}" => uuid.clone(),
            "${auth_access_token}" | "${auth_session}" => token.clone(),
            "${user_properties}" => "{}".into(),
            "${user_type}" => user_type.into(),
            other => other.to_string(),
        };
        args.push(v);
    }
    let mut out = vec![s.java.to_string_lossy().into_owned()];
    out.extend(args);
    out
}

/// Linha de comando para o log: sem o token e com o classpath resumido.
pub fn redact(cmd: &[String]) -> String {
    let mut out = Vec::with_capacity(cmd.len());
    let mut prev = "";
    for a in cmd {
        out.push(match prev {
            "-cp" => format!("<classpath: {} arquivos>", a.split(if cfg!(windows) { ';' } else { ':' }).count()),
            "--accessToken" => "••••".to_string(),
            _ => a.clone(),
        });
        prev = a;
    }
    out.join(" ")
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ExitInfo {
    code: Option<i32>,
    crash_report: Option<String>,
    /// problema reconhecido no relatório/log, com o que o jogador pode fazer
    diagnosis: Option<super::crash::Diagnosis>,
}

/// Lê o relatório de crash (ou o fim do log do jogo) e tenta reconhecer o problema.
fn diagnose_exit(instance: &Path, crash_report: Option<&str>) -> Option<super::crash::Diagnosis> {
    let text = match crash_report.and_then(|p| std::fs::read_to_string(p).ok()) {
        Some(t) => t,
        None => {
            let log = std::fs::read(instance.join("logs").join("fml-client-latest.log")).or_else(|_| std::fs::read(instance.join("logs").join("latest.log"))).ok()?;
            // só o fim: o erro que fechou o jogo está lá
            String::from_utf8_lossy(&log[log.len().saturating_sub(256 * 1024)..]).into_owned()
        }
    };
    super::crash::diagnose(&text, super::crash::detect_gpus)
}

fn newest_crash_report(instance: &Path, since: SystemTime) -> Option<String> {
    let dir = instance.join("crash-reports");
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let m = e.metadata().ok()?.modified().ok()?;
        if m >= since && best.as_ref().is_none_or(|(t, _)| m > *t) {
            best = Some((m, e.path()));
        }
    }
    best.map(|(_, p)| p.to_string_lossy().into_owned())
}

/// A configuração de log da Mojang (que corrige o Log4Shell) escreve no console em
/// XML. Converte cada evento numa linha legível: `[thread/LEVEL] [logger]: mensagem`.
#[derive(Default)]
struct XmlLog {
    head: Option<String>,
    body: Vec<String>,
    cdata: Option<String>,
}

fn attr<'a>(line: &'a str, name: &str) -> &'a str {
    let key = format!("{name}=\"");
    line.find(&key)
        .and_then(|i| {
            let rest = &line[i + key.len()..];
            rest.find('"').map(|j| &rest[..j])
        })
        .unwrap_or("")
}

impl XmlLog {
    fn feed(&mut self, line: &str) -> Vec<String> {
        let mut out = Vec::new();
        let t = line.trim();
        // dentro de um bloco CDATA (mensagem ou stack trace com várias linhas)
        if let Some(buf) = self.cdata.as_mut() {
            if let Some(end) = line.find("]]>") {
                buf.push_str(&line[..end]);
                let text = self.cdata.take().unwrap();
                self.body.extend(text.lines().map(str::to_string));
            } else {
                buf.push_str(line);
                buf.push('\n');
            }
            return out;
        }
        if t.starts_with("<log4j:Event") {
            self.head = Some(format!("[{}/{}] [{}]:", attr(t, "thread"), attr(t, "level"), attr(t, "logger")));
            self.body.clear();
            return out;
        }
        if t.starts_with("</log4j:Event>") {
            if let Some(head) = self.head.take() {
                let mut lines = std::mem::take(&mut self.body).into_iter();
                out.push(format!("{head} {}", lines.next().unwrap_or_default()));
                out.extend(lines);
            }
            return out;
        }
        if self.head.is_some() {
            if let Some(i) = t.find("<![CDATA[") {
                let rest = &t[i + 9..];
                match rest.find("]]>") {
                    Some(end) => self.body.push(rest[..end].to_string()),
                    None => self.cdata = Some(format!("{rest}\n")),
                }
            }
            return out;
        }
        out.push(line.to_string());
        out
    }
}

/// Marcos do log do Forge → progresso da fase "abrindo o portal".
fn milestone(line: &str) -> Option<f64> {
    let marks: [(&str, f64); 5] = [
        ("RFB plugins", 0.1),
        ("Installing tweaker cpw.mods.fml.common.launcher.FMLTweaker", 0.4),
        ("Forge Mod Loader version", 0.5),
        ("Setting user:", 0.8),
        ("LWJGL Version", 1.0),
    ];
    marks.iter().find(|(m, _)| line.contains(m)).map(|(_, f)| *f)
}

/// Inicia o jogo e acompanha até ele fechar (em segundo plano).
pub async fn spawn<R: Runtime>(app: &AppHandle<R>, cmd: Vec<String>, instance: PathBuf, progress: std::sync::Arc<Progress>, ticker: Ticker, header: Vec<String>) -> Result<()> {
    let mut c = tokio::process::Command::new(&cmd[0]);
    c.args(&cmd[1..]).current_dir(&instance).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        // javaw sem janela de console
        c.creation_flags(0x0800_0000);
    }
    let mut child = c.spawn().context("não foi possível iniciar o Java")?;
    let started_at = SystemTime::now();

    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    for pipe in [child.stdout.take().map(|p| Box::new(p) as Box<dyn tokio::io::AsyncRead + Unpin + Send>), child.stderr.take().map(|p| Box::new(p) as Box<dyn tokio::io::AsyncRead + Unpin + Send>)]
        .into_iter()
        .flatten()
    {
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(pipe).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                if tx.send(l).is_err() {
                    break;
                }
            }
        });
    }
    drop(tx);

    // logs: lotes a cada 150 ms + cópia completa em logs/launcher-latest.log
    let log_app = app.clone();
    let log_path = instance.join("logs").join("launcher-latest.log");
    let window_app = app.clone();
    tokio::spawn(async move {
        let _ = tokio::fs::create_dir_all(log_path.parent().unwrap()).await;
        let mut file = tokio::fs::File::create(&log_path).await.ok();
        // cabeçalho: qual build do launcher e qual modpack (ajuda a diagnosticar pelo log)
        if let Some(f) = file.as_mut() {
            for h in &header {
                let _ = f.write_all(format!("{h}\n").as_bytes()).await;
            }
        }
        let mut batch: Vec<String> = Vec::new();
        let mut last = Instant::now();
        let mut window_open = false;
        // o progresso segue sendo emitido até a janela do jogo abrir
        let mut ticker = Some(ticker);
        let deadline = Instant::now() + Duration::from_secs(90);
        let mut xml = XmlLog::default();
        loop {
            let next = tokio::time::timeout(Duration::from_millis(150), rx.recv()).await;
            match next {
                Ok(Some(raw)) => for line in xml.feed(&raw) {
                    if let Some(f) = file.as_mut() {
                        let _ = f.write_all(line.as_bytes()).await;
                        let _ = f.write_all(b"\n").await;
                    }
                    if !window_open {
                        if let Some(p) = milestone(&line) {
                            progress.set_fraction(p);
                            progress.set_current(line.chars().take(120).collect::<String>());
                            if p >= 1.0 {
                                window_open = true;
                                ticker.take();
                                let _ = window_app.emit("game:window", ());
                            }
                        }
                    }
                    batch.push(line);
                },
                Ok(None) => break,
                Err(_) => {}
            }
            if !window_open && Instant::now() > deadline {
                window_open = true;
                ticker.take();
                let _ = window_app.emit("game:window", ());
            }
            if !batch.is_empty() && (last.elapsed() >= Duration::from_millis(150) || batch.len() > 200) {
                let _ = log_app.emit("launch:logs", std::mem::take(&mut batch));
                last = Instant::now();
            }
        }
        if !batch.is_empty() {
            let _ = log_app.emit("launch:logs", batch);
        }
        if let Some(mut f) = file {
            let _ = f.flush().await;
        }
    });

    // espera o processo (ou o pedido de fechar)
    let (kill_tx, kill_rx) = oneshot::channel::<()>();
    *app.state::<GameState>().kill.lock().unwrap() = Some(kill_tx);
    let exit_app = app.clone();
    tokio::spawn(async move {
        let status = tokio::select! {
            s = child.wait() => s.ok(),
            _ = kill_rx => {
                let _ = child.kill().await;
                child.wait().await.ok()
            }
        };
        let state = exit_app.state::<GameState>();
        state.kill.lock().unwrap().take();
        state.running.store(false, std::sync::atomic::Ordering::Relaxed);
        let code = status.and_then(|s| s.code());
        let failed = code.is_some_and(|c| c != 0);
        let crash_report = if failed { newest_crash_report(&instance, started_at) } else { None };
        let diagnosis = if failed {
            let (dir, report) = (instance.clone(), crash_report.clone());
            tokio::task::spawn_blocking(move || diagnose_exit(&dir, report.as_deref())).await.ok().flatten()
        } else {
            None
        };
        let _ = exit_app.emit("game:exit", ExitInfo { code, crash_report, diagnosis });
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_log_vira_linhas_legiveis() {
        let mut x = XmlLog::default();
        let input = [
            r#"<log4j:Event logger="FML" timestamp="1794226660915" level="INFO" thread="main">"#,
            r#"  <log4j:Message><![CDATA[Forge Mod Loader version 7.99.40.1614 for Minecraft 1.7.10 loading]]></log4j:Message>"#,
            r#"</log4j:Event>"#,
            r#"<log4j:Event logger="net.minecraft.client.Minecraft" timestamp="1" level="ERROR" thread="Client thread">"#,
            r#"  <log4j:Message><![CDATA[Falhou]]></log4j:Message>"#,
            r#"  <log4j:Throwable><![CDATA[java.lang.RuntimeException: x"#,
            r#"	at a.b(c.java:1)"#,
            r#"]]></log4j:Throwable>"#,
            r#"</log4j:Event>"#,
            "linha comum",
        ];
        let out: Vec<String> = input.iter().flat_map(|l| x.feed(l)).collect();
        assert_eq!(out[0], "[main/INFO] [FML]: Forge Mod Loader version 7.99.40.1614 for Minecraft 1.7.10 loading");
        assert_eq!(out[1], "[Client thread/ERROR] [net.minecraft.client.Minecraft]: Falhou");
        assert_eq!(out[2], "java.lang.RuntimeException: x");
        assert_eq!(out[3], "\tat a.b(c.java:1)");
        assert_eq!(out[4], "linha comum");
        assert!(milestone(&out[0]).is_some());
    }

    #[test]
    fn comando_para_o_java_21() {
        let forge = Forge {
            id: "1.7.10-lwjgl3ify".into(),
            main_class: "rfb.Main".into(),
            game_args: ["--username", "${auth_player_name}", "--version", "${version_name}"].map(String::from).into(),
            jvm_args: ["-Djava.library.path=${natives_directory}", "-cp", "${classpath}", "--add-opens", "java.base/java.lang=ALL-UNNAMED"].map(String::from).into(),
            classpath: vec!["patches.jar".into(), "forge.jar".into()],
            natives: Vec::new(),
            jobs: Vec::new(),
            from_pack: true,
        };
        let vanilla = Vanilla { jar: "mc.jar".into(), asset_index: "1.7.10".into(), logging_arg: None, jobs: Vec::new() };
        let account = Account { username: "Teste".into(), uuid: "0".into(), kind: "offline".into() };
        let user: Vec<String> = ["-XX:+UseConcMarkSweepGC", "-Xmx3G"].map(String::from).into();
        let cmd = command_line(&Spec {
            java: Path::new("java"),
            instance: Path::new("inst"),
            mc_root: Path::new("mc"),
            natives: Path::new("nat"),
            vanilla: &vanilla,
            forge: &forge,
            account: &account,
            access_token: None,
            memory_gb: 6,
            jvm_args: &user,
        });
        let sep = if cfg!(windows) { ";" } else { ":" };
        let at = |s: &str| cmd.iter().position(|a| a == s).unwrap_or_else(|| panic!("faltou {s}: {cmd:?}"));
        assert_eq!(cmd[at("-cp") + 1], ["patches.jar", "forge.jar", "mc.jar"].join(sep));
        at("-Djava.library.path=nat");
        assert!(at("-XX:+IgnoreUnrecognizedVMOptions") < at("-XX:+UseConcMarkSweepGC"));
        assert!(at("--add-opens") < at("rfb.Main") && at("rfb.Main") < at("--username"));
        assert_eq!(cmd[at("--username") + 1], "Teste");
        assert!(!cmd.iter().any(|a| a == "-Xmx6G" || a.contains("${")));
    }

    #[test]
    fn token_e_classpath_nao_aparecem_no_log() {
        let cmd: Vec<String> = ["java", "-cp", "a.jar:b.jar", "Main", "--accessToken", "segredo"].iter().map(|s| s.to_string()).collect();
        let r = redact(&cmd);
        assert!(!r.contains("segredo"));
        assert!(r.contains("<classpath"));
    }
}
