use crate::server_pack::models::{
    LoaderType, ModInfo, PackEntry, PackManifest, ServerContext, SideType,
};
use crate::server_pack::utils::validate_relative_path;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use zip::ZipArchive;

#[derive(Debug, Deserialize)]
struct MrPackIndex {
    #[serde(default)]
    name: String,
    #[serde(default, rename = "versionId")]
    version_id: String,
    dependencies: std::collections::BTreeMap<String, String>,
    files: Vec<MrPackFile>,
}

#[derive(Debug, Deserialize)]
struct MrPackFile {
    path: String,
    hashes: MrPackHashes,
    env: Option<MrPackEnv>,
    downloads: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct MrPackHashes {
    sha1: Option<String>,
    sha512: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MrPackEnv {
    client: Option<String>,
    server: Option<String>,
}

pub(crate) fn parse_modrinth_url(url: &str) -> (String, String) {
    let Ok(url) = reqwest::Url::parse(url) else {
        return (String::new(), String::new());
    };
    if url.scheme() != "https" || url.host_str() != Some("cdn.modrinth.com") {
        return (String::new(), String::new());
    }
    let Some(mut parts) = url.path_segments() else {
        return (String::new(), String::new());
    };
    let (Some("data"), Some(project), Some("versions"), Some(version), Some(_)) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return (String::new(), String::new());
    };
    (project.to_owned(), version.to_owned())
}

pub(crate) fn read_mrpack(path: &Path) -> Result<PackManifest> {
    let file = File::open(path).with_context(|| format!("Failed to open file: {:?}", path))?;
    let mut archive = ZipArchive::new(file).with_context(|| "Failed to open zip archive")?;

    let mut index_file = archive
        .by_name("modrinth.index.json")
        .with_context(|| "modrinth.index.json not found in archive")?;

    let mut json_content = String::new();
    index_file.read_to_string(&mut json_content)?;

    let index: MrPackIndex = serde_json::from_str(&json_content)
        .with_context(|| "Failed to parse modrinth.index.json")?;

    let mc_version = index
        .dependencies
        .get("minecraft")
        .with_context(|| "Minecraft version not found in dependencies")?
        .clone();

    let mut loader = None;
    for (key, version) in index
        .dependencies
        .iter()
        .filter(|(key, _)| key.as_str() != "minecraft")
    {
        let kind = match key.as_str() {
            "fabric-loader" => LoaderType::Fabric,
            "forge" => LoaderType::Forge,
            "neoforge" => LoaderType::NeoForge,
            "quilt-loader" => LoaderType::Quilt,
            _ => bail!("Unknown loader dependency '{key}'"),
        };
        if loader.replace((kind, version.clone())).is_some() {
            bail!("Modrinth pack declares multiple loaders");
        }
    }
    let (loader_type, loader_version) = loader.unwrap_or((LoaderType::Vanilla, String::new()));
    let context = ServerContext {
        minecraft_version: mc_version,
        loader_type,
        loader_version,
        override_dirs: vec!["overrides".into(), "server-overrides".into()],
    };

    let mut entries = Vec::new();

    for file in index.files {
        let file_path_in_pack = validate_relative_path(&file.path)?;
        let declared_client = file.env.as_ref().and_then(|e| e.client.clone());
        let declared_server = file.env.as_ref().and_then(|e| e.server.clone());
        let client_env = declared_client.as_deref().unwrap_or("required");
        let server_env = declared_server.as_deref().unwrap_or("required");
        if client_env == "unsupported" && server_env == "unsupported" {
            bail!("File unsupported on both sides: {}", file.path);
        }
        for env in [client_env, server_env] {
            if !matches!(env, "required" | "optional" | "unsupported") {
                bail!("Invalid environment '{env}' for {}", file.path);
            }
        }
        let side = match (client_env, server_env) {
            (_, "unsupported") => SideType::Client,
            ("unsupported", _) => SideType::Server,
            _ => SideType::Both,
        };
        let file_name = file_path_in_pack
            .file_name()
            .context("File name missing")?
            .to_string_lossy()
            .into_owned();
        let name = file_path_in_pack
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| file_name.clone());
        let sha1 = file.hashes.sha1;
        let (hash, hash_algo) = if let Some(h) = file.hashes.sha512 {
            (h, "sha512".to_string())
        } else if let Some(h) = sha1.clone() {
            (h, "sha1".to_string())
        } else {
            (String::new(), "none".to_string())
        };
        let download_urls = file.downloads;
        if download_urls.is_empty() {
            bail!("Missing download URLs for {}", file.path);
        }
        let mut identities = download_urls
            .iter()
            .map(|url| parse_modrinth_url(url))
            .filter(|(p, v)| !p.is_empty() && !v.is_empty());
        let (project_id, version_id) = identities.next().unwrap_or_default();
        if identities.any(|(p, v)| p != project_id || v != version_id) {
            bail!("Conflicting Modrinth artifact identities for {}", file.path);
        }
        entries.push(PackEntry {
            info: ModInfo {
                name,
                file_name,
                relative_path: Some(file_path_in_pack),
                download_origin: crate::server_pack::sources::DownloadOrigin::Modrinth,
                download_urls,
                hash,
                hash_algo,
                side,
                is_required: server_env == "required",
            },
            project_id,
            version_id,
            sha1,
            client_env: declared_client,
            server_env: declared_server,
        });
    }
    Ok(PackManifest {
        name: index.name,
        version: index.version_id,
        source: "modrinth",
        context,
        entries,
    })
}

