//! Forge 1.7.10 no Java 21.
//!
//! O Forge 1.7.10 puro só abre no Java 8. Quem o leva ao Java moderno é o mod
//! lwjgl3ify, que vem no modpack com o perfil de abertura (bibliotecas, LWJGL 3,
//! argumentos do Java) e o `forgePatches` (substituto do LaunchWrapper + correções do
//! Forge). Lemos os dois direto do pack, então a versão usada é sempre a dele, sem nada
//! fixado aqui. Eles podem estar em dois lugares:
//!
//! - dentro do .jar do mod (o lwjgl3ify original, até o TEOF-7.6);
//! - em `versions/<nome>/<nome>.json` e `libraries/` (do TEOF-7.7 em diante o .jar do mod
//!   vem enxuto, sem eles; o perfil em `versions/` chegou no TEOF-7.9).
//!
//! O pack também traz `patches/` (Prism). Esse perfil não serve aqui: a classe de entrada
//! dele reorganiza a pasta do jogo.
//!
//! O Forge em si continua o do pack (`bin/modpack.jar`, formato Technic) ou, sem
//! ele, o 10.13.4.1614 oficial.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use super::minecraft::{maven_path, resolve_libraries, rules_allow, Library, Rule, FORGE_MAVEN};
use super::net::{Job, Net};
use super::progress::Progress;

const FORGE_NAME: &str = "net.minecraftforge:forge:1.7.10-10.13.4.1614-1.7.10";
const FORGE_UNIVERSAL: &str = "net/minecraftforge/forge/1.7.10-10.13.4.1614-1.7.10/forge-1.7.10-10.13.4.1614-1.7.10-universal.jar";
const FORGE_UNIVERSAL_SHA1: &str = "25fd97f72beca728112256938e03e8105b1b78cc";

/// Pasta, dentro do .jar do lwjgl3ify, com o perfil e o forgePatches.
const PROFILE_DIR: &str = "me/eigenraven/lwjgl3ify/relauncher/";

#[derive(Deserialize)]
struct Profile {
    id: String,
    #[serde(rename = "mainClass")]
    main_class: String,
    arguments: Arguments,
    libraries: Vec<Library>,
}

#[derive(Deserialize, Default)]
struct Arguments {
    #[serde(default)]
    game: Vec<Arg>,
    #[serde(default)]
    jvm: Vec<Arg>,
}

