use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::cache;
use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::paths;
use crate::mc::manifest::{
    ArgumentValue, AssetIndexInfo, JavaVersion, Library, LoggingConfig, VersionJson, artifact_path,
    classifier_path,
};
use crate::mc::rules::rules_match;
use crate::net::download::Downloader;

pub struct AuthInfo {
    pub username: String,
    pub uuid: String,
    pub access_token: String,
    /// msa | legacy
    pub user_type: String,
}

pub struct Merged {
    pub version_id: String,
    /// 继承链底层（vanilla）的版本 id，client jar 所在层
    pub client_jar_id: String,
    pub kind: String,
    pub main_class: Option<String>,
    pub game_args: Vec<String>,
    pub jvm_args: Vec<String>,
    pub libraries: Vec<Library>,
    /// 需要解压的 natives：(库, 老格式 classifier key；None = 新格式独立条目)
    pub native_jars: Vec<(Library, Option<String>)>,
    pub asset_index: Option<AssetIndexInfo>,
    pub logging: Option<LoggingConfig>,
    pub java_version: Option<JavaVersion>,
}

/// 沿 inheritsFrom 递归加载版本链（子层在前）
pub fn load_chain(root_id: &str) -> Result<Vec<VersionJson>> {
    let mut chain = Vec::new();
    let mut id = root_id.to_string();
    for _ in 0..16 {
        let path = cache::version_json_path(&id);
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("version '{id}' is not installed (run 'mcv install {id}')"))?;
        let vj: VersionJson = serde_json::from_str(&text)?;
        let next = vj.inherits_from.clone();
        chain.push(vj);
        match next {
            Some(n) => id = n,
            None => break,
        }
    }
    Ok(chain)
}

/// 合并版本链：子层字段覆盖父层；libraries 去重（子层优先）；arguments 按链序拼接
pub fn merge(chain: &[VersionJson]) -> Result<Merged> {
    let mut merged = Merged {
        version_id: chain[0].id.clone(),
        client_jar_id: chain
            .last()
            .map(|v| v.id.clone())
            .unwrap_or_else(|| chain[0].id.clone()),
        kind: chain[0].kind.clone(),
        main_class: None,
        game_args: Vec::new(),
        jvm_args: Vec::new(),
        libraries: Vec::new(),
        native_jars: Vec::new(),
        asset_index: None,
        logging: None,
        java_version: None,
    };

    let mut seen = std::collections::HashSet::new();
    for vj in chain {
        if merged.main_class.is_none() {
            merged.main_class = vj.main_class.clone();
        }
        if merged.java_version.is_none() {
            merged.java_version = vj.java_version.clone();
        }
        if merged.logging.is_none() {
            merged.logging = vj.logging.clone().map(|l| l.client);
        }
        if merged.asset_index.is_none() {
            merged.asset_index = vj.asset_index.clone();
        }
        for a in &vj.arguments.game {
            if let Some(s) = filter_arg(a) {
                merged.game_args.push(s);
            }
        }
        for a in &vj.arguments.jvm {
            if let Some(s) = filter_arg(a) {
                merged.jvm_args.push(s);
            }
        }
        for l in &vj.libraries {
            if seen.insert(l.name.clone()) {
                merged.libraries.push(l.clone());
            }
        }
    }

    // rules 平台过滤
    merged
        .libraries
        .retain(|l| l.rules.as_ref().is_none_or(|rules| rules_match(rules)));

    // natives 收集：老格式（natives 字段 + classifiers）与新格式（坐标带 :natives- 段）
    let libs = merged.libraries.clone();
    for lib in &libs {
        if let Some(natives) = &lib.natives {
            if let Some(d) = &lib.downloads
                && let Some(cs) = &d.classifiers
                && let Some(key) = natives_classifier_key(natives, cs)
            {
                merged.native_jars.push((lib.clone(), Some(key)));
            }
        } else if lib.name.contains(":natives-") {
            merged.native_jars.push((lib.clone(), None));
        }
    }
    Ok(merged)
}

fn filter_arg(a: &ArgumentValue) -> Option<String> {
    match a {
        ArgumentValue::Plain(s) => Some(s.clone()),
        ArgumentValue::Ruled { rules, value } => {
            if rules_match(rules) {
                Some(value.as_vec().join(" "))
            } else {
                None
            }
        }
    }
}

