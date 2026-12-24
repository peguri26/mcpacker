use crate::models::{ModInfo, ModMetadata};
use crate::sources::{DownloadOrigin, USER_AGENT};
use crate::utils::{
    create_safe_output_root, safe_destination, sanitize_filename, validate_relative_path,
};
use anyhow::{Context, Result};
use futures::StreamExt;
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use reqwest::{
    Client, Response, Url,
    header::{HeaderValue, LOCATION},
};
use sha1::Sha1;
use sha2::{Digest, Sha512};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio::fs::{self, File};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufWriter};
use tokio::sync::Mutex;
use tokio::time::sleep;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HashAlgorithm {
    Sha1,
    Sha512,
}

pub async fn download_all(
    mods: Vec<ModInfo>,
    output_dir: PathBuf,
    parallel: usize,
    skip_hash: bool,
    proxy: Option<&str>,
) -> Result<()> {
    create_safe_output_root(&output_dir)?;
    let parallel = if mods
        .iter()
        .any(|entry| entry.download_origin == DownloadOrigin::Mcim)
    {
        let limit = parallel.min(4);
        crate::ui::print_info("MCIM download concurrency", &limit.to_string());
        limit
    } else {
        parallel
    };
    let mut known_paths = HashSet::new();
    for entry in &mods {
        if let Some(relative) = &entry.relative_path {
            claim_relative_path(&mut known_paths, relative)?;
        }
    }
    let destinations = Arc::new(Mutex::new(HashSet::new()));
    let mut client_builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(USER_AGENT)
        .tcp_nodelay(true)
        .pool_max_idle_per_host(50)
        .pool_idle_timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(10));

    if let Some(proxy_url) = proxy {
        let proxy =
            reqwest::Proxy::all(proxy_url).map_err(|_| anyhow::anyhow!("Invalid proxy URL"))?;
        client_builder = client_builder.proxy(proxy);
    }

    let client = client_builder.build()?;

    let multi_pb = MultiProgress::new();
    let total_pb = multi_pb.add(ProgressBar::new(mods.len() as u64));
    total_pb.set_style(
        ProgressStyle::with_template(
            "{spinner:.green} [{elapsed_precise}] {bar:40.cyan/blue} {pos:>3}/{len:3} {msg}",
        )?
        .progress_chars("━╸ "),
    );
    total_pb.set_message("Preparing to start...");

    let byte_pb = multi_pb.add(ProgressBar::new_spinner());
    byte_pb.set_style(ProgressStyle::with_template(
        "    {bytes_per_sec} [Downloaded: {total_bytes}]",
    )?);

    let bodies = futures::stream::iter(mods)
        .map(|mod_info| {
            let client = client.clone();
            let output_dir = output_dir.clone();
            let destinations = destinations.clone();
            let total_pb = total_pb.clone();
            let byte_pb = byte_pb.clone();
            async move {
                download_single_mod(
                    &client,
                    &mod_info,
                    &output_dir,
                    &destinations,
                    &total_pb,
                    &byte_pb,
                    skip_hash,
                )
                .await
            }
        })
        .buffer_unordered(parallel);

    let error_count = AtomicUsize::new(0);
    bodies
        .for_each(|res| async {
            total_pb.inc(1);
            if let Err(e) = res {
                error_count.fetch_add(1, Ordering::SeqCst);
                total_pb.suspend(|| {
                    eprintln!("Download error: {:#}", e);
                });
            }
        })
        .await;

    let failures = error_count.load(Ordering::SeqCst);
    if failures > 0 {
        total_pb.finish_with_message("Some mods failed to download");
        byte_pb.finish_and_clear();
        anyhow::bail!("{} mods failed to download", failures);
    }

    total_pb.finish_with_message("All mods downloaded!");
    byte_pb.finish_and_clear();
    Ok(())
}

