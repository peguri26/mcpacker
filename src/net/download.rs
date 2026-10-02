use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures::stream::{self, StreamExt};

use crate::core::config::Config;
use crate::util;

use super::provider::{DownloadProvider, provider_for};

/// Retry budget per file: a stalled or truncated transfer is retried before giving up
const MAX_ATTEMPTS: usize = 3;

#[derive(Clone)]
pub struct Downloader {
    pub client: reqwest::Client,
    pub provider: Arc<dyn DownloadProvider>,
    pub concurrency: usize,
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
        }
    }

    pub fn rewrite(&self, url: &str) -> String {
        self.provider.rewrite(url)
    }

    pub async fn get_text(&self, url: &str) -> Result<String> {
        let bytes = self.fetch(url, None).await?;
        String::from_utf8(bytes).context("响应不是 UTF-8")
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
            bail!("HTTP {}: {url}", resp.status());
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
