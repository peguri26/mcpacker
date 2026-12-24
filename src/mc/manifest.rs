use std::collections::BTreeMap;

use anyhow::Result;
use serde::{Deserialize, Serialize};

/// version_manifest_v2.json
#[derive(Serialize, Deserialize)]
pub struct VersionManifest {
    pub latest: Latest,
    pub versions: Vec<ManifestVersion>,
}

#[derive(Serialize, Deserialize)]
pub struct Latest {
    pub release: String,
    pub snapshot: String,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct ManifestVersion {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub url: String,
    pub sha1: String,
    pub time: String,
    #[serde(rename = "releaseTime")]
    pub release_time: String,
}

/// 单个版本的 version.json（补丁链中的一层）
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionJson {
    pub id: String,
    #[serde(default)]
    pub inherits_from: Option<String>,
    #[serde(default)]
    pub main_class: Option<String>,
    #[serde(default)]
    pub arguments: Arguments,
    /// Pre-1.13 versions declare their game arguments as one template string instead of the
    /// structured `arguments.game` list.
    #[serde(default, rename = "minecraftArguments")]
    pub minecraft_arguments: Option<String>,
    #[serde(default)]
    pub asset_index: Option<AssetIndexInfo>,
    #[serde(default)]
    pub assets: Option<String>,
    #[serde(default)]
    pub java_version: Option<JavaVersion>,
    #[serde(default)]
    pub libraries: Vec<Library>,
    #[serde(default)]
    pub downloads: Downloads,
    #[serde(default)]
    pub logging: Option<Logging>,
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub minimum_launcher_version: Option<i32>,
}

#[derive(Serialize, Deserialize, Default)]
pub struct Arguments {
    #[serde(default)]
    pub game: Vec<ArgumentValue>,
    #[serde(default)]
    pub jvm: Vec<ArgumentValue>,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub enum ArgumentValue {
    Plain(String),
    Ruled { rules: Vec<Rule>, value: RuleValue },
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub enum RuleValue {
    One(String),
    Many(Vec<String>),
}

impl RuleValue {
    pub fn as_vec(&self) -> Vec<&str> {
        match self {
            RuleValue::One(s) => vec![s.as_str()],
            RuleValue::Many(v) => v.iter().map(|s| s.as_str()).collect(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Rule {
    pub action: String,
    #[serde(default)]
    pub os: Option<OsRule>,
    #[serde(default)]
    pub features: Option<serde_json::Value>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct OsRule {
    pub name: Option<String>,
    pub arch: Option<String>,
    pub version: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Library {
    pub name: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub downloads: Option<LibraryDownloads>,
    #[serde(default)]
    pub rules: Option<Vec<Rule>>,
    #[serde(default)]
    pub extract: Option<Extract>,
    #[serde(default)]
    pub natives: Option<BTreeMap<String, String>>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct LibraryDownloads {
    #[serde(default)]
    pub artifact: Option<Artifact>,
    #[serde(default)]
    pub classifiers: Option<BTreeMap<String, Artifact>>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Artifact {
    pub url: String,
    pub sha1: String,
    pub size: i64,
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Extract {
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AssetIndexInfo {
    pub id: String,
    pub url: String,
    pub sha1: String,
    pub size: i64,
    #[serde(default)]
    pub total_size: Option<i64>,
}

#[derive(Serialize, Deserialize, Default)]
pub struct Downloads {
    #[serde(default)]
    pub client: Option<Artifact>,
    #[serde(default)]
    #[allow(dead_code)]
    pub server: Option<Artifact>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Logging {
    pub client: LoggingConfig,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct LoggingConfig {
    pub argument: String,
    pub file: Artifact,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct JavaVersion {
    pub component: String,
    #[serde(rename = "majorVersion")]
    pub major_version: i32,
}

/// 解析 Maven 坐标 `group:artifact:version` 或 `group:artifact:version:classifier`
pub fn parse_coord(name: &str) -> (String, String, String, Option<String>) {
    let parts: Vec<&str> = name.split(':').collect();
    match parts.len() {
        3 => (parts[0].into(), parts[1].into(), parts[2].into(), None),
        4 => (
            parts[0].into(),
            parts[1].into(),
            parts[2].into(),
            Some(parts[3].into()),
        ),
        _ => (name.into(), String::new(), String::new(), None),
    }
}

/// 坐标 → maven 相对路径（g:a:v → g/a/v/a-v.jar）
pub fn maven_path(name: &str) -> String {
    coord_to_path(name)
}

/// Maven coordinate → repository-relative path, honoring the `@ext` suffix the Forge/NeoForge
/// install profiles use (`group:artifact:version[:classifier][@ext]`).
pub fn coord_to_path(name: &str) -> String {
    let (coord, ext) = match name.rsplit_once('@') {
        Some((c, e)) if !e.is_empty() && !e.contains(':') => (c, e),
        _ => (name, "jar"),
    };
    let (group, artifact, version, classifier) = parse_coord(coord);
    let file = match classifier {
        Some(c) => format!("{artifact}-{version}-{c}.{ext}"),
        None => format!("{artifact}-{version}.{ext}"),
    };
    format!(
        "{}/{}/{}/{}",
        group.replace('.', "/"),
        artifact,
        version,
        file
    )
}

/// library 实际下载目标（优先 downloads.artifact.path，否则按坐标拼）
pub fn artifact_path(lib: &Library) -> String {
    if let Some(d) = &lib.downloads
        && let Some(a) = &d.artifact
        && let Some(p) = &a.path
    {
        return p.clone();
    }
    maven_path(&lib.name)
}

/// 解析版本参数（精确 / latest-release / latest-snapshot / 范围如 26.x），可选类型过滤
pub fn resolve_version<'a>(
    manifest: &'a VersionManifest,
    arg: &str,
    type_filter: Option<&str>,
) -> Result<&'a ManifestVersion> {
    let matches_type = |v: &ManifestVersion| type_filter.is_none_or(|t| v.kind == t);
    let find = |id: &str| {
        manifest
            .versions
            .iter()
            .find(|v| v.id == id && matches_type(v))
    };

    let v = match arg {
        "latest-release" => find(&manifest.latest.release),
        "latest-snapshot" => find(&manifest.latest.snapshot),
        _ if arg.ends_with(".x") => {
            let prefix = &arg[..arg.len() - 2];
            manifest
                .versions
                .iter()
                .filter(|v| v.id.starts_with(prefix) && matches_type(v))
                .max_by(|a, b| a.release_time.cmp(&b.release_time))
        }
        _ => find(arg),
    };
    v.ok_or_else(|| anyhow::anyhow!("version not found: {arg}"))
}

/// classifier 的相对路径（g/a/v/a-v-<classifier>.jar）
pub fn classifier_path(rel_coord: &str, classifier: &str) -> String {
    let (group, artifact, version, _) = parse_coord(rel_coord);
    format!(
        "{}/{}/{}/{}-{}-{}.jar",
        group.replace('.', "/"),
        artifact,
        version,
        artifact,
        version,
        classifier
    )
}

#[cfg(test)]
mod coord_tests {
    use super::*;

    #[test]
    fn coord_to_path_handles_classifier_and_extension() {
        assert_eq!(
            coord_to_path("net.minecraft:client:1.21.1-20240808.144430:slim"),
            "net/minecraft/client/1.21.1-20240808.144430/client-1.21.1-20240808.144430-slim.jar"
        );
        assert_eq!(
            coord_to_path("net.neoforged:neoform:1.21.1-20240808.144430:mappings@txt"),
            "net/neoforged/neoform/1.21.1-20240808.144430/neoform-1.21.1-20240808.144430-mappings.txt"
        );
        assert_eq!(
            coord_to_path("de.siegmar:fastcsv:2.0.0@jar"),
            "de/siegmar/fastcsv/2.0.0/fastcsv-2.0.0.jar"
        );
        assert_eq!(
            coord_to_path("net.neoforged:neoforge:21.1.1:universal"),
            "net/neoforged/neoforge/21.1.1/neoforge-21.1.1-universal.jar"
        );
    }
}
