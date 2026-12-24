use crate::models::{LoaderType, ModInfo, ServerContext, SideType};
use crate::parsers::filter;
use crate::sources::{CurseForgeProvider, CurseForgeSource, DownloadOrigin, MCIM_API, USER_AGENT};
use crate::ui::print_warn;
use crate::utils::validate_relative_path;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use futures::StreamExt;
use reqwest::{Client, Url, header::HeaderValue};
use serde::Deserialize;
use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::time::Duration;
use zip::ZipArchive;

#[derive(Debug, Deserialize)]
struct Manifest {
    minecraft: MinecraftInfo,
    files: Vec<ManifestFile>,
    overrides: String,
}

#[derive(Debug, Deserialize)]
struct MinecraftInfo {
    version: String,
    #[serde(rename = "modLoaders")]
    mod_loaders: Vec<ModLoader>,
}

#[derive(Debug, Deserialize)]
struct ModLoader {
    id: String,
    primary: bool,
}

#[derive(Debug, Deserialize)]
struct ManifestFile {
    #[serde(rename = "projectID")]
    project_id: u32,
    #[serde(rename = "fileID")]
    file_id: u32,
    required: bool,
}

#[derive(Debug, Deserialize)]
struct CfFileResponse {
    data: CfFileData,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CfFileData {
    id: u32,
    #[serde(default)]
    game_id: Option<u32>,
    #[serde(default, rename = "sync_at")]
    sync_at: Option<String>,
    mod_id: u32,
    is_available: bool,
    file_name: String,
    download_url: Option<String>,
    #[serde(default)]
    hashes: Vec<CfFileHash>,
}

#[derive(Debug, Deserialize)]
struct CfFileHash {
    algo: u8,
    value: String,
}

#[derive(Deserialize)]
struct CfDownloadUrl {
    data: Option<String>,
}

#[derive(Deserialize)]
struct McimProjectResponse {
    data: McimProject,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct McimProject {
    id: u32,
    game_id: u32,
    is_available: Option<bool>,
    allow_mod_distribution: Option<bool>,
    #[serde(rename = "sync_at")]
    sync_at: Option<String>,
    #[serde(rename = "checked_at")]
    checked_at: Option<String>,
}

const API_ROOT: &str = "https://api.curseforge.com/v1";
const API_KEY_ENV: &str = "CURSEFORGE_API_KEY";

pub async fn parse_curseforge(
    path: &Path,
    filter_client: bool,
    proxy: Option<&str>,
    source: CurseForgeSource,
) -> Result<(ServerContext, Vec<ModInfo>)> {
    let file = File::open(path).with_context(|| format!("Failed to open file: {:?}", path))?;
    let mut archive = ZipArchive::new(file).with_context(|| "Failed to open zip archive")?;

    let mut manifest_file = archive
        .by_name("manifest.json")
        .with_context(|| "manifest.json not found in archive")?;

    let mut json_content = String::new();
    manifest_file.read_to_string(&mut json_content)?;

    let manifest: Manifest =
        serde_json::from_str(&json_content).with_context(|| "Failed to parse manifest.json")?;

    let override_dir = manifest.overrides.trim_end_matches('/').to_owned();
    validate_relative_path(&override_dir)?;
    let mc_version = manifest.minecraft.version;

    let primary_loader = manifest
        .minecraft
        .mod_loaders
        .iter()
        .find(|ml| ml.primary)
        .or_else(|| manifest.minecraft.mod_loaders.first());

    let (loader_type, loader_version) = if let Some(loader) = primary_loader {
        if loader.id.starts_with("forge-") {
            (
                LoaderType::Forge,
                loader.id.trim_start_matches("forge-").to_string(),
            )
        } else if loader.id.starts_with("fabric-") {
            (
                LoaderType::Fabric,
                loader.id.trim_start_matches("fabric-").to_string(),
            )
        } else if loader.id.starts_with("quilt-") {
            (
                LoaderType::Quilt,
                loader.id.trim_start_matches("quilt-").to_string(),
            )
        } else if loader.id.starts_with("neoforge-") {
            (
                LoaderType::NeoForge,
                loader.id.trim_start_matches("neoforge-").to_string(),
            )
        } else {
            (LoaderType::Forge, loader.id.clone())
        }
    } else {
        bail!("No mod loader found in manifest");
    };

    let server_context = ServerContext {
        minecraft_version: mc_version,
        loader_type,
        loader_version,
        override_dirs: vec![override_dir],
    };

    let keywords = if filter_client {
        filter::client_only_keywords()
    } else {
        Vec::new()
    };
    if filter_client && keywords.is_empty() {
        print_warn("Client-only filter list is empty; CurseForge filtering may be incomplete.");
    }

    if manifest.files.is_empty() {
        return Ok((server_context, Vec::new()));
    }
    let provider =
        source.resolve(std::env::var(API_KEY_ENV).is_ok_and(|key| !key.trim().is_empty()));
    provider.ensure_registered()?;
    let client = build_metadata_client(proxy)?;
    crate::ui::print_info("CurseForge source", provider.label());
    if provider == CurseForgeProvider::Mcim {
        let files =
            resolve_mcim(&client, MCIM_API, manifest.files, &keywords, filter_client).await?;
        return Ok((server_context, files));
    }
    let api_key = read_api_key()?;
    let mods = futures::stream::iter(manifest.files)
        .map(|file| {
            let client = &client;
            let api_key = &api_key;
            let keywords = &keywords;
            async move {
                let mut data = fetch_cf_file(client, api_key, &file).await?;
                if filter_client && filter::is_client_only_name(&data.file_name, keywords) {
                    return Ok(None);
                }
                if !data.is_available {
                    bail!(
                        "CurseForge file {} / {} is not available for download",
                        file.project_id,
                        file.file_id
                    );
                }
                if data.download_url.as_ref().is_none_or(|url| url.is_empty()) {
                    data.download_url = fetch_cf_download_url(client, api_key, &file).await?;
                }
                build_mod_info(&file, data).map(Some)
            }
        })
        .buffer_unordered(10)
        .collect::<Vec<Result<Option<ModInfo>>>>()
        .await
        .into_iter()
        .collect::<Result<Vec<Option<ModInfo>>>>()?
        .into_iter()
        .flatten()
        .collect();

    Ok((server_context, mods))
}

pub(crate) fn read_api_key() -> Result<HeaderValue> {
    api_key_header(std::env::var(API_KEY_ENV).ok())
}

fn api_key_header(value: Option<String>) -> Result<HeaderValue> {
    let value = value.filter(|value| !value.trim().is_empty())
        .context("CurseForge manifest downloads require CURSEFORGE_API_KEY (obtain an authorized key from the CurseForge for Studios developer console)")?;
    let mut header = HeaderValue::from_str(&value)
        .map_err(|_| anyhow::anyhow!("Invalid CURSEFORGE_API_KEY header value"))?;
    header.set_sensitive(true);
    Ok(header)
}

fn build_metadata_client(proxy: Option<&str>) -> Result<Client> {
    let mut client_builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20));
    if let Some(proxy_url) = proxy {
        client_builder = client_builder.proxy(
            reqwest::Proxy::all(proxy_url).map_err(|_| anyhow::anyhow!("Invalid proxy URL"))?,
        );
    }
    client_builder.build().map_err(Into::into)
}

