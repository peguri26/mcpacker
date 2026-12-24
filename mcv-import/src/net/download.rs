use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures::stream::{self, StreamExt};

use crate::core::config::Config;
use crate::util;

use super::provider::{DownloadProvider, provider_for};
use crate::mc::source::{Route, SourceId};

/// The host CurseForge's API hands out for its files, and the host that actually serves them to a
/// request without an API key.
///
/// Verified October 2026: the API still reports `edge.forgecdn.net`, and a ranged GET of the same
/// path answers 404 there while `mediafilez` answers 206 with no credential. Downloads from mcv carry
/// no key — a key attributes traffic, and we do not ask the user for one — so the host is swapped
/// rather than letting every CurseForge install fail.
pub fn keyless_cdn(url: &str) -> String {
    const EDGE: &str = "https://edge.forgecdn.net";
    match url.strip_prefix(EDGE) {
        // Only a real path separator follows the host: `edge.forgecdn.net.evil.example` is not it.
        Some(rest) if rest.starts_with('/') => {
            format!("https://mediafilez.forgecdn.net{rest}")
        }
        _ => url.to_string(),
    }
}

/// Retry budget per file: a stalled or truncated transfer is retried before giving up
const MAX_ATTEMPTS: usize = 3;

/// A response that is an answer rather than a failure.
///
/// "No file is registered under this hash" is how a registry says it does not know something, and
/// the caller has to be able to tell that apart from "the request failed". Matching on the text of
/// an error would break the moment the message is reworded, so the status stays structured.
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

/// Whether this failure means "the registry does not have it", which is not an error.
pub fn is_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<HttpStatus>()
        .is_some_and(|s| s.status == 404)
}

#[derive(Clone)]
pub struct Downloader {
    pub client: reqwest::Client,
    pub provider: Arc<dyn DownloadProvider>,
    pub concurrency: usize,
    /// Where CurseForge metadata comes from, and with what credential.
    pub curseforge: CurseForgeAccess,
}

/// Which CurseForge route this install reads through.
///
/// Chosen once, from the configuration, because it decides what can be asked: the official API
/// answers fingerprint lookups but wants a key, and the community mirror needs no key and has no
/// such endpoint. Deciding it per call would let two parts of one run disagree.
#[derive(Clone, Debug)]
pub struct CurseForgeAccess {
    pub route: Route,
    pub base: String,
    /// Present only on the official route.
    pub key: Option<String>,
}

const CURSEFORGE_API: &str = "https://api.curseforge.com/v1";
/// A mirror run by the community, reached without a key of our own. Its project asks integrators to
/// identify themselves, which the request user agent does, and it is only used for metadata:
/// artifact downloads stay pointed at the official CDN.
const CURSEFORGE_MIRROR: &str = "https://mod.mcimirror.top/curseforge/v1";

impl CurseForgeAccess {
    /// What this route can be asked, for callers deciding whether asking is even possible.
    pub fn capabilities(&self) -> crate::mc::source::Capabilities {
        SourceId::CurseForge.capabilities(self.route)
    }

    /// The one place that decides which route is in use, so the client and the report of what the
    /// install can do cannot disagree about it.
    pub fn from_config(cfg: &Config) -> Self {
        match cfg.curseforge_key.trim().is_empty() {
            true => CurseForgeAccess {
                route: Route::Mirror,
                base: CURSEFORGE_MIRROR.to_string(),
                key: None,
            },
            false => CurseForgeAccess {
                route: Route::Official,
                base: CURSEFORGE_API.to_string(),
                key: Some(cfg.curseforge_key.clone()),
            },
        }
    }

    /// The headers every CurseForge request needs.
    ///
    /// The mirror asks to be told who is calling; that identity is the request user agent the
    /// whole client already sends, so there is nothing extra to fake here.
    pub fn headers(&self) -> Vec<(&'static str, String)> {
        let mut headers = Vec::new();
        if let Some(key) = &self.key {
            headers.push(("x-api-key", key.clone()));
        }
        headers
    }
}

