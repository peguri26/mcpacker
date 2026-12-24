use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures::stream::{self, StreamExt};
use reqwest::{Url, header::HeaderValue};

use crate::core::config::Config;
use crate::mc::source::{Route, SourceId};
use crate::server_pack::sources::{self, CurseForgeProvider, CurseForgeSource, DownloadOrigin};

use super::artifact::{self, DownloadAccess, HashAlgorithm};
use super::provider::{DownloadProvider, mirror_source_name, provider_for};

const MAX_ATTEMPTS: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpStatus {
    pub status: u16,
    pub url: String,
}

impl std::fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}: {}", self.status, self.url)
    }
}
impl std::error::Error for HttpStatus {}
pub fn is_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<HttpStatus>()
        .is_some_and(|s| s.status == 404)
}

#[derive(Clone)]
pub struct Downloader {
    pub client: reqwest::Client,
    pub provider: Arc<dyn DownloadProvider>,
    pub concurrency: usize,
    pub curseforge: CurseForgeAccess,
}

#[derive(Clone)]
pub struct CurseForgeAccess {
    pub route: Route,
    base: &'static str,
    credential: Option<HeaderValue>,
}
impl CurseForgeAccess {
    fn provider(&self) -> CurseForgeProvider {
        if self.route == Route::Official {
            CurseForgeProvider::Official
        } else {
            CurseForgeProvider::Mcim
        }
    }
    pub fn capabilities(&self) -> crate::mc::source::Capabilities {
        let mut caps = SourceId::CurseForge.capabilities(self.route);
        if !self.available() {
            caps.hash_lookup = false;
        }
        caps
    }
    pub fn available(&self) -> bool {
        self.ensure_available().is_ok()
    }
    fn ensure_available(&self) -> Result<()> {
        self.provider().ensure_registered()?;
        if self.route == Route::Official && self.credential.is_none() {
            bail!(
                "CurseForge official source requires a valid authorized CURSEFORGE_API_KEY or mcv curseforge-key"
            );
        }
        Ok(())
    }
    pub fn from_config(cfg: &Config) -> Self {
        let key = sources::key_from_config(cfg);
        match CurseForgeSource::from_config(cfg).resolve(key.is_some()) {
            CurseForgeProvider::Mcim => Self {
                route: Route::Mirror,
                base: sources::MCIM_API,
                credential: None,
            },
            CurseForgeProvider::Official => Self {
                route: Route::Official,
                base: sources::CURSEFORGE_API,
                credential: sources::key_header(key).ok(),
            },
        }
    }
    fn access(&self) -> DownloadAccess<'_> {
        DownloadAccess {
            origin: if self.route == Route::Official {
                DownloadOrigin::CurseForgeOfficial
            } else {
                DownloadOrigin::Mcim
            },
            api_key: self.credential.as_ref(),
        }
    }
}

pub(crate) fn resolve_proxy(cfg: &Config) -> Option<String> {
    if !cfg.proxy_url.is_empty() {
        return Some(cfg.proxy_url.clone());
    }
    for var in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
        if let Ok(v) = std::env::var(var)
            && !v.is_empty()
        {
            return Some(v);
        }
    }
    None
}

#[derive(Clone, Debug)]
pub struct Job {
    pub url: String,
    pub dest: PathBuf,
    pub sha1: Option<String>,
}

fn safe_host(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| "invalid URL".into())
}

fn anonymous() -> DownloadAccess<'static> {
    DownloadAccess {
        origin: DownloadOrigin::Modrinth,
        api_key: None,
    }
}

impl Downloader {
    pub fn new(cfg: &Config) -> Self {
        let proxy = resolve_proxy(cfg);
        let client = artifact::artifact_client(proxy.as_deref()).unwrap_or_else(|_| {
            crate::util::warn("ignoring unusable proxy; downloading directly");
            artifact::artifact_client(None).expect("failed to build HTTP client")
        });
        Self {
            client,
            provider: Arc::from(provider_for(cfg)),
            concurrency: cfg.concurrency.max(1),
            curseforge: CurseForgeAccess::from_config(cfg),
        }
    }

    pub async fn get_text(&self, url: &str) -> Result<String> {
        let response = artifact::fetch_download(&self.client, url, anonymous()).await?;
        Self::response_text(response, url).await
    }

