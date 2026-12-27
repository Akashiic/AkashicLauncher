//! Modpack (releases TEOF- do GitHub): instalação e atualizador.
//!
//! - **1ª vez**: baixa o .zip inteiro (com retomada) e extrai. O launcher não traz
//!   pack nenhum: tudo começa no primeiro JOGAR, sempre na versão mais nova.
//! - **Atualização incremental**: lê só o índice do .zip novo (HTTP Range), compara
//!   o CRC-32 de cada arquivo com o instalado e baixa apenas o que mudou. Se não
//!   compensar (ou o servidor não aceitar pedaços), volta ao download completo.
//! - **Segura**: os arquivos novos vão para uma área separada e são conferidos; a
//!   troca é registrada num diário e, se algo falhar no meio, a versão anterior é
//!   restaurada (inclusive na próxima abertura, se o PC desligar durante a troca).
//! - **Respeita o jogador**: configs editadas só são trocadas se o pack mudou aquele
//!   arquivo; opções, servidores, mundos e mapas nunca são tocados.
//! - **Autorreparo**: a cada JOGAR, arquivos do pack apagados ou corrompidos são
//!   baixados de novo, só eles.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use super::net::{is_network, write_synced, Net};
use super::progress::Progress;
use super::zipremote::{self, Entry, RangeUnsupported};

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PackInfo {
    pub tag: String,
    pub url: String,
    pub size: Option<u64>,
    pub sha256: Option<String>,
}

/// Um arquivo instalado pelo pack (CRC-32 e tamanho como estão no .zip).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct FileRec {
    pub path: String,
    pub crc: u32,
    pub size: u64,
}

/// Versão da regra que decide onde os arquivos do .zip vão parar. Instalações
/// feitas com uma regra mais antiga são reinstaladas do zero no próximo JOGAR.
const LAYOUT: u32 = 2;

