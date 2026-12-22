//! Minecraft 1.7.10 "vanilla": JSON da versão (fixado por SHA-1), client.jar,
//! índice de assets, assets e a configuração de log da Mojang que corrige o
//! Log4Shell. As bibliotecas não saem daqui: a lista da Mojang é a do Java 8
//! (LWJGL 2); no Java 21 vale a do lwjgl3ify (veja forge.rs).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

use super::net::{Job, Net};
use super::progress::Progress;

pub const VERSION: &str = "1.7.10";
const VERSION_URL: &str = "https://piston-meta.mojang.com/v1/packages/ed5d8789ed29872ea2ef1c348302b0c55e3f3468/1.7.10.json";
const VERSION_SHA1: &str = "ed5d8789ed29872ea2ef1c348302b0c55e3f3468";
const RESOURCES: &str = "https://resources.download.minecraft.net/";

#[derive(Deserialize)]
struct VersionJson {
    #[serde(rename = "assetIndex")]
    asset_index: AssetIndexRef,
    downloads: Downloads,
    logging: Option<Logging>,
}

#[derive(Deserialize)]
struct AssetIndexRef {
    id: String,
    sha1: String,
    size: u64,
    url: String,
}

#[derive(Deserialize)]
struct Downloads {
    client: Artifact,
}

#[derive(Deserialize, Clone)]
struct Artifact {
    path: Option<String>,
    sha1: String,
    size: u64,
    url: String,
}

#[derive(Deserialize)]
pub struct Library {
    pub name: String,
    downloads: Option<LibDownloads>,
    natives: Option<HashMap<String, String>>,
    extract: Option<Extract>,
    rules: Option<Vec<Rule>>,
}

#[derive(Deserialize)]
struct LibDownloads {
    artifact: Option<Artifact>,
    classifiers: Option<HashMap<String, Artifact>>,
}

#[derive(Deserialize)]
struct Extract {
    #[serde(default)]
    exclude: Vec<String>,
}

#[derive(Deserialize)]
pub struct Rule {
    action: String,
    os: Option<OsRule>,
    /// recursos opcionais do launcher oficial (modo demo, tamanho da janela...)
    features: Option<serde_json::Value>,
}

#[derive(Deserialize)]
pub struct OsRule {
    name: Option<String>,
    arch: Option<String>,
    version: Option<String>,
}

#[derive(Deserialize)]
struct Logging {
    client: Option<LoggingClient>,
}

#[derive(Deserialize)]
struct LoggingClient {
    argument: String,
    file: LoggingFile,
}

#[derive(Deserialize)]
struct LoggingFile {
    id: String,
    sha1: String,
    size: u64,
    url: String,
}

#[derive(Deserialize)]
struct AssetIndex {
    objects: HashMap<String, AssetObject>,
}

#[derive(Deserialize)]
struct AssetObject {
    hash: String,
    size: u64,
}

/// Nome do sistema no formato dos JSONs da Mojang.
pub fn os_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "osx"
    } else {
        "linux"
    }
}

fn os_matches(os: &Option<OsRule>) -> bool {
    let Some(o) = os else { return true };
    if let Some(name) = &o.name {
        if name != os_name() {
            return false;
        }
    }
    // regras por arquitetura x86 e por versões antigas do sistema não se aplicam aqui
    o.arch.as_deref() != Some("x86") && o.version.is_none()
}

pub fn rules_allow(rules: &Option<Vec<Rule>>) -> bool {
    let Some(rules) = rules else { return true };
    let mut allowed = false;
    for r in rules {
        if r.features.is_none() && os_matches(&r.os) {
            allowed = r.action == "allow";
        }
    }
    allowed
}

/// "grupo:artefato:versão[:classificador]" → caminho Maven.
pub fn maven_path(name: &str) -> Option<String> {
    let mut parts = name.split(':');
    let (group, artifact, version) = (parts.next()?, parts.next()?, parts.next()?);
    let classifier = parts.next().map(|c| format!("-{c}")).unwrap_or_default();
    Some(format!("{}/{artifact}/{version}/{artifact}-{version}{classifier}.jar", group.replace('.', "/")))
}

pub const MOJANG_LIBS: &str = "https://libraries.minecraft.net/";
pub const FORGE_MAVEN: &str = "https://maven.minecraftforge.net/";
const MAVEN_CENTRAL: &str = "https://repo1.maven.org/maven2/";
const REPOS: [&str; 3] = [MOJANG_LIBS, FORGE_MAVEN, MAVEN_CENTRAL];

/// Bibliotecas de um JSON de versão resolvidas para este sistema.
#[derive(Default)]
pub struct Libraries {
    /// caminhos na ordem do JSON
    pub classpath: Vec<PathBuf>,
    /// (jar de nativos, prefixos a não extrair)
    pub natives: Vec<(PathBuf, Vec<String>)>,
    pub jobs: Vec<Job>,
}

