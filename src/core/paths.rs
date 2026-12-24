use std::path::PathBuf;

/// mcv global home directory ~/.mcv
pub fn mcv_home() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".mcv")
}

pub fn config_file() -> PathBuf {
    mcv_home().join("config.toml")
}

pub fn auth_file() -> PathBuf {
    mcv_home().join("auth.json")
}

pub fn instances_file() -> PathBuf {
    mcv_home().join("instances.toml")
}

pub fn cache_dir() -> PathBuf {
    mcv_home().join("cache")
}

pub fn java_dir() -> PathBuf {
    mcv_home().join("java")
}

/// ~/.mcv/index — cached registry metadata (candidate lists).
///
/// Separate from `cache/` on purpose: artifacts are content-addressed and never expire, while
/// registry facts are per-project, mutable upstream, and therefore TTL'd.
pub fn index_dir() -> PathBuf {
    mcv_home().join("index")
}

/// index/<source>/<project>.json — both segments are remote data, so both are sanitised.
pub fn index_project_path(source: &str, project: &str) -> PathBuf {
    let source = crate::util::safe_file_name(source).unwrap_or_else(|| "unknown".to_string());
    let file = crate::util::safe_file_name(project).unwrap_or_else(|| "unknown".to_string());
    index_dir().join(source).join(format!("{file}.json"))
}

/// cache/jars — candidate jars downloaded only to read their metadata.
///
/// Content-addressed by the same SHA-1 the lock uses, so the bytes a resolution read are the bytes
/// `sync` installs: no second download, and a corrupted file is re-fetched rather than trusted.
pub fn jar_cache_dir() -> PathBuf {
    cache_dir().join("jars")
}

/// <dir>/<sha1>.jar — the blob layout the resolver's cache and `sync` both read.
///
/// One definition on purpose: if the sanitisation changed in only one of them, `sync` would stop
/// recognising the jars a resolution had already downloaded and silently fetch them again.
pub fn jar_blob_path(dir: &std::path::Path, sha1: &str) -> PathBuf {
    let file = crate::util::safe_file_name(sha1).unwrap_or_else(|| "invalid".to_string());
    dir.join(format!("{file}.jar"))
}

/// cache/jars/<sha1>.jar — the SHA-1 is remote data, so it is sanitised like any other.
pub fn jar_cache_path(sha1: &str) -> PathBuf {
    jar_blob_path(&jar_cache_dir(), sha1)
}

pub fn versions_dir() -> PathBuf {
    cache_dir().join("versions")
}

pub fn libraries_dir() -> PathBuf {
    cache_dir().join("libraries")
}

pub fn assets_dir() -> PathBuf {
    cache_dir().join("assets")
}

pub fn assets_indexes_dir() -> PathBuf {
    assets_dir().join("indexes")
}

pub fn natives_dir() -> PathBuf {
    cache_dir().join("natives")
}

/// cache/logging/<version_id>-<sha1_prefix_12>.xml (log4j config)
pub fn logging_path(version_id: &str, sha1: &str) -> PathBuf {
    let version = crate::util::safe_file_name(version_id).unwrap_or_else(|| "unknown".to_string());
    let tag = crate::util::prefix(sha1, 12);
    cache_dir().join("logging").join(format!("{version}-{tag}"))
}

/// cache/versions/<id>/<id>.json
pub fn version_json_path(id: &str) -> PathBuf {
    versions_dir().join(id).join(format!("{id}.json"))
}

/// cache/versions/<id>/<id>.jar
pub fn version_jar_path(id: &str) -> PathBuf {
    versions_dir().join(id).join(format!("{id}.jar"))
}

/// cache/libraries/<rel_path 目录>/<sha1前12>/<filename>
///
/// `rel` and `sha1` come from remote metadata, so both are sanitised: a coordinate that tries
/// to climb out of the cache (`../../..`) is reduced to its file name, and a value that is not
/// a hex hash simply loses the content bucket instead of dictating the directory.
pub fn library_path(rel: &str, sha1: &str) -> PathBuf {
    let flat = flat_library_path(rel);
    if sha1.is_empty() || !crate::util::is_hex_hash(sha1, 12) {
        return flat;
    }
    let dir = flat.parent().unwrap_or(&flat).to_path_buf();
    match flat.file_name() {
        Some(name) => dir.join(crate::util::prefix(sha1, 12)).join(name),
        None => flat,
    }
}

