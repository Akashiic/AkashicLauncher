//! Monta a linha de comando do Minecraft 1.7.10 + Forge (no Java 21) e acompanha o processo:
//! logs em lotes para a interface, aviso quando a janela do jogo abre e quando fecha.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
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
    pub window: Window,
}

/// Como a janela do jogo abre (Configurações → Jogo → Resolução).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Window {
    /// o Minecraft decide (854×480)
    #[default]
    Default,
    Size(u32, u32),
    Fullscreen,
    /// tela cheia numa janela sem moldura (trocar de programa não pisca a tela)
    Borderless,
}

impl Window {
    /// Escolha do jogador → janela, sem passar do tamanho do monitor.
    pub fn from_setting(setting: &str, monitor: Option<(u32, u32)>) -> Self {
        let fit = |w: u32, h: u32| monitor.map_or(Self::Size(w, h), |(mw, mh)| Self::Size(w.min(mw), h.min(mh)));
        match setting {
            "1080p" => fit(1920, 1080),
            "720p" => fit(1280, 720),
            "fullscreen" => Self::Fullscreen,
            "borderless" => Self::Borderless,
            _ => Self::Default,
        }
    }
}

/// Diz ao lwjgl3ify se a tela cheia é uma janela sem moldura ou exclusiva (o `--fullscreen`
/// é o mesmo para as duas). Nos outros tamanhos a escolha do jogador para o F11 fica como está.
pub fn set_borderless(instance: &Path, window: Window) -> Result<bool> {
    let on = match window {
        Window::Borderless => true,
        Window::Fullscreen => false,
        Window::Default | Window::Size(..) => return Ok(false),
    };
    let path = instance.join("config").join("lwjgl3ify.cfg");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).context("lendo config/lwjgl3ify.cfg"),
    };
    let new = with_borderless(&text, on);
    if new == text {
        return Ok(false);
    }
    std::fs::create_dir_all(instance.join("config"))?;
    super::net::write_synced(&path, new.as_bytes()).context("gravando config/lwjgl3ify.cfg")?;
    Ok(true)
}

/// Troca (ou inclui) `B:borderless` na seção `window` de um .cfg do Forge.
fn with_borderless(text: &str, on: bool) -> String {
    const KEY: &str = "B:borderless=";
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let entry = format!("    {KEY}{on}{eol}");
    let mut out = String::with_capacity(text.len() + 64);
    let mut done = false;
    let mut in_window = false;
    for line in text.split_inclusive('\n') {
        let t = line.trim();
        if !done && in_window && (t.starts_with(KEY) || t == "}") {
            out.push_str(&entry);
            done = true;
            if t.starts_with(KEY) {
                continue;
            }
        }
        if t == "window {" {
            in_window = true;
        } else if t == "}" {
            in_window = false;
        }
        out.push_str(line);
    }
    if !done {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(eol);
        }
        out.push_str(&format!("window {{{eol}{entry}}}{eol}"));
    }
    out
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
            // caminho absoluto ou com ".." nunca sai da pasta de nativos
            let Some(name) = e.enclosed_name() else { continue };
            if !e.is_file() || exclude.iter().any(|x| e.name().starts_with(x.as_str())) {
                continue;
            }
            let target = dir.join(&name);
            if let Some(p) = target.parent() {
                std::fs::create_dir_all(p)?;
            }
            let mut buf = Vec::new();
            e.read_to_end(&mut buf)?;
            std::fs::write(&target, buf)?;
        }
    }
    Ok(())
}

fn has_flag(args: &[String], prefix: &str) -> bool {
    args.iter().any(|a| a.starts_with(prefix))
}

/// Tamanho de memória do Java em bytes: "6G", "512m", "1048576".
fn heap_size(v: &str) -> Option<u64> {
    let digits = v.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let unit = match v[digits.len()..].to_ascii_lowercase().as_str() {
        "" => 1,
        "k" => 1 << 10,
        "m" => 1 << 20,
        "g" => 1 << 30,
        "t" => 1 << 40,
        _ => return None,
    };
    digits.parse::<u64>().ok()?.checked_mul(unit)
}

/// Valor de -Xms/-Xmx nas flags do jogador (repetida, o Java usa a última).
fn heap_flag(args: &[String], prefix: &str) -> Option<u64> {
    args.iter().rev().find_map(|a| a.trim().strip_prefix(prefix)).and_then(heap_size)
}