async fn download_single_mod(
    client: &Client,
    mod_info: &ModInfo,
    output_dir: &Path,
    destinations: &Mutex<HashSet<String>>,
    main_pb: &ProgressBar,
    byte_pb: &ProgressBar,
    skip_hash: bool,
) -> Result<()> {
    main_pb.set_message(format!("Downloading: {}", mod_info.name));

    let mut target_filename = if mod_info.file_name.is_empty() {
        format!("{}.jar", mod_info.name)
    } else {
        sanitize_filename(&mod_info.file_name)
    };
    let exact_path = mod_info.relative_path.as_deref();
    let api_key = if mod_info.download_origin == DownloadOrigin::CurseForgeOfficial {
        Some(crate::parsers::curseforge::read_api_key()?)
    } else {
        None
    };
    let access = DownloadAccess {
        origin: mod_info.download_origin,
        api_key: api_key.as_ref(),
    };
    if access.origin == DownloadOrigin::Mcim && (skip_hash || mod_info.hash.is_empty()) {
        anyhow::bail!(
            "MCIM downloads require SHA-1 verification; omit --skip-hash or select the official source"
        );
    }
    let mut resolved_real_name = exact_path.is_some() || !mod_info.file_name.is_empty();
    let download_urls = &mod_info.download_urls;

    if exact_path.is_none() && resolved_real_name && target_filename.ends_with(".zip") {
        main_pb.set_message(format!("Skipping resource pack: {}", target_filename));
        return Ok(());
    }

    let staging = tempfile::tempdir_in(output_dir)?;
    let temp_file_path = staging.path().join("download.part");
    let expected_hash = if skip_hash || mod_info.hash.is_empty() {
        None
    } else {
        parse_hash_algorithm(&mod_info.hash_algo)?
            .map(|algorithm| (algorithm, mod_info.hash.as_str()))
    };

    let initial_relative = download_relative_path(exact_path, &target_filename)?;
    let current_file_path = safe_destination(output_dir, &initial_relative)?;
    if current_file_path.is_file()
        && (skip_hash
            || (expected_hash.is_some() && verify_hash(&current_file_path, expected_hash).await?))
    {
        claim_relative_path(&mut *destinations.lock().await, &initial_relative)?;
        main_pb.set_message(format!("Already exists: {}", initial_relative.display()));
        return Ok(());
    }

    main_pb.set_message(format!("Downloading: {}", target_filename));

    let mut last_error = None;
    for (url_index, url) in download_urls.iter().enumerate() {
        if url_index > 0 {
            let wait = Duration::from_millis(500 * url_index as u64);
            sleep(wait).await;
            main_pb.set_message(format!(
                "Retrying: {} (node {})",
                target_filename,
                url_index + 1
            ));
        }

        match try_download_from_url(
            client,
            url,
            &temp_file_path,
            main_pb,
            byte_pb,
            expected_hash,
            access,
        )
        .await
        {
            Ok((final_url, hash_ok)) => {
                if exact_path.is_none()
                    && !resolved_real_name
                    && let Some(real_name) = extract_filename_from_url(&final_url)
                {
                    target_filename = sanitize_filename(&real_name);
                    resolved_real_name = true;
                }

                if exact_path.is_none() && target_filename.ends_with(".zip") {
                    main_pb.set_message(format!("Skipping resource pack: {}", target_filename));
                    if temp_file_path.exists() {
                        let _ = fs::remove_file(&temp_file_path).await;
                    }
                    return Ok(());
                }

                main_pb.set_message(format!("Verifying: {}", target_filename));

                if skip_hash || hash_ok {
                    if !resolved_real_name
                        && target_filename.starts_with("CF-")
                        && let Ok(meta) = ModMetadata::extract_from_jar(&temp_file_path)
                    {
                        target_filename = sanitize_filename(&format!(
                            "{}-{}.jar",
                            meta.get_display_name(&mod_info.name),
                            meta.get_version()
                        ));
                    }
                    let relative = download_relative_path(exact_path, &target_filename)?;
                    let mut claims = destinations.lock().await;
                    claim_relative_path(&mut claims, &relative)?;
                    let final_path = safe_destination(output_dir, &relative)?;
                    fs::rename(&temp_file_path, &final_path).await?;
                    main_pb.set_message(format!("Completed: {}", relative.display()));
                    return Ok(());
                } else {
                    last_error = Some(anyhow::anyhow!("Hash mismatch"));
                }
            }
            Err(e) => last_error = Some(e.context(format!("Downloading {}", mod_info.name))),
        }
    }

    if temp_file_path.exists() {
        let _ = fs::remove_file(&temp_file_path).await;
    }

    main_pb.set_message(format!("Failed: {}", mod_info.name));
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("All nodes failed to download")))
}

#[derive(Clone, Copy)]
struct DownloadAccess<'a> {
    origin: DownloadOrigin,
    api_key: Option<&'a HeaderValue>,
}

fn is_curseforge_cdn(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some("edge.forgecdn.net")
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
}

fn download_request(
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

fn validate_download_url(url: &Url, require_https: bool) -> Result<()> {
    if (require_https && url.scheme() != "https")
        || !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        anyhow::bail!("Refusing invalid or insecure download redirect");
    }
    Ok(())
}