/// Estado do pack instalado (`instances/forbidden/.forbidden/pack.json`).
#[derive(Serialize, Deserialize, Default)]
pub struct InstalledPack {
    pub tag: String,
    #[serde(default)]
    pub layout: u32,
    #[serde(default)]
    pub entries: Vec<FileRec>,
    /// formato antigo (só caminhos), lido para remover arquivos numa atualização
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    /// SHA-256 do .zip de onde veio: percebe um release republicado com a mesma tag
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

impl InstalledPack {
    fn paths(&self) -> Vec<String> {
        if self.entries.is_empty() {
            self.files.clone()
        } else {
            self.entries.iter().map(|e| e.path.clone()).collect()
        }
    }
}

/// Arquivos do jogador: o pack nunca sobrescreve se já existirem, nem remove.
const KEEP_IF_EXISTS: &[&str] = &["options.txt", "optionsof.txt", "optionsnf.txt", "optionsshaders.txt", "servers.dat"];
const KEEP_DIRS: &[&str] = &["saves/", "screenshots/", "logs/", "crash-reports/", "journeymap/data/"];

fn is_keep(rel: &str) -> bool {
    KEEP_IF_EXISTS.contains(&rel) || KEEP_DIRS.iter().any(|d| rel.starts_with(d))
}

/// Partes do jogo em si: os .json daqui (ex.: o perfil do Java 21 em `versions/`) não são
/// configs do jogador, e um deles corrompido impede o jogo de abrir.
const GAME_DIRS: &[&str] = &["versions/", "libraries/", "bin/", "patches/"];

/// Configs: o jogador pode editar. Só são trocadas quando o pack muda o arquivo.
fn is_config(rel: &str) -> bool {
    if GAME_DIRS.iter().any(|d| rel.starts_with(d)) {
        return false;
    }
    rel.starts_with("config/") || rel.ends_with(".cfg") || rel.ends_with(".txt") || rel.ends_with(".json") || rel.ends_with(".properties")
}

fn meta_dir(instance: &Path) -> PathBuf {
    instance.join(".forbidden")
}

fn state_file(instance: &Path) -> PathBuf {
    meta_dir(instance).join("pack.json")
}

pub fn installed(instance: &Path) -> Option<InstalledPack> {
    let raw = std::fs::read(state_file(instance)).ok()?;
    serde_json::from_slice(&raw).ok()
}

fn write_state(instance: &Path, state: &InstalledPack) -> Result<()> {
    let file = state_file(instance);
    std::fs::create_dir_all(file.parent().unwrap())?;
    let tmp = file.with_extension("json.tmp");
    write_synced(&tmp, &serde_json::to_vec_pretty(state)?)?;
    std::fs::rename(&tmp, &file)?;
    Ok(())
}

/// CRC-32 do estado gravado: diz se uma atualização chegou a ser concluída.
fn state_crc(instance: &Path) -> Option<u32> {
    std::fs::read(state_file(instance)).ok().map(|b| crc32fast::hash(&b))
}

/// Instalação completa em andamento: o que já estava instalado e o que está sendo
/// extraído. Se ela for interrompida, a próxima sabe o que limpar.
#[derive(Serialize, Deserialize, Default)]
struct Installing {
    /// arquivos da versão anterior (para manter as configs que o pack não mudou)
    old: Vec<FileRec>,
    /// tudo que pode ter ficado na pasta por causa do pack
    paths: Vec<String>,
}

fn installing_file(instance: &Path) -> PathBuf {
    meta_dir(instance).join("installing.json")
}

/// Caminho relativo seguro (sem `..`, sem raiz) com `/`.
fn safe_rel(name: &str) -> Option<String> {
    let p = Path::new(name);
    let mut parts = Vec::new();
    for c in p.components() {
        match c {
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Lixo de sistema que às vezes vem dentro do .zip.
fn is_junk(rel: &str) -> bool {
    rel.starts_with("__MACOSX/") || rel.ends_with(".DS_Store") || rel.ends_with("Thumbs.db") || rel.ends_with("desktop.ini")
}

/// Onde fica a "pasta do jogo" dentro do .zip, para remover o que vem antes.
///
/// Procura a pasta que contém `mods/` (a mais rasa, preferindo a que também tem
/// `bin/modpack.jar` ou `config/`). Funciona com o pack na raiz, dentro de
/// `.minecraft/`, de `TEOF-5.3/.minecraft/` etc. Sem `mods/`, usa a pasta do
/// `bin/modpack.jar`; sem os dois, remove uma pasta raiz única, se houver.
fn pack_root(names: &[String]) -> Option<String> {
    let names: Vec<&String> = names.iter().filter(|n| !is_junk(n)).collect();
    let mut candidates: Vec<String> = Vec::new();
    for n in &names {
        let idx = if n.starts_with("mods/") { Some(0) } else { n.find("/mods/").map(|i| i + 1) };
        if let Some(i) = idx {
            let prefix = n[..i].to_string();
            if !candidates.contains(&prefix) {
                candidates.push(prefix);
            }
        }
    }
    let marker = |p: &str| names.iter().any(|n| n.starts_with(&format!("{p}bin/modpack.jar")) || n.starts_with(&format!("{p}config/")));
    if let Some(best) = candidates.iter().min_by_key(|p| (!marker(p), p.matches('/').count(), p.len())) {
        return Some(best.clone());
    }
    if let Some(n) = names.iter().find(|n| n.ends_with("bin/modpack.jar")) {
        return Some(n[..n.len() - "bin/modpack.jar".len()].to_string());
    }
    let first = names.first()?.split('/').next()?.to_string();
    let prefix = format!("{first}/");
    names.iter().all(|n| n.starts_with(&prefix)).then_some(prefix)
}

// ---- Modo compatibilidade (placas de vídeo sem OpenGL 3.3) ----

/// Sufixo dos mods desligados pelo modo compatibilidade (o Forge ignora o arquivo).
pub const COMPAT_OFF: &str = ".compat-off";

/// Mods que exigem OpenGL 3.3 ou mais: o Angelica (e o fix que depende dele) e o
/// Mirai (Distant Horizons). Os outros mods só têm integração opcional com o Angelica.
const NEEDS_GL33: &[&str] = &["angelica-", "akashic-angelica-", "mirai-", "distanthorizons"];

pub fn needs_gl33(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel).to_ascii_lowercase();
    rel.starts_with("mods/") && (name.ends_with(".jar") || name.ends_with(".zip")) && NEEDS_GL33.iter().any(|p| name.starts_with(p))
}

/// Onde o arquivo do pack está de fato: o próprio, ou a cópia desligada pelo modo
/// compatibilidade (que conta como instalada, para não baixar de novo).
fn on_disk(instance: &Path, rel: &str) -> PathBuf {
    let target = instance.join(rel);
    if !target.exists() {
        let off = instance.join(format!("{rel}{COMPAT_OFF}"));
        if off.exists() {
            return off;
        }
    }
    target
}

/// Liga/desliga o modo compatibilidade nos mods do pack instalado. Devolve os nomes
/// dos mods que mudaram de estado. Também apaga cópias desligadas que saíram do pack.
pub fn set_compat(instance: &Path, on: bool) -> Result<Vec<String>> {
    let Some(state) = installed(instance) else { return Ok(Vec::new()) };
    let pack: HashSet<String> = state.paths().into_iter().collect();
    let mut changed = Vec::new();
    for rel in pack.iter().filter(|r| needs_gl33(r)) {
        let (target, off) = (instance.join(rel), instance.join(format!("{rel}{COMPAT_OFF}")));
        if on && target.exists() {
            let _ = std::fs::remove_file(&off);
            std::fs::rename(&target, &off).with_context(|| format!("desligando {rel}"))?;
            changed.push(rel.rsplit('/').next().unwrap_or(rel).to_string());
        } else if !on && !target.exists() && off.exists() {
            std::fs::rename(&off, &target).with_context(|| format!("religando {rel}"))?;
            changed.push(rel.rsplit('/').next().unwrap_or(rel).to_string());
        } else if !on && target.exists() {
            let _ = std::fs::remove_file(&off);
        }
    }
    // cópias desligadas de mods que o pack não tem mais
    for dir in [instance.join("mods"), instance.join("mods").join("1.7.10")] {
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if let Some(base) = name.strip_suffix(COMPAT_OFF) {
                let rel = e.path().with_file_name(base).strip_prefix(instance).map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_default();
                if !pack.contains(&rel) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }
    Ok(changed)
}

/// Um mod da pasta mods/ do jogo instalado (lido do próprio jar).
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ModInfo {
    /// nome do arquivo (sem o sufixo do modo compatibilidade)
    pub file: String,
    /// nome do mcmod.info (ou o nome do arquivo)
    pub name: String,
    pub version: Option<String>,
    /// false = desligado pelo modo compatibilidade
    pub enabled: bool,
}

/// Nome e versão do primeiro mod do mcmod.info (lista ou {"modList": [...]}).
fn mcmod_info(jar: &Path) -> Option<(String, Option<String>)> {
    use std::io::Read;
    let mut zip = zip::ZipArchive::new(std::fs::File::open(jar).ok()?).ok()?;
    let entry = zip.by_name("mcmod.info").ok()?;
    let mut raw = Vec::new();
    entry.take(1 << 20).read_to_end(&mut raw).ok()?;
    let text = String::from_utf8_lossy(&raw);
    let v: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let first = match &v {
        serde_json::Value::Array(a) => a.first()?.clone(),
        serde_json::Value::Object(o) => o.get("modList")?.as_array()?.first()?.clone(),
        _ => return None,
    };
    let name = first.get("name")?.as_str()?.trim().to_string();
    let version = first.get("version").and_then(|v| v.as_str()).map(|v| v.trim().to_string()).filter(|v| !v.is_empty() && !v.contains("${"));
    (!name.is_empty()).then_some((name, version))
}

/// Os mods de verdade da pasta do jogo (mods/ e mods/1.7.10/), em ordem alfabética.
pub fn list_mods(instance: &Path) -> Vec<ModInfo> {
    let mut out = Vec::new();
    for dir in [instance.join("mods"), instance.join("mods").join("1.7.10")] {
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = e.path();
            if !path.is_file() {
                continue;
            }
            let raw = e.file_name().to_string_lossy().into_owned();
            let (file, enabled) = match raw.strip_suffix(COMPAT_OFF) {
                Some(base) => (base.to_string(), false),
                None => (raw.clone(), true),
            };
            let lower = file.to_ascii_lowercase();
            if !(lower.ends_with(".jar") || lower.ends_with(".zip")) {
                continue;
            }
            let (name, version) = mcmod_info(&path).unwrap_or_else(|| (file.rsplit_once('.').map_or(file.as_str(), |(stem, _)| stem).to_string(), None));
            out.push(ModInfo { file, name, version, enabled });
        }
    }
    out.sort_by_key(|m| m.name.to_ascii_lowercase());
    out
}

/// Resumo do pack instalado para o log: quantos mods e de onde vem o Forge.
pub fn layout_report(instance: &Path) -> (usize, bool) {
    let mods = std::fs::read_dir(instance.join("mods"))
        .map(|rd| rd.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "jar" || x == "zip")).count())
        .unwrap_or(0);
    (mods, instance.join("bin").join("modpack.jar").is_file())
}

/// Mapeia as entradas do .zip para caminhos dentro da pasta do jogo.
fn map_entries(entries: Vec<Entry>) -> Vec<(String, Entry)> {
    let files: Vec<Entry> = entries.into_iter().filter(|e| !e.is_dir).collect();
    let names: Vec<String> = files.iter().filter_map(|e| safe_rel(&e.name)).collect();
    let prefix = pack_root(&names);
    // caminho repetido dentro do .zip: vale a última entrada (como ao extrair)
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<(String, Entry)> = Vec::new();
    let mapped = files
        .into_iter()
        .filter_map(|e| {
            let rel = safe_rel(&e.name).filter(|r| !is_junk(r))?;
            let rel = match &prefix {
                Some(p) => rel.strip_prefix(p.as_str())?.to_string(),
                None => rel,
            };
            (!rel.is_empty()).then_some((rel, e))
        });
    for (rel, e) in mapped {
        match index.get(&rel) {
            Some(&i) => out[i].1 = e,
            None => {
                index.insert(rel.clone(), out.len());
                out.push((rel, e));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Plano de atualização
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// nada a fazer
    None,
    /// download completo do .zip
    Full,
    /// só os arquivos que mudaram entre as versões
    Delta,
    /// mesma versão, restaurando arquivos apagados/corrompidos
    Repair,
}

pub struct Plan {
    pub mode: Mode,
    pub summary: Summary,
    total: u64,
    remote: Vec<(String, Entry)>,
    fetch: Vec<(String, Entry)>,
    remove: Vec<String>,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub mode: Mode,
    pub from: Option<String>,
    pub to: String,
    pub download_bytes: u64,
    pub added: usize,
    pub changed: usize,
    pub removed: usize,
    pub repaired: usize,
}

fn full_plan(pack: &PackInfo, from: Option<String>) -> Plan {
    Plan {
        mode: Mode::Full,
        summary: Summary { mode: Mode::Full, from, to: pack.tag.clone(), download_bytes: pack.size.unwrap_or(0), added: 0, changed: 0, removed: 0, repaired: 0 },
        total: 0,
        remote: Vec::new(),
        fetch: Vec::new(),
        remove: Vec::new(),
    }
}

/// Arquivos do pack que sumiram ou mudaram de tamanho no disco (sem rede).
/// Configs só contam se sumiram (o jogador pode tê-las editado). Com `deep`,
/// confere também o CRC-32 dos arquivos que não são config.
pub fn damaged(instance: &Path, state: &InstalledPack, deep: bool) -> Vec<String> {
    state
        .entries
        .iter()
        .filter(|r| !is_keep(&r.path))
        .filter(|r| {
            let target = on_disk(instance, &r.path);
            let Ok(meta) = std::fs::metadata(&target) else { return true };
            if is_config(&r.path) {
                return false;
            }
            if meta.len() != r.size {
                return true;
            }
            deep && zipremote::crc32_file(&target).map(|c| c != r.crc).unwrap_or(true)
        })
        .map(|r| r.path.clone())
        .collect()
}

/// Decide como chegar à versão `pack` (sem baixar nada além do índice do .zip).
///
/// Só lê: a interface chama isto a qualquer hora para mostrar o tamanho da próxima
/// atualização, inclusive com um JOGAR em andamento. Quem vai aplicar o plano chama
/// `recover` antes.
pub async fn plan(net: &Net, instance: &Path, pack: &PackInfo, deep: bool) -> Result<Plan> {
    let state = installed(instance);
    let from = state.as_ref().map(|s| s.tag.clone());
    // mesma tag com outro conteúdo (release republicado) é uma atualização
    let republished = state.as_ref().is_some_and(|s| matches!((&s.sha256, &pack.sha256), (Some(a), Some(b)) if !a.eq_ignore_ascii_case(b)));
    let same = from.as_deref() == Some(pack.tag.as_str()) && !republished;
    // sem estado ou instalado com uma regra antiga de pastas: reinstala do zero
    let Some(state) = state.filter(|s| !s.entries.is_empty() && s.layout >= LAYOUT) else {
        return Ok(full_plan(pack, from));
    };
    // conferir centenas de MB não pode parar o progresso nem o cancelamento
    let dir = instance.to_owned();
    let (state, broken) = tokio::task::spawn_blocking(move || {
        let broken: HashSet<String> = damaged(&dir, &state, deep).into_iter().collect();
        (state, broken)
    })
    .await?;
    net.check()?;
    if same && broken.is_empty() {
        return Ok(Plan {
            mode: Mode::None,
            summary: Summary { mode: Mode::None, from, to: pack.tag.clone(), download_bytes: 0, added: 0, changed: 0, removed: 0, repaired: 0 },
            total: 0,
            remote: Vec::new(),
            fetch: Vec::new(),
            remove: Vec::new(),
        });
    }

    let index = match zipremote::read_index(net, &pack.url).await {
        Ok(i) => i,
        Err(e) if super::net::is_cancelled(&e) => return Err(e),
        // servidor sem Range ou .zip estranho: download completo resolve tudo.
        // Uma queda de rede não: baixar o pack inteiro (centenas de MB) falharia igual
        Err(e) if e.is::<RangeUnsupported>() || !(same || is_network(&e)) => return Ok(full_plan(pack, from)),
        Err(e) => return Err(e.context("lendo o índice do modpack")),
    };
    let remote = map_entries(index.entries);
    let old: HashMap<&str, &FileRec> = state.entries.iter().map(|r| (r.path.as_str(), r)).collect();
    let mut fetch = Vec::new();
    let (mut added, mut changed, mut repaired) = (0, 0, 0);
    for (rel, e) in &remote {
        let exists = on_disk(instance, rel).exists();
        if is_keep(rel) && exists {
            continue;
        }
        match old.get(rel.as_str()) {
            Some(r) if r.crc == e.crc32 && r.size == e.size => {
                if !exists || broken.contains(rel) {
                    repaired += 1;
                    fetch.push((rel.clone(), e.clone()));
                }
            }
            Some(_) => {
                changed += 1;
                fetch.push((rel.clone(), e.clone()));
            }
            None => {
                added += 1;
                fetch.push((rel.clone(), e.clone()));
            }
        }
    }
    let remote_set: HashSet<&str> = remote.iter().map(|(r, _)| r.as_str()).collect();
    let remove: Vec<String> = state.paths().into_iter().filter(|p| !remote_set.contains(p.as_str()) && !is_keep(p)).collect();
    let refs: Vec<&Entry> = fetch.iter().map(|(_, e)| e).collect();
    let download_bytes = zipremote::transfer_size(&refs);

    // se for baixar quase tudo, um download único e contínuo é mais rápido
    if !same && download_bytes as f64 > index.total as f64 * 0.7 {
        return Ok(full_plan(pack, from));
    }
    let mode = if same { Mode::Repair } else { Mode::Delta };
    Ok(Plan {
        mode,
        summary: Summary { mode, from, to: pack.tag.clone(), download_bytes, added, changed, removed: remove.len(), repaired },
        total: index.total,
        remote,
        fetch,
        remove,
    })
}

// ---------------------------------------------------------------------------
// Aplicar
// ---------------------------------------------------------------------------

/// Executa o plano. Retorna o resumo do que foi feito.
pub async fn apply(net: &Net, prog: &Arc<Progress>, instance: &Path, cache: &Path, pack: &PackInfo, plan: Plan) -> Result<Summary> {
    match plan.mode {
        Mode::None => {
            // instalado por uma versão do launcher que ainda não guardava o SHA-256
            if let Some(mut state) = installed(instance).filter(|s| s.sha256.is_none() && s.tag == pack.tag) {
                if pack.sha256.is_some() {
                    state.sha256 = pack.sha256.clone();
                    let _ = write_state(instance, &state);
                }
            }
            Ok(plan.summary)
        }
        Mode::Full => {
            install_full(net, prog, instance, cache, pack).await?;
            Ok(plan.summary)
        }
        Mode::Delta | Mode::Repair => {
            let summary = plan.summary.clone();
            apply_incremental(net, prog, instance, pack, plan).await?;
            Ok(summary)
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Journal {
    tag: String,
    /// arquivos novos/alterados (o anterior, se havia, está em backup/)
    placed: Vec<String>,
    removed: Vec<String>,
    /// dos `placed`, os que não existiam antes (None em diários de versões antigas)
    #[serde(default)]
    created: Option<Vec<String>>,
    /// CRC-32 do pack.json de antes da troca
    #[serde(default)]
    before: Option<u32>,
}

fn journal_file(instance: &Path) -> PathBuf {
    meta_dir(instance).join("update.json")
}

/// Desfaz uma troca interrompida (PC desligou, erro no meio) e limpa as sobras.
/// Só pode rodar quando nenhuma atualização está em andamento.
pub fn recover(instance: &Path) {
    if let Ok(raw) = std::fs::read(journal_file(instance)) {
        if let Ok(j) = serde_json::from_slice::<Journal>(&raw) {
            // o estado novo já foi gravado: a troca terminou, só faltava limpar
            let committed = j.before.is_some_and(|crc| state_crc(instance).unwrap_or_default() != crc);
            if !committed && !rollback(instance, &j) {
                // algum arquivo está em uso: o backup e o diário ficam para a próxima
                return;
            }
        }
    }
    discard_swap(instance);
}

/// Apaga o diário e as áreas temporárias da troca.
fn discard_swap(instance: &Path) {
    let meta = meta_dir(instance);
    let _ = std::fs::remove_file(journal_file(instance));
    let _ = std::fs::remove_dir_all(meta.join("staging"));
    let _ = std::fs::remove_dir_all(meta.join("backup"));
}

/// Volta os arquivos de antes da troca. `false` = algum não pôde ser devolvido
/// (pode ser chamado de novo: o que já voltou não é tocado).
fn rollback(instance: &Path, j: &Journal) -> bool {
    let meta = meta_dir(instance);
    let (backup, staging) = (meta.join("backup"), meta.join("staging"));
    let mut ok = true;
    for rel in j.placed.iter().chain(j.removed.iter()) {
        let target = instance.join(rel);
        let saved = backup.join(rel);
        if saved.exists() {
            if let Some(d) = target.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            ok &= std::fs::rename(&saved, &target).is_ok();
            continue;
        }
        // sem backup: ou o arquivo não existia antes (apaga), ou a troca ainda não
        // tinha chegado nele (é o original do jogador: nunca apagar)
        let new_file = match &j.created {
            Some(created) => created.contains(rel),
            None => j.placed.contains(rel) && !staging.join(rel).exists(),
        };
        if new_file && target.exists() {
            ok &= std::fs::remove_file(&target).is_ok();
        }
    }
    ok
}

fn move_into(from: &Path, to: &Path) -> Result<()> {
    if let Some(d) = to.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::rename(from, to).with_context(|| format!("movendo {}", from.display()))
}

async fn apply_incremental(net: &Net, prog: &Arc<Progress>, instance: &Path, pack: &PackInfo, plan: Plan) -> Result<()> {
    let meta = meta_dir(instance);
    if journal_file(instance).exists() {
        bail!("uma atualização anterior ainda não foi desfeita porque algum arquivo do jogo está em uso; feche o Minecraft (e programas abertos na pasta do jogo) e tente de novo");
    }
    let staging = meta.join("staging");
    let _ = std::fs::remove_dir_all(&staging);
    let _ = std::fs::remove_dir_all(meta.join("backup"));
    std::fs::create_dir_all(&staging)?;

    // 1) baixa só o que mudou, já conferindo o CRC-32 de cada arquivo
    let label = match plan.mode {
        Mode::Repair => format!("Restaurando {} arquivo(s)", plan.fetch.len()),
        _ => format!("Atualizando para {} · só o que mudou", pack.tag),
    };
    prog.stage("downloading", &label);
    prog.set_totals(plan.fetch.len() as u64, plan.summary.download_bytes);
    let by_name: HashMap<String, String> = plan.fetch.iter().map(|(rel, e)| (e.name.clone(), rel.clone())).collect();
    let entries: Vec<Entry> = plan.fetch.iter().map(|(_, e)| e.clone()).collect();
    zipremote::fetch_entries(net, &pack.url, plan.total, entries, prog, |e, data| {
        let rel = by_name.get(&e.name).context("entrada inesperada")?;
        let path = staging.join(rel);
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::write(&path, data)?;
        Ok(())
    })
    .await?;
    net.check()?;

    // 2) troca registrada em diário: tudo ou nada
    prog.stage("downloading", "Aplicando a atualização");
    let placed: Vec<String> = plan.fetch.iter().map(|(r, _)| r.clone()).collect();
    let journal = Journal {
        tag: pack.tag.clone(),
        created: Some(placed.iter().filter(|r| !instance.join(r).exists()).cloned().collect()),
        before: Some(state_crc(instance).unwrap_or_default()),
        placed,
        removed: plan.remove.clone(),
    };
    write_synced(&journal_file(instance), &serde_json::to_vec(&journal)?)?;
    let backup = meta.join("backup");
    let result = (|| -> Result<()> {
        for rel in &journal.removed {
            let target = instance.join(rel);
            if target.exists() {
                move_into(&target, &backup.join(rel))?;
            }
        }
        for rel in &journal.placed {
            let target = instance.join(rel);
            if target.exists() {
                move_into(&target, &backup.join(rel))?;
            }
            move_into(&staging.join(rel), &target)?;
        }
        let entries = plan.remote.iter().map(|(rel, e)| FileRec { path: rel.clone(), crc: e.crc32, size: e.size }).collect();
        write_state(instance, &InstalledPack { tag: pack.tag.clone(), layout: LAYOUT, entries, files: Vec::new(), sha256: pack.sha256.clone() })
    })();
    if let Err(e) = result {
        if !rollback(instance, &journal) {
            return Err(e.context("a atualização parou no meio porque algum arquivo do jogo está em uso; feche o Minecraft e clique em JOGAR de novo para o launcher desfazer a troca"));
        }
        discard_swap(instance);
        return Err(e.context("a atualização foi desfeita; a versão anterior continua instalada"));
    }
    discard_swap(instance);
    Ok(())
}

/// Apaga downloads antigos do modpack (cada .zip tem centenas de MB).
fn clean_cache(cache: &Path, keep: &Path) {
    let keep = keep.file_name().unwrap_or_default().to_string_lossy();
    for e in std::fs::read_dir(cache).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let ours = name.starts_with("TEOF-") && (name.ends_with(".zip") || name.ends_with(".zip.part"));
        if ours && !name.starts_with(&*keep) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// O .zip já foi baixado e conferido antes (ex.: extração cancelada)?
async fn already_downloaded(zip: &Path, pack: &PackInfo) -> bool {
    let Ok(meta) = tokio::fs::metadata(zip).await else { return false };
    let Some(sha) = &pack.sha256 else { return false };
    pack.size == Some(meta.len()) && super::net::sha256_file(zip).await.is_ok_and(|h| h.eq_ignore_ascii_case(sha))
}

async fn install_full(net: &Net, prog: &Arc<Progress>, instance: &Path, cache: &Path, pack: &PackInfo) -> Result<()> {
    // o nome inclui o tamanho: um .part de outro anexo da mesma tag nunca é "retomado"
    let zip_path = cache.join(format!("{}-{}.zip", pack.tag, pack.size.unwrap_or(0)));
    clean_cache(cache, &zip_path);
    prog.set_current(format!("{}.zip", pack.tag));
    if !already_downloaded(&zip_path, pack).await {
        net.fetch_resumable(&pack.url, &zip_path, pack.size, pack.sha256.as_deref(), prog)
            .await
            .with_context(|| format!("baixando o modpack {}", pack.tag))?;
    }
    net.check()?;

    prog.stage("downloading", &format!("Instalando {}", pack.tag));
    let instance = instance.to_owned();
    let info = pack.clone();
    let cancel_net = net.clone();
    let zip_for_task = zip_path.clone();
    let prog_task = prog.clone();
    let done = tokio::task::spawn_blocking(move || extract(&cancel_net, &prog_task, &zip_for_task, &instance, &info)).await?;
    // cancelado, disco cheio, arquivo em uso: o .zip conferido fica para a próxima vez não
    // baixar tudo de novo (sem SHA-256 ele não seria reaproveitado)
    if done.is_ok() || pack.sha256.is_none() {
        let _ = tokio::fs::remove_file(&zip_path).await;
    }
    done.context("extraindo o modpack")?;
    Ok(())
}

fn extract(net: &Net, prog: &Progress, zip_path: &Path, instance: &Path, pack: &PackInfo) -> Result<()> {
    use std::io::{Read, Write};
    let mut zip = zip::ZipArchive::new(std::fs::File::open(zip_path)?).context("o arquivo do modpack não é um .zip válido")?;
    let names: Vec<String> = (0..zip.len())
        .filter_map(|i| zip.by_index_raw(i).ok().filter(|e| e.is_file()).and_then(|e| safe_rel(e.name())))
        .collect();
    if names.is_empty() {
        bail!("o .zip do modpack está vazio");
    }
    let prefix = pack_root(&names);
    let strip = |n: &str| -> Option<String> {
        if is_junk(n) {
            return None;
        }
        let n = match &prefix {
            Some(p) => n.strip_prefix(p.as_str())?.to_string(),
            None => n.to_string(),
        };
        (!n.is_empty()).then_some(n)
    };
    let new_files: HashSet<String> = names.iter().filter_map(|n| strip(n)).collect();

    // remove o que a versão anterior instalou e saiu do pack (ex.: mods antigos);
    // sem estado durante a extração: se for interrompida, a próxima vez reinstala
    std::fs::create_dir_all(instance)?;
    std::fs::create_dir_all(meta_dir(instance))?;
    let mut before: Installing = std::fs::read(installing_file(instance)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    if let Some(old) = installed(instance) {
        before.paths.extend(old.paths());
        before.old = old.entries;
    }
    for f in before.paths.iter().filter(|f| !new_files.contains(*f) && !is_keep(f)) {
        if let Some(rel) = safe_rel(f) {
            for path in [instance.join(&rel), instance.join(format!("{rel}{COMPAT_OFF}"))] {
                let removed = std::fs::remove_file(&path);
                // um mod antigo que ficasse ao lado do novo impediria o Forge de abrir: para
                // aqui, com o estado anterior ainda gravado, e a próxima vez tenta de novo
                if let (Err(e), true) = (removed, rel.starts_with("mods/") && path.is_file()) {
                    return Err(anyhow::Error::new(e).context(format!("não deu para tirar {rel}, de uma versão anterior do modpack; feche o Minecraft (e o antivírus, se ele estiver examinando a pasta) e tente de novo")));
                }
            }
        }
    }
    // se a extração parar no meio, a próxima ainda sabe tudo que o pack pôs na pasta
    before.paths = new_files.iter().cloned().collect();
    write_synced(&installing_file(instance), &serde_json::to_vec(&before)?)?;
    let _ = std::fs::remove_file(state_file(instance));
    let old: HashMap<&str, &FileRec> = before.old.iter().map(|r| (r.path.as_str(), r)).collect();

    prog.set_totals(new_files.len() as u64, 0);
    let mut records = Vec::with_capacity(new_files.len());
    let mut buf = vec![0u8; 256 * 1024];
    for i in 0..zip.len() {
        net.check()?;
        let mut entry = zip.by_index(i)?;
        if !entry.is_file() {
            continue;
        }
        let Some(rel) = safe_rel(entry.name()).and_then(|n| strip(&n)) else { continue };
        records.push(FileRec { path: rel.clone(), crc: entry.crc32(), size: entry.size() });
        let target = instance.join(&rel);
        // arquivos do jogador, e configs que o pack não mudou desde a versão instalada
        let same_config = is_config(&rel) && old.get(rel.as_str()).is_some_and(|r| r.crc == entry.crc32() && r.size == entry.size());
        if (is_keep(&rel) || same_config) && target.exists() {
            prog.file_done();
            continue;
        }
        if let Some(dir) = target.parent() {
            std::fs::create_dir_all(dir)?;
        }
        prog.set_current(rel.clone());
        let tmp = target.with_extension("forbidden-tmp");
        let written = (|| -> Result<()> {
            let mut out = std::fs::File::create(&tmp)?;
            loop {
                let n = entry.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n])?;
            }
            drop(out);
            std::fs::rename(&tmp, &target)?;
            Ok(())
        })();
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.context(format!("gravando {rel}")));
        }
        prog.file_done();
    }
    // caminho repetido no .zip: vale o último, que é o que ficou no disco
    let mut seen = HashSet::new();
    records.reverse();
    records.retain(|r| seen.insert(r.path.clone()));
    records.reverse();
    write_state(instance, &InstalledPack { tag: pack.tag.clone(), layout: LAYOUT, entries: records, files: Vec::new(), sha256: pack.sha256.clone() })?;
    let _ = std::fs::remove_file(installing_file(instance));
    // o pack inteiro foi regravado: não há mais troca antiga para desfazer
    discard_swap(instance);
    Ok(())
}

/// Para os testes que acessam a rede: o release TEOF mais novo PUBLICADO e o
/// anexo que o launcher escolhe (mesma regra de src/lib/modpack.ts → pickAsset).
#[cfg(test)]
pub(crate) async fn latest_published_pack() -> (PackInfo, Vec<serde_json::Value>) {
    let client = reqwest::Client::builder().user_agent(super::net::USER_AGENT).build().unwrap();
    let mut req = client
        .get("https://api.github.com/repos/Akashiic/Technic-Forbidden/releases?per_page=100")
        .header("Accept", "application/vnd.github+json");
    if let Ok(t) = std::env::var("GITHUB_TOKEN") {
        req = req.bearer_auth(t);
    }
    let body = req.send().await.unwrap().error_for_status().unwrap().bytes().await.unwrap();
    let releases: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
    let version = |t: &str| -> Option<Vec<u64>> { t.strip_prefix("TEOF-")?.split('.').map(|p| p.parse().ok()).collect() };
    let latest = releases
        .iter()
        .filter(|r| !r["draft"].as_bool().unwrap_or(true) && !r["prerelease"].as_bool().unwrap_or(true))
        .filter_map(|r| Some((version(r["tag_name"].as_str()?)?, r)))
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, r)| r.clone())
        .expect("nenhum release TEOF- publicado");
    let tag = latest["tag_name"].as_str().unwrap().to_string();
    let zips: Vec<serde_json::Value> = latest["assets"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["name"].as_str().is_some_and(|n| n.to_lowercase().ends_with(".zip")))
        .cloned()
        .collect();
    let name = |a: &serde_json::Value| a["name"].as_str().unwrap_or_default().to_lowercase();
    let variant = |n: &str| ["manual", "server", "servidor", "source", "src"].iter().any(|k| n.contains(k));
    let asset = zips
        .iter()
        .find(|a| name(a) == format!("{}.zip", tag.to_lowercase()))
        .or_else(|| zips.iter().filter(|a| !variant(&name(a))).max_by_key(|a| a["size"].as_u64().unwrap_or(0)))
        .or_else(|| zips.iter().max_by_key(|a| a["size"].as_u64().unwrap_or(0)))
        .expect("o release não tem anexo .zip")
        .clone();
    let sha256 = asset["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")).map(str::to_string);
    let pack = PackInfo { tag, url: asset["browser_download_url"].as_str().unwrap().to_string(), size: asset["size"].as_u64(), sha256 };
    (pack, zips)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modo_compatibilidade_desliga_e_religa_sem_baixar_de_novo() {
        let dir = std::env::temp_dir().join(format!("forbidden-compat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("mods")).unwrap();
        let files = [("mods/angelica-2.2.43.jar", "A"), ("mods/Mirai-forge17-1.0-BETA-1.7.10.jar", "MI"), ("mods/Akashic-Angelica-Atlas-Heap-Fix-1.0.0-rc1-client.jar", "F"), ("mods/gtnhlib-0.11.54.jar", "G")];
        let mut entries = Vec::new();
        for (rel, body) in files {
            std::fs::write(dir.join(rel), body).unwrap();
            entries.push(FileRec { path: rel.into(), crc: crc32fast::hash(body.as_bytes()), size: body.len() as u64 });
        }
        write_state(&dir, &InstalledPack { tag: "TEOF-5.6".into(), layout: LAYOUT, entries, files: Vec::new(), sha256: None }).unwrap();
        std::fs::write(dir.join("mods/velho.jar.compat-off"), "x").unwrap();

        let off = set_compat(&dir, true).unwrap();
        assert_eq!(off.len(), 3, "{off:?}");
        assert!(dir.join("mods/angelica-2.2.43.jar.compat-off").exists() && !dir.join("mods/angelica-2.2.43.jar").exists());
        assert!(dir.join("mods/gtnhlib-0.11.54.jar").exists(), "os outros mods ficam");
        assert!(!dir.join("mods/velho.jar.compat-off").exists(), "cópia de mod que saiu do pack é apagada");
        // desligado não conta como estrago: o atualizador não baixa de novo
        assert!(damaged(&dir, &installed(&dir).unwrap(), true).is_empty());
        assert_eq!(layout_report(&dir).0, 1);

        assert_eq!(set_compat(&dir, false).unwrap().len(), 3);
        assert!(dir.join("mods/angelica-2.2.43.jar").exists());
        assert_eq!(layout_report(&dir).0, 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lista_os_mods_reais_da_pasta() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("forbidden-mods-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("mods/1.7.10")).unwrap();
        let jar = |path: &str, info: Option<&str>| {
            let mut z = zip::ZipWriter::new(std::fs::File::create(dir.join(path)).unwrap());
            if let Some(info) = info {
                z.start_file("mcmod.info", zip::write::SimpleFileOptions::default()).unwrap();
                z.write_all(info.as_bytes()).unwrap();
            }
            z.finish().unwrap();
        };
        jar("mods/Thaumcraft-1.7.10-4.2.3.5.jar", Some(r#"[{"modid":"Thaumcraft","name":"Thaumcraft","version":"4.2.3.5"}]"#));
        jar("mods/ae2.jar", Some(r#"{"modListVersion":2,"modList":[{"modid":"appliedenergistics2","name":"Applied Energistics 2","version":"rv3-beta-1093-GTNH"}]}"#));
        jar("mods/1.7.10/ForgeMultipart-1.7.12.jar", None);
        jar("mods/angelica-2.2.43.jar.compat-off", Some(r#"[{"modid":"angelica","name":"Angelica","version":"${version}"}]"#));
        std::fs::write(dir.join("mods/leia.txt"), "x").unwrap();
        let mods = list_mods(&dir);
        let names: Vec<_> = mods.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["Angelica", "Applied Energistics 2", "ForgeMultipart-1.7.12", "Thaumcraft"]);
        assert!(!mods[0].enabled && mods[0].file == "angelica-2.2.43.jar" && mods[0].version.is_none(), "{:?}", mods[0]);
        assert_eq!(mods[1].version.as_deref(), Some("rv3-beta-1093-GTNH"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn caminhos_perigosos_sao_recusados() {
        assert_eq!(safe_rel("mods/a.jar").as_deref(), Some("mods/a.jar"));
        assert_eq!(safe_rel("./config/x.cfg").as_deref(), Some("config/x.cfg"));
        assert_eq!(safe_rel("../fora.txt"), None);
        assert_eq!(safe_rel("/etc/passwd"), None);
    }

    #[test]
    fn arquivos_do_jogador_e_configs() {
        assert!(is_keep("options.txt"));
        assert!(is_keep("saves/Mundo/level.dat"));
        assert!(is_keep("journeymap/data/sp/Mundo/waypoints/a.json"));
        assert!(!is_keep("mods/a.jar"));
        assert!(is_config("config/forge.cfg"));
        assert!(!is_config("mods/a.jar"));
        assert!(!is_config("versions/TEOF/TEOF.json") && !is_config("bin/version.json"));
    }

    #[test]
    fn diario_desfaz_troca_interrompida() {
        let dir = std::env::temp_dir().join(format!("forbidden-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let backup = meta_dir(&dir).join("backup");
        std::fs::create_dir_all(dir.join("mods")).unwrap();
        std::fs::create_dir_all(backup.join("mods")).unwrap();
        // estado no meio da troca: a.jar novo no lugar (antigo no backup), b.jar novo (não existia),
        // c.jar removido (está no backup)
        std::fs::write(dir.join("mods/a.jar"), b"novo").unwrap();
        std::fs::write(backup.join("mods/a.jar"), b"antigo").unwrap();
        std::fs::write(dir.join("mods/b.jar"), b"novo").unwrap();
        std::fs::write(backup.join("mods/c.jar"), b"removido").unwrap();
        let j = Journal { tag: "TEOF-9.9".into(), placed: vec!["mods/a.jar".into(), "mods/b.jar".into()], removed: vec!["mods/c.jar".into()], created: None, before: None };
        std::fs::write(journal_file(&dir), serde_json::to_vec(&j).unwrap()).unwrap();
        recover(&dir);
        assert_eq!(std::fs::read(dir.join("mods/a.jar")).unwrap(), b"antigo");
        assert!(!dir.join("mods/b.jar").exists());
        assert_eq!(std::fs::read(dir.join("mods/c.jar")).unwrap(), b"removido");
        assert!(!journal_file(&dir).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn pasta(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("forbidden-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("mods")).unwrap();
        std::fs::create_dir_all(meta_dir(&dir)).unwrap();
        dir
    }

    fn rec(path: &str, body: &[u8]) -> FileRec {
        FileRec { path: path.into(), crc: crc32fast::hash(body), size: body.len() as u64 }
    }

    #[test]
    fn desfazer_nao_apaga_o_que_a_troca_ainda_nao_tocou() {
        for created in [Some(vec!["mods/novo.jar".to_string()]), None] {
            let dir = pasta("rollback");
            let meta = meta_dir(&dir);
            std::fs::create_dir_all(meta.join("staging/mods")).unwrap();
            std::fs::create_dir_all(meta.join("backup/mods")).unwrap();
            // a.jar já trocado; b.jar (original) e novo.jar ainda esperando na área separada
            std::fs::write(dir.join("mods/a.jar"), "a novo").unwrap();
            std::fs::write(meta.join("backup/mods/a.jar"), "a antigo").unwrap();
            std::fs::write(dir.join("mods/b.jar"), "b antigo").unwrap();
            std::fs::write(meta.join("staging/mods/b.jar"), "b novo").unwrap();
            std::fs::write(meta.join("staging/mods/novo.jar"), "novo").unwrap();
            let j = Journal { tag: "TEOF-9".into(), placed: vec!["mods/a.jar".into(), "mods/b.jar".into(), "mods/novo.jar".into()], removed: vec![], created, before: None };
            assert!(rollback(&dir, &j));
            assert_eq!(std::fs::read(dir.join("mods/b.jar")).unwrap(), b"b antigo");
            assert_eq!(std::fs::read(dir.join("mods/a.jar")).unwrap(), b"a antigo");
            assert!(!dir.join("mods/novo.jar").exists());
            if j.created.is_some() {
                // repetir (a 1ª vez parou num arquivo em uso) não apaga o que já voltou
                assert!(rollback(&dir, &j));
                assert!(dir.join("mods/a.jar").exists());
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn troca_concluida_nao_e_desfeita_na_proxima_abertura() {
        let dir = pasta("concluida");
        let state = |tag: &str| InstalledPack { tag: tag.into(), layout: LAYOUT, ..Default::default() };
        write_state(&dir, &state("TEOF-1")).unwrap();
        let before = state_crc(&dir);
        // o PC desligou depois de gravar o estado novo e antes de apagar o diário
        std::fs::create_dir_all(meta_dir(&dir).join("backup/mods")).unwrap();
        std::fs::write(meta_dir(&dir).join("backup/mods/velho.jar"), "velho").unwrap();
        let j = Journal { tag: "TEOF-2".into(), placed: vec![], removed: vec!["mods/velho.jar".into()], created: Some(vec![]), before };
        std::fs::write(journal_file(&dir), serde_json::to_vec(&j).unwrap()).unwrap();
        write_state(&dir, &state("TEOF-2")).unwrap();
        recover(&dir);
        assert!(!dir.join("mods/velho.jar").exists(), "mod removido voltaria duplicado");
        assert!(!journal_file(&dir).exists() && !meta_dir(&dir).join("backup").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn calcular_o_plano_nao_mexe_numa_atualizacao_em_andamento() {
        let dir = pasta("plano");
        write_state(&dir, &InstalledPack { tag: "TEOF-1".into(), layout: LAYOUT, entries: vec![rec("mods/a.jar", b"a")], files: vec![], sha256: None }).unwrap();
        std::fs::write(dir.join("mods/a.jar"), "a").unwrap();
        std::fs::create_dir_all(meta_dir(&dir).join("staging")).unwrap();
        std::fs::write(meta_dir(&dir).join("staging/x"), "x").unwrap();
        std::fs::write(journal_file(&dir), "{}").unwrap();
        let net = Net::new(Default::default()).unwrap();
        let pack = PackInfo { tag: "TEOF-1".into(), url: "http://127.0.0.1:1/".into(), size: None, sha256: None };
        assert_eq!(plan(&net, &dir, &pack, false).await.unwrap().mode, Mode::None);
        assert!(meta_dir(&dir).join("staging/x").exists() && journal_file(&dir).exists());
        // sem rede numa versão nova: erro (joga com a instalada), não um download completo
        let newer = PackInfo { tag: "TEOF-2".into(), ..pack };
        let e = plan(&net, &dir, &newer, false).await.err().expect("deveria falhar sem rede");
        assert!(is_network(&e), "{e:#}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn instalacao_completa_interrompida_limpa_as_sobras_e_mantem_configs() {
        use std::io::Write;
        let dir = pasta("completa");
        let zip = |files: &[(&str, &str)]| {
            let path = dir.join("pack.zip");
            let mut z = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
            for (n, b) in files {
                z.start_file(*n, zip::write::SimpleFileOptions::default()).unwrap();
                z.write_all(b.as_bytes()).unwrap();
            }
            z.finish().unwrap();
            path
        };
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let net = Net::new(cancel.clone()).unwrap();
        let info = |tag: &str| PackInfo { tag: tag.into(), url: String::new(), size: None, sha256: None };
        let v1 = zip(&[("mods/a-1.jar", "a1"), ("config/a.cfg", "padrao"), ("config/b.cfg", "b1")]);
        extract(&net, &Progress::default(), &v1, &dir, &info("TEOF-1")).unwrap();
        std::fs::write(dir.join("config/a.cfg"), "editado pelo jogador").unwrap();
        // a 2.0 é cancelada antes de terminar
        let v2 = zip(&[("mods/a-2.jar", "a2"), ("config/a.cfg", "padrao"), ("config/b.cfg", "b2")]);
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(extract(&net, &Progress::default(), &v2, &dir, &info("TEOF-2")).is_err());
        assert!(installed(&dir).is_none());
        std::fs::write(dir.join("mods/a-2.jar"), "a2").unwrap(); // já tinha saído do .zip
        cancel.store(false, std::sync::atomic::Ordering::Relaxed);
        // e a próxima vez já encontra a 3.0
        let v3 = zip(&[("mods/a-3.jar", "a3"), ("config/a.cfg", "padrao"), ("config/b.cfg", "b3")]);
        extract(&net, &Progress::default(), &v3, &dir, &info("TEOF-3")).unwrap();
        let mods: Vec<String> = std::fs::read_dir(dir.join("mods")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(mods, vec!["a-3.jar"], "mods de versões anteriores ficaram na pasta");
        assert_eq!(std::fs::read(dir.join("config/a.cfg")).unwrap(), b"editado pelo jogador");
        assert_eq!(std::fs::read(dir.join("config/b.cfg")).unwrap(), b"b3");
        assert!(!installing_file(&dir).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn perfil_do_java_21_corrompido_e_reparado() {
        let dir = pasta("perfil");
        let good = br#"{"id":"TEOF"}"#;
        let entries = ["versions/TEOF/TEOF.json", "config/a.json"].map(|p| {
            std::fs::create_dir_all(dir.join(p).parent().unwrap()).unwrap();
            // mesmo tamanho, conteúdo estragado: só a conferência completa percebe
            std::fs::write(dir.join(p), vec![0u8; good.len()]).unwrap();
            FileRec { path: p.into(), crc: crc32fast::hash(good), size: good.len() as u64 }
        });
        let state = InstalledPack { tag: "TEOF-1".into(), layout: LAYOUT, entries: entries.into(), files: Vec::new(), sha256: None };
        assert_eq!(damaged(&dir, &state, true), vec!["versions/TEOF/TEOF.json"], "a config editada continua do jogador");
        std::fs::write(dir.join("versions/TEOF/TEOF.json"), "").unwrap();
        assert_eq!(damaged(&dir, &state, false), vec!["versions/TEOF/TEOF.json"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Só o Windows trava arquivos abertos (job da CI): o mod antigo em uso não pode ficar
    /// na pasta ao lado do novo.
    #[cfg(windows)]
    #[test]
    fn mod_antigo_em_uso_interrompe_a_instalacao() {
        use std::io::Write;
        use std::os::windows::fs::OpenOptionsExt;
        let dir = pasta("travado");
        let old = "mods/a-1.jar";
        std::fs::create_dir_all(dir.join("mods")).unwrap();
        std::fs::write(dir.join(old), "a1").unwrap();
        let entries = vec![FileRec { path: old.into(), crc: crc32fast::hash(b"a1"), size: 2 }];
        write_state(&dir, &InstalledPack { tag: "TEOF-1".into(), layout: LAYOUT, entries, files: Vec::new(), sha256: None }).unwrap();
        let path = dir.join("pack.zip");
        let mut z = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        z.start_file("mods/a-2.jar", zip::write::SimpleFileOptions::default()).unwrap();
        z.write_all(b"a2").unwrap();
        z.finish().unwrap();
        let net = Net::new(Arc::new(std::sync::atomic::AtomicBool::new(false))).unwrap();
        let info = PackInfo { tag: "TEOF-2".into(), url: String::new(), size: None, sha256: None };
        let locked = std::fs::OpenOptions::new().read(true).share_mode(1).open(dir.join(old)).unwrap();
        let err = extract(&net, &Progress::default(), &path, &dir, &info).unwrap_err();
        assert!(format!("{err:#}").contains("feche o Minecraft"), "{err:#}");
        assert_eq!(installed(&dir).unwrap().tag, "TEOF-1");
        assert!(!dir.join("mods/a-2.jar").exists());
        drop(locked);
        extract(&net, &Progress::default(), &path, &dir, &info).unwrap();
        assert!(!dir.join(old).exists() && dir.join("mods/a-2.jar").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Confere o release TEOF mais novo PUBLICADO: lê só o índice do .zip (HTTP Range)
    /// e verifica que o launcher coloca os mods em mods/. Roda no CI (acessa a rede).
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "acessa a rede: roda no workflow 'Modpack publicado'"]
    async fn release_mais_novo_tem_formato_que_o_launcher_entende() {
        use std::sync::atomic::AtomicBool;
        let (pack, zips) = latest_published_pack().await;
        println!("Release mais novo: {}", pack.tag);
        for a in &zips {
            println!("  anexo: {} ({} bytes)", a["name"], a["size"]);
        }
        println!("Anexo escolhido pelo launcher: {}", pack.url.rsplit('/').next().unwrap_or_default());
        let url = pack.url.as_str();

        // para diagnóstico: a estrutura dos outros .zip do release
        let net_info = Net::new(Arc::new(AtomicBool::new(false))).unwrap();
        for other in zips.iter().filter(|a| a["browser_download_url"].as_str() != Some(url)) {
            if let Ok(idx) = zipremote::read_index(&net_info, other["browser_download_url"].as_str().unwrap()).await {
                let names: Vec<String> = idx.entries.iter().filter(|e| !e.is_dir).filter_map(|e| safe_rel(&e.name)).collect();
                let mut tops: Vec<String> = names.iter().map(|n| n.split('/').take(2).collect::<Vec<_>>().join("/")).collect();
                tops.dedup();
                tops.truncate(15);
                println!("Outro anexo {}: {} arquivos · raiz {:?} · {:?}", other["name"], names.len(), pack_root(&names), tops);
            }
        }

        let net = Net::new(Arc::new(AtomicBool::new(false))).unwrap();
        let index = zipremote::read_index(&net, url).await.expect("não deu para ler o índice do .zip");
        let names: Vec<String> = index.entries.iter().filter(|e| !e.is_dir).filter_map(|e| safe_rel(&e.name)).collect();
        println!("{} arquivos no .zip ({} bytes)", names.len(), index.total);
        let mut tops: Vec<(String, usize)> = Vec::new();
        for n in &names {
            let top: String = n.split('/').take(2).collect::<Vec<_>>().join("/");
            match tops.iter_mut().find(|(t, _)| *t == top) {
                Some(t) => t.1 += 1,
                None => tops.push((top, 1)),
            }
        }
        for (t, c) in tops.iter().take(40) {
            println!("  {t}  ({c})");
        }
        println!("Raiz detectada: {:?}", pack_root(&names));
        let mapped = map_entries(index.entries);
        let mods = mapped.iter().filter(|(r, _)| r.starts_with("mods/") && (r.ends_with(".jar") || r.ends_with(".zip"))).count();
        let forge = mapped.iter().any(|(r, _)| r == "bin/modpack.jar");
        println!("Depois do mapeamento: {mods} mod(s) em mods/ · bin/modpack.jar: {forge}");
        assert!(mods > 0, "nenhum mod em mods/ depois do mapeamento: o launcher abriria o Forge puro");

        // o perfil do Java 21 já mudou de lugar dentro do pack: baixa só os arquivos dele e lê
        let dir = std::env::temp_dir().join(format!("forbidden-release-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let wanted = |r: &str| (r.starts_with("mods/") && r.to_lowercase().contains("lwjgl3ify")) || r.starts_with("versions/") || r.contains("forgePatches");
        let (rels, entries): (Vec<String>, Vec<Entry>) = mapped.into_iter().filter(|(r, _)| wanted(r)).unzip();
        let by_name: HashMap<String, String> = entries.iter().map(|e| e.name.clone()).zip(rels).collect();
        zipremote::fetch_entries(&net, url, index.total, entries, &Progress::default(), |e, data| {
            let path = dir.join(&by_name[&e.name]);
            std::fs::create_dir_all(path.parent().unwrap())?;
            Ok(std::fs::write(path, data)?)
        })
        .await
        .expect("não deu para baixar o lwjgl3ify do pack");
        let profile = super::super::forge::check_pack(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        println!("Perfil do Java 21: {}", profile.expect("o launcher não consegue abrir este release no Java 21"));
    }

    #[test]
    fn pasta_raiz_unica_e_removida() {
        let n = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(pack_root(&n(&["TEOF-5.3/mods/a.jar", "TEOF-5.3/bin/modpack.jar"])).as_deref(), Some("TEOF-5.3/"));
        assert_eq!(pack_root(&n(&["mods/a.jar", "bin/modpack.jar"])).as_deref(), Some(""));
        assert_eq!(pack_root(&n(&["a/x", "b/y"])), None);
        // formatos que causavam "Forge puro, sem mods"
        assert_eq!(pack_root(&n(&[".minecraft/mods/a.jar", ".minecraft/config/x.cfg", ".minecraft/bin/modpack.jar"])).as_deref(), Some(".minecraft/"));
        assert_eq!(pack_root(&n(&["Forbidden/.minecraft/mods/a.jar", "Forbidden/.minecraft/bin/modpack.jar", "Forbidden/LEIA-ME.txt"])).as_deref(), Some("Forbidden/.minecraft/"));
        // mods/ dentro de config não confunde; mods/1.7.10 também não
        assert_eq!(pack_root(&n(&["mods/1.7.10/a.jar", "config/x/mods/y.cfg", "bin/modpack.jar"])).as_deref(), Some(""));
        // lixo do macOS é ignorado
        assert_eq!(pack_root(&n(&["__MACOSX/._a", "pack/mods/a.jar", "pack/config/b.cfg"])).as_deref(), Some("pack/"));
    }
}