/// 代理解析：config.proxy-url > HTTPS_PROXY/ALL_PROXY 环境变量 > 默认 127.0.0.1:7890
/// Resolve proxy: config.proxy-url > HTTPS_PROXY/ALL_PROXY environment variables.
///
/// There is deliberately no hardcoded fallback: a remote headless server has no
/// local proxy listening, and defaulting to one turns every request into a
/// confusing "tunnel error: connection refused" instead of a direct connection.
fn resolve_proxy(cfg: &Config) -> Option<String> {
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

impl Downloader {
    pub fn new(cfg: &Config) -> Self {
        let mut builder = reqwest::Client::builder()
            .user_agent(format!("mcv/{}", env!("CARGO_PKG_VERSION")))
            // A stalled transfer must fail and be retried instead of hanging forever.
            // `read_timeout` resets on every successful read, so it only trips when a
            // connection goes silent — slow-but-progressing downloads are unaffected.
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(60));
        if let Some(proxy) = resolve_proxy(cfg) {
            match reqwest::Proxy::all(&proxy) {
                Ok(p) => builder = builder.proxy(p),
                // An unusable proxy-url used to be dropped in silence, leaving the user with a
                // censored network and no hint why nothing downloads.
                Err(e) => crate::util::warn(format!(
                    "ignoring unusable proxy '{proxy}' ({e}); downloading directly"
                )),
            }
        }
        let client = builder.build().expect("failed to build HTTP client");
        Downloader {
            client,
            provider: Arc::from(provider_for(cfg)),
            concurrency: cfg.concurrency.max(1),
            curseforge: CurseForgeAccess::from_config(cfg),
        }
    }

    pub fn rewrite(&self, url: &str) -> String {
        keyless_cdn(&self.provider.rewrite(url))
    }

    pub async fn get_text(&self, url: &str) -> Result<String> {
        let bytes = self.fetch(url, None).await?;
        String::from_utf8(bytes).context("响应不是 UTF-8")
    }

    /// Like `get_text`, but a 404 is an answer (`None`) instead of an error.
    ///
    /// For lookups whose expected outcome is "nothing here" — a file hash no project claims, for
    /// instance — the alternative is a caller that cannot distinguish a negative answer from a
    /// broken network, which is exactly the distinction the tri-state rule rests on.
    pub async fn get_text_or_none(&self, url: &str) -> Result<Option<String>> {
        match self.get_text(url).await {
            Ok(text) => Ok(Some(text)),
            Err(e) if is_not_found(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// A metadata GET with headers, which is what an API that wants a key looks like.
    ///
    /// Deliberately *not* routed through the artifact mirror: a mirror for downloads is not a
    /// mirror for a metadata API, and rewriting the host there would send an API key somewhere it
    /// was never meant to go.
    pub async fn get_text_with(&self, url: &str, headers: &[(&str, &str)]) -> Result<String> {
        let mut last: Option<anyhow::Error> = None;
        for attempt in 0..2 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(500 * attempt as u64)).await;
            }
            match self.get_once_with(url, headers).await {
                Ok(bytes) => return String::from_utf8(bytes).context("响应不是 UTF-8"),
                Err(e) => last = Some(e),
            }
        }
        Err(last.expect("循环至少执行一次"))
    }

    /// A metadata POST with headers, for an API that takes its input in the body.
    pub async fn post_json_with(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: &serde_json::Value,
    ) -> Result<String> {
        let mut last: Option<anyhow::Error> = None;
        for attempt in 0..2 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(500 * attempt as u64)).await;
            }
            let mut req = self.client.post(url).json(body);
            for (name, value) in headers {
                req = req.header(*name, *value);
            }
            match req.send().await {
                Ok(resp) if resp.status().is_success() => {
                    // Strict, like the GET path: a response that is not UTF-8 is a broken response,
                    // and lossy bytes only turn into a vaguer JSON error two lines later.
                    let bytes = resp
                        .bytes()
                        .await
                        .context("failed to read response bytes")?;
                    return String::from_utf8(bytes.to_vec()).context("响应不是 UTF-8");
                }
                Ok(resp) => {
                    last = Some(
                        HttpStatus {
                            status: resp.status().as_u16(),
                            url: url.to_string(),
                        }
                        .into(),
                    );
                }
                Err(e) => last = Some(anyhow::Error::new(e).context(format!("request failed: {url}"))),
            }
        }
        Err(last.expect("循环至少执行一次"))
    }

    async fn get_once_with(&self, url: &str, headers: &[(&str, &str)]) -> Result<Vec<u8>> {
        let mut req = self.client.get(url);
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("request failed: {url}"))?;
        if !resp.status().is_success() {
            return Err(HttpStatus {
                status: resp.status().as_u16(),
                url: url.to_string(),
            }
            .into());
        }
        Ok(resp
            .bytes()
            .await
            .context("failed to read response bytes")?
            .to_vec())
    }

    /// 下载到 dest；已存在且 sha1 正确则跳过；失败重试一次
    ///
    /// Returns the bytes actually transferred, 0 when the file was already there and correct.
    /// A caller that budgets its traffic gets a measured number rather than a claimed one: the
    /// registry's idea of a file's size is remote metadata, and a corrupt cached file is
    /// re-fetched here without anyone being able to guess that from the outside.
    pub async fn download_to(
        &self,
        url: &str,
        dest: &Path,
        expected_sha1: Option<&str>,
    ) -> Result<u64> {
        if dest.exists() {
            match expected_sha1 {
                Some(sha) if util::sha1_file(dest)? == sha => return Ok(0),
                Some(_) => {} // sha1 不符：文件损坏，重新下载
                None => return Ok(0),
            }
        }
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let tmp = dest.with_extension(format!("tmp.{}", util::uuid_v4()));
        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 0..MAX_ATTEMPTS {
            if attempt > 0 {
                // brief backoff so a flaky mirror does not burn every attempt at once
                tokio::time::sleep(Duration::from_millis(500 * attempt as u64)).await;
            }
            match self.fetch(url, expected_sha1).await {
                Ok(bytes) => {
                    let written = bytes.len() as u64;
                    tokio::fs::write(&tmp, &bytes).await?;
                    tokio::fs::rename(&tmp, dest).await?;
                    return Ok(written);
                }
                Err(e) => {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.expect("循环至少执行一次"))
    }

    /// 并发下载一批，全部成功才返回；打印进度
    pub async fn download_many(&self, jobs: Vec<Job>) -> Result<usize> {
        let _total = jobs.len();
        let mut done = 0usize;
        let results = stream::iter(jobs)
            .map(|job| {
                let url = job.url;
                let dest = job.dest;
                let sha1 = job.sha1;
                async move {
                    let r = self.download_to(&url, &dest, sha1.as_deref()).await;
                    (url, r)
                }
            })
            .buffer_unordered(self.concurrency)
            .collect::<Vec<_>>()
            .await;
        let mut errors = Vec::new();
        for (url, r) in results {
            match r {
                Ok(_) => done += 1,
                Err(e) => errors.push(format!("{url}: {e:#}")),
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

    async fn fetch(&self, url: &str, expected_sha1: Option<&str>) -> Result<Vec<u8>> {
        let rewritten = self.rewrite(url);
        // 镜像优先，失败自动回退官方源
        let targets: Vec<&str> = if rewritten == url {
            vec![url]
        } else {
            vec![rewritten.as_str(), url]
        };
        let mut last_err: Option<anyhow::Error> = None;
        for t in targets {
            match self.fetch_once(t, expected_sha1).await {
                Ok(bytes) => return Ok(bytes),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.expect("至少一个下载源"))
    }

    async fn fetch_once(&self, url: &str, expected_sha1: Option<&str>) -> Result<Vec<u8>> {
        let resp = self
            .client
            .get(url)
            .send()
            .await
            .with_context(|| format!("request failed: {url}"))?;
        if !resp.status().is_success() {
            // Structured so a caller can treat "the registry does not know this" as an answer.
            return Err(HttpStatus {
                status: resp.status().as_u16(),
                url: url.to_string(),
            }
            .into());
        }
        let bytes = resp
            .bytes()
            .await
            .context("failed to read response bytes")?;
        if let Some(sha) = expected_sha1 {
            let got = util::sha1_hex(&bytes);
            if got != sha {
                bail!("sha1 checksum mismatch for {url} (expected {sha}, got {got})");
            }
        }
        Ok(bytes.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_curseforge_file_moves_to_the_host_that_serves_it_without_a_key() {
        // The API hands out `edge.forgecdn.net`, and a request without a key gets 404 from it while
        // the same path on `mediafilez` answers. Downloads here carry no key, so the host is what
        // has to change.
        assert_eq!(
            keyless_cdn(
                "https://edge.forgecdn.net/files/9027/820/jei-1.21.1-fabric-19.51.0.418.jar"
            ),
            "https://mediafilez.forgecdn.net/files/9027/820/jei-1.21.1-fabric-19.51.0.418.jar"
        );
        // Everything else is left alone, including a host that merely starts with the same text.
        for url in [
            "https://cdn.modrinth.com/data/AANobbMI/versions/abc/sodium.jar",
            "https://piston-data.mojang.com/v1/objects/abc/client.jar",
            "https://edge.forgecdn.net.evil.example/files/x.jar",
            "https://edge.forgecdn.net",
        ] {
            assert_eq!(keyless_cdn(url), url, "{url}");
        }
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
        assert!(
            !is_not_found(&forbidden),
            "a forbidden answer is not a negative one"
        );
        assert!(
            !is_not_found(&anyhow::anyhow!("timed out")),
            "a network failure is not a negative answer"
        );
        assert_eq!(
            missing.to_string(),
            "HTTP 404: https://example.com/x",
            "the message a user sees keeps the status and the url"
        );
    }
}
