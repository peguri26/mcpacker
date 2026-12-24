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
    let mut seen = std::collections::HashSet::new();
    for _ in 0..16 {
        if id.contains(['/', '\\']) || !seen.insert(id.clone()) {
            bail!("invalid or cyclic Minecraft version inheritance");
        }
        crate::server_pack::utils::validate_relative_path(&id)?;
        let path = cache::version_json_path(&id);
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("version '{id}' is not installed (run 'mcv install {id}')"))?;
        let vj: VersionJson = serde_json::from_str(&text)?;
        if vj.id != id {
            bail!("installed profile identity does not match '{id}'");
        }
        let next = vj.inherits_from.clone();
        chain.push(vj);
        match next {
            Some(n) => id = n,
            None => return Ok(chain),
        }
    }
    bail!("Minecraft version inheritance is too deep")
}

/// 合并版本链：子层字段覆盖父层；libraries 去重（子层优先）；arguments 按链序拼接
pub fn merge(chain: &[VersionJson]) -> Result<Merged> {
    let root = chain
        .first()
        .context("version inheritance chain is empty")?;
    let mut merged = Merged {
        version_id: root.id.clone(),
        client_jar_id: chain
            .last()
            .map(|v| v.id.clone())
            .unwrap_or_else(|| root.id.clone()),
        kind: root.kind.clone(),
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
        for l in &vj.libraries {
            // Only an applicable child library can override its parent. Preserve
            // separate classifiers/native variants but not two versions of the
            // same Maven artifact on the same classpath.
            if l.rules.as_ref().is_some_and(|rules| !rules_match(rules)) {
                continue;
            }
            if seen.insert(library_key(l)) {
                merged.libraries.push(l.clone());
            }
        }
    }

    // Modern child arguments extend the parent's array. Legacy Forge profiles
    // instead contain a complete minecraftArguments template, which replaces
    // the parent template rather than repeating --username, --version, etc.
    let legacy = chain
        .iter()
        .position(|v| v.arguments.game.is_empty() && v.minecraft_arguments.is_some());
    for (index, vj) in chain.iter().enumerate().rev() {
        if Some(index) == legacy
            && let Some(template) = &vj.minecraft_arguments
        {
            merged
                .game_args
                .extend(template.split_whitespace().map(String::from));
        }
        for arg in &vj.arguments.game {
            merged.game_args.extend(filter_arg(arg));
        }
        for arg in &vj.arguments.jvm {
            merged.jvm_args.extend(filter_arg(arg));
        }
    }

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

/// Maven artifact identity without its version. Keep ordinary and native
/// entries distinct even when a legacy manifest repeats their coordinates.
fn library_key(library: &Library) -> (String, String, Option<String>, String, bool) {
    let (coordinate, extension) = library
        .name
        .rsplit_once('@')
        .unwrap_or((&library.name, "jar"));
    let (group, artifact, _, classifier) = crate::mc::manifest::parse_coord(coordinate);
    (
        group,
        artifact,
        classifier,
        extension.to_owned(),
        carries_natives(library),
    )
}

/// Does this library entry carry native binaries (either style)?
fn carries_natives(l: &Library) -> bool {
    l.natives.is_some()
        || l.name.contains(":natives-")
        || l.downloads
            .as_ref()
            .and_then(|d| d.classifiers.as_ref())
            .is_some()
}

/// One argument entry can hold several values (the Windows `-Dos.name` / `-Dos.version`
/// pair in 1.13-1.18.2, for instance). Each becomes its own argv element — joining them with a
/// space produced a single, silently corrupted JVM property.
fn filter_arg(a: &ArgumentValue) -> Vec<String> {
    match a {
        ArgumentValue::Plain(s) => vec![s.clone()],
        ArgumentValue::Ruled { rules, value } => {
            if rules_match(rules) {
                value.as_vec().into_iter().map(String::from).collect()
            } else {
                Vec::new()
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
        // Extract flat into `dir`, which is exactly what -Djava.library.path points at:
        // java.library.path entries are not searched recursively, so a per-hash subdirectory
        // left every native one level too deep for the JVM to find.
        let stamp = dir.join(format!(".stamp-{}", crate::util::prefix(&sha1, 12)));
        if !stamp.exists() {
            extract_jar(&jar, &dir, exclude.as_deref())?;
            std::fs::write(&stamp, "")?;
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
        let relative = entry
            .enclosed_name()
            .context("unsafe path in native archive")?;
        if entry
            .unix_mode()
            .is_some_and(|mode| mode & 0o170000 == 0o120000)
        {
            bail!("symbolic link in native archive");
        }
        let out = crate::server_pack::utils::safe_destination(dest, &relative)?;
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
    entries.dedup();
    Ok(entries
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(classpath_separator()))
}

/// The JVM splits `-cp` on the platform path separator: `;` on Windows, `:` elsewhere.
pub fn classpath_separator() -> &'static str {
    if cfg!(windows) { ";" } else { ":" }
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
    log_level: crate::logfilter::Level,
) -> Result<i32> {
    let natives = ensure_natives(merged)?;
    let java_major = merged
        .java_version
        .as_ref()
        .map(|j| j.major_version)
        .unwrap_or(8);
    let java = crate::java::resolve_java(java_major)?;
    // Older caches predate the flat layout: publish it for everything already on disk so
    // loader module paths can resolve without a re-download.
    for lib in &merged.libraries {
        if let Some(a) = lib.downloads.as_ref().and_then(|d| d.artifact.as_ref()) {
            let rel = a.path.clone().unwrap_or_else(|| artifact_path(lib));
            crate::mc::version::materialize_flat_library(&rel, &a.sha1);
        }
    }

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
    // ≤1.6.4 resolves assets by name from a materialised tree; every other version reads the
    // object store directly. `--assetsDir` must name whichever one this version uses.
    let assets_root = crate::mc::assets::assets_root_for(&asset_index.id);
    vars.insert("assets_root", assets_root.display().to_string());
    // Pre-13w48b template used ${game_assets} for the same thing
    vars.insert("game_assets", assets_root.display().to_string());
    vars.insert("assets_index_name", asset_index.id.clone());
    vars.insert("game_directory", dir.display().to_string());
    vars.insert("version_name", merged.version_id.clone());
    vars.insert("natives_directory", natives.display().to_string());
    vars.insert("classpath", cp);
    vars.insert("classpath_separator", classpath_separator().to_string());
    vars.insert("launcher_name", "mcv".to_string());
    vars.insert("launcher_version", env!("CARGO_PKG_VERSION").to_string());
    vars.insert("auth_player_name", auth.username.clone());
    // 13w16a-13w39b passed the session as `token:<accessToken>:<uuid>`
    vars.insert(
        "auth_session",
        format!("token:{}:{}", auth.access_token, auth.uuid),
    );
    vars.insert("user_properties", "{}".to_string());
    vars.insert("profile_properties", "{}".to_string());
    vars.insert("version_type", merged.kind.clone());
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
    cmd.env_remove("CURSEFORGE_API_KEY");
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
    // User-supplied JVM flags belong to the JVM, which means before the main class: anything
    // after it is handed to Minecraft, whose argument parser drops unknown options silently.
    for a in &inst.launch.jvm_args {
        cmd.arg(expand(a, &vars));
    }
    cmd.arg(format!("-Djava.library.path={}", natives.display()));
    if !merged.jvm_args.iter().any(|arg| {
        matches!(arg.as_str(), "-cp" | "-classpath" | "--class-path")
            || arg.starts_with("--class-path=")
    }) {
        cmd.arg("-cp").arg(expand("${classpath}", &vars));
    }
    cmd.arg(main_class);
    for a in &merged.game_args {
        cmd.arg(expand(a, &vars));
    }
    // The version's own template is authoritative: 1.5.2 passes the player name positionally
    // and 1.21.9 dropped --userType, so only fill in arguments when a version declared none.
    if merged.game_args.is_empty() {
        cmd.arg("--gameDir").arg(dir);
        cmd.arg("--assetsDir").arg(&assets_root);
        cmd.arg("--assetIndex").arg(&asset_index.id);
        cmd.arg("--version").arg(&merged.version_id);
        cmd.arg("--accessToken").arg(&auth.access_token);
        cmd.arg("--uuid").arg(&auth.uuid);
        cmd.arg("--username").arg(&auth.username);
        cmd.arg("--userType").arg(&auth.user_type);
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
    // The game's log goes through a level filter; the untruncated log still lands in the
    // instance's logs/latest.log, so filtering the console loses nothing.
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().with_context(|| {
        format!(
            "failed to launch Minecraft process (Java: {})",
            java.display()
        )
    })?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_thread = stdout.map(|s| {
        std::thread::spawn(move || {
            let mut sink = std::io::stdout();
            let _ = crate::logfilter::pump(std::io::BufReader::new(s), &mut sink, log_level);
        })
    });
    let err_thread = stderr.map(|s| {
        std::thread::spawn(move || {
            let mut sink = std::io::stderr();
            let _ = crate::logfilter::pump(std::io::BufReader::new(s), &mut sink, log_level);
        })
    });

    let status = child.wait().context("failed to launch Minecraft process")?;
    if let Some(t) = out_thread {
        let _ = t.join();
    }
    if let Some(t) = err_thread {
        let _ = t.join();
    }
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vj(value: serde_json::Value) -> VersionJson {
        serde_json::from_value(value).unwrap()
    }

    /// 1.13-1.18.2 metadata ships the same LWJGL coordinate twice: a plain copy first, then a
    /// copy carrying `natives`/`classifiers`. Both must survive the merge, and the natives
    /// variant must reach `native_jars`.
    #[test]
    fn merge_keeps_natives_bearing_duplicate_coordinates() {
        // Keys follow the host so the test exercises the same platform path the launcher does
        let os = crate::util::mojang_os();
        let plain = serde_json::json!({
            "name": "org.lwjgl:lwjgl:3.2.2",
            "downloads": {"artifact": {"url": "https://x/lwjgl.jar", "sha1": "aa", "size": 1,
                                       "path": "org/lwjgl/lwjgl/3.2.2/lwjgl-3.2.2.jar"}}
        });
        let mut natives_map = serde_json::Map::new();
        natives_map.insert(os.to_string(), serde_json::json!("natives-test"));
        let mut classifiers = serde_json::Map::new();
        classifiers.insert(
            "natives-test".to_string(),
            serde_json::json!({"url": "https://x/lwjgl-natives.jar", "sha1": "bb", "size": 1,
                               "path": "org/lwjgl/lwjgl/3.2.2/lwjgl-3.2.2-natives.jar"}),
        );
        let with_natives = serde_json::json!({
            "name": "org.lwjgl:lwjgl:3.2.2",
            "natives": serde_json::Value::Object(natives_map),
            "downloads": {
                "artifact": {"url": "https://x/lwjgl.jar", "sha1": "aa", "size": 1,
                             "path": "org/lwjgl/lwjgl/3.2.2/lwjgl-3.2.2.jar"},
                "classifiers": serde_json::Value::Object(classifiers)
            }
        });

        let child = vj(serde_json::json!({
            "id": "1.16.5",
            "type": "release",
            "mainClass": "net.minecraft.client.main.Main",
            "libraries": [plain, with_natives]
        }));
        let merged = merge(&[child]).unwrap();

        assert_eq!(
            merged
                .libraries
                .iter()
                .filter(|l| l.natives.is_some())
                .count(),
            1,
            "the natives-bearing copy of a duplicated coordinate must be kept"
        );
        assert_eq!(
            merged.native_jars.len(),
            1,
            "the platform natives entry must reach native_jars"
        );
    }

    #[test]
    fn modern_child_overrides_library_versions_and_extends_parent_arguments() {
        let child = vj(serde_json::json!({
            "id": "1.20.1-forge-47.3.0",
            "inheritsFrom": "1.20.1",
            "mainClass": "cpw.mods.bootstraplauncher.BootstrapLauncher",
            "arguments": {"game": ["--launchTarget", "forgeclient"], "jvm": ["-Dchild=true"]},
            "libraries": [
                {"name": "org.ow2.asm:asm:9.7"},
                {"name": "test:other:2.0:classifier"}
            ]
        }));
        let parent = vj(serde_json::json!({
            "id": "1.20.1",
            "mainClass": "net.minecraft.client.main.Main",
            "arguments": {"game": ["--username", "${auth_player_name}"], "jvm": ["-Dparent=true"]},
            "libraries": [
                {"name": "org.ow2.asm:asm:9.4"},
                {"name": "test:other:1.0"},
                {"name": "test:other:1.0:classifier"}
            ]
        }));
        let merged = merge(&[child, parent]).unwrap();
        assert_eq!(merged.client_jar_id, "1.20.1");
        assert_eq!(
            merged.main_class.as_deref(),
            Some("cpw.mods.bootstraplauncher.BootstrapLauncher")
        );
        assert_eq!(
            merged.game_args,
            [
                "--username",
                "${auth_player_name}",
                "--launchTarget",
                "forgeclient"
            ]
        );
        assert_eq!(merged.jvm_args, ["-Dparent=true", "-Dchild=true"]);
        let names = merged
            .libraries
            .iter()
            .map(|l| l.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "org.ow2.asm:asm:9.7",
                "test:other:2.0:classifier",
                "test:other:1.0"
            ]
        );
    }

    #[test]
    fn legacy_forge_child_template_replaces_parent_template() {
        let child = vj(serde_json::json!({
            "id": "1.12.2-forge-14.23.5.2860",
            "inheritsFrom": "1.12.2",
            "minecraftArguments": "--username ${auth_player_name} --version ${version_name} --tweakClass net.minecraftforge.fml.common.launcher.FMLTweaker"
        }));
        let parent = vj(serde_json::json!({
            "id": "1.12.2",
            "minecraftArguments": "--username ${auth_player_name} --version ${version_name}"
        }));
        let merged = merge(&[child, parent]).unwrap();
        assert_eq!(
            merged.game_args,
            [
                "--username",
                "${auth_player_name}",
                "--version",
                "${version_name}",
                "--tweakClass",
                "net.minecraftforge.fml.common.launcher.FMLTweaker"
            ]
        );
        assert!(merge(&[]).is_err());
    }

    #[test]
    fn native_archive_cannot_escape_its_extraction_root() {
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("natives");
        std::fs::create_dir(&dest).unwrap();
        let outside = temp.path().join("outside");
        std::fs::write(&outside, b"sentinel").unwrap();
        let zip = temp.path().join("natives.jar");
        crate::server_pack::utils::write_fixture_archive(&zip, &[("../outside", b"bad")]);
        assert!(extract_jar(&zip, &dest, None).is_err());
        assert_eq!(std::fs::read(&outside).unwrap(), b"sentinel");
    }

    #[test]
    fn classpath_separator_matches_the_platform() {
        let sep = classpath_separator();
        if cfg!(windows) {
            assert_eq!(sep, ";");
        } else {
            assert_eq!(sep, ":");
        }
    }
}