/// 老格式 natives：按当前平台从 classifiers 里挑 key（优先带 arch 的）
fn natives_classifier_key(
    natives: &BTreeMap<String, String>,
    classifiers: &BTreeMap<String, crate::mc::manifest::Artifact>,
) -> Option<String> {
    let base = natives.get(crate::util::mojang_os())?;
    let with_arch = format!("{base}-{}", crate::util::mojang_arch());
    if classifiers.contains_key(&with_arch) {
        Some(with_arch)
    } else if classifiers.contains_key(base) {
        Some(base.clone())
    } else {
        None
    }
}

/// 解压 natives jar 到缓存（stamp 标记避免重复解压）
fn ensure_natives(merged: &Merged) -> Result<PathBuf> {
    let dir = paths::natives_dir().join(&merged.version_id);
    for (lib, classifier) in &merged.native_jars {
        let d = lib
            .downloads
            .as_ref()
            .context("natives library missing downloads")?;
        let (rel, sha1, exclude) = match classifier {
            Some(key) => {
                let cs = d
                    .classifiers
                    .as_ref()
                    .context("natives library missing classifiers")?;
                let a = cs.get(key).context("classifier not found")?;
                (
                    a.path
                        .clone()
                        .unwrap_or_else(|| classifier_path(&lib.name, key)),
                    a.sha1.clone(),
                    lib.extract.as_ref().map(|e| e.exclude.clone()),
                )
            }
            None => {
                let a = d
                    .artifact
                    .as_ref()
                    .context("natives library missing artifact")?;
                (
                    a.path.clone().unwrap_or_else(|| artifact_path(lib)),
                    a.sha1.clone(),
                    lib.extract.as_ref().map(|e| e.exclude.clone()),
                )
            }
        };
        let jar = cache::library_path(&rel, &sha1);
        if !jar.exists() {
            bail!(
                "natives file missing: {} (run 'mcv install' to fix)",
                jar.display()
            );
        }
        let out = dir.join(&sha1[..12.min(sha1.len())]);
        if !out.join("stamp").exists() {
            extract_jar(&jar, &out, exclude.as_deref())?;
            std::fs::write(out.join("stamp"), "")?;
        }
    }
    Ok(dir)
}

fn extract_jar(jar: &Path, dest: &Path, exclude: Option<&[String]>) -> Result<()> {
    let file = std::fs::File::open(jar)?;
    let mut zip = zip::ZipArchive::new(file).context("打开 jar")?;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        let name = entry.name().to_string();
        if name.ends_with('/') || name.starts_with("META-INF/") {
            continue;
        }
        if let Some(ex) = exclude
            && ex.iter().any(|e| name.starts_with(e))
        {
            continue;
        }
        let out = dest.join(&name);
        if let Some(p) = out.parent() {
            std::fs::create_dir_all(p)?;
        }
        let mut f = std::fs::File::create(&out)?;
        std::io::copy(&mut entry, &mut f)?;
    }
    Ok(())
}

/// classpath：全部库 artifact jar + client jar（末尾）
/// （NeoForge 的 patched/universal jar 不在 classpath，由 FML 从 libraryDirectory 加载）
fn classpath(merged: &Merged) -> Result<String> {
    let mut entries: Vec<PathBuf> = Vec::new();
    for lib in &merged.libraries {
        if let Some(a) = lib.downloads.as_ref().and_then(|d| d.artifact.as_ref()) {
            let rel = a.path.clone().unwrap_or_else(|| artifact_path(lib));
            let p = cache::library_path(&rel, &a.sha1);
            if !p.exists() {
                bail!(
                    "library file missing: {} (run 'mcv install' to fix)",
                    p.display()
                );
            }
            entries.push(p);
        }
    }
    let client = cache::version_jar_path(&merged.client_jar_id);
    if !client.exists() {
        bail!(
            "client jar missing: {} (run 'mcv install' to fix)",
            client.display()
        );
    }
    entries.push(client);
    Ok(entries
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(":"))
}

