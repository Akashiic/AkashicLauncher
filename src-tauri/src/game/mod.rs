//! Núcleo do launcher: do clique em JOGAR até a janela do Minecraft 1.7.10 abrir.
//!
//! Etapas: Java 21 (Azul Zulu) → Minecraft 1.7.10 → modpack TEOF- (instala/atualiza)
//! → Forge e bibliotecas → nativos → processo do jogo. O progresso vai para a
//! interface pelo evento `launch:progress`; os logs, por `launch:logs`.

mod compat;
pub mod crash;
pub mod forge;
pub mod gpu;
pub mod java;
pub mod launch;
mod log4j;
pub mod minecraft;
pub mod modpack;
pub mod net;
pub mod progress;
pub mod zipremote;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, Runtime, State};
use tokio::sync::oneshot;

use net::Net;
use progress::{Progress, Ticker};

#[derive(Default)]
pub struct GameState {
    busy: AtomicBool,
    pub running: AtomicBool,
    cancel: Arc<AtomicBool>,
    pub kill: Mutex<Option<oneshot::Sender<()>>>,
}

impl GameState {
    /// Registra como fechar o processo recém-aberto. Se o jogador pediu para fechar
    /// enquanto o Java iniciava, fecha já.
    fn arm(&self, tx: oneshot::Sender<()>) {
        let mut kill = self.kill.lock().unwrap();
        if self.cancel.load(Ordering::Relaxed) {
            let _ = tx.send(());
        } else {
            *kill = Some(tx);
        }
    }

    /// Fecha o jogo; se ele ainda está sendo preparado, cancela a abertura.
    /// `false` = não havia nada aberto nem abrindo.
    pub fn stop(&self) -> bool {
        // com a trava na mão, o processo não consegue nascer entre as duas checagens
        let mut kill = self.kill.lock().unwrap();
        match kill.take() {
            Some(tx) => tx.send(()).is_ok(),
            None if self.busy.load(Ordering::Relaxed) => {
                self.cancel.store(true, Ordering::Relaxed);
                true
            }
            None => false,
        }
    }
}

/// Pastas do launcher (Windows: %APPDATA%\.forbiddenseries\...).
pub struct Paths {
    /// bibliotecas, assets e versões do Minecraft (compartilhados)
    pub mc: PathBuf,
    /// pasta do jogo: mods, config, saves...
    pub instance: PathBuf,
    pub runtime: PathBuf,
    pub cache: PathBuf,
    /// runtime Java empacotado no instalador (opcional)
    pub bundled: Option<PathBuf>,
}

/// Pasta do Forbidden Series: %APPDATA%\.forbiddenseries no Windows
/// (como o .minecraft e o .technic); ~/.local/share/.forbiddenseries no Linux.
pub fn data_root<R: Runtime>(app: &AppHandle<R>) -> Result<PathBuf> {
    Ok(app.path().data_dir()?.join(".forbiddenseries"))
}

/// Primeira abertura depois da mudança de pasta: move os dados da pasta antiga
/// (com o nome do identificador do app) para a .forbiddenseries.
pub fn migrate_data<R: Runtime>(app: &AppHandle<R>) {
    let (Ok(old), Ok(new)) = (app.path().app_data_dir(), data_root(app)) else { return };
    if old == new || !old.exists() {
        return;
    }
    let _ = std::fs::create_dir_all(&new);
    for name in ["settings.json", "accounts.dat", "minecraft", "instances", "runtime", "cache"] {
        let (from, to) = (old.join(name), new.join(name));
        if from.exists() && !to.exists() {
            if let Err(e) = std::fs::rename(&from, &to) {
                eprintln!("[migração] não deu para mover {name}: {e}");
            }
        }
    }
}