fn cf_file_endpoint(file: &ManifestFile) -> String {
    format!("{API_ROOT}/mods/{}/files/{}", file.project_id, file.file_id)
}

fn api_file_request(
    client: &Client,
    api_key: &HeaderValue,
    file: &ManifestFile,
    download_url: bool,
) -> reqwest::RequestBuilder {
    let mut endpoint = cf_file_endpoint(file);
    if download_url {
        endpoint.push_str("/download-url");
    }
    client
        .get(endpoint)
        .header("Accept", "application/json")
        .header("x-api-key", api_key.clone())
}

async fn fetch_cf_file(
    client: &Client,
    api_key: &HeaderValue,
    file: &ManifestFile,
) -> Result<CfFileData> {
    let response = api_file_request(client, api_key, file, false)
        .send()
        .await
        .with_context(|| {
            format!(
                "Failed to resolve CurseForge project {} file {}",
                file.project_id, file.file_id
            )
        })?;
    if !response.status().is_success() {
        bail!(
            "CurseForge metadata request failed for project {} file {}: HTTP {} (check API access and file availability)",
            file.project_id,
            file.file_id,
            response.status()
        );
    }
    let result: CfFileResponse = response
        .json()
        .await
        .context("Invalid CurseForge file metadata")?;
    validate_file_identity(file, &result.data)?;
    Ok(result.data)
}

