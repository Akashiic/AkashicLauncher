//! Downloads verificados: arquivo temporário `.part`, SHA-1/SHA-256, novas
//! tentativas, URLs alternativas, retomada (arquivos grandes) e cancelamento.

use std::{
    collections::HashSet,
    future::Future,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use anyhow::{anyhow, bail, Context, Result};
use futures_util::{stream, StreamExt};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use tokio::{fs, io::AsyncWriteExt};

use super::progress::Progress;

pub const USER_AGENT: &str = concat!("ForbiddenLauncher/", env!("CARGO_PKG_VERSION"));

/// Erro usado quando o usuário cancela (a interface não mostra como falha).
#[derive(Debug)]
pub struct Cancelled;
impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("operação cancelada")
    }
}
impl std::error::Error for Cancelled {}

pub fn is_cancelled(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<Cancelled>())
}

/// Falha de rede (sem conexão, tempo esgotado, servidor com erro), e não de disco ou de conteúdo.
pub fn is_network(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<reqwest::Error>())
}

/// Vale repetir a mesma URL? 404/403 não mudam; 408 e 429 são passageiros.
pub fn is_retryable(e: &anyhow::Error) -> bool {
    e.chain()
        .find_map(|c| c.downcast_ref::<reqwest::Error>())
        .and_then(|e| e.status())
        .is_none_or(|s| !s.is_client_error() || matches!(s.as_u16(), 408 | 425 | 429))
}

/// Grava o arquivo inteiro e só volta com os dados no disco (aguenta queda de energia).
pub fn write_synced(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::File::create(path)?;
    f.write_all(data)?;
    f.sync_all()
}

/// Um arquivo a garantir no disco.
#[derive(Clone, Debug)]
pub struct Job {
    /// URLs em ordem de preferência (a primeira que funcionar vence).
    pub urls: Vec<String>,
    pub path: PathBuf,
    /// SHA-1 aceitos (vazio = sem verificação de hash).
    pub sha1: Vec<String>,
    pub size: Option<u64>,
}

#[derive(Clone)]
pub struct Net {
    client: reqwest::Client,
    cancel: Arc<AtomicBool>,
}

fn part_path(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

pub async fn sha1_file(path: &Path) -> Result<String> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || -> Result<String> {
        use std::io::Read;
        let mut f = std::fs::File::open(&path)?;
        let mut h = Sha1::new();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        Ok(hex::encode(h.finalize()))
    })
    .await?
}

pub async fn sha256_file(path: &Path) -> Result<String> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || -> Result<String> {
        use std::io::Read;
        let mut f = std::fs::File::open(&path)?;
        let mut h = Sha256::new();
        let mut buf = vec![0u8; 1024 * 1024];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        Ok(hex::encode(h.finalize()))
    })
    .await?
}