/// The official Maven layout for a library: `libraries/<path>`.
///
/// The launcher metadata defines `downloads.artifact.path` as relative to the libraries
/// directory, and loaders reference exactly that layout (`${library_directory}/<path>` in
/// Forge/NeoForge module paths), so the flat file has to exist alongside our content bucket.
pub fn flat_library_path(rel: &str) -> PathBuf {
    let file = crate::util::safe_file_name(rel).unwrap_or_else(|| "lib.jar".to_string());
    let dir_rel = rel
        .trim_end_matches(&file)
        .trim_end_matches('/')
        .replace('\\', "/");
    let mut base = libraries_dir();
    if !dir_rel.split('/').any(|c| c == "..") {
        base.push(&dir_rel);
    }
    base.join(file)
}

/// 资源对象路径：一律 assets/objects/<hash前2>/<hash>
/// （游戏客户端硬编码 objects/ 目录，virtual 标志与布局无关）
///
/// The hash is remote data: a malformed one is routed to an `invalid/` bucket rather than
/// panicking on a short or non-ASCII string, or escaping the assets directory.
pub fn asset_object_path(hash: &str) -> PathBuf {
    let objects = assets_dir().join("objects");
    if !crate::util::is_hex_hash(hash, 2) {
        return objects
            .join("invalid")
            .join(crate::util::safe_file_name(hash).unwrap_or_else(|| "unknown".to_string()));
    }
    objects.join(crate::util::prefix(hash, 2)).join(hash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mc::manifest::{Library, artifact_path};

    fn lib(name: &str, path: Option<&str>) -> Library {
        serde_json::from_value(serde_json::json!({
            "name": name,
            "downloads": { "artifact": { "url": "https://x/", "sha1": "abc", "size": 1, "path": path } }
        }))
        .unwrap()
    }

    #[test]
    fn artifact_path_from_downloads() {
        let l = lib(
            "net.fabricmc:fabric-loader:0.19.3",
            Some("net/fabricmc/fabric-loader/0.19.3/fabric-loader-0.19.3.jar"),
        );
        assert_eq!(
            artifact_path(&l),
            "net/fabricmc/fabric-loader/0.19.3/fabric-loader-0.19.3.jar"
        );
    }

    #[test]
    fn artifact_path_fallback() {
        let l = lib("net.fabricmc:fabric-loader:0.19.3", None);
        assert_eq!(
            artifact_path(&l),
            "net/fabricmc/fabric-loader/0.19.3/fabric-loader-0.19.3.jar"
        );
    }

    #[test]
    fn artifact_path_with_classifier() {
        let l = lib("net.neoforged:mergetool:2.0.7:api", None);
        assert_eq!(
            artifact_path(&l),
            "net/neoforged/mergetool/2.0.7/mergetool-2.0.7-api.jar"
        );
    }

    #[test]
    fn same_coord_diff_sha1_separate_buckets() {
        let rel = "g/a/1.0/a-1.0.jar";
        let p1 = library_path(rel, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let p2 = library_path(rel, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        assert_ne!(p1, p2);
        assert!(p1.to_string_lossy().contains("aaaaaaaaaaaa"));
    }

    #[test]
    fn index_path_cannot_escape_the_index_dir() {
        let p = index_project_path("modrinth", "../../etc/passwd");
        assert!(p.starts_with(index_dir()), "{}", p.display());
        assert!(!p.to_string_lossy().contains(".."));
    }

    #[test]
    fn jar_cache_path_is_content_addressed_and_contained() {
        let a = jar_cache_path("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let b = jar_cache_path("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        assert_ne!(a, b, "the hash decides the file");
        assert!(a.starts_with(jar_cache_dir()));

        let escape = jar_cache_path("../../../../etc/passwd");
        assert!(escape.starts_with(jar_cache_dir()), "{}", escape.display());
        assert!(!escape.to_string_lossy().contains(".."));

        // One layout, wherever it is rooted: sync reads the resolver's blobs through this path.
        let elsewhere = jar_blob_path(std::path::Path::new("/tmp/blobs"), "aabb");
        assert_eq!(elsewhere, std::path::PathBuf::from("/tmp/blobs/aabb.jar"));
    }
}