async fn fetch_cf_download_url(
    client: &Client,
    api_key: &HeaderValue,
    file: &ManifestFile,
) -> Result<Option<String>> {
    let response = api_file_request(client, api_key, file, true).send().await?;
    if !response.status().is_success() {
        bail!(
            "CurseForge refused the download URL for project {} file {}: HTTP {}; obtain the file through an authorized distribution channel",
            file.project_id,
            file.file_id,
            response.status()
        );
    }
    let result: CfDownloadUrl = response
        .json()
        .await
        .context("Invalid CurseForge download URL response")?;
    Ok(result.data)
}

fn mcim_api_request(client: &Client, api_root: &str, endpoint: &str) -> reqwest::RequestBuilder {
    client
        .get(format!("{api_root}/{endpoint}"))
        .header("Accept", "application/json")
}

async fn mcim_get<T: serde::de::DeserializeOwned>(
    client: &Client,
    api_root: &str,
    endpoint: &str,
) -> Result<T> {
    let response = mcim_api_request(client, api_root, endpoint)
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("MCIM metadata request failed")?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        bail!(
            "MCIM cache miss (404). The mirror queues missing records; retry later or explicitly use --curseforge-source official with an authorized key."
        );
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        bail!("MCIM rate limit (429). Please retry later.");
    }
    if !status.is_success() {
        bail!("MCIM metadata request failed: HTTP {}", status);
    }
    response
        .json()
        .await
        .map_err(reqwest::Error::without_url)
        .context("Invalid MCIM metadata")
}

fn cached_time(value: Option<&str>, now: DateTime<Utc>) -> Result<DateTime<Utc>> {
    let value = value.context("MCIM cache timestamp is missing")?;
    let stamp = DateTime::parse_from_rfc3339(value)
        .context("Invalid MCIM cache timestamp")?
        .with_timezone(&Utc);
    if stamp > now + chrono::Duration::minutes(5) {
        bail!("MCIM cache timestamp is in the future");
    }
    Ok(stamp)
}

fn validate_mcim_project(
    project_id: u32,
    project: &McimProject,
    now: DateTime<Utc>,
) -> Result<DateTime<Utc>> {
    if project.id != project_id
        || project.game_id != 432
        || project.is_available != Some(true)
        || project.allow_mod_distribution != Some(true)
    {
        bail!(
            "MCIM project {} does not affirmatively permit available third-party Minecraft distribution; use an authorized source",
            project_id
        );
    }
    let stamp = cached_time(
        project.checked_at.as_deref().or(project.sync_at.as_deref()),
        now,
    )?;
    if now - stamp > chrono::Duration::days(7) {
        bail!(
            "MCIM project {} distribution metadata is older than 7 days; use the official CurseForge API to confirm",
            project_id
        );
    }
    Ok(stamp)
}

