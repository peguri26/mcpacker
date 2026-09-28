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
    cache_dir()
        .join("logging")
        .join(format!("{version_id}-{}", &sha1[..12.min(sha1.len())]))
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
/// 坐标分桶 + 内容哈希兜底：同坐标不同内容自动分两条记录；sha1 为空 = 本地生成文件（标准路径）
pub fn library_path(rel: &str, sha1: &str) -> PathBuf {
    let file = rel.rsplit('/').next().unwrap_or("lib.jar").to_string();
    let dir = rel.trim_end_matches(&file).trim_end_matches('/');
    let base = libraries_dir().join(dir);
    if sha1.is_empty() {
        base.join(file)
    } else {
        base.join(&sha1[..12.min(sha1.len())]).join(file)
    }
}

/// 资源对象路径：一律 assets/objects/<hash前2>/<hash>
/// （游戏客户端硬编码 objects/ 目录，virtual 标志与布局无关）
pub fn asset_object_path(hash: &str) -> PathBuf {
    assets_dir().join("objects").join(&hash[..2]).join(hash)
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
}
