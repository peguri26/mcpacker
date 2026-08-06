use std::path::PathBuf;

use crate::core::paths;

/// cache/versions/<id>/<id>.json
pub fn version_json_path(id: &str) -> PathBuf {
    paths::versions_dir().join(id).join(format!("{id}.json"))
}

/// cache/versions/<id>/<id>.jar
pub fn version_jar_path(id: &str) -> PathBuf {
    paths::versions_dir().join(id).join(format!("{id}.jar"))
}

/// cache/libraries/<rel_path 目录>/<sha1前12>/<filename>
/// 坐标分桶 + 内容哈希兜底：同坐标不同内容自动分两条记录；sha1 为空 = 本地生成文件（标准路径）
pub fn library_path(rel: &str, sha1: &str) -> PathBuf {
    let file = rel.rsplit('/').next().unwrap_or("lib.jar").to_string();
    let dir = rel.trim_end_matches(&file).trim_end_matches('/');
    let base = paths::libraries_dir().join(dir);
    if sha1.is_empty() {
        base.join(file)
    } else {
        base.join(&sha1[..12.min(sha1.len())]).join(file)
    }
}

/// 资源对象路径：一律 assets/objects/<hash前2>/<hash>
/// （游戏客户端硬编码 objects/ 目录，virtual 标志与布局无关）
pub fn asset_object_path(hash: &str) -> PathBuf {
    paths::assets_dir()
        .join("objects")
        .join(&hash[..2])
        .join(hash)
}

/// cache/natives/<version_id>/<lib_sha1前12>/
pub fn natives_dir(version_id: &str, lib_sha1: &str) -> PathBuf {
    paths::natives_dir()
        .join(version_id)
        .join(&lib_sha1[..12.min(lib_sha1.len())])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mc::manifest::{artifact_path, Library};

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