fn mcim_download_url(url: &str, file_id: u32, filename: &str) -> Result<String> {
    let mut parsed = Url::parse(url).context("Invalid MCIM upstream download URL")?;
    if parsed.scheme() != "https"
        || parsed.port_or_known_default() != Some(443)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        bail!("MCIM requires an unsigned public HTTPS CDN URL");
    }
    let segments: Vec<_> = parsed
        .path_segments()
        .context("Invalid MCIM CDN path")?
        .collect();
    if segments.len() != 4
        || segments[0] != "files"
        || segments[1].parse::<u32>().ok() != Some(file_id / 1000)
        || segments[2].parse::<u32>().ok() != Some(file_id % 1000)
        || urlencoding::decode(segments[3]).ok().as_deref() != Some(filename)
    {
        bail!("MCIM upstream URL does not match the manifest file ID and filename");
    }
    match parsed.host_str() {
        Some("edge.forgecdn.net") => {
            parsed
                .set_host(Some("mod.mcimirror.top"))
                .map_err(|_| anyhow::anyhow!("Invalid MCIM mirror URL"))?;
        }
        Some("mediafilez.forgecdn.net") => {}
        _ => bail!("MCIM upstream file is not on a documented CurseForge CDN"),
    }
    Ok(parsed.to_string())
}

fn build_mcim_mod_info(
    file: &ManifestFile,
    mut data: CfFileData,
    now: DateTime<Utc>,
) -> Result<ModInfo> {
    validate_file_identity(file, &data)?;
    if data.game_id != Some(432) || !data.is_available {
        bail!(
            "MCIM file {} is not an available Minecraft file",
            file.file_id
        );
    }
    cached_time(data.sync_at.as_deref(), now)?;
    let url = data.download_url.as_deref().filter(|url| !url.is_empty())
        .context("MCIM cache has no permitted upstream download URL; do not substitute a guessed file URL")?;
    data.download_url = Some(mcim_download_url(url, file.file_id, &data.file_name)?);
    let mut info = build_mod_info(file, data)?;
    if info.hash.is_empty() {
        bail!(
            "MCIM file {} has no SHA-1 checksum; use an authorized source with integrity metadata",
            file.file_id
        );
    }
    info.download_origin = DownloadOrigin::Mcim;
    Ok(info)
}

async fn resolve_mcim(
    client: &Client,
    api_root: &str,
    files: Vec<ManifestFile>,
    keywords: &[String],
    filter_client: bool,
) -> Result<Vec<ModInfo>> {
    let selected = futures::stream::iter(files)
        .map(|file| async move {
            let result: CfFileResponse = mcim_get(
                client,
                api_root,
                &format!("mods/{}/files/{}", file.project_id, file.file_id),
            )
            .await?;
            validate_file_identity(&file, &result.data)?;
            if filter_client && filter::is_client_only_name(&result.data.file_name, keywords) {
                return Ok(None);
            }
            Ok(Some((file, result.data)))
        })
        .buffer_unordered(4)
        .collect::<Vec<Result<Option<(ManifestFile, CfFileData)>>>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();

    let projects = selected
        .iter()
        .map(|(file, _)| file.project_id)
        .collect::<HashSet<_>>();
    let now = Utc::now();
    let timestamps = futures::stream::iter(projects)
        .map(|id| async move {
            let result: McimProjectResponse =
                mcim_get(client, api_root, &format!("mods/{}", id)).await?;
            validate_mcim_project(id, &result.data, now)
        })
        .buffer_unordered(4)
        .collect::<Vec<Result<DateTime<Utc>>>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>>>()?;
    if let Some(oldest) = timestamps.iter().min() {
        crate::ui::print_info(
            "MCIM oldest project permission timestamp",
            &oldest.to_rfc3339(),
        );
    }
    selected
        .into_iter()
        .map(|(file, data)| build_mcim_mod_info(&file, data, now))
        .collect()
}

fn validate_file_identity(file: &ManifestFile, data: &CfFileData) -> Result<()> {
    if data.id != file.file_id || data.mod_id != file.project_id {
        bail!(
            "CurseForge returned unexpected file identity for project {} file {}",
            file.project_id,
            file.file_id
        );
    }
    if data.file_name.is_empty() {
        bail!("CurseForge returned an empty filename");
    }
    Ok(())
}