pub fn paths<R: Runtime>(app: &AppHandle<R>) -> Result<Paths> {
    let data = data_root(app)?;
    Ok(Paths {
        mc: data.join("minecraft"),
        instance: data.join("instances").join("forbidden"),
        runtime: data.join("runtime"),
        cache: data.join("cache"),
        bundled: app.path().resource_dir().ok().map(|r| r.join("runtime")),
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayRequest {
    account: launch::Account,
    memory_gb: u32,
    #[serde(default)]
    jvm_args: Vec<String>,
    java_path: Option<String>,
    pack: Option<modpack::PackInfo>,
    /// placa de vídeo do jogo: auto | integrated | dedicated
    #[serde(default)]
    gpu_preference: String,
    /// modo compatibilidade: desliga os mods que exigem OpenGL 3.3 (placas antigas)
    #[serde(default)]
    compat_gpu: bool,
    /// false = não verifica nem repara o modpack ao jogar (para testes com mods trocados à mão)
    #[serde(default = "yes")]
    verify_pack: bool,
    /// janela do jogo: 1080p | 720p | fullscreen | borderless
    #[serde(default)]
    resolution: String,
}

fn yes() -> bool {
    true
}

fn log<R: Runtime>(app: &AppHandle<R>, s: impl AsRef<str>) {
    let _ = app.emit("launch:logs", vec![format!("[Launcher] {}", s.as_ref())]);
}

pub struct Busy<'a>(&'a AtomicBool);
impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

/// Reserva o launcher para uma operação (jogar, verificar, atualizar). Solta ao sair do escopo.
pub fn begin<'a>(state: &'a GameState) -> Result<Busy<'a>, String> {
    if state.running.load(Ordering::Relaxed) {
        return Err("O jogo já está aberto.".into());
    }
    if state.busy.swap(true, Ordering::Relaxed) {
        return Err("Já existe uma operação em andamento.".into());
    }
    state.cancel.store(false, Ordering::Relaxed);
    Ok(Busy(&state.busy))
}

/// Impede mexer nos arquivos com o jogo aberto por uma sessão anterior do launcher.
pub fn no_leftover_game<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    match paths(app) {
        Ok(p) if launch::still_running(&p.instance) => Err("O Minecraft ainda está aberto (iniciado antes de o launcher ser reaberto). Feche o jogo e tente de novo.".into()),
        _ => Ok(()),
    }
}

/// Mensagem para o jogador: o disco cheio é dito com todas as letras (o erro do sistema
/// vem em inglês ou só com um número).
fn friendly(e: &anyhow::Error) -> String {
    let full = e.chain().filter_map(|c| c.downcast_ref::<std::io::Error>()).any(|io| io.kind() == std::io::ErrorKind::StorageFull);
    if full {
        format!("o disco está cheio; libere alguns GB e tente de novo ({e:#})")
    } else {
        format!("{e:#}")
    }
}

fn report<R: Runtime>(app: &AppHandle<R>, e: anyhow::Error) -> String {
    if net::is_cancelled(&e) {
        return "cancelado".into();
    }
    let msg = friendly(&e);
    log(app, format!("ERRO: {msg}"));
    msg
}

/// JOGAR: prepara tudo e inicia o jogo. Retorna quando o processo do Java começou;
/// a abertura da janela e o fechamento chegam pelos eventos `game:window` e `game:exit`.
#[tauri::command]
pub async fn game_play(app: AppHandle, state: State<'_, GameState>, req: PlayRequest) -> Result<(), String> {
    let _busy = begin(&state)?;
    no_leftover_game(&app)?;
    let progress = Arc::new(Progress::default());
    let ticker = Ticker::start(app.clone(), progress.clone());
    play(&app, &state, req, progress, ticker).await.map_err(|e| report(&app, e))
}

/// Versão e build do launcher, para o log ("Launcher v0.1.0 · build 0a8e022").
pub fn build_label() -> String {
    format!("Forbidden Series Launcher v{} · build {}", env!("CARGO_PKG_VERSION"), env!("FORBIDDEN_BUILD"))
}