fn validate_mcim_redirect(url: &Url, original_path: &str) -> Result<()> {
    if url.scheme() != "https"
        || url.port_or_known_default() != Some(443)
        || !matches!(
            url.host_str(),
            Some("mod.mcimirror.top" | "edge.forgecdn.net" | "mediafilez.forgecdn.net")
        )
        || url.path() != original_path
    {
        anyhow::bail!(
            "MCIM returned an unexpected file redirect; select an authorized official source instead"
        );
    }
    Ok(())
}

async fn fetch_download(
    client: &Client,
    url: &str,
    access: DownloadAccess<'_>,
) -> Result<Response> {
    let mut url = Url::parse(url).context("Invalid download URL")?;
    let require_https = url.scheme() == "https" || access.origin != DownloadOrigin::Modrinth;
    let original_path = url.path().to_owned();
    for _ in 0..=10 {
        validate_download_url(&url, require_https)?;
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

async fn try_download_from_url(
    client: &Client,
    url: &str,
    file_path: &Path,
    main_pb: &ProgressBar,
    byte_pb: &ProgressBar,
    expected_hash: Option<(HashAlgorithm, &str)>,
    access: DownloadAccess<'_>,
) -> Result<(String, bool)> {
    let response = fetch_download(client, url, access).await?;

    if !response.status().is_success() {
        if is_curseforge_cdn(response.url())
            && access.origin == DownloadOrigin::CurseForgeOfficial
            && matches!(response.status().as_u16(), 401 | 403)
        {
            anyhow::bail!(
                "CurseForge download authorization refused: HTTP {} (check authorized API key and file availability)",
                response.status()
            );
        }
        if access.origin == DownloadOrigin::Mcim {
            anyhow::bail!(
                "MCIM download failed: HTTP {}; retry later or select the official CurseForge source with an authorized key",
                response.status()
            );
        }
        anyhow::bail!("Download failed: HTTP {}", response.status());
    }

    if let Some(disposition) = response.headers().get(reqwest::header::CONTENT_DISPOSITION)
        && let Ok(disp_str) = disposition.to_str()
        && let Some(real_name) = parse_content_disposition(disp_str)
    {
        main_pb.set_message(format!("Downloading: {}", real_name));
    }

    let content_length = response.content_length();
    let final_url = response.url().to_string();
    let file = File::create(file_path).await?;
    if let Some(len) = content_length {
        let _ = file.set_len(len).await;
    }
    let mut writer = BufWriter::new(file);
    let mut stream = response.bytes_stream();

    let mut sha1_hasher = Sha1::new();
    let mut sha512_hasher = Sha512::new();
    let do_hash = expected_hash.is_some();

    while let Some(item) = stream.next().await {
        let chunk = item.map_err(reqwest::Error::without_url)?;
        writer.write_all(&chunk).await?;
        if let Some((algorithm, _)) = expected_hash {
            match algorithm {
                HashAlgorithm::Sha1 => sha1_hasher.update(&chunk),
                HashAlgorithm::Sha512 => sha512_hasher.update(&chunk),
            }
        }
        byte_pb.inc(chunk.len() as u64);
    }
    writer.flush().await?;

    let hash_ok = if do_hash {
        let (algorithm, expected) = expected_hash.expect("hash is present when hashing is enabled");
        let computed = match algorithm {
            HashAlgorithm::Sha1 => hex::encode(sha1_hasher.finalize()),
            HashAlgorithm::Sha512 => hex::encode(sha512_hasher.finalize()),
        };
        hashes_match(&computed, expected)
    } else {
        true
    };

    Ok((final_url, hash_ok))
}

fn parse_content_disposition(header: &str) -> Option<String> {
    header
        .split(';')
        .find(|p| p.trim().starts_with("filename="))
        .map(|p| {
            p.trim()
                .trim_start_matches("filename=")
                .trim_matches('"')
                .to_string()
        })
}

fn extract_filename_from_url(url_str: &str) -> Option<String> {
    let url = Url::parse(url_str).ok()?;
    let last_seg = url.path_segments()?.next_back()?;
    let decoded = urlencoding::decode(last_seg).ok()?.to_string();
    if decoded.ends_with(".jar") || decoded.ends_with(".zip") {
        Some(decoded)
    } else {
        None
    }
}

async fn verify_hash(path: &Path, expected_hash: Option<(HashAlgorithm, &str)>) -> Result<bool> {
    let Some((algorithm, expected_hash)) = expected_hash else {
        return Ok(true);
    };

    let mut file = File::open(path).await?;
    let mut hasher_sha512 = Sha512::new();
    let mut hasher_sha1 = sha1::Sha1::new();
    let mut buf = [0u8; 8192];

    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        match algorithm {
            HashAlgorithm::Sha512 => hasher_sha512.update(&buf[..n]),
            HashAlgorithm::Sha1 => hasher_sha1.update(&buf[..n]),
        }
    }

    let computed = match algorithm {
        HashAlgorithm::Sha512 => hex::encode(hasher_sha512.finalize()),
        HashAlgorithm::Sha1 => hex::encode(hasher_sha1.finalize()),
    };
    Ok(hashes_match(&computed, expected_hash))
}

fn download_relative_path(exact: Option<&Path>, filename: &str) -> Result<PathBuf> {
    match exact {
        Some(path) => Ok(path.to_path_buf()),
        None => validate_relative_path(&format!("mods/{}", filename)),
    }
}

fn claim_relative_path(claims: &mut HashSet<String>, relative: &Path) -> Result<()> {
    let key = relative.to_string_lossy().replace('\\', "/").to_lowercase();
    if claims.iter().any(|previous| {
        previous == &key
            || previous.starts_with(&format!("{}/", key))
            || key.starts_with(&format!("{}/", previous))
    }) {
        anyhow::bail!("Conflicting download destination: {}", relative.display());
    }
    claims.insert(key);
    Ok(())
}

fn hashes_match(computed: &str, expected: &str) -> bool {
    computed.eq_ignore_ascii_case(expected)
}

fn parse_hash_algorithm(algo: &str) -> Result<Option<HashAlgorithm>> {
    match algo.to_ascii_lowercase().as_str() {
        "" | "none" => Ok(None),
        "sha1" => Ok(Some(HashAlgorithm::Sha1)),
        "sha512" => Ok(Some(HashAlgorithm::Sha512)),
        _ => anyhow::bail!("Unsupported hash algorithm: {}", algo),
    }
}

#[cfg(test)]
mod tests {
    use super::{HashAlgorithm, hashes_match, parse_hash_algorithm};

    #[test]
    fn curseforge_key_is_attached_only_to_the_exact_official_https_cdn() {
        let client = reqwest::Client::new();
        let mut key = reqwest::header::HeaderValue::from_static("nonsecret-test-value");
        key.set_sensitive(true);
        for (url, expected) in [
            ("https://edge.forgecdn.net/files/1/2/file.jar", true),
            ("https://edge.forgecdn.net:443/files/1/2/file.jar", true),
            ("https://edge.forgecdn.net:8443/files/1/2/file.jar", false),
            ("http://edge.forgecdn.net/files/1/2/file.jar", false),
            ("https://other.example.invalid/files/1/2/file.jar", false),
            ("https://edge.forgecdn.net.example.invalid/file.jar", false),
            ("https://other.example.invalid/edge.forgecdn.net", false),
        ] {
            let request = super::download_request(
                &client,
                reqwest::Url::parse(url).unwrap(),
                super::DownloadAccess {
                    origin: super::DownloadOrigin::CurseForgeOfficial,
                    api_key: Some(&key),
                },
            )
            .build()
            .unwrap();
            assert_eq!(request.headers().contains_key("x-api-key"), expected);
            if expected {
                assert!(request.headers()["x-api-key"].is_sensitive());
            }
        }
        let modrinth = super::download_request(
            &client,
            reqwest::Url::parse("https://edge.forgecdn.net/files/1/2/file.jar").unwrap(),
            super::DownloadAccess {
                origin: super::DownloadOrigin::Modrinth,
                api_key: None,
            },
        )
        .build()
        .unwrap();
        assert!(!modrinth.headers().contains_key("x-api-key"));
    }

    #[test]
    fn mcim_never_sends_key_and_rejects_unexpected_cdn_redirects() {
        let client = reqwest::Client::new();
        let key = reqwest::header::HeaderValue::from_static("nonsecret-fixture-key");
        let access = super::DownloadAccess {
            origin: super::DownloadOrigin::Mcim,
            api_key: Some(&key),
        };
        let path = "/files/4810/975/ferritecore.jar";
        for host in [
            "mod.mcimirror.top",
            "mediafilez.forgecdn.net",
            "edge.forgecdn.net",
        ] {
            let url = reqwest::Url::parse(&format!("https://{host}{path}")).unwrap();
            assert!(super::validate_mcim_redirect(&url, path).is_ok());
            let request = super::download_request(&client, url, access)
                .build()
                .unwrap();
            assert!(!request.headers().contains_key("x-api-key"));
        }
        for url in [
            "https://untrusted.example.invalid/files/4810/975/ferritecore.jar",
            "https://mediafilez.forgecdn.net/files/4810/976/ferritecore.jar",
            "http://mod.mcimirror.top/files/4810/975/ferritecore.jar",
        ] {
            assert!(
                super::validate_mcim_redirect(&reqwest::Url::parse(url).unwrap(), path).is_err()
            );
        }
    }

    #[tokio::test]
    async fn validates_each_redirect_and_keeps_anonymous_downloads_anonymous() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let second = TcpListener::bind("127.0.0.1:0").unwrap();
        let start = format!("http://{}/start", first.local_addr().unwrap());
        let next = format!("http://{}/final", second.local_addr().unwrap());
        let destination = next.clone();
        let worker = std::thread::spawn(move || {
            for (listener, reply) in [
                (
                    first,
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: {destination}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    ),
                ),
                (
                    second,
                    "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata".into(),
                ),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    stream.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                assert!(
                    !String::from_utf8_lossy(&request)
                        .to_ascii_lowercase()
                        .contains("x-api-key")
                );
                stream.write_all(reply.as_bytes()).unwrap();
            }
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let response = super::fetch_download(
            &client,
            &start,
            super::DownloadAccess {
                origin: super::DownloadOrigin::Modrinth,
                api_key: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(response.url().as_str(), next);
        assert_eq!(response.bytes().await.unwrap().as_ref(), b"data");
        worker.join().unwrap();
        let downgrade = reqwest::Url::parse("http://edge.forgecdn.net/file").unwrap();
        assert!(super::validate_download_url(&downgrade, true).is_err());
    }

    #[test]
    fn rejects_colliding_destinations_before_writing() {
        use std::collections::HashSet;
        use std::path::Path;
        let mut claims = HashSet::new();
        super::claim_relative_path(&mut claims, Path::new("config/a.txt")).unwrap();
        super::claim_relative_path(&mut claims, Path::new("mods/a.txt")).unwrap();
        assert!(super::claim_relative_path(&mut claims, Path::new("config/A.txt")).is_err());
        assert!(super::claim_relative_path(&mut claims, Path::new("config/a.txt/child")).is_err());
        assert!(super::claim_relative_path(&mut claims, Path::new("config")).is_err());
    }

    #[tokio::test]
    async fn downloaded_paths_do_not_follow_source_filenames_or_skip_zip_files() {
        use crate::models::{ModInfo, SideType};
        use indicatif::ProgressBar;
        use sha2::{Digest, Sha512};
        use std::collections::HashSet;
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::path::PathBuf;
        use tokio::sync::Mutex;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/same.jar", listener.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    stream.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata",
                    )
                    .unwrap();
            }
        });
        let mk = |path: &str| ModInfo {
            name: path.to_string(),
            file_name: "same.jar".into(),
            relative_path: Some(PathBuf::from(path)),
            download_origin: super::DownloadOrigin::Modrinth,
            download_urls: vec![url.clone()],
            hash: hex::encode(Sha512::digest(b"data")),
            hash_algo: "sha512".into(),
            side: SideType::Both,
            is_required: true,
        };
        let dir = tempfile::tempdir().unwrap();
        let claims = Mutex::new(HashSet::new());
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let pb = ProgressBar::hidden();
        let a = mk("mods/nested/same.jar");
        let b = mk("resourcepacks/same.zip");
        let (a_result, b_result) = tokio::join!(
            super::download_single_mod(&client, &a, dir.path(), &claims, &pb, &pb, false),
            super::download_single_mod(&client, &b, dir.path(), &claims, &pb, &pb, false)
        );
        a_result.unwrap();
        b_result.unwrap();
        worker.join().unwrap();
        for relative in ["mods/nested/same.jar", "resourcepacks/same.zip"] {
            assert_eq!(std::fs::read(dir.path().join(relative)).unwrap(), b"data");
        }
        assert!(!dir.path().join("mods/same.jar").exists());
    }

    #[test]
    fn compares_hashes_case_insensitively() {
        assert!(hashes_match("deadbeef", "DEADBEEF"));
        assert!(!hashes_match("deadbeef", "deadbeee"));
    }

    #[test]
    fn parses_hash_algorithm_case_insensitively() {
        assert_eq!(
            parse_hash_algorithm("SHA1").unwrap(),
            Some(HashAlgorithm::Sha1)
        );
        assert_eq!(
            parse_hash_algorithm("sha512").unwrap(),
            Some(HashAlgorithm::Sha512)
        );
        assert_eq!(parse_hash_algorithm("none").unwrap(), None);
        assert!(parse_hash_algorithm("md5").is_err());
    }
}