/// Linha de comando completa (executável + argumentos).
pub fn command_line(s: &Spec) -> Vec<String> {
    let sep = if cfg!(windows) { ";" } else { ":" };
    let cp: Vec<String> = s.forge.classpath.iter().chain([&s.vanilla.jar]).map(|p| p.to_string_lossy().into_owned()).collect();
    let (cp, natives) = (cp.join(sep), s.natives.to_string_lossy());

    // flags de Java 8 que não existem mais (CMS, MaxPermSize...) são ignoradas em
    // vez de impedir o jogo de abrir
    let mut args: Vec<String> = vec!["-XX:+IgnoreUnrecognizedVMOptions".into()];
    // memória inicial maior que a máxima: o Java se recusa a abrir
    let max = heap_flag(s.jvm_args, "-Xmx").unwrap_or(u64::from(s.memory_gb.max(1)) << 30);
    let bad_start = heap_flag(s.jvm_args, "-Xms").is_some_and(|start| start > max);
    if !has_flag(s.jvm_args, "-Xms") && max >= 1 << 30 {
        args.push("-Xms1G".into());
    }
    if !has_flag(s.jvm_args, "-Xmx") {
        args.push(format!("-Xmx{}G", s.memory_gb.max(1)));
    }
    // um argumento vazio (espaço sobrando no campo) seria lido como nome da classe
    args.extend(s.jvm_args.iter().map(|a| a.trim()).filter(|a| !a.is_empty() && !(bad_start && a.starts_with("-Xms"))).map(str::to_string));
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
    match s.window {
        Window::Default => {}
        Window::Size(w, h) => args.extend(["--width".into(), w.to_string(), "--height".into(), h.to_string()]),
        // o FML 1.7.10 lê os argumentos em pares: sem um valor, o próximo se perderia
        Window::Fullscreen | Window::Borderless => args.extend(["--fullscreen".into(), "true".into()]),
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

/// Token da conta na linha de comando (o que não pode aparecer em log nenhum).
fn secret_of(cmd: &[String]) -> Option<String> {
    let i = cmd.iter().position(|a| a == "--accessToken")?;
    cmd.get(i + 1).filter(|t| t.len() >= 8).cloned()
}

/// O Minecraft 1.7.10 escreve "(Session ID is token:<token>:<uuid>)" no log ao abrir. Quem
/// recebe um log com isso entra em servidores com a conta do jogador.
fn hide_secret(line: String, secret: Option<&str>) -> String {
    match secret {
        Some(s) if line.contains(s) => line.replace(s, "••••"),
        _ => line,
    }
}

/// Tira o token dos logs que o próprio jogo gravou nesta sessão (são os que o jogador manda
/// quando pede ajuda).
fn scrub_logs(instance: &Path, secret: &str, since: SystemTime) {
    for e in std::fs::read_dir(instance.join("logs")).into_iter().flatten().flatten() {
        let path = e.path();
        let ours = e.metadata().is_ok_and(|m| m.is_file() && m.len() < 256 << 20 && m.modified().is_ok_and(|t| t >= since));
        if !ours || path.extension().is_none_or(|x| x != "log") {
            continue;
        }
        let Ok(mut raw) = std::fs::read(&path) else { continue };
        // no lugar, com o mesmo tamanho: o arquivo pode não ser UTF-8
        let mut found = false;
        let mut i = 0;
        while let Some(at) = raw[i..].windows(secret.len()).position(|w| w == secret.as_bytes()) {
            raw[i + at..i + at + secret.len()].fill(b'*');
            i += at + secret.len();
            found = true;
        }
        if found {
            let _ = std::fs::write(&path, raw);
        }
    }
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ExitInfo {
    code: Option<i32>,
    /// fechado pelo launcher (botão ou bandeja): não é um crash, seja qual for o código
    stopped: bool,
    crash_report: Option<String>,
    /// problema reconhecido no relatório/log, com o que o jogador pode fazer
    diagnosis: Option<super::crash::Diagnosis>,
}

/// Lê o relatório de crash (ou o fim do log do jogo) e tenta reconhecer o problema.
fn diagnose_exit(instance: &Path, crash_report: Option<&str>, since: SystemTime) -> Option<super::crash::Diagnosis> {
    let text = match crash_report.and_then(|p| std::fs::read_to_string(p).ok()) {
        Some(t) => t,
        None => {
            // só logs desta sessão: se o Java nem abriu, os do Forge são da vez anterior
            // e apontariam um problema antigo (o do launcher tem o erro do próprio Java)
            let fresh = |name: &str| {
                let path = instance.join("logs").join(name);
                let modified = std::fs::metadata(&path).ok()?.modified().ok()?;
                (modified >= since).then(|| std::fs::read(&path).ok()).flatten()
            };
            let mut text = String::new();
            for name in ["fml-client-latest.log", "launcher-latest.log"] {
                if let Some(log) = fresh(name) {
                    // só o fim: o erro que fechou o jogo está lá
                    text.push_str(&String::from_utf8_lossy(&log[log.len().saturating_sub(256 * 1024)..]));
                    text.push('\n');
                }
            }
            text
        }
    };
    super::crash::diagnose(&text, super::crash::detect_gpus)
}

fn newest_crash_report(instance: &Path, since: SystemTime) -> Option<String> {
    let dir = instance.join("crash-reports");
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let Some(m) = e.metadata().ok().and_then(|m| m.modified().ok()) else { continue };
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
            } else if !t.is_empty() && !t.starts_with('<') {
                // outra saída (stderr, println de um mod) no meio do evento
                out.push(line.to_string());
            }
            return out;
        }
        out.push(line.to_string());
        out
    }
}

