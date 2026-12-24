use crate::server_pack::sources::{CurseForgeProvider, DownloadOrigin, USER_AGENT};
use anyhow::{Context, Result, bail};
use futures::StreamExt;
use reqwest::{
    Client, Response, Url,
    header::{HeaderValue, LOCATION},
};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufWriter};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HashAlgorithm {
    Sha1,
    Sha256,
    Sha512,
}

pub(crate) fn artifact_client(proxy: Option<&str>) -> Result<Client> {
    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(USER_AGENT)
        .connect_timeout(std::time::Duration::from_secs(20))
        .read_timeout(std::time::Duration::from_secs(60));
    if let Some(proxy) = proxy {
        builder = builder
            .proxy(reqwest::Proxy::all(proxy).map_err(|_| anyhow::anyhow!("Invalid proxy URL"))?);
    }
    builder.build().map_err(Into::into)
}

#[derive(Clone, Copy)]
pub(crate) struct DownloadAccess<'a> {
    pub origin: DownloadOrigin,
    pub api_key: Option<&'a HeaderValue>,
}

pub(crate) fn is_curseforge_cdn(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some("edge.forgecdn.net")
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
}

pub(crate) fn download_request(
    client: &Client,
    url: Url,
    access: DownloadAccess<'_>,
) -> reqwest::RequestBuilder {
    let send_key = access.origin == DownloadOrigin::CurseForgeOfficial && is_curseforge_cdn(&url);
    let mut request = client.get(url).header("Accept", "*/*");
    if send_key && let Some(key) = access.api_key {
        request = request.header("x-api-key", key.clone());
    }
    request
}

pub(crate) fn validate_download_url(url: &Url, require_https: bool) -> Result<()> {
    if (require_https && url.scheme() != "https")
        || !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        anyhow::bail!("Refusing invalid or insecure download redirect");
    }
    Ok(())
}

pub(crate) fn validate_mcim_redirect(url: &Url, original_path: &str) -> Result<()> {
    if url.scheme() != "https"
        || url.port_or_known_default() != Some(443)
        || !matches!(
            url.host_str(),
            Some("mod.mcimirror.top" | "edge.forgecdn.net" | "mediafilez.forgecdn.net")
        )
        || url.path() != original_path
        || url.query().is_some()
        || url.fragment().is_some()
    {
        anyhow::bail!(
            "MCIM returned an unexpected file redirect; select an authorized official source instead"
        );
    }
    Ok(())
}

pub(crate) async fn fetch_download(
    client: &Client,
    url: &str,
    access: DownloadAccess<'_>,
) -> Result<Response> {
    let mut url = Url::parse(url).context("Invalid download URL")?;
    if access.origin == DownloadOrigin::Mcim {
        CurseForgeProvider::Mcim.ensure_registered()?;
    }
    let require_https = url.scheme() == "https" || access.origin != DownloadOrigin::Modrinth;
    let original_path = url.path().to_owned();
    for _ in 0..=10 {
        validate_download_url(&url, require_https)?;
        if url.host_str() == Some("mod.mcimirror.top") && access.origin != DownloadOrigin::Mcim {
            anyhow::bail!(
                "MCIM requires explicitly authorized CurseForge metadata and registration"
            );
        }
        if access.origin == DownloadOrigin::Mcim {
            validate_mcim_redirect(&url, &original_path)?;
        }
        let response = download_request(client, url.clone(), access)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            return Ok(response);
        }
        let location = response
            .headers()
            .get(LOCATION)
            .context("Download redirect has no Location")?
            .to_str()
            .context("Invalid download redirect Location")?;
        url = url
            .join(location)
            .context("Invalid download redirect URL")?;
    }
    anyhow::bail!("Too many download redirects")
}

pub(crate) fn check_status(response: &Response, access: DownloadAccess<'_>) -> Result<()> {
    if response.status().is_success() {
        return Ok(());
    }
    if is_curseforge_cdn(response.url())
        && access.origin == DownloadOrigin::CurseForgeOfficial
        && matches!(response.status().as_u16(), 401 | 403)
    {
        bail!(
            "CurseForge download authorization refused: HTTP {} (check authorized API key and file availability)",
            response.status()
        );
    }
    if access.origin == DownloadOrigin::Mcim {
        bail!(
            "MCIM download failed: HTTP {}; retry later or select the official CurseForge source with an authorized key",
            response.status()
        );
    }
    bail!("Download failed: HTTP {}", response.status())
}

enum Hasher {
    Sha1(Sha1),
    Sha256(Sha256),
    Sha512(Sha512),
}
impl Hasher {
    fn new(algorithm: HashAlgorithm) -> Self {
        match algorithm {
            HashAlgorithm::Sha1 => Self::Sha1(Sha1::new()),
            HashAlgorithm::Sha256 => Self::Sha256(Sha256::new()),
            HashAlgorithm::Sha512 => Self::Sha512(Sha512::new()),
        }
    }
    fn update(&mut self, chunk: &[u8]) {
        match self {
            Self::Sha1(h) => h.update(chunk),
            Self::Sha256(h) => h.update(chunk),
            Self::Sha512(h) => h.update(chunk),
        }
    }
    fn finish(self) -> String {
        match self {
            Self::Sha1(h) => hex::encode(h.finalize()),
            Self::Sha256(h) => hex::encode(h.finalize()),
            Self::Sha512(h) => hex::encode(h.finalize()),
        }
    }
}
pub(crate) fn hashes_match(computed: &str, expected: &str) -> bool {
    computed.eq_ignore_ascii_case(expected)
}

pub(crate) async fn compute_hash(path: &Path, algorithm: HashAlgorithm) -> Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Hasher::new(algorithm);
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finish())
}

pub(crate) async fn verify_hash(
    path: &Path,
    expected: Option<(HashAlgorithm, &str)>,
) -> Result<bool> {
    if let Some((algorithm, expected)) = expected {
        return Ok(hashes_match(
            &compute_hash(path, algorithm).await?,
            expected,
        ));
    }
    Ok(true)
}

pub(crate) async fn stream_to(
    response: Response,
    path: &Path,
    expected: Option<(HashAlgorithm, &str)>,
    mut progress: impl FnMut(u64),
) -> Result<(u64, bool)> {
    let mut writer = BufWriter::new(tokio::fs::File::create(path).await?);
    let mut stream = response.bytes_stream();
    let mut hasher = expected.map(|(algo, _)| Hasher::new(algo));
    let mut transferred = 0;
    while let Some(item) = stream.next().await {
        let chunk = item.map_err(reqwest::Error::without_url)?;
        writer.write_all(&chunk).await?;
        if let Some(hasher) = &mut hasher {
            hasher.update(&chunk);
        }
        transferred += chunk.len() as u64;
        progress(chunk.len() as u64);
    }
    writer.flush().await?;
    let hash_ok = match (hasher, expected) {
        (Some(h), Some((_, hash))) => hashes_match(&h.finish(), hash),
        _ => true,
    };
    Ok((transferred, hash_ok))
}