    pub async fn get_text_or_none(&self, url: &str) -> Result<Option<String>> {
        match self.get_text(url).await {
            Ok(text) => Ok(Some(text)),
            Err(e) if is_not_found(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn response_text(resp: reqwest::Response, url: &str) -> Result<String> {
        if !resp.status().is_success() {
            return Err(HttpStatus {
                status: resp.status().as_u16(),
                url: safe_host(url),
            }
            .into());
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(reqwest::Error::without_url)
            .context("failed to read response bytes")?;
        String::from_utf8(bytes.to_vec()).context("response is not UTF-8")
    }

    pub(crate) async fn curseforge_json(
        &self,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<String> {
        self.curseforge.ensure_available()?;
        if !path.starts_with('/') || path.starts_with("//") {
            bail!("invalid CurseForge API path");
        }
        let url = format!("{}{path}", self.curseforge.base);
        let parsed = Url::parse(&url)?;
        let expected_host = if self.curseforge.route == Route::Official {
            "api.curseforge.com"
        } else {
            "mod.mcimirror.top"
        };
        if parsed.scheme() != "https"
            || parsed.host_str() != Some(expected_host)
            || parsed.port_or_known_default() != Some(443)
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.fragment().is_some()
        {
            bail!("invalid CurseForge metadata endpoint");
        }
        let mut req = match body {
            Some(body) => self.client.post(parsed).json(body),
            None => self.client.get(parsed),
        }
        .header("Accept", "application/json");
        if self.curseforge.route == Route::Official
            && let Some(key) = &self.curseforge.credential
        {
            req = req.header("x-api-key", key.clone());
        }
        let resp = req.send().await.map_err(reqwest::Error::without_url)?;
        if self.curseforge.route == Route::Mirror {
            match resp.status().as_u16() {
                404 => bail!(
                    "MCIM cache miss (404); retry later or explicitly use the official source with an authorized key"
                ),
                429 => bail!("MCIM rate limit (429); retry later"),
                _ => {}
            }
        }
        Self::response_text(resp, &url).await
    }

    pub async fn download_to(
        &self,
        url: &str,
        dest: &Path,
        expected_sha1: Option<&str>,
    ) -> Result<u64> {
        self.download_from(url, dest, expected_sha1, anonymous(), true)
            .await
    }

    pub async fn download_curseforge_to(
        &self,
        project: &str,
        file_id: &str,
        url: &str,
        dest: &Path,
        sha1: &str,
    ) -> Result<u64> {
        if sha1.len() != 40 || !sha1.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("CurseForge locked artifact requires a valid SHA-1");
        }
        // Verified local content can still be used offline; only a network transfer needs
        // currently available official or registered mirror file metadata.
        if dest.is_file() && artifact::verify_hash(dest, Some((HashAlgorithm::Sha1, sha1))).await? {
            return Ok(0);
        }
        self.curseforge.ensure_available()?;
        let resolved =
            crate::mc::curseforge::resolve_locked_download(self, project, file_id, url, sha1)
                .await?;
        self.download_from(&resolved, dest, Some(sha1), self.curseforge.access(), false)
            .await
    }

    async fn download_from(
        &self,
        url: &str,
        dest: &Path,
        expected_sha1: Option<&str>,
        access: DownloadAccess<'_>,
        allow_mirror: bool,
    ) -> Result<u64> {
        let expected = expected_sha1.map(|sha| (HashAlgorithm::Sha1, sha));
        if let Some(sha) = expected_sha1
            && (sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            bail!("invalid SHA-1 checksum");
        }
        if dest.exists() && artifact::verify_hash(dest, expected).await? {
            return Ok(0);
        }
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let parent = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let staging = tempfile::tempdir_in(parent)?;
        let tmp = staging.path().join("download.part");
        let targets = if allow_mirror {
            self.provider.targets(url, expected_sha1)
        } else {
            vec![url.to_owned()]
        };
        let mut last = None;
        let attempts = if access.origin == DownloadOrigin::Mcim {
            1
        } else {
            MAX_ATTEMPTS
        };
        for attempt in 0..attempts {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(500 * attempt as u64)).await;
            }
            for target in &targets {
                let mirrored = target != url;
                // A failed or corrupt mirror is tried once; subsequent retries go to the
                // publisher rather than repeatedly consuming unaffiliated mirror capacity.
                if mirrored && attempt > 0 {
                    continue;
                }
                if mirrored {
                    let source = mirror_source_name(target).unwrap_or("Configured mirror");
                    crate::util::info(format!("download source: {source} ({})", safe_host(target)));
                } else if targets.len() > 1 && attempt == 0 {
                    crate::util::info(format!("download source: official ({})", safe_host(target)));
                }
                let result = async {
                    let response = artifact::fetch_download(&self.client, target, access).await?;
                    if !response.status().is_success() {
                        return Err(HttpStatus {
                            status: response.status().as_u16(),
                            url: safe_host(target),
                        }
                        .into());
                    }
                    let (written, ok) =
                        artifact::stream_to(response, &tmp, expected, |_| {}).await?;
                    if !ok {
                        bail!("artifact checksum mismatch");
                    }
                    tokio::fs::rename(&tmp, dest).await?;
                    Ok(written)
                }
                .await;
                match result {
                    Ok(bytes) => return Ok(bytes),
                    Err(e) => {
                        if mirrored {
                            let source = mirror_source_name(target).unwrap_or("Configured mirror");
                            crate::util::warn(format!(
                                "{source} download or checksum verification failed; trying the next source"
                            ));
                        }
                        let _ = tokio::fs::remove_file(&tmp).await;
                        if access.origin != DownloadOrigin::Modrinth
                            && e.downcast_ref::<HttpStatus>()
                                .is_some_and(|e| matches!(e.status, 401 | 403 | 404 | 429))
                        {
                            return Err(e);
                        }
                        last = Some(e);
                    }
                }
            }
        }
        Err(last.expect("at least one download source"))
    }

    pub async fn download_many(&self, jobs: Vec<Job>) -> Result<usize> {
        let results = stream::iter(jobs)
            .map(|job| async move {
                let r = self
                    .download_to(&job.url, &job.dest, job.sha1.as_deref())
                    .await;
                (job.dest, r)
            })
            .buffer_unordered(self.concurrency)
            .collect::<Vec<_>>()
            .await;
        let mut done = 0;
        let mut errors = Vec::new();
        for (dest, r) in results {
            match r {
                Ok(_) => done += 1,
                Err(e) => errors.push(format!("{}: {e:#}", dest.display())),
            }
        }
        if !errors.is_empty() {
            bail!(
                "{} files failed to download:\n{}",
                errors.len(),
                errors.join("\n")
            );
        }
        Ok(done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_url_never_rewrites_to_bypass_curseforge_credentials() {
        let dl = Downloader::new(&Config::default());
        let url = "https://edge.forgecdn.net/files/9027/820/jei.jar";
        assert_eq!(dl.provider.targets(url, Some(&"a".repeat(40))), [url]);
    }

    #[tokio::test]
    async fn rejected_mirror_bytes_fall_back_to_verified_official_artifact() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        struct FixtureProvider(String);
        impl DownloadProvider for FixtureProvider {
            fn targets(&self, url: &str, _: Option<&str>) -> Vec<String> {
                vec![self.0.clone(), url.to_owned()]
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let mirror = format!("{base}/mirror");
        let official = format!("{base}/official");
        let server = tokio::spawn(async move {
            for (path, data) in [("/mirror", b"evil"), ("/official", b"good")] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    header.push(stream.read_u8().await.unwrap());
                }
                let request = String::from_utf8(header).unwrap();
                assert!(request.starts_with(&format!("GET {path} ")));
                assert!(!request.to_ascii_lowercase().contains("x-api-key"));
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
                stream.write_all(data).await.unwrap();
            }
        });
        let dl = Downloader {
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            provider: Arc::new(FixtureProvider(mirror)),
            ..Downloader::new(&Config::default())
        };
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("library.jar");
        std::fs::write(&dest, b"old damaged file").unwrap();
        assert_eq!(
            dl.download_to(&official, &dest, Some(&crate::util::sha1_hex(b"good")))
                .await
                .unwrap(),
            4
        );
        server.await.unwrap();
        assert_eq!(std::fs::read(dest).unwrap(), b"good");
    }

    #[test]
    fn a_missing_resource_is_told_apart_from_a_failed_request() {
        let missing = anyhow::Error::new(HttpStatus {
            status: 404,
            url: "https://example.com/x".to_string(),
        });
        assert!(is_not_found(&missing));
        let forbidden = anyhow::Error::new(HttpStatus {
            status: 403,
            url: "https://example.com/x".to_string(),
        });
        assert!(!is_not_found(&forbidden));
        assert!(!is_not_found(&anyhow::anyhow!("timed out")));
        assert_eq!(missing.to_string(), "HTTP 404: https://example.com/x");
    }

    #[tokio::test]
    async fn mcim_metadata_and_generic_mirror_url_are_blocked_before_network() {
        let cfg = Config {
            curseforge_source: "mcim".to_owned(),
            ..Config::default()
        };
        let dl = Downloader::new(&cfg);
        assert!(
            dl.curseforge_json("/mods/1", None)
                .await
                .unwrap_err()
                .to_string()
                .contains("registration")
        );
        assert!(
            dl.get_text("https://mod.mcimirror.top/curseforge/v1/mods/1")
                .await
                .unwrap_err()
                .to_string()
                .contains("registration")
        );
    }

    #[tokio::test]
    async fn existing_verified_artifact_can_be_reused_without_curseforge_access() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("fixture.jar");
        std::fs::write(&file, b"fixture").unwrap();
        let hash = crate::util::sha1_hex(b"fixture");
        let cfg = Config {
            curseforge_source: "mcim".into(),
            ..Config::default()
        };
        let dl = Downloader::new(&cfg);
        assert_eq!(
            dl.download_curseforge_to(
                "cf:1",
                "2",
                "https://edge.forgecdn.net/files/0/2/fixture.jar",
                &file,
                &hash
            )
            .await
            .unwrap(),
            0
        );
    }
}