/// Lê a saída do jogo linha a linha. O Java do Windows escreve acentos na página de
/// código do sistema: bytes que não são UTF-8 são convertidos, e nunca param a leitura
/// (sem leitor, o jogo travaria ao encher o pipe).
async fn read_lines(pipe: impl AsyncRead + Unpin, mut each: impl FnMut(String) -> bool) {
    let mut reader = BufReader::new(pipe);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        while matches!(buf.last(), Some(b'\n' | b'\r')) {
            buf.pop();
        }
        let line = String::from_utf8(std::mem::take(&mut buf)).unwrap_or_else(|e| e.as_bytes().iter().map(|&b| b as char).collect());
        if !each(line) {
            return;
        }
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

fn running_file(instance: &Path) -> PathBuf {
    instance.join(".forbidden").join("running")
}

/// O Minecraft aberto por uma sessão anterior do launcher ainda está rodando?
/// Trocar mods com ele aberto quebraria a instalação (e o mundo em uso).
pub fn still_running(instance: &Path) -> bool {
    let file = running_file(instance);
    let Ok(text) = std::fs::read_to_string(&file) else { return false };
    let (pid, exe) = text.split_once('\n').unwrap_or((&text, ""));
    let alive = pid.trim().parse().is_ok_and(|pid| crate::system::is_process(pid, Path::new(exe)));
    if !alive {
        let _ = std::fs::remove_file(&file);
    }
    alive
}

/// Inicia o jogo e acompanha até ele fechar (em segundo plano).
pub async fn spawn<R: Runtime>(app: &AppHandle<R>, cmd: Vec<String>, instance: PathBuf, progress: std::sync::Arc<Progress>, ticker: Ticker, header: Vec<String>) -> Result<()> {
    let secret = secret_of(&cmd);
    let mut c = tokio::process::Command::new(&cmd[0]);
    c.args(&cmd[1..]).current_dir(&instance).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        // javaw sem janela de console
        c.creation_flags(0x0800_0000);
    }
    // o relógio dos arquivos pode ter resolução menor que a do sistema
    let started_at = SystemTime::now() - Duration::from_secs(2);
    let mut child = c.spawn().context("não foi possível iniciar o Java")?;
    // se o launcher for fechado com o jogo aberto, o próximo reconhece o processo
    let mark = running_file(&instance);
    if let Some(pid) = child.id() {
        let _ = std::fs::create_dir_all(mark.parent().unwrap_or(&instance));
        let _ = std::fs::write(&mark, format!("{pid}\n{}", cmd[0]));
    }

    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    for pipe in [child.stdout.take().map(|p| Box::new(p) as Box<dyn AsyncRead + Unpin + Send>), child.stderr.take().map(|p| Box::new(p) as Box<dyn AsyncRead + Unpin + Send>)]
        .into_iter()
        .flatten()
    {
        let tx = tx.clone();
        tokio::spawn(async move {
            read_lines(pipe, |l| tx.send(l).is_ok()).await;
        });
    }
    drop(tx);

    // logs: lotes a cada 150 ms + cópia completa em logs/launcher-latest.log
    let log_app = app.clone();
    let log_path = instance.join("logs").join("launcher-latest.log");
    let window_app = app.clone();
    let hidden = secret.clone();
    let logs = tokio::spawn(async move {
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
                Ok(Some(raw)) => for line in xml.feed(&raw).into_iter().map(|l| hide_secret(l, hidden.as_deref())) {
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
    app.state::<GameState>().arm(kill_tx);
    let exit_app = app.clone();
    tokio::spawn(async move {
        let mut stopped = false;
        let status = tokio::select! {
            s = child.wait() => s.ok(),
            Ok(()) = kill_rx => {
                stopped = true;
                let _ = child.kill().await;
                child.wait().await.ok()
            }
        };
        let _ = std::fs::remove_file(&mark);
        let state = exit_app.state::<GameState>();
        state.kill.lock().unwrap().take();
        state.running.store(false, std::sync::atomic::Ordering::Relaxed);
        // as últimas linhas chegam antes do aviso de que fechou (e entram no diagnóstico)
        let _ = tokio::time::timeout(Duration::from_secs(3), logs).await;
        if let Some(secret) = secret {
            let dir = instance.clone();
            let _ = tokio::task::spawn_blocking(move || scrub_logs(&dir, &secret, started_at)).await;
        }
        let code = status.and_then(|s| s.code());
        // sem código = encerrado pelo sistema (falta de memória, sinal)
        let failed = !stopped && code != Some(0);
        let crash_report = if failed { newest_crash_report(&instance, started_at) } else { None };
        let diagnosis = if failed {
            let (dir, report) = (instance.clone(), crash_report.clone());
            tokio::task::spawn_blocking(move || diagnose_exit(&dir, report.as_deref(), started_at)).await.ok().flatten()
        } else {
            None
        };
        let _ = exit_app.emit("game:exit", ExitInfo { code, stopped, crash_report, diagnosis });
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

    #[tokio::test]
    async fn acento_fora_do_utf8_nao_para_a_leitura_do_log() {
        // "Usuário" como o Java do Windows escreve (página de código 1252)
        let raw = b"C:\\Users\\Usu\xe1rio\r\nj\xc3\xa1 em UTF-8\n\nfim";
        let mut out = Vec::new();
        read_lines(&raw[..], |l| {
            out.push(l);
            true
        })
        .await;
        assert_eq!(out, vec!["C:\\Users\\Usuário", "já em UTF-8", "", "fim"]);
    }

    #[test]
    fn resolucao_respeita_o_monitor() {
        assert_eq!(Window::from_setting("1080p", None), Window::Size(1920, 1080));
        assert_eq!(Window::from_setting("1080p", Some((1366, 768))), Window::Size(1366, 768));
        assert_eq!(Window::from_setting("borderless", None), Window::Borderless);
        assert_eq!(Window::from_setting("", Some((1, 1))), Window::Default);
    }

    #[test]
    fn sem_bordas_vai_para_a_config_do_lwjgl3ify() {
        let cfg = "# Configuration file\n\ndebug {\n    B:x=false\n}\n\nwindow {\n    # Should...\n    B:borderless=false\n    B:borderlessWindowsCompatibility=true\n}\n";
        let on = with_borderless(cfg, true);
        assert_eq!(on, cfg.replace("B:borderless=false", "B:borderless=true"));
        assert_eq!(with_borderless(&on, false), cfg);
        // sem a chave, sem a seção, arquivo novo
        assert_eq!(with_borderless("window {\r\n    B:a=true\r\n}\r\n", true), "window {\r\n    B:a=true\r\n    B:borderless=true\r\n}\r\n");
        assert_eq!(with_borderless("core {\n}", true), "core {\n}\nwindow {\n    B:borderless=true\n}\n");
        assert_eq!(with_borderless("", true), "window {\n    B:borderless=true\n}\n");

        let dir = std::env::temp_dir().join(format!("forbidden-borderless-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!set_borderless(&dir, Window::Size(1280, 720)).unwrap() && !dir.exists(), "outros tamanhos não mexem");
        assert!(set_borderless(&dir, Window::Borderless).unwrap());
        assert!(!set_borderless(&dir, Window::Borderless).unwrap(), "já estava");
        assert!(set_borderless(&dir, Window::Fullscreen).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn log_de_outra_sessao_nao_vira_diagnostico() {
        let dir = std::env::temp_dir().join(format!("forbidden-diag-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("logs")).unwrap();
        std::fs::write(dir.join("logs/fml-client-latest.log"), "java.lang.OutOfMemoryError: Java heap space").unwrap();
        let now = SystemTime::now();
        assert_eq!(diagnose_exit(&dir, None, now - Duration::from_secs(60)).unwrap().kind, "memory");
        assert!(diagnose_exit(&dir, None, now + Duration::from_secs(60)).is_none());
        // o arquivo do jogo aberto some quando o processo não existe mais
        std::fs::create_dir_all(dir.join(".forbidden")).unwrap();
        std::fs::write(running_file(&dir), "4294967294\njava").unwrap();
        assert!(!still_running(&dir));
        assert!(!running_file(&dir).exists());
        let _ = std::fs::remove_dir_all(&dir);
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
            window: Window::Fullscreen,
        });
        let sep = if cfg!(windows) { ";" } else { ":" };
        let at = |s: &str| cmd.iter().position(|a| a == s).unwrap_or_else(|| panic!("faltou {s}: {cmd:?}"));
        assert_eq!(cmd[at("-cp") + 1], ["patches.jar", "forge.jar", "mc.jar"].join(sep));
        at("-Djava.library.path=nat");
        assert!(at("-XX:+IgnoreUnrecognizedVMOptions") < at("-XX:+UseConcMarkSweepGC"));
        assert!(at("--add-opens") < at("rfb.Main") && at("rfb.Main") < at("--username"));
        assert_eq!(cmd[at("--username") + 1], "Teste");
        assert_eq!(cmd[at("--fullscreen") + 1], "true");
        assert!(!cmd.iter().any(|a| a == "-Xmx6G" || a.contains("${")));

        // memória inicial nunca passa da máxima (o Java não abriria)
        let heap = |flags: &[&str], memory_gb: u32| {
            let user: Vec<String> = flags.iter().map(|s| s.to_string()).collect();
            let spec = Spec { java: Path::new("java"), instance: Path::new("i"), mc_root: Path::new("m"), natives: Path::new("n"), vanilla: &vanilla, forge: &forge, account: &account, access_token: None, memory_gb, jvm_args: &user, window: Window::Default };
            command_line(&spec).into_iter().filter(|a| a.starts_with("-Xm")).collect::<Vec<_>>()
        };
        assert_eq!(heap(&[], 4), ["-Xms1G", "-Xmx4G"]);
        assert_eq!(heap(&["-Xmx768M"], 4), ["-Xmx768M"]);
        assert_eq!(heap(&["-Xms8G"], 4), ["-Xmx4G"]);
        assert_eq!(heap(&["-Xms2G"], 4), ["-Xmx4G", "-Xms2G"]);
    }

    #[test]
    fn token_que_o_jogo_escreve_nao_fica_nos_logs() {
        let token = "eyJhbGciOi.segredo.da-conta";
        let cmd: Vec<String> = ["java", "Main", "--accessToken", token].map(String::from).into();
        let secret = secret_of(&cmd).unwrap();
        let line = format!("[Client thread/INFO]: (Session ID is token:{token}:069a79f4)");
        assert_eq!(hide_secret(line.clone(), Some(&secret)), "[Client thread/INFO]: (Session ID is token:••••:069a79f4)");
        let dir = std::env::temp_dir().join(format!("forbidden-token-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("logs")).unwrap();
        let log = dir.join("logs/fml-client-latest.log");
        let mut raw = b"acento \xe3\n".to_vec();
        raw.extend_from_slice(format!("{line}\n{line}\nfim").as_bytes());
        std::fs::write(&log, &raw).unwrap();
        scrub_logs(&dir, &secret, SystemTime::now() - Duration::from_secs(60));
        let after = std::fs::read(&log).unwrap();
        assert_eq!(after.len(), raw.len());
        assert!(after.starts_with(b"acento \xe3\n") && after.ends_with(b"fim"));
        assert!(!String::from_utf8_lossy(&after).contains(token));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn token_e_classpath_nao_aparecem_no_log() {
        let cmd: Vec<String> = ["java", "-cp", "a.jar:b.jar", "Main", "--accessToken", "segredo"].iter().map(|s| s.to_string()).collect();
        let r = redact(&cmd);
        assert!(!r.contains("segredo"));
        assert!(r.contains("<classpath"));
    }
}
