use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use futures::stream::{self, StreamExt};

use crate::core::config::Config;
use crate::util;

use super::provider::{DownloadProvider, provider_for};

pub struct Downloader {
    pub client: reqwest::Client,
    pub provider: Arc<dyn DownloadProvider>,
    pub concurrency: usize,
}

/// 代理解析：config.proxy-url > HTTPS_PROXY/ALL_PROXY 环境变量 > 默认 127.0.0.1:7890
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
    Some("http://127.0.0.1:7890".to_string())
}

pub struct Job {
    pub url: String,
    pub dest: PathBuf,
    pub sha1: Option<String>,
}

impl Downloader {
    pub fn new(cfg: &Config) -> Self {
        let mut builder =
            reqwest::Client::builder().user_agent(format!("mcv/{}", env!("CARGO_PKG_VERSION")));
        if let Some(proxy) = resolve_proxy(cfg)
            && let Ok(p) = reqwest::Proxy::all(&proxy)
        {
            builder = builder.proxy(p);
        }
        let client = builder.build().expect("构建 HTTP 客户端");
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
    pub async fn download_to(
        &self,
        url: &str,
        dest: &Path,
        expected_sha1: Option<&str>,
    ) -> Result<()> {
        if dest.exists() {
            match expected_sha1 {
                Some(sha) if util::sha1_file(dest)? == sha => return Ok(()),
                Some(_) => {} // sha1 不符：文件损坏，重新下载
                None => return Ok(()),
            }
        }
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let tmp = dest.with_extension("tmp");
        let mut last_err: Option<anyhow::Error> = None;
        for _ in 0..2 {
            match self.fetch(url, expected_sha1).await {
                Ok(bytes) => {
                    tokio::fs::write(&tmp, &bytes).await?;
                    tokio::fs::rename(&tmp, dest).await?;
                    return Ok(());
                }
                Err(e) => last_err = Some(e),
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
                Ok(()) => done += 1,
                Err(e) => errors.push(format!("{url}: {e:#}")),
            }
        }
        if !errors.is_empty() {
            bail!("{} 个文件下载失败:\n{}", errors.len(), errors.join("\n"));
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
            .with_context(|| format!("请求失败: {url}"))?;
        if !resp.status().is_success() {
            bail!("HTTP {}: {url}", resp.status());
        }
        let bytes = resp.bytes().await.context("读取响应")?;
        if let Some(sha) = expected_sha1 {
            let got = util::sha1_hex(&bytes);
            if got != sha {
                bail!("sha1 校验失败: {url}（期望 {sha}，实际 {got}）");
            }
        }
        Ok(bytes.to_vec())
    }
}