fn build_mod_info(file: &ManifestFile, data: CfFileData) -> Result<ModInfo> {
    validate_file_identity(file, &data)?;
    if !data.is_available {
        bail!(
            "CurseForge file {} / {} is not available for download",
            file.project_id,
            file.file_id
        );
    }
    let url = data.download_url.filter(|url| !url.is_empty())
        .with_context(|| format!("CurseForge did not provide a permitted download URL for project {} file {}; obtain the file through an authorized distribution channel", file.project_id, file.file_id))?;
    let parsed = Url::parse(&url)?;
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("CurseForge returned an invalid download URL");
    }
    let hash = match data.hashes.into_iter().find(|hash| hash.algo == 1) {
        Some(hash) => {
            if hash.value.len() != 40 || !hash.value.bytes().all(|c| c.is_ascii_hexdigit()) {
                bail!("CurseForge returned an invalid SHA-1 checksum");
            }
            hash.value
        }
        None => {
            print_warn(&format!(
                "CurseForge did not provide a SHA-1 checksum for project {} file {}",
                file.project_id, file.file_id
            ));
            String::new()
        }
    };
    let hash_algo = if hash.is_empty() { "none" } else { "sha1" };
    Ok(ModInfo {
        name: display_name_from_file_name(&data.file_name),
        file_name: data.file_name,
        relative_path: None,
        download_origin: DownloadOrigin::CurseForgeOfficial,
        download_urls: vec![url],
        hash,
        hash_algo: hash_algo.into(),
        side: SideType::Both,
        is_required: file.required,
    })
}

fn display_name_from_file_name(file_name: &str) -> String {
    Path::new(file_name)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| file_name.to_string())
}

#[cfg(test)]
mod tests {
    use super::{CfFileData, ManifestFile, build_mod_info, display_name_from_file_name};
    use crate::sources::CurseForgeSource;