/// Nativos do LWJGL 3 para outra arquitetura (o Java do launcher é sempre x64).
fn other_arch(name: &str) -> bool {
    let artifact = name.split(':').nth(1).unwrap_or_default();
    artifact.contains("-natives-") && ["-arm64", "-arm32", "-x86", "-ppc64le"].iter().any(|a| artifact.ends_with(a))
}

/// Caminho relativo em `libraries/`: o do JSON, o da URL (repositório conhecido) ou o do nome Maven.
fn library_path(name: &str, a: &Artifact) -> Option<String> {
    let rel = a
        .path
        .clone()
        .or_else(|| REPOS.iter().find_map(|r| a.url.strip_prefix(r)).map(str::to_string))
        .or_else(|| maven_path(name))?;
    // o JSON vem de dentro do modpack: nada pode sair da pasta de bibliotecas
    let safe = !rel.contains(['\\', ':']) && rel.split('/').all(|p| !p.is_empty() && p != "." && p != "..");
    safe.then_some(rel)
}

fn library_job(rel: &str, a: &Artifact, libdir: &Path) -> Job {
    let mut urls = vec![a.url.clone()];
    for r in REPOS {
        let u = format!("{r}{rel}");
        if !urls.contains(&u) {
            urls.push(u);
        }
    }
    Job { urls, path: libdir.join(rel), sha1: vec![a.sha1.clone()], size: Some(a.size) }
}

/// Separa o que vai para o classpath e o que é extraído como nativo, com os downloads.
pub fn resolve_libraries<'a>(libs: impl IntoIterator<Item = &'a Library>, libdir: &Path) -> Result<Libraries> {
    let mut out = Libraries::default();
    for lib in libs {
        if !rules_allow(&lib.rules) || other_arch(&lib.name) {
            continue;
        }
        let Some(dl) = &lib.downloads else { continue };
        let bad = || format!("caminho inválido na biblioteca {}", lib.name);
        if let Some(map) = &lib.natives {
            let Some(classifier) = map.get(os_name()) else { continue };
            let classifier = classifier.replace("${arch}", "64");
            let Some(a) = dl.classifiers.as_ref().and_then(|c| c.get(&classifier)) else { continue };
            let job = library_job(&library_path(&format!("{}:{classifier}", lib.name), a).with_context(bad)?, a, libdir);
            out.natives.push((job.path.clone(), lib.extract.as_ref().map(|e| e.exclude.clone()).unwrap_or_default()));
            out.jobs.push(job);
        } else if let Some(a) = &dl.artifact {
            let job = library_job(&library_path(&lib.name, a).with_context(bad)?, a, libdir);
            out.classpath.push(job.path.clone());
            out.jobs.push(job);
        }
    }
    Ok(out)
}

pub struct Vanilla {
    pub jar: PathBuf,
    pub asset_index: String,
    /// argumento da JVM já com o caminho do XML de log
    pub logging_arg: Option<String>,
    pub jobs: Vec<Job>,
}

async fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let bytes = tokio::fs::read(path).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Monta a lista de arquivos do 1.7.10. Baixa na hora só os dois JSONs pequenos
/// que dizem o que mais é preciso (versão e índice de assets).
pub async fn plan(net: &Net, prog: &Progress, root: &Path) -> Result<Vanilla> {
    let vdir = root.join("versions").join(VERSION);
    let vjson = Job {
        urls: vec![VERSION_URL.into()],
        path: vdir.join(format!("{VERSION}.json")),
        sha1: vec![VERSION_SHA1.into()],
        size: None,
    };
    if !Net::is_ok(&vjson, true).await {
        net.fetch(&vjson, prog).await?;
    }
    let v: VersionJson = read_json(&vjson.path).await.context("lendo o JSON do Minecraft 1.7.10")?;

    let mut jobs = Vec::new();
    let jar = vdir.join(format!("{VERSION}.jar"));
    jobs.push(Job { urls: vec![v.downloads.client.url.clone()], path: jar.clone(), sha1: vec![v.downloads.client.sha1.clone()], size: Some(v.downloads.client.size) });

    // índice de assets (pequeno): baixa agora para saber quais assets faltam
    let assets = root.join("assets");
    let index = Job {
        urls: vec![v.asset_index.url.clone()],
        path: assets.join("indexes").join(format!("{}.json", v.asset_index.id)),
        sha1: vec![v.asset_index.sha1.clone()],
        size: Some(v.asset_index.size),
    };
    if !Net::is_ok(&index, true).await {
        net.fetch(&index, prog).await?;
    }
    let idx: AssetIndex = read_json(&index.path).await.context("lendo o índice de assets")?;
    let mut seen = std::collections::HashSet::new();
    for obj in idx.objects.values() {
        if !seen.insert(obj.hash.clone()) {
            continue;
        }
        let Some(sub) = obj.hash.get(..2) else { continue };
        jobs.push(Job {
            urls: vec![format!("{RESOURCES}{sub}/{}", obj.hash)],
            path: assets.join("objects").join(sub).join(&obj.hash),
            sha1: vec![obj.hash.clone()],
            size: Some(obj.size),
        });
    }

    let mut logging_arg = None;
    if let Some(lc) = v.logging.and_then(|l| l.client) {
        let path = assets.join("log_configs").join(&lc.file.id);
        jobs.push(Job { urls: vec![lc.file.url.clone()], path: path.clone(), sha1: vec![lc.file.sha1.clone()], size: Some(lc.file.size) });
        logging_arg = Some(lc.argument.replace("${path}", &path.to_string_lossy()));
    }

    Ok(Vanilla { jar, asset_index: v.asset_index.id, logging_arg, jobs })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caminho_maven() {
        assert_eq!(maven_path("net.minecraft:launchwrapper:1.12").unwrap(), "net/minecraft/launchwrapper/1.12/launchwrapper-1.12.jar");
        assert_eq!(maven_path("org.lwjgl.lwjgl:lwjgl-platform:2.9.1:natives-windows").unwrap(), "org/lwjgl/lwjgl/lwjgl-platform/2.9.1/lwjgl-platform-2.9.1-natives-windows.jar");
    }

    #[test]
    fn regras_de_sistema() {
        let r: Option<Vec<Rule>> = serde_json::from_str(r#"[{"action":"allow"},{"action":"disallow","os":{"name":"linux"}}]"#).unwrap();
        assert_eq!(rules_allow(&r), os_name() != "linux");
        let only_win: Option<Vec<Rule>> = serde_json::from_str(r#"[{"action":"allow","os":{"name":"windows"}}]"#).unwrap();
        assert_eq!(rules_allow(&only_win), os_name() == "windows");
        assert!(rules_allow(&None));
    }

    #[test]
    fn bibliotecas_deste_sistema() {
        let libs: Vec<Library> = serde_json::from_str(
            r#"[
            {"name":"lzma:lzma:0.0.1","downloads":{"artifact":{"path":"lzma/lzma/0.0.1/lzma-0.0.1.jar","sha1":"a","size":1,"url":"https://libraries.minecraft.net/lzma/lzma/0.0.1/lzma-0.0.1.jar"}}},
            {"name":"org.lwjgl:lwjgl-natives-x:3.4.3","downloads":{"artifact":{"sha1":"b","size":2,"url":"https://repo1.maven.org/maven2/org/lwjgl/lwjgl/3.4.3/lwjgl-3.4.3-natives-x.jar"}}},
            {"name":"org.lwjgl:lwjgl-natives-windows-arm64:3.4.3","downloads":{"artifact":{"sha1":"c","size":3,"url":"https://repo1.maven.org/maven2/org/lwjgl/lwjgl/3.4.3/lwjgl-3.4.3-natives-windows-arm64.jar"}}},
            {"name":"a:demo:1","rules":[{"action":"allow","features":{"is_demo_user":true}}],"downloads":{"artifact":{"sha1":"d","size":4,"url":"https://x/y.jar"}}},
            {"name":"n:n:1","natives":{"linux":"natives-linux","windows":"natives-windows-${arch}","osx":"natives-osx"},"extract":{"exclude":["META-INF/"]},"downloads":{"classifiers":{
                "natives-linux":{"path":"n/l.jar","sha1":"e","size":5,"url":"https://x/l.jar"},
                "natives-windows-64":{"path":"n/w.jar","sha1":"e","size":5,"url":"https://x/w.jar"},
                "natives-osx":{"path":"n/o.jar","sha1":"e","size":5,"url":"https://x/o.jar"}}}}
        ]"#,
        )
        .unwrap();
        let dir = Path::new("libs");
        let r = resolve_libraries(&libs, dir).unwrap();
        assert_eq!(r.classpath, [dir.join("lzma/lzma/0.0.1/lzma-0.0.1.jar"), dir.join("org/lwjgl/lwjgl/3.4.3/lwjgl-3.4.3-natives-x.jar")]);
        assert_eq!(r.natives.len(), 1);
        assert_eq!(r.natives[0].1, ["META-INF/"]);
        assert_eq!(r.jobs.len(), 3);

        let bad: Vec<Library> = serde_json::from_str(r#"[{"name":"a:b:1","downloads":{"artifact":{"path":"../../fora.jar","sha1":"a","size":1,"url":"https://x/y.jar"}}}]"#).unwrap();
        assert!(resolve_libraries(&bad, dir).is_err());
    }
}