/// 展开 ${var} 模板；未定义的变量替换为空（官方 launcher 同语义）
fn expand(template: &str, vars: &BTreeMap<&str, String>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find('}') {
            Some(end) => {
                let name = &after[..end];
                out.push_str(vars.get(name).map(String::as_str).unwrap_or(""));
                rest = &after[end + 1..];
            }
            None => {
                out.push_str("${");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// 组装 JVM/游戏参数并启动，返回游戏退出码
pub async fn launch(
    dl: &Downloader,
    merged: &Merged,
    inst: &Instance,
    dir: &Path,
    cfg: &Config,
    auth: &AuthInfo,
) -> Result<i32> {
    let natives = ensure_natives(merged)?;
    let java_major = merged
        .java_version
        .as_ref()
        .map(|j| j.major_version)
        .unwrap_or(8);
    let java = crate::java::resolve_java(java_major)?;
    let cp = classpath(merged)?;
    let asset_index = merged
        .asset_index
        .clone()
        .context("version chain missing assetIndex")?;

    // logging 文件（版本 JSON 声明，缺失则下载；失败不阻断启动）
    let mut vars = BTreeMap::new();
    if let Some(log) = &merged.logging {
        let log_path = paths::logging_path(&merged.version_id, &log.file.sha1);
        if !log_path.exists()
            && let Err(e) = dl
                .download_to(&log.file.url, &log_path, Some(&log.file.sha1))
                .await
        {
            crate::util::warn(format!(
                "failed to download log4j configuration, skipping: {e:#}"
            ));
        }
        if log_path.exists() {
            vars.insert("path", log_path.display().to_string());
        }
    }
    vars.insert(
        "library_directory",
        paths::libraries_dir().display().to_string(),
    );
    vars.insert("assets_root", paths::assets_dir().display().to_string());
    vars.insert("assets_index_name", asset_index.id.clone());
    vars.insert("game_directory", dir.display().to_string());
    vars.insert("version_name", merged.version_id.clone());
    vars.insert("natives_directory", natives.display().to_string());
    vars.insert("classpath", cp);
    vars.insert("launcher_name", "mcv".to_string());
    vars.insert("launcher_version", env!("CARGO_PKG_VERSION").to_string());
    vars.insert("auth_player_name", auth.username.clone());
    vars.insert("auth_uuid", auth.uuid.clone());
    vars.insert("auth_access_token", auth.access_token.clone());
    vars.insert("user_type", auth.user_type.clone());
    vars.insert("version_type", merged.kind.clone());
    vars.insert("profile_name", inst.instance.name.clone());
    vars.insert("resolution_width", "854".to_string());
    vars.insert("resolution_height", "480".to_string());
    let _ = cfg;

    let main_class = merged
        .main_class
        .as_ref()
        .context("version manifest missing mainClass")?;

    let mut cmd = std::process::Command::new(&java);
    cmd.current_dir(dir);
    let memory = if inst.launch.memory.is_empty() {
        "2G"
    } else {
        inst.launch.memory.as_str()
    };
    cmd.arg(format!("-Xmx{memory}"));
    for a in &merged.jvm_args {
        cmd.arg(expand(a, &vars));
    }
    if let Some(log) = &merged.logging {
        cmd.arg(expand(&log.argument, &vars));
    }
    cmd.arg(format!("-Djava.library.path={}", natives.display()));
    cmd.arg("-cp").arg(expand("${classpath}", &vars));
    cmd.arg(main_class);
    for a in &merged.game_args {
        cmd.arg(expand(a, &vars));
    }
    // 固定参数：新版版本 JSON 的 arguments 自带（展开后已含），老版本缺失时补齐
    let has_arg = |name: &str| merged.game_args.iter().any(|a| a == name);
    if !has_arg("--gameDir") {
        cmd.arg("--gameDir").arg(dir);
    }
    if !has_arg("--assetsDir") {
        cmd.arg("--assetsDir").arg(paths::assets_dir());
    }
    if !has_arg("--assetIndex") {
        cmd.arg("--assetIndex").arg(&asset_index.id);
    }
    if !has_arg("--version") {
        cmd.arg("--version").arg(&merged.version_id);
    }
    if !has_arg("--accessToken") {
        cmd.arg("--accessToken").arg(&auth.access_token);
    }
    if !has_arg("--uuid") {
        cmd.arg("--uuid").arg(&auth.uuid);
    }
    if !has_arg("--username") {
        cmd.arg("--username").arg(&auth.username);
    }
    if !has_arg("--userType") {
        cmd.arg("--userType").arg(&auth.user_type);
    }
    for a in &inst.launch.jvm_args {
        cmd.arg(a);
    }
    for a in &inst.launch.game_args {
        cmd.arg(a);
    }

    crate::util::info(format!(
        "launching {} (Java {}: {})",
        merged.version_id,
        java_major,
        java.display()
    ));
    let status = cmd.status().context("failed to launch Minecraft process")?;
    Ok(status.code().unwrap_or(1))
}