    #[tokio::test]
    async fn uses_manifest_override_directory_and_rejects_invalid_root() {
        let dir = tempfile::tempdir().unwrap();
        for (name, root, valid) in [
            ("custom.zip", "custom/root", true),
            ("invalid.zip", "../outside", false),
        ] {
            let path = dir.path().join(name);
            let manifest = format!(
                r#"{{"minecraft":{{"version":"1.20.1",
                "modLoaders":[{{"id":"forge-47.3.0","primary":true}}]}},"files":[],"overrides":"{root}"}}"#
            );
            crate::utils::write_fixture_archive(&path, &[("manifest.json", manifest.as_bytes())]);
            let result = super::parse_curseforge(&path, false, None, CurseForgeSource::Auto).await;
            if valid {
                assert_eq!(result.unwrap().0.override_dirs, ["custom/root"]);
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[test]
    fn strips_extension_from_resolved_file_name() {
        assert_eq!(
            display_name_from_file_name("Sodium-Fabric-0.5.0+mc1.20.1.jar"),
            "Sodium-Fabric-0.5.0+mc1.20.1"
        );
    }

    fn metadata_fixture() -> CfFileData {
        serde_json::from_str(&format!(r#"{{"id":1234567,"modId":394468,"isAvailable":true,
            "fileName":"Sodium-Fabric-0.5.0+mc1.20.1.jar","downloadUrl":"https://example.invalid/mod.jar",
            "hashes":[{{"algo":1,"value":"{}"}}]}}"#, "a".repeat(40))).unwrap()
    }

    fn manifest_file() -> ManifestFile {
        ManifestFile {
            project_id: 394468,
            file_id: 1234567,
            required: true,
        }
    }

    #[test]
    fn mcim_preserves_authorized_file_url_and_requires_fresh_distribution_permission() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-24T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let mut project: super::McimProject = serde_json::from_str(r#"{"id":394468,"gameId":432,"isAvailable":true,"allowModDistribution":true,"sync_at":"2026-12-01T00:00:00Z","checked_at":"2026-12-23T00:00:00Z"}"#).unwrap();
        assert!(super::validate_mcim_project(394468, &project, now).is_ok());
        project.allow_mod_distribution = Some(false);
        assert!(super::validate_mcim_project(394468, &project, now).is_err());
        project.allow_mod_distribution = Some(true);
        project.checked_at = None;
        assert!(super::validate_mcim_project(394468, &project, now).is_err());

        let mut data = metadata_fixture();
        data.game_id = Some(432);
        data.sync_at = Some("2026-12-01T00:00:00Z".into());
        data.download_url = Some(format!(
            "https://edge.forgecdn.net/files/1234/567/{}",
            data.file_name
        ));
        let info = super::build_mcim_mod_info(&manifest_file(), data, now).unwrap();
        assert_eq!(info.download_origin, crate::sources::DownloadOrigin::Mcim);
        assert!(info.download_urls[0].starts_with("https://mod.mcimirror.top/files/1234/567/"));
        assert_eq!(info.hash, "a".repeat(40));

        let url = "https://mediafilez.forgecdn.net/files/1234/567/mod.jar";
        assert_eq!(
            super::mcim_download_url(url, 1234567, "mod.jar").unwrap(),
            url
        );
        for invalid in [
            "https://edge.forgecdn.net/files/1234/568/mod.jar",
            "https://edge.forgecdn.net/files/1234/567/other.jar",
            "https://edge.forgecdn.net/files/1234/567/mod.jar?api-key=secret",
            "https://unguarded.example.invalid/files/1234/567/mod.jar",
        ] {
            assert!(super::mcim_download_url(invalid, 1234567, "mod.jar").is_err());
        }
        let mut missing = metadata_fixture();
        missing.game_id = Some(432);
        missing.sync_at = Some("2026-12-23T00:00:00Z".into());
        missing.download_url = None;
        assert!(super::build_mcim_mod_info(&manifest_file(), missing, now).is_err());
    }

    #[test]
    fn mcim_requests_do_not_contain_official_api_key() {
        let client = super::build_metadata_client(None).unwrap();
        let request = super::mcim_api_request(
            &client,
            crate::sources::MCIM_API,
            "mods/394468/files/1234567",
        )
        .build()
        .unwrap();
        assert_eq!(request.url().host_str(), Some("mod.mcimirror.top"));
        assert!(!request.headers().contains_key("x-api-key"));
    }

    async fn fixture_server(
        replies: Vec<(&'static str, &'static str, String)>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let worker = tokio::spawn(async move {
            for (path, status, body) in replies {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await.unwrap());
                }
                let request = String::from_utf8(request).unwrap().to_ascii_lowercase();
                assert!(request.starts_with(&format!("get {path} ")));
                assert!(!request.contains("x-api-key"));
                assert!(request.contains(&format!("user-agent: {}", crate::sources::USER_AGENT)));
                stream
                    .write_all(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes())
                    .await
                    .unwrap();
            }
        });
        (base, worker)
    }

    #[tokio::test]
    async fn resolves_mcim_fixture_and_rejects_restricted_or_missing_metadata() {
        use serde_json::json;
        let now = chrono::Utc::now().to_rfc3339();
        let file = json!({"data":{"id":1234567,"modId":394468,"gameId":432,
            "isAvailable":true,"fileName":"test.jar","sync_at":now,
            "downloadUrl":"https://edge.forgecdn.net/files/1234/567/test.jar",
            "hashes":[{"algo":1,"value":"a".repeat(40)}]}})
        .to_string();
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(crate::sources::USER_AGENT)
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        for allowed in [true, false] {
            let (base, worker) = fixture_server(vec![
                ("/mods/394468/files/1234567", "200 OK", file.clone()),
                (
                    "/mods/394468",
                    "200 OK",
                    json!({"data":{"id":394468,"gameId":432,
                    "isAvailable":true,"allowModDistribution":allowed,"checked_at":now}})
                    .to_string(),
                ),
            ])
            .await;
            let result =
                super::resolve_mcim(&client, &base, vec![manifest_file()], &[], false).await;
            worker.await.unwrap();
            if allowed {
                let mods = result.unwrap();
                assert_eq!(mods.len(), 1);
                assert_eq!(mods[0].file_name, "test.jar");
                assert_eq!(
                    mods[0].download_urls,
                    ["https://mod.mcimirror.top/files/1234/567/test.jar"]
                );
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("does not affirmatively permit")
                );
            }
        }
        for (status, expected) in [
            ("404 Not Found", "cache miss"),
            ("429 Too Many Requests", "rate limit"),
        ] {
            let (base, worker) =
                fixture_server(vec![("/mods/394468/files/1234567", status, "{}".into())]).await;
            let error = super::resolve_mcim(&client, &base, vec![manifest_file()], &[], false)
                .await
                .unwrap_err();
            worker.await.unwrap();
            assert!(error.to_string().contains(expected));
        }
    }

    #[test]
    fn missing_key_is_actionable_and_api_auth_is_confined_to_official_requests() {
        let error = super::api_key_header(None).unwrap_err().to_string();
        assert!(error.contains("CURSEFORGE_API_KEY"));
        let client = super::build_metadata_client(None).unwrap();
        let key = super::api_key_header(Some("nonsecret-unit-test-value".into())).unwrap();
        assert!(key.is_sensitive());
        let file = manifest_file();
        let metadata = super::api_file_request(&client, &key, &file, false)
            .build()
            .unwrap();
        let download_url = super::api_file_request(&client, &key, &file, true)
            .build()
            .unwrap();
        assert_eq!(
            metadata.url().as_str(),
            "https://api.curseforge.com/v1/mods/394468/files/1234567"
        );
        assert_eq!(
            download_url.url().as_str(),
            "https://api.curseforge.com/v1/mods/394468/files/1234567/download-url"
        );
        assert!(metadata.headers()["x-api-key"].is_sensitive());
        assert!(download_url.headers()["x-api-key"].is_sensitive());
        let info = build_mod_info(&file, metadata_fixture()).unwrap();
        let anonymous = reqwest::Client::new()
            .get(&info.download_urls[0])
            .build()
            .unwrap();
        assert!(!anonymous.headers().contains_key("x-api-key"));
    }

    #[test]
    fn uses_authorized_metadata_file_name_download_url_and_hash() {
        let info = build_mod_info(&manifest_file(), metadata_fixture()).unwrap();
        assert_eq!(info.name, "Sodium-Fabric-0.5.0+mc1.20.1");
        assert_eq!(info.file_name, "Sodium-Fabric-0.5.0+mc1.20.1.jar");
        assert_eq!(info.download_urls, ["https://example.invalid/mod.jar"]);
        assert_eq!(info.hash_algo, "sha1");
        assert_eq!(info.hash, "a".repeat(40));
        assert!(crate::parsers::filter::is_client_only_name(
            &info.file_name,
            &["sodium".to_string()]
        ));
    }

    #[test]
    fn rejects_unavailable_file_or_missing_authorized_download_url() {
        let file = manifest_file();
        let mut unavailable = metadata_fixture();
        unavailable.is_available = false;
        assert!(build_mod_info(&file, unavailable).is_err());
        let mut missing_url = metadata_fixture();
        missing_url.download_url = None;
        assert!(build_mod_info(&file, missing_url).is_err());
        let mut bad_identity = metadata_fixture();
        bad_identity.mod_id = 0;
        assert!(build_mod_info(&file, bad_identity).is_err());
        let mut insecure_url = metadata_fixture();
        insecure_url.download_url = Some("http://example.invalid/mod.jar".into());
        assert!(build_mod_info(&file, insecure_url).is_err());
    }
}