/// Argumento do JSON da Mojang: texto simples ou condicionado a regras (sistema, recursos).
#[derive(Deserialize)]
#[serde(untagged)]
enum Arg {
    Plain(String),
    Conditional { rules: Option<Vec<Rule>>, value: Values },
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Values {
    One(String),
    Many(Vec<String>),
}

fn resolve_args(args: Vec<Arg>) -> Vec<String> {
    let mut out = Vec::new();
    for a in args {
        match a {
            Arg::Plain(s) => out.push(s),
            Arg::Conditional { rules, value } if rules_allow(&rules) => match value {
                Values::One(s) => out.push(s),
                Values::Many(v) => out.extend(v),
            },
            Arg::Conditional { .. } => {}
        }
    }
    out
}

pub struct Forge {
    pub id: String,
    pub main_class: String,
    pub game_args: Vec<String>,
    /// argumentos do Java pedidos pelo lwjgl3ify e pelo pack (ainda com `${classpath}` etc.)
    pub jvm_args: Vec<String>,
    /// forgePatches, Forge e bibliotecas, nesta ordem
    pub classpath: Vec<PathBuf>,
    pub natives: Vec<(PathBuf, Vec<String>)>,
    pub jobs: Vec<Job>,
    pub from_pack: bool,
}

/// O que o launcher lê do lwjgl3ify do pack.
struct Lwjgl3ify {
    profile: Profile,
    /// None = o pack não trouxe uma cópia: baixa pelo endereço do perfil
    patches: Option<Vec<u8>>,
}

fn is_patches(l: &Library) -> bool {
    l.name.contains(":lwjgl3ify:")
}

fn read_entry(zip: &mut zip::ZipArchive<std::fs::File>, name: &str) -> Option<Vec<u8>> {
    let mut e = zip.by_name(name).ok()?;
    let mut buf = Vec::with_capacity(e.size() as usize);
    e.read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// Perfil que o pack traz pronto em `versions/<nome>/<nome>.json`, com o forgePatches em `libraries/`.
fn read_versions(instance: &Path) -> Result<Option<Lwjgl3ify>> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(instance.join("versions"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path().join(format!("{}.json", e.file_name().to_string_lossy())))
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    let mut unreadable = None;
    for file in files {
        let read = || -> Result<Profile> { Ok(serde_json::from_slice(&std::fs::read(&file)?)?) };
        let profile = match read() {
            Ok(p) => p,
            Err(e) => {
                unreadable = Some(e.context(format!("lendo o perfil do Java 21 em {}", file.display())));
                continue;
            }
        };
        // outras versões (ex.: o Minecraft puro) não abrem o pack no Java 21
        let Some(lib) = profile.libraries.iter().find(|l| is_patches(l)) else { continue };
        let patches = maven_path(&lib.name)
            .and_then(|p| p.rsplit('/').next().map(|n| instance.join("libraries").join(n)))
            .and_then(|p| std::fs::read(p).ok());
        return Ok(Some(Lwjgl3ify { profile, patches }));
    }
    unreadable.map_or(Ok(None), Err)
}

/// Acha o lwjgl3ify do pack (3.x em diante): perfil dentro do .jar em mods/ ou em versions/.
fn read_lwjgl3ify(instance: &Path) -> Result<Lwjgl3ify> {
    let mods = instance.join("mods");
    let mut jars: Vec<PathBuf> = [mods.clone(), mods.join("1.7.10")]
        .iter()
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flat_map(|rd| rd.flatten().map(|e| e.path()))
        .filter(|p| {
            let name = p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
            name.contains("lwjgl3ify") && name.ends_with(".jar")
        })
        .collect();
    jars.sort();
    for jar in &jars {
        let Ok(mut zip) = std::fs::File::open(jar).map_err(anyhow::Error::from).and_then(|f| Ok(zip::ZipArchive::new(f)?)) else { continue };
        let (Some(json), Some(patches)) = (read_entry(&mut zip, &format!("{PROFILE_DIR}version.json")), read_entry(&mut zip, &format!("{PROFILE_DIR}forgePatches.zip"))) else {
            continue;
        };
        let profile = serde_json::from_slice(&json).with_context(|| format!("lendo o perfil do Java 21 em {}", jar.display()))?;
        return Ok(Lwjgl3ify { profile, patches: Some(patches) });
    }
    if let (false, Some(found)) = (jars.is_empty(), read_versions(instance)?) {
        return Ok(found);
    }
    match jars.first() {
        Some(j) => bail!(
            "o modpack não trouxe o perfil do Java 21 (nem dentro do {}, nem em versions/); atualize o modpack para a versão mais nova ou use \"Verificar arquivos\"",
            j.file_name().unwrap_or_default().to_string_lossy()
        ),
        None => bail!("este modpack não traz o mod lwjgl3ify, que faz o Minecraft 1.7.10 abrir no Java 21; atualize o modpack para a versão mais nova"),
    }
}

/// Argumentos do Java que o próprio pack pede em `bin/version.json` (ex.: métodos que
/// o compilador do Java 21 não pode otimizar). Só opções soltas: classpath, pastas e
/// `--add-opens` já vêm do lwjgl3ify.
fn pack_jvm_args(raw: &[u8]) -> Vec<String> {
    #[derive(Deserialize)]
    struct PackJson {
        #[serde(default)]
        arguments: Arguments,
    }
    let Ok(p) = serde_json::from_slice::<PackJson>(raw) else { return Vec::new() };
    resolve_args(p.arguments.jvm).into_iter().filter(|a| (a.starts_with("-XX:") || a.starts_with("-D")) && !a.contains("${")).collect()
}

pub async fn plan(net: &Net, prog: &Progress, mc_root: &Path, instance: &Path) -> Result<Forge> {
    let libdir = mc_root.join("libraries");
    let inst = instance.to_path_buf();
    let Lwjgl3ify { profile, patches } = tokio::task::spawn_blocking(move || read_lwjgl3ify(&inst)).await??;

    // 1) forgePatches: precisa vir antes do Forge no classpath
    let is_forge = |l: &Library| l.name.starts_with("net.minecraftforge:forge:") || l.name.starts_with("net.minecraftforge:minecraftforge:");
    let mut jobs = Vec::new();
    let patches_jar = if let Some(patches) = patches {
        let rel = profile.libraries.iter().find(|l| is_patches(l)).and_then(|l| maven_path(&l.name)).unwrap_or_else(|| "lwjgl3ify-forgePatches.jar".into());
        let path = libdir.join(rel);
        if tokio::fs::read(&path).await.ok().as_deref() != Some(&patches[..]) {
            if let Some(p) = path.parent() {
                tokio::fs::create_dir_all(p).await?;
            }
            let tmp = path.with_extension("tmp");
            tokio::fs::write(&tmp, &patches).await?;
            tokio::fs::rename(&tmp, &path).await.context("preparando o Forge para o Java 21")?;
        }
        path
    } else {
        let mut lib = resolve_libraries(profile.libraries.iter().filter(|l| is_patches(l)), &libdir)?;
        jobs.append(&mut lib.jobs);
        lib.classpath.pop().context("o perfil do Java 21 do modpack não diz onde baixar o lwjgl3ify")?
    };

    // 2) o Forge: do pack ou o oficial
    let pack_jar = instance.join("bin").join("modpack.jar");
    let from_pack = tokio::fs::metadata(&pack_jar).await.is_ok_and(|m| m.is_file());
    let jar = if from_pack {
        pack_jar
    } else {
        let job = Job {
            urls: vec![format!("{FORGE_MAVEN}{FORGE_UNIVERSAL}")],
            path: libdir.join(maven_path(FORGE_NAME).unwrap_or_default()),
            sha1: vec![FORGE_UNIVERSAL_SHA1.into()],
            size: None,
        };
        if !Net::is_ok(&job, false).await {
            prog.set_current("Forge 10.13.4.1614");
            net.fetch(&job, prog).await?;
        }
        job.path
    };

    // 3) bibliotecas (LWJGL 3, Scala...)
    let libs = resolve_libraries(profile.libraries.iter().filter(|l| !is_patches(l) && !is_forge(l)), &libdir)?;
    let mut classpath = vec![patches_jar, jar];
    classpath.extend(libs.classpath);
    jobs.extend(libs.jobs);

    let mut jvm_args = resolve_args(profile.arguments.jvm);
    if from_pack {
        if let Ok(raw) = tokio::fs::read(instance.join("bin").join("version.json")).await {
            for a in pack_jvm_args(&raw) {
                if !jvm_args.contains(&a) {
                    jvm_args.push(a);
                }
            }
        }
    }

    Ok(Forge { id: profile.id, main_class: profile.main_class, game_args: resolve_args(profile.arguments.game), jvm_args, classpath, natives: libs.natives, jobs, from_pack })
}

/// Para o teste do release publicado: o pack em `instance` tem como abrir no Java 21?
#[cfg(test)]
pub(crate) fn check_pack(instance: &Path) -> Result<String> {
    read_lwjgl3ify(instance).map(|l| format!("{} ({})", l.profile.id, l.profile.main_class))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("forbidden-forge-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("inst/mods")).unwrap();
        std::fs::create_dir_all(d.join("inst/bin")).unwrap();
        d
    }

    fn jar(path: &Path, files: &[(&str, &str)]) {
        let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        for (n, c) in files {
            z.start_file(*n, zip::write::SimpleFileOptions::default()).unwrap();
            z.write_all(c.as_bytes()).unwrap();
        }
        z.finish().unwrap();
    }

    const PROFILE: &str = r#"{"id":"1.7.10-lwjgl3ify-3.1.2","mainClass":"rfb.Main",
        "arguments":{
            "game":["--username","${auth_player_name}",{"rules":[{"action":"allow","features":{"is_demo_user":true}}],"value":"--demo"}],
            "jvm":[{"rules":[{"action":"allow","os":{"arch":"x86"}}],"value":"-Xss1M"},"-cp","${classpath}","--add-opens","java.base/java.lang=ALL-UNNAMED"]},
        "libraries":[
            {"name":"com.github.GTNewHorizons:lwjgl3ify:3.1.2:forgePatches","downloads":{"artifact":{"sha1":"a","size":1,"url":"https://x/p.jar"}}},
            {"name":"net.minecraftforge:forge:1.7.10-10.13.4.1614-1.7.10:universal","downloads":{"artifact":{"sha1":"a","size":1,"url":"https://x/f.jar"}}},
            {"name":"lzma:lzma:0.0.1","downloads":{"artifact":{"path":"lzma/lzma.jar","sha1":"a","size":1,"url":"https://x/l.jar"}}}]}"#;

    #[tokio::test]
    async fn perfil_do_java_21_vem_do_mod_do_pack() {
        let dir = temp("perfil");
        let inst = dir.join("inst");
        jar(&inst.join("mods/lwjgl3ify-3.1.2.jar"), &[(&format!("{PROFILE_DIR}version.json"), PROFILE), (&format!("{PROFILE_DIR}forgePatches.zip"), "patches")]);
        std::fs::write(inst.join("bin/modpack.jar"), "forge do pack").unwrap();
        std::fs::write(
            inst.join("bin/version.json"),
            r#"{"libraries":[],"arguments":{"jvm":["-XX:CompileCommand=exclude,a/B.c","-cp","${classpath}","-Djava.library.path=${natives_directory}"]}}"#,
        )
        .unwrap();
        let net = Net::new(Default::default()).unwrap();
        let f = plan(&net, &Progress::default(), &dir.join("mc"), &inst).await.unwrap();
        assert!(f.from_pack);
        assert_eq!(f.main_class, "rfb.Main");
        assert_eq!(f.game_args, ["--username", "${auth_player_name}"]);
        assert_eq!(f.jvm_args, ["-cp", "${classpath}", "--add-opens", "java.base/java.lang=ALL-UNNAMED", "-XX:CompileCommand=exclude,a/B.c"]);
        // forgePatches primeiro, depois o Forge do pack; nada de baixar os dois
        assert_eq!(std::fs::read_to_string(&f.classpath[0]).unwrap(), "patches");
        assert_eq!(f.classpath[1], inst.join("bin/modpack.jar"));
        assert_eq!(f.classpath.len(), 3);
        assert_eq!(f.jobs.len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Do TEOF-7.7 em diante o .jar do mod vem sem o perfil e sem o forgePatches.
    #[tokio::test]
    async fn perfil_do_java_21_vem_de_versions_quando_o_mod_e_enxuto() {
        let dir = temp("versions");
        let inst = dir.join("inst");
        jar(&inst.join("mods/lwjgl3ify-3.1.2.jar"), &[(&format!("{PROFILE_DIR}Relauncher.class"), "x")]);
        std::fs::write(inst.join("bin/modpack.jar"), "forge do pack").unwrap();
        for (name, json) in [("1.7.10", r#"{"id":"1.7.10","mainClass":"puro.Main","arguments":{},"libraries":[]}"#), ("Quebrado", "{"), ("TEOF", PROFILE)] {
            std::fs::create_dir_all(inst.join("versions").join(name)).unwrap();
            std::fs::write(inst.join(format!("versions/{name}/{name}.json")), json).unwrap();
        }
        let net = Net::new(Default::default()).unwrap();

        // sem a cópia do pack: o forgePatches entra na lista de downloads
        let f = plan(&net, &Progress::default(), &dir.join("mc"), &inst).await.unwrap();
        assert_eq!(f.main_class, "rfb.Main");
        assert!(f.classpath[0].ends_with("lwjgl3ify-3.1.2-forgePatches.jar"));
        assert_eq!(f.jobs.len(), 2);
        assert_eq!(f.jobs[0].path, f.classpath[0]);

        // com a cópia do pack: nada a baixar além das outras bibliotecas
        std::fs::create_dir_all(inst.join("libraries")).unwrap();
        std::fs::write(inst.join("libraries/lwjgl3ify-3.1.2-forgePatches.jar"), "patches do pack").unwrap();
        let f = plan(&net, &Progress::default(), &dir.join("mc"), &inst).await.unwrap();
        assert_eq!(std::fs::read_to_string(&f.classpath[0]).unwrap(), "patches do pack");
        assert_eq!(f.classpath[1], inst.join("bin/modpack.jar"));
        assert_eq!(f.jobs.len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pack_sem_lwjgl3ify_explica_o_que_fazer() {
        let dir = temp("sem");
        let inst = dir.join("inst");
        let err = |i: &Path| read_lwjgl3ify(i).err().unwrap().to_string();
        assert!(err(&inst).contains("não traz o mod lwjgl3ify"));
        jar(&inst.join("mods/lwjgl3ify-1.5.0.jar"), &[("mcmod.info", "[]")]);
        assert!(err(&inst).contains("lwjgl3ify-1.5.0.jar"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