impl Net {
    pub fn new(cancel: Arc<AtomicBool>) -> Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(60))
            .pool_max_idle_per_host(16)
            .build()?;
        Ok(Self { client, cancel })
    }

    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    pub fn check(&self) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(Cancelled.into());
        }
        Ok(())
    }

    /// Espera `f`, mas desiste assim que o jogador cancela (mesmo com a rede parada).
    pub async fn or_cancel<F: Future>(&self, f: F) -> Result<F::Output> {
        tokio::pin!(f);
        loop {
            self.check()?;
            if let Ok(out) = tokio::time::timeout(Duration::from_millis(150), &mut f).await {
                return Ok(out);
            }
        }
    }

    /// Pausa entre tentativas, interrompida pelo cancelamento.
    pub async fn pause(&self, ms: u64) -> Result<()> {
        self.or_cancel(tokio::time::sleep(Duration::from_millis(ms))).await
    }

    /// O arquivo já está certo? Rápido: confere tamanho. Completo: confere o SHA-1.
    pub async fn is_ok(job: &Job, deep: bool) -> bool {
        let Ok(meta) = fs::metadata(&job.path).await else { return false };
        if !meta.is_file() {
            return false;
        }
        if let Some(size) = job.size {
            if meta.len() != size {
                return false;
            }
        }
        if deep && !job.sha1.is_empty() {
            return match sha1_file(&job.path).await {
                Ok(h) => job.sha1.iter().any(|x| x.eq_ignore_ascii_case(&h)),
                Err(_) => false,
            };
        }
        true
    }

    async fn try_fetch(&self, url: &str, job: &Job, prog: &Progress) -> Result<()> {
        if let Some(dir) = job.path.parent() {
            fs::create_dir_all(dir).await?;
        }
        let part = part_path(&job.path);
        let resp = self.or_cancel(self.client.get(url).send()).await??.error_for_status()?;
        let mut file = fs::File::create(&part).await?;
        let mut hasher = Sha1::new();
        let mut written = 0u64;
        let mut body = resp.bytes_stream();
        let res: Result<()> = async {
            while let Some(chunk) = self.or_cancel(body.next()).await? {
                let chunk = chunk?;
                hasher.update(&chunk);
                file.write_all(&chunk).await?;
                written += chunk.len() as u64;
                prog.add_bytes(chunk.len() as u64);
            }
            file.flush().await?;
            Ok(())
        }
        .await;
        drop(file);
        let res = res.and_then(|_| {
            if let Some(size) = job.size {
                if written != size {
                    bail!("tamanho inesperado ({written} de {size} bytes)");
                }
            }
            if !job.sha1.is_empty() {
                let h = hex::encode(hasher.finalize());
                if !job.sha1.iter().any(|x| x.eq_ignore_ascii_case(&h)) {
                    bail!("SHA-1 não confere");
                }
            }
            Ok(())
        });
        if let Err(e) = res {
            prog.sub_bytes(written);
            let _ = fs::remove_file(&part).await;
            return Err(e);
        }
        fs::rename(&part, &job.path).await?;
        Ok(())
    }

    /// Baixa um arquivo, tentando cada URL até 3 vezes.
    pub async fn fetch(&self, job: &Job, prog: &Progress) -> Result<()> {
        let mut last: Option<anyhow::Error> = None;
        for url in &job.urls {
            for attempt in 0..3u64 {
                self.check()?;
                match self.try_fetch(url, job, prog).await {
                    Ok(()) => return Ok(()),
                    Err(e) if is_cancelled(&e) => return Err(e),
                    Err(e) => {
                        let retry = is_retryable(&e);
                        last = Some(e.context(url.clone()));
                        if !retry {
                            break;
                        }
                        self.pause(400 * (attempt + 1)).await?;
                    }
                }
            }
        }
        let name = job.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        Err(last.unwrap_or_else(|| anyhow!("sem endereço de download")).context(format!("falha ao baixar {name}")))
    }

    /// Garante uma lista de arquivos: confere os existentes e baixa só o que falta,
    /// vários ao mesmo tempo. Retorna quantos foram baixados.
    pub async fn ensure_all(&self, jobs: Vec<Job>, prog: &Progress, deep: bool, parallel: usize) -> Result<usize> {
        // o mesmo arquivo pedido duas vezes seria baixado em paralelo por cima dele mesmo
        let mut seen = HashSet::new();
        let jobs: Vec<Job> = jobs.into_iter().filter(|j| seen.insert(j.path.clone())).collect();
        prog.set_totals(jobs.len() as u64, 0);
        // 1) conferência (rápida: só metadados; completa: SHA-1)
        let mut checks = stream::iter(jobs)
            .map(|job| async move {
                let ok = Net::is_ok(&job, deep).await;
                (job, ok)
            })
            .buffer_unordered(if deep { 8 } else { 64 });
        let mut missing = Vec::new();
        while let Some((job, ok)) = checks.next().await {
            self.check()?;
            if ok {
                prog.file_done();
            } else {
                prog.add_bytes_total(job.size.unwrap_or(0));
                missing.push(job);
            }
        }
        self.check()?;
        let count = missing.len();
        // 2) downloads em paralelo; a primeira falha definitiva interrompe os outros
        // (sem internet, esperar cada um dos arquivos falhar levaria muitos minutos)
        let mut results = stream::iter(missing)
            .map(|job| async move {
                if let Some(name) = job.path.file_name() {
                    prog.set_current(name.to_string_lossy());
                }
                let r = self.fetch(&job, prog).await;
                if r.is_ok() {
                    prog.file_done();
                }
                r
            })
            .buffer_unordered(parallel);
        while let Some(r) = results.next().await {
            r?;
        }
        Ok(count)
    }

    /// Download grande com retomada (Range) e SHA-256 opcional — o .zip do modpack.
    pub async fn fetch_resumable(&self, url: &str, path: &Path, size: Option<u64>, sha256: Option<&str>, prog: &Progress) -> Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).await?;
        }
        let part = part_path(path);
        prog.set_totals(1, size.unwrap_or(0));
        let mut attempt = 0u64;
        loop {
            self.check()?;
            let mut have = fs::metadata(&part).await.map(|m| m.len()).unwrap_or(0);
            if let Some(size) = size {
                if have > size {
                    let _ = fs::remove_file(&part).await;
                    have = 0;
                } else if have == size && size > 0 {
                    // já estava completo (launcher fechado antes da conferência): pedir
                    // "do fim em diante" faria o servidor responder 416 para sempre
                    prog.sub_bytes(u64::MAX);
                    prog.add_bytes(have);
                    break;
                }
            }
            prog.sub_bytes(u64::MAX);
            prog.add_bytes(have);
            let res: Result<()> = async {
                let mut req = self.client.get(url);
                if have > 0 {
                    req = req.header(reqwest::header::RANGE, format!("bytes={have}-"));
                }
                let resp = self.or_cancel(req.send()).await??;
                if have > 0 && resp.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
                    let _ = fs::remove_file(&part).await;
                    bail!("o servidor recusou a retomada; recomeçando o download");
                }
                let resp = resp.error_for_status()?;
                let resumed = resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
                if size.is_none() {
                    if let Some(len) = resp.content_length() {
                        prog.set_totals(1, len + if resumed { have } else { 0 });
                    }
                }
                let mut file = if resumed {
                    fs::OpenOptions::new().append(true).open(&part).await?
                } else {
                    prog.sub_bytes(u64::MAX);
                    fs::File::create(&part).await?
                };
                let mut body = resp.bytes_stream();
                while let Some(chunk) = self.or_cancel(body.next()).await? {
                    let chunk = chunk?;
                    file.write_all(&chunk).await?;
                    prog.add_bytes(chunk.len() as u64);
                }
                file.flush().await?;
                Ok(())
            }
            .await;
            match res {
                Ok(()) => break,
                Err(e) if is_cancelled(&e) => return Err(e),
                Err(e) if attempt >= 5 || !is_retryable(&e) => return Err(e),
                Err(_) => {
                    // só conta tentativas seguidas sem baixar nada
                    let now = fs::metadata(&part).await.map(|m| m.len()).unwrap_or(0);
                    attempt = if now > have { 1 } else { attempt + 1 };
                    self.pause(attempt.min(5) * 1000).await?;
                }
            }
        }
        let len = fs::metadata(&part).await?.len();
        if let Some(size) = size {
            if len != size {
                if len > size {
                    let _ = fs::remove_file(&part).await;
                }
                bail!("o arquivo baixado tem {len} bytes, esperado {size}");
            }
        }
        if let Some(expected) = sha256 {
            prog.set_current("Conferindo SHA-256");
            let h = sha256_file(&part).await?;
            if !h.eq_ignore_ascii_case(expected) {
                let _ = fs::remove_file(&part).await;
                bail!("o SHA-256 do arquivo baixado não confere com o oficial");
            }
        }
        fs::rename(&part, path).await.context("salvando o download")?;
        prog.file_done();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::atomic::AtomicUsize;

    /// Servidor HTTP mínimo: responde cada pedido com o que `reply` devolver.
    pub(crate) fn serve(reply: impl Fn(&str) -> Vec<u8> + Send + Sync + 'static) -> String {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        let reply = Arc::new(reply);
        std::thread::spawn(move || {
            for mut c in server.incoming().flatten() {
                let reply = reply.clone();
                std::thread::spawn(move || {
                    let mut req = Vec::new();
                    let mut buf = [0u8; 2048];
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        match c.read(&mut buf) {
                            Ok(n) if n > 0 => req.extend_from_slice(&buf[..n]),
                            _ => return,
                        }
                    }
                    let _ = c.write_all(&reply(&String::from_utf8_lossy(&req)));
                });
            }
        });
        url
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("forbidden-net-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn net() -> (Net, Arc<AtomicBool>) {
        let c = Arc::new(AtomicBool::new(false));
        (Net::new(c.clone()).unwrap(), c)
    }

    #[tokio::test]
    async fn download_ja_completo_nao_trava_na_retomada() {
        let dir = tmp("completo");
        let url = serve(|_| b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec());
        let path = dir.join("pack.zip");
        std::fs::write(part_path(&path), b"0123456789").unwrap();
        let sha = hex::encode(Sha256::digest(b"0123456789"));
        net().0.fetch_resumable(&url, &path, Some(10), Some(&sha), &Progress::default()).await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"0123456789");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn retomada_recusada_recomeca_do_zero() {
        let dir = tmp("recusada");
        let url = serve(|req| {
            if req.to_ascii_lowercase().contains("range:") {
                b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            } else {
                b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnovo".to_vec()
            }
        });
        let path = dir.join("pack.zip");
        std::fs::write(part_path(&path), b"resto de outro arquivo").unwrap();
        net().0.fetch_resumable(&url, &path, None, None, &Progress::default()).await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"novo");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn primeira_falha_interrompe_a_fila() {
        let dir = tmp("falha");
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let url = serve(move |_| {
            h.fetch_add(1, Ordering::Relaxed);
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        });
        let jobs = (0..200).map(|i| Job { urls: vec![url.clone()], path: dir.join(format!("{i}")), sha1: vec![], size: None }).collect();
        assert!(net().0.ensure_all(jobs, &Progress::default(), false, 4).await.is_err());
        assert!(hits.load(Ordering::Relaxed) < 50, "a fila continuou depois da falha");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cancelar_funciona_com_a_rede_parada() {
        let dir = tmp("cancelar");
        let url = serve(|_| {
            std::thread::sleep(Duration::from_secs(20));
            Vec::new()
        });
        let (net, cancel) = net();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            cancel.store(true, Ordering::Relaxed);
        });
        let started = std::time::Instant::now();
        let job = Job { urls: vec![url], path: dir.join("a"), sha1: vec![], size: None };
        let e = net.fetch(&job, &Progress::default()).await.unwrap_err();
        assert!(is_cancelled(&e), "{e:#}");
        assert!(started.elapsed() < Duration::from_secs(3));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