async fn play<R: Runtime>(app: &AppHandle<R>, state: &GameState, req: PlayRequest, prog: Arc<Progress>, ticker: Ticker) -> Result<()> {
    let p = paths(app)?;
    let net = Net::new(state.cancel.clone())?;
    log(app, build_label());

    // conta original: token do Minecraft do cofre (renovado se preciso) antes de baixar qualquer coisa
    let access_token = if req.account.kind == "microsoft" {
        prog.stage("verifying", "Conta Microsoft");
        // em outra tarefa: CANCELAR responde na hora, e uma renovação já começada termina e
        // grava a sessão nova
        let (app, uuid) = (app.clone(), req.account.uuid.clone());
        let token = tokio::spawn(async move { crate::auth::launch_token(&app, &uuid).await });
        Some(net.or_cancel(token).await???)
    } else {
        None
    };

    // 1) Java
    prog.stage("verifying", java::LABEL);
    let mut custom_java = None;
    // "Copiar como caminho", no Windows, põe aspas em volta
    if let Some(custom) = req.java_path.as_deref().map(|s| s.trim().trim_matches('"').trim()).filter(|s| !s.is_empty()) {
        let pb = PathBuf::from(custom);
        if !pb.is_file() {
            bail!("o Java personalizado não foi encontrado: {custom}");
        }
        match java::major_version(&pb).await {
            Some(java::MAJOR) => custom_java = Some(pb),
            // só o Java 21 abre o jogo: usa o do launcher em vez de falhar
            other => {
                let found = other.map_or("de versão desconhecida".to_string(), |v| format!("Java {v}"));
                log(app, format!("O Java personalizado é {found}, e o jogo precisa do Java {}: usando o do launcher. ({custom})", java::MAJOR));
                let _ = app.emit("launch:notice", serde_json::json!({
                    "kind": "warning",
                    "title": "Java personalizado ignorado",
                    "body": format!("O caminho escolhido é {found}. O jogo só usa o Java {}, então abrimos com o que vem no launcher.", java::MAJOR),
                }));
            }
        }
    }
    let java = match custom_java {
        Some(j) => j,
        None => java::ensure(&net, &prog, &p.runtime, &p.cache, p.bundled.as_deref()).await?,
    };
    if java::remove_old_runtimes(&p.runtime).await {
        log(app, "Java 8 antigo do launcher removido.");
    }
    log(app, format!("Java: {}", java.display()));
    // Intel HD 2000/3000 no Windows 10: o driver só dá OpenGL acelerado a um Java
    // que não se declara "Windows 10" (modo compatibilidade, placa Intel antiga)
    let java = if req.compat_gpu && cfg!(windows) && gpu::detect_soon().await.gpus.iter().any(|g| g.legacy) {
        match java::legacy_gl_java(&java) {
            Ok(copy) if copy != java => {
                log(app, format!("Placa Intel antiga: usando {} (cópia do Java sem a marca de Windows 10, que o driver da Intel HD 2000/3000 recusa).", copy.display()));
                copy
            }
            Ok(_) => java,
            Err(e) => {
                log(app, format!("Não deu para preparar o Java para a placa Intel antiga: {e:#}"));
                java
            }
        }
    } else {
        java
    };
    if let Some(label) = gpu::apply_preference(&java, &req.gpu_preference) {
        log(app, format!("Placa de vídeo do jogo: {label}"));
    }

    // 2) Minecraft 1.7.10
    prog.stage("verifying", "Minecraft 1.7.10");
    let vanilla = minecraft::plan(&net, &prog, &p.mc).await?;
    let n = net.ensure_all(vanilla.jobs.clone(), &prog, false, 16).await?;
    log(app, if n > 0 { format!("Minecraft 1.7.10: {n} arquivos baixados.") } else { "Minecraft 1.7.10 verificado.".into() });

    // 3) Modpack: instala na 1ª vez, atualiza só o que mudou, repara o que sumiu
    let mut phase = "verifying";
    // desfaz uma troca interrompida (PC desligou no meio) antes de olhar para os arquivos
    modpack::recover(&p.instance);
    // verificação desligada: abre com os arquivos como estão (só instala se ainda não houver pack)
    let skip = if req.verify_pack { None } else { modpack::installed(&p.instance) };
    if let Some(state) = &skip {
        log(app, format!(
            "Verificação do modpack desligada: abrindo {} com os arquivos como estão na pasta (nada é reparado nem atualizado).",
            state.tag
        ));
        let _ = app.emit("launch:pack-installed", &state.tag);
    }
    match &req.pack {
        _ if skip.is_some() => {}
        Some(pack) => {
            prog.stage("verifying", &format!("Modpack {}", pack.tag));
            let result: Result<()> = async {
                let plan = modpack::plan(&net, &p.instance, pack, false).await?;
                match plan.mode {
                    modpack::Mode::None => log(app, format!("Modpack {} em dia.", pack.tag)),
                    modpack::Mode::Full => {
                        prog.stage("downloading", &format!("Baixando {}", pack.tag));
                        log(app, match &plan.summary.from {
                            Some(old) => format!("Atualizando o modpack: {old} → {} (download completo)", pack.tag),
                            None => format!("Instalando o modpack {} (versão mais nova)", pack.tag),
                        });
                    }
                    modpack::Mode::Delta => {
                        let s = &plan.summary;
                        log(app, format!(
                            "Atualizando o modpack: {} → {} · {} novo(s), {} alterado(s), {} removido(s) · {:.1} MB",
                            s.from.as_deref().unwrap_or("?"), pack.tag, s.added, s.changed, s.removed, s.download_bytes as f64 / 1048576.0
                        ));
                    }
                    modpack::Mode::Repair => log(app, format!("Restaurando {} arquivo(s) do modpack que estavam faltando ou corrompidos.", plan.summary.repaired)),
                }
                if plan.mode != modpack::Mode::None {
                    phase = "downloading";
                }
                let summary = modpack::apply(&net, &prog, &p.instance, &p.cache, pack, plan).await?;
                if summary.mode != modpack::Mode::None {
                    log(app, format!("Modpack {} pronto.", pack.tag));
                    let _ = app.emit("launch:pack-updated", &summary);
                }
                let _ = app.emit("launch:pack-installed", &pack.tag);
                Ok(())
            }
            .await;
            if let Err(e) = result {
                // queda de rede com uma versão já instalada: avisa e joga com ela
                let offline = !net::is_cancelled(&e) && net::is_network(&e);
                match modpack::installed(&p.instance).filter(|_| offline) {
                    Some(state) => {
                        log(app, format!("Não foi possível atualizar agora ({e:#}). Jogando com {}.", state.tag));
                        let _ = app.emit("launch:notice", serde_json::json!({
                            "kind": "warning",
                            "title": "Atualização adiada",
                            "body": format!("Sem conexão estável com o GitHub. Abrindo com {}; a atualização tenta de novo no próximo JOGAR.", state.tag),
                        }));
                        let _ = app.emit("launch:pack-installed", &state.tag);
                    }
                    None => return Err(e),
                }
            }
        }
        None => match modpack::installed(&p.instance) {
            // sem conexão com o GitHub: joga com o que está instalado
            Some(state) => {
                let broken = modpack::damaged(&p.instance, &state, false);
                if !broken.is_empty() {
                    log(app, format!("Atenção: {} arquivo(s) do modpack faltando; conecte-se para restaurar.", broken.len()));
                }
                log(app, format!("Sem conexão com o GitHub: usando o modpack instalado ({}).", state.tag));
                let _ = app.emit("launch:pack-installed", &state.tag);
            }
            None => bail!("o modpack ainda não foi instalado e não deu para consultar as versões no GitHub; verifique sua conexão"),
        },
    }

    // modo compatibilidade (placa de vídeo sem OpenGL 3.3)
    match modpack::set_compat(&p.instance, req.compat_gpu) {
        Ok(changed) if !changed.is_empty() => log(app, format!(
            "Modo compatibilidade {}: {}",
            if req.compat_gpu { "ligado, mods desligados" } else { "desligado, mods religados" },
            changed.join(", ")
        )),
        Ok(_) if req.compat_gpu => log(app, "Modo compatibilidade ligado (Angelica e Mirai desligados)."),
        Ok(_) => {}
        Err(e) => log(app, format!("Não deu para aplicar o modo compatibilidade: {e:#}")),
    }
    match compat::set_openblocks(&p.instance, req.compat_gpu) {
        Ok(true) => log(app, format!("OpenBlocks: guia com desenho {}.", if req.compat_gpu { "simples (modo compatibilidade)" } else { "avançado" })),
        Ok(false) => {}
        Err(e) => log(app, format!("Não deu para ajustar o OpenBlocks: {e:#}")),
    }

    // só nos testes: troca um mod do pack por um jar recém-compilado ("prefixo=caminho")
    #[cfg(test)]
    if let Ok(spec) = std::env::var("FORBIDDEN_E2E_REPLACE_MOD") {
        if let Some((prefix, jar)) = spec.split_once('=') {
            for e in std::fs::read_dir(p.instance.join("mods")).into_iter().flatten().flatten() {
                if e.file_name().to_string_lossy().starts_with(prefix) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
            let name = std::path::Path::new(jar).file_name().map(|n| n.to_owned()).unwrap_or_default();
            std::fs::copy(jar, p.instance.join("mods").join(&name))?;
            log(app, format!("Teste: {prefix}* trocado por {}", name.to_string_lossy()));
        }
    }

    // resumo para o log: um pack sem mods nunca passa em silêncio
    let (mod_count, pack_forge) = modpack::layout_report(&p.instance);
    log(app, format!(
        "Modpack: {mod_count} mod(s) em mods/ · Forge {}",
        if pack_forge { "do modpack (bin/modpack.jar)" } else { "oficial 10.13.4.1614 (o pack não trouxe bin/modpack.jar)" }
    ));
    if mod_count == 0 {
        let _ = app.emit("launch:notice", serde_json::json!({
            "kind": "warning",
            "title": "Nenhum mod encontrado",
            "body": "A pasta mods/ do jogo está vazia. Use \"Verificar arquivos\" nas configurações ou avise a equipe: o .zip do release pode estar num formato diferente.",
        }));
    }

    // 4) Forge e bibliotecas
    prog.stage(phase, "Forge 1.7.10");
    let mut forge = forge::plan(&net, &prog, &p.mc, &p.instance).await?;
    let n = net.ensure_all(forge.jobs.clone(), &prog, false, 8).await?;
    if let Err(e) = log4j::apply(&mut forge.classpath) {
        log(app, format!("Não deu para corrigir o log4j para o Java 21: {e:#}"));
    }
    log(app, format!("Forge: {} ({}){}", forge.id, if forge.from_pack { "do modpack" } else { "oficial" }, if n > 0 { format!(", {n} bibliotecas baixadas") } else { String::new() }));

    // 5) Nativos e processo
    prog.stage("launching", "Abrindo o Minecraft");
    net.check()?;
    let natives = p.instance.join(".forbidden").join("natives");
    let (list, dir) = (forge.natives.clone(), natives.clone());
    tokio::task::spawn_blocking(move || launch::extract_natives(&list, &dir)).await??;
    std::fs::create_dir_all(&p.instance)?;
    let monitor = app
        .get_webview_window("main")
        .and_then(|w| w.current_monitor().ok().flatten().or_else(|| w.primary_monitor().ok().flatten()))
        .map(|m| (m.size().width, m.size().height))
        .filter(|(w, h)| *w > 0 && *h > 0);
    let window = launch::Window::from_setting(&req.resolution, monitor);
    if let Err(e) = launch::set_borderless(&p.instance, window) {
        log(app, format!("Não deu para ajustar a janela sem bordas: {e:#}"));
    }
    let cmd = launch::command_line(&launch::Spec {
        java: &java,
        instance: &p.instance,
        mc_root: &p.mc,
        natives: &natives,
        vanilla: &vanilla,
        forge: &forge,
        account: &req.account,
        access_token: access_token.as_deref(),
        memory_gb: req.memory_gb,
        jvm_args: &req.jvm_args,
        window,
    });
    log(app, format!("Perfil: {} ({})", req.account.username, req.account.kind));
    log(app, launch::redact(&cmd));
    // último momento em que o CANCELAR ainda evita abrir o jogo
    net.check()?;
    state.running.store(true, Ordering::Relaxed);
    let header = vec![
        format!("[Launcher] {}", build_label()),
        format!("[Launcher] Modpack {} · {mod_count} mod(s) em mods/ · Forge {}", modpack::installed(&p.instance).map(|i| i.tag).unwrap_or_default(), if pack_forge { "do modpack" } else { "oficial" }),
    ];
    if let Err(e) = launch::spawn(app, cmd, p.instance.clone(), prog.clone(), ticker, header).await {
        state.running.store(false, Ordering::Relaxed);
        return Err(e);
    }
    Ok(())
}

/// Os mods instalados de verdade na pasta do jogo (lidos dos jars).
#[tauri::command]
pub async fn game_mods(app: AppHandle) -> Result<Vec<modpack::ModInfo>, String> {
    let p = paths(&app).map_err(|e| e.to_string())?;
    tokio::task::spawn_blocking(move || modpack::list_mods(&p.instance)).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub fn game_cancel(state: State<'_, GameState>) {
    state.cancel.store(true, Ordering::Relaxed);
}

/// Fecha o jogo (menu da bandeja / botão na interface).
#[tauri::command]
pub fn game_stop(state: State<'_, GameState>) -> bool {
    state.stop()
}

/// Versão do modpack instalada de fato na pasta do jogo (ex.: "TEOF-5.3").
#[tauri::command]
pub fn game_installed(app: AppHandle) -> Option<String> {
    let p = paths(&app).ok()?;
    modpack::installed(&p.instance).map(|i| i.tag)
}

/// Calcula o que uma atualização vai baixar (só lê o índice do .zip remoto).
/// A interface mostra o tamanho exato antes do jogador clicar em ATUALIZAR.
#[tauri::command]
pub async fn game_update_plan(app: AppHandle, state: State<'_, GameState>, pack: modpack::PackInfo) -> Result<modpack::Summary, String> {
    // no meio de uma atualização os arquivos estão mudando: a conta sairia errada
    if state.busy.load(Ordering::Relaxed) {
        return Err("Já existe uma operação em andamento.".into());
    }
    let p = paths(&app).map_err(|e| e.to_string())?;
    let net = Net::new(Arc::new(AtomicBool::new(false))).map_err(|e| e.to_string())?;
    modpack::plan(&net, &p.instance, &pack, false).await.map(|plan| plan.summary).map_err(|e| format!("{e:#}"))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyResult {
    checked: usize,
    repaired: usize,
    /// arquivos do modpack com problema que não deu para restaurar agora (sem o release)
    damaged: usize,
}

/// Confere o SHA-1 de todos os arquivos do Minecraft e do Forge e baixa de novo os corrompidos.
#[tauri::command]
pub async fn game_verify(app: AppHandle, state: State<'_, GameState>, pack: Option<modpack::PackInfo>) -> Result<VerifyResult, String> {
    let _busy = begin(&state)?;
    no_leftover_game(&app)?;
    let progress = Arc::new(Progress::default());
    let _ticker = Ticker::start(app.clone(), progress.clone());
    async {
        let p = paths(&app)?;
        let net = Net::new(state.cancel.clone())?;
        let mut repaired = 0;
        progress.stage("verifying", java::LABEL);
        let runtime = p.runtime.clone();
        if tokio::task::spawn_blocking(move || java::is_damaged(&runtime)).await? {
            log(&app, "O Java do launcher está com arquivos faltando ou corrompidos: baixando de novo.");
            java::discard(&p.runtime).await;
            java::ensure(&net, &progress, &p.runtime, &p.cache, p.bundled.as_deref()).await?;
            repaired += 1;
        }
        progress.stage("verifying", "Minecraft 1.7.10");
        let vanilla = minecraft::plan(&net, &progress, &p.mc).await?;
        let mut checked = vanilla.jobs.len();
        repaired += net.ensure_all(vanilla.jobs, &progress, true, 8).await?;
        let mut damaged = 0;
        // arquivos do modpack: CRC-32 de cada um (exceto configs, que o jogador pode editar)
        modpack::recover(&p.instance);
        if let Some(installed) = modpack::installed(&p.instance) {
            progress.stage("verifying", &format!("Modpack {}", installed.tag));
            checked += installed.entries.len();
            match pack.as_ref().filter(|pack| pack.tag == installed.tag) {
                Some(pack) => {
                    let plan = modpack::plan(&net, &p.instance, pack, true).await?;
                    if plan.mode != modpack::Mode::None {
                        let whole = installed.entries.len().max(1);
                        let summary = modpack::apply(&net, &progress, &p.instance, &p.cache, pack, plan).await?;
                        repaired += if summary.mode == modpack::Mode::Full { whole } else { summary.added + summary.changed + summary.repaired };
                    }
                }
                // sem o release desta versão (offline): pelo menos avisa o que está errado
                None => {
                    let dir = p.instance.clone();
                    damaged = tokio::task::spawn_blocking(move || modpack::damaged(&dir, &installed, true).len()).await?;
                }
            }
        }
        // o Forge vem dentro do modpack: só depois de ele estar inteiro
        progress.stage("verifying", "Forge 1.7.10");
        let forge = forge::plan(&net, &progress, &p.mc, &p.instance).await?;
        checked += forge.jobs.len();
        repaired += net.ensure_all(forge.jobs, &progress, true, 8).await?;
        log(&app, format!("Integridade: {checked} arquivos conferidos, {repaired} corrigidos{}.", if damaged > 0 { format!(", {damaged} ainda com problema") } else { String::new() }));
        Ok(VerifyResult { checked, repaired, damaged })
    }
    .await
    .map_err(|e| report(&app, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disco_cheio_vira_uma_mensagem_clara() {
        let full = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::StorageFull)).context("extraindo o modpack");
        assert!(friendly(&full).starts_with("o disco está cheio"));
        assert_eq!(friendly(&anyhow::anyhow!("outro")), "outro");
    }

    #[test]
    fn fechar_enquanto_o_java_abre_nao_deixa_o_jogo_escapar() {
        let state = GameState::default();
        assert!(!state.stop(), "nada aberto");
        let _busy = begin(&state).unwrap();
        // fechou antes de existir um processo: o processo que nascer é fechado na hora
        assert!(state.stop());
        let (tx, mut rx) = oneshot::channel();
        state.arm(tx);
        assert!(rx.try_recv().is_ok());
        assert!(state.kill.lock().unwrap().is_none());
    }

    #[test]
    fn uma_operacao_por_vez() {
        let state = GameState::default();
        let busy = begin(&state).unwrap();
        assert!(begin(&state).is_err());
        drop(busy);
        assert!(begin(&state).is_ok());
    }
}

/// Teste de ponta a ponta: o mesmo fluxo do botão JOGAR, com o release TEOF real.
/// Roda no workflow "Teste completo" (rede + tela virtual), não no `cargo test` comum.
#[cfg(test)]
mod e2e {
    use super::*;
    use std::time::{Duration, Instant};

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "baixa ~1 GB e abre o Minecraft: roda no workflow 'Teste completo'"]
    async fn jogar_instala_o_pack_e_o_forge_encontra_os_mods() {
        let app = tauri::test::mock_builder()
            .manage(GameState::default())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("app de teste");
        let handle = app.handle().clone();
        let (pack, _) = modpack::latest_published_pack().await;
        println!("{}", build_label());
        println!("Pack: {} ({:?} bytes)", pack.tag, pack.size);

        let req = PlayRequest {
            account: launch::Account { username: "CI_Tester".into(), uuid: "6c6f6361-6c00-3000-8000-000000000001".into(), kind: "offline".into() },
            memory_gb: 4,
            jvm_args: Vec::new(),
            java_path: None,
            pack: Some(pack.clone()),
            gpu_preference: String::new(),
            compat_gpu: std::env::var("FORBIDDEN_E2E_COMPAT").is_ok_and(|v| v == "1"),
            verify_pack: true,
            resolution: String::new(),
        };
        let state = handle.state::<GameState>();
        let progress = Arc::new(Progress::default());
        let ticker = Ticker::start(handle.clone(), progress.clone());
        let started = Instant::now();
        play(&handle, &state, req, progress, ticker).await.expect("o JOGAR falhou");
        println!("Java + Minecraft + modpack prontos e jogo iniciado em {:?}", started.elapsed());

        // arquivos no lugar certo
        let p = paths(&handle).unwrap();
        let (mods, pack_forge) = modpack::layout_report(&p.instance);
        println!("Na pasta do jogo: {mods} mod(s) em mods/ · Forge do pack: {pack_forge}");
        assert!(mods >= 50, "poucos mods em mods/: {mods}");
        assert!(pack_forge, "o bin/modpack.jar do pack não está na pasta do jogo");

        // o Forge precisa identificar os mods do pack (o Forge puro mostra só 3)
        let log = p.instance.join("logs").join("launcher-latest.log");
        let deadline = Instant::now() + Duration::from_secs(600);
        let mut identified: Option<usize> = None;
        while Instant::now() < deadline && identified.is_none() {
            tokio::time::sleep(Duration::from_secs(3)).await;
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            identified = text.lines().find_map(|l| {
                let i = l.find("has identified ")?;
                l[i + 15..].split_whitespace().next()?.parse().ok()
            });
            if !state.running.load(Ordering::Relaxed) {
                break;
            }
        }
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        println!("---- início do launcher-latest.log ----");
        for l in text.lines().take(12) {
            println!("{l}");
        }
        println!("---- fim do launcher-latest.log ----");
        for l in text.lines().rev().take(25).collect::<Vec<_>>().into_iter().rev() {
            println!("{l}");
        }
        if std::env::var("FORBIDDEN_E2E_GL31").is_err() {
            if let Some(tx) = state.kill.lock().unwrap().take() {
                let _ = tx.send(());
            }
        }
        // PC fraco (OpenGL limitado a 3.1 no Mesa, como a Intel HD 2000):
        // sem o modo compatibilidade o jogo tem que dar o crash do Angelica;
        // com ele, tem que terminar de carregar os mods.
        if let Ok(expect) = std::env::var("FORBIDDEN_E2E_GL31") {
            let deadline = Instant::now() + Duration::from_secs(45 * 60);
            let mut loaded = false;
            while Instant::now() < deadline && state.running.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let t = std::fs::read_to_string(&log).unwrap_or_default();
                if t.contains("has successfully loaded") {
                    loaded = true;
                    break;
                }
            }
            let t = std::fs::read_to_string(&log).unwrap_or_default();
            let reports: String = std::fs::read_dir(p.instance.join("crash-reports"))
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| std::fs::read_to_string(e.path()).ok())
                .collect();
            for l in t.lines().filter(|l| l.contains("successfully loaded") || l.contains("OpenGL") || l.contains("Exception") || l.contains("Modo compatibilidade") || l.contains("NeoStates x DragonAPI") || l.contains("Teste:")).take(60) {
                println!("{l}");
            }
            // erros de mixin completos (o crash report corta a causa)
            let fml = std::fs::read_to_string(p.instance.join("logs").join("fml-client-latest.log")).unwrap_or_default();
            println!("---- erros de mixin / causas ----");
            for l in fml.lines().chain(reports.lines()).filter(|l| {
                let low = l.to_ascii_lowercase();
                (low.contains("mixin") && (low.contains("error") || low.contains("fatal") || low.contains("injection") || low.contains("critical") || low.contains("failed")))
                    || low.contains("caused by")
                    || low.contains("invalidinjection")
                    || low.contains("injectionerror")
            }).take(80) {
                println!("{}", l.chars().take(1500).collect::<String>());
            }
            if let Some(tx) = state.kill.lock().unwrap().take() {
                let _ = tx.send(());
            }
            match expect.as_str() {
                "crash" => {
                    assert!(!loaded, "com OpenGL 3.1 e o Angelica ligado o jogo não deveria carregar");
                    assert!((t.clone() + &reports).contains("OpenGL 3.3"), "esperava o crash do Angelica pedindo OpenGL 3.3");
                    println!("OK: sem o modo compatibilidade, o crash é o mesmo do jogador (OpenGL 3.3)");
                }
                _ => {
                    assert!(loaded, "com o modo compatibilidade o jogo deveria carregar todos os mods (veja o log acima){}", if reports.is_empty() { String::new() } else { format!("\n{}", &reports[..reports.len().min(4000)]) });
                    println!("OK: com o modo compatibilidade e OpenGL 3.1, o Forge carregou todos os mods");
                }
            }
            return;
        }
        let identified = identified.expect("o Forge não chegou a identificar os mods (veja o log acima)");
        println!("Forge identificou {identified} mods (pasta mods/ tem {mods} arquivos)");
        assert!(identified > 3 + mods / 2, "o Forge identificou só {identified} mods: o pack não foi carregado");
        assert!(text.contains(&build_label()), "o log não mostra a build do launcher");
    }
}