#[cfg(test)]
fn parse_mrpack(path: &Path, keep_client: bool) -> Result<(ServerContext, Vec<ModInfo>)> {
    let plan = read_mrpack(path)?;
    let mods = plan
        .entries
        .into_iter()
        .filter_map(|entry| {
            let info = entry.info;
            (keep_client || info.side != SideType::Client).then_some(info)
        })
        .collect();
    Ok((plan.context, mods))
}

#[cfg(test)]
mod tests {
    use super::parse_mrpack;
    use crate::server_pack::utils::write_fixture_archive;
    use std::path::Path;

    #[test]
    fn preserves_manifest_destinations_and_server_side_selection() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("test.mrpack");
        let index = br#"{"dependencies":{"minecraft":"1.20.1","fabric-loader":"0.16.14"},
            "files":[{"path":"mods/deep/a.jar","hashes":{"sha1":"one"},"downloads":["https://example.invalid/a.jar"]},
            {"path":"resourcepacks/a.zip","hashes":{"sha1":"two"},"downloads":["https://example.invalid/other.zip"]},
            {"path":"config/a.jar","hashes":{},"env":{"server":"unsupported"},"downloads":["https://example.invalid/client.jar"]}]}"#;
        write_fixture_archive(&pack, &[("modrinth.index.json", index)]);
        let (ctx, mods) = parse_mrpack(&pack, false).unwrap();
        assert_eq!(ctx.override_dirs, ["overrides", "server-overrides"]);
        assert_eq!(mods.len(), 2);
        assert_eq!(
            mods[0].relative_path.as_deref(),
            Some(Path::new("mods/deep/a.jar"))
        );
        assert_eq!(
            mods[1].relative_path.as_deref(),
            Some(Path::new("resourcepacks/a.zip"))
        );
        assert_eq!(parse_mrpack(&pack, true).unwrap().1.len(), 3);
    }

    #[test]
    fn rejects_invalid_paths_and_entries_without_download_urls() {
        let dir = tempfile::tempdir().unwrap();
        for (name, path, urls) in [
            (
                "unsafe.mrpack",
                "../outside.jar",
                "[\"https://example.invalid/a.jar\"]",
            ),
            ("missing.mrpack", "mods/a.jar", "[]"),
        ] {
            let pack = dir.path().join(name);
            let index = format!(
                r#"{{"dependencies":{{"minecraft":"1.20.1","fabric-loader":"0.16.14"}},
                "files":[{{"path":"{path}","hashes":{{}},"downloads":{urls}}}]}}"#
            );
            write_fixture_archive(&pack, &[("modrinth.index.json", index.as_bytes())]);
            assert!(parse_mrpack(&pack, false).is_err());
        }
    }
}
