use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::net::download::Downloader;

pub async fn init(
    mc: Option<String>,
    loader: Option<String>,
    agree_eula: bool,
    port: u16,
) -> Result<()> {
    let dir = std::env::current_dir()?;
    let inst = Instance::load(&dir).ok();

    let target_loader = loader
        .or_else(|| inst.as_ref().map(|i| i.instance.loader.clone()))
        .unwrap_or_else(|| "none".to_string());
    let target_mc = mc
        .or_else(|| inst.as_ref().map(|i| i.instance.minecraft.clone()))
        .unwrap_or_else(|| "latest-release".to_string());

    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);

    crate::util::info(format!(
        "initializing dedicated server (mc={target_mc}, loader={target_loader})..."
    ));

    // 1. Resolve concrete version manifest
    let vj = crate::mc::version::ensure_version(&dl, &target_mc, None).await?;
    let concrete_mc = &vj.id;

    // 2. Download vanilla server.jar
    let server_artifact = vj
        .downloads
        .server
        .as_ref()
        .context("version manifest has no official server.jar download")?;

    let server_dest = dir.join("server.jar");
    crate::util::info(format!(
        "downloading official Minecraft {concrete_mc} server.jar..."
    ));
    dl.download_to(
        &server_artifact.url,
        &server_dest,
        Some(&server_artifact.sha1),
    )
    .await?;

    // 3. Install the loader
    if target_loader != "fabric" && target_loader != "none" && target_loader != "neoforge" {
        bail!("unknown server loader '{target_loader}' (expected: none, fabric, neoforge)");
    }
    if target_loader == "neoforge" {
        // NeoForge ships no ready-made server jar: its installer patches the vanilla one and
        // writes the loader argument file the server is launched with.
        let declared = inst
            .as_ref()
            .and_then(|i| i.instance.loader_version.clone());
        let (_, installed) =
            crate::mc::neoforge::install_server(&dl, &dir, concrete_mc, declared.as_deref())
                .await?;
        record_loader_version(&dir, &target_loader, &installed);
    }
    if target_loader == "fabric" {
        let loader_version = if let Some(i) = &inst
            && let Some(lv) = &i.instance.loader_version
        {
            lv.clone()
        } else {
            let meta_url = format!("https://meta.fabricmc.net/v2/versions/loader/{concrete_mc}");
            let text = dl.get_text(&meta_url).await?;
            let entries: Vec<serde_json::Value> = serde_json::from_str(&text)?;
            entries
                .first()
                .and_then(|e| e["loader"]["version"].as_str())
                .context("no Fabric loader found for this Minecraft version")?
                .to_string()
        };

        let installer_version = {
            let inst_url = "https://meta.fabricmc.net/v2/versions/installer";
            dl.get_text(inst_url)
                .await
                .ok()
                .and_then(|t| serde_json::from_str::<Vec<serde_json::Value>>(&t).ok())
                .and_then(|list| {
                    list.first()
                        .and_then(|v| v["version"].as_str().map(|s| s.to_string()))
                })
                .unwrap_or_else(|| "1.1.2".to_string())
        };

        crate::util::info(format!(
            "downloading Fabric server launcher ({loader_version}, installer {installer_version})..."
        ));
        let fabric_server_url = format!(
            "https://meta.fabricmc.net/v2/versions/loader/{concrete_mc}/{loader_version}/{installer_version}/server/jar"
        );
        let fabric_dest = dir.join("fabric-server-launch.jar");
        dl.download_to(&fabric_server_url, &fabric_dest, None)
            .await?;
        record_loader_version(&dir, &target_loader, &loader_version);
    }

    // 4. Generate eula.txt and server.properties first. These are independent of mod
    //    downloads, so a flaky download must not leave behind a server directory that
    //    is missing its EULA and therefore refuses to start.
    let eula_file = dir.join("eula.txt");
    if agree_eula {
        std::fs::write(&eula_file, "eula=true\n")?;
        crate::util::info("eula.txt generated with eula=true.");
    } else if !eula_file.exists() {
        std::fs::write(
            &eula_file,
            "# By changing the setting below to TRUE you are indicating your agreement to the Minecraft EULA (https://aka.ms/MinecraftEULA).\neula=false\n",
        )?;
        crate::util::warn(
            "eula.txt generated with eula=false. Set eula=true or pass '--agree-eula' to run the server.",
        );
    }

    let props_file = dir.join("server.properties");
    if !props_file.exists() {
        let default_props = format!(
            "server-port={port}\nmotd=A Minecraft Server managed by mcv\nmax-players=20\nonline-mode=true\npvp=true\ndifficulty=easy\n"
        );
        std::fs::write(&props_file, default_props)?;
        crate::util::info(format!("server.properties generated with port {port}."));
    }

    // 5. Filter out client-only mods and fetch the server-compatible ones
    sync_server_mods(&dir, &dl).await?;

    crate::util::info(format!(
        "dedicated server initialized successfully for Minecraft {concrete_mc}. Run 'mcv server run' to start."
    ));

    Ok(())
}

pub async fn run_server(
    memory: String,
    nogui: bool,
    jvm_args: Vec<String>,
    log_level: Option<String>,
) -> Result<()> {
    let dir = std::env::current_dir()?;

    // 1. Check eula.txt
    let eula_file = dir.join("eula.txt");
    if !eula_file.exists() {
        bail!("eula.txt not found. Run 'mcv server init --agree-eula' first.");
    }
    let eula_content = std::fs::read_to_string(&eula_file)?;
    if !eula_content.contains("eula=true") {
        bail!(
            "you must accept the Minecraft EULA in eula.txt (set eula=true) before launching the server."
        );
    }

    // 2. Select what to launch: NeoForge servers start through the loader argument file its
    //    installer writes (the same contract as the official run.sh), everything else with -jar.
    let neoforge_args = dir.join("neoforge_args.txt");
    let target_jar = if dir.join("fabric-server-launch.jar").exists() {
        dir.join("fabric-server-launch.jar")
    } else if dir.join("server.jar").exists() {
        dir.join("server.jar")
    } else if !neoforge_args.exists() {
        bail!("no server jar found in current directory. Run 'mcv server init' first.");
    } else {
        neoforge_args.clone()
    };

    // 3. Ensure server mods are synced without client-only mods
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);
    let log_level = crate::logfilter::resolve(log_level.as_deref(), &cfg.log_level)?;
    sync_server_mods(&dir, &dl).await?;

    // 4. Resolve Java
    let java_bin = resolve_server_java(&dir)?;

    crate::util::info(format!(
        "starting dedicated server with {} (Java: {})...",
        if neoforge_args.exists() {
            "NeoForge loader arguments".to_string()
        } else {
            target_jar
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string()
        },
        java_bin.display()
    ));

    let mut cmd = std::process::Command::new(&java_bin);
    cmd.current_dir(&dir);
    cmd.arg(format!("-Xmx{memory}"));
    cmd.arg(format!("-Xms{memory}"));

    for arg in &jvm_args {
        cmd.arg(arg);
    }

    if neoforge_args.exists() {
        // The argument file already carries the module path, classpath and main class
        cmd.arg(format!("@{}", neoforge_args.display()));
    } else {
        cmd.arg("-jar").arg(&target_jar);
    }

    if nogui {
        cmd.arg("nogui");
    }

    // Filter the server's console the same way the client's is filtered; the full log stays in
    // logs/latest.log inside the server directory.
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    let mut child = cmd
        .spawn()
        .with_context(|| jvm_launch_hint(&java_bin, &target_jar))?;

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

    let status = child.wait().context("failed to launch server process")?;
    if let Some(t) = out_thread {
        let _ = t.join();
    }
    if let Some(t) = err_thread {
        let _ = t.join();
    }
    if !status.success() {
        bail!("server process exited with code {:?}", status.code());
    }

    Ok(())
}

/// Explain the common reasons a JVM spawn fails, instead of a bare `os error 2`
fn jvm_launch_hint(java: &Path, jar: &Path) -> String {
    let mut msg = format!(
        "failed to launch server process (java: {}, jar: {})",
        java.display(),
        jar.display()
    );
    if !java.exists() {
        msg.push_str("\n  cause: the Java runtime does not exist; run 'mcv java install <major>'");
    } else if std::process::Command::new(java)
        .arg("-version")
        .output()
        .is_err()
    {
        msg.push_str(
            "\n  cause: the Java runtime exists but cannot execute \u{2014} Adoptium builds need glibc, so on musl distros (Alpine) install a musl JDK (apk add openjdk21) or use a glibc-based distribution",
        );
    }
    msg
}

/// Filter out client-only mods and download/sync only server-compatible mods
pub async fn sync_server_mods(dir: &Path, dl: &Downloader) -> Result<usize> {
    let lock = match Lock::load(dir) {
        Ok(l) => l,
        Err(_) => return Ok(0),
    };

    let plan = crate::mc::modsync::ModSync::plan_sync(
        dir,
        &lock,
        crate::mc::modsync::SideFilter::ServerOnly,
    )?;
    let report = crate::mc::modsync::ModSync::apply(dl, dir, &plan).await?;
    Ok(report
        .target_mod_count
        .saturating_sub(report.filtered_client_mods))
}

/// Export lightweight server bundle archive (toml + lock + config + local mods) without online jars
pub async fn export_bundle(output: Option<&str>) -> Result<PathBuf> {
    let dir = std::env::current_dir()?;
    let inst = Instance::load(&dir)?;
    let _ = Lock::load(&dir)?;

    let sanitized_name = inst
        .instance
        .name
        .replace(|c: char| !c.is_alphanumeric() && c != '-' && c != '_', "_");
    let dest_path = output
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("{sanitized_name}-server.tar.gz")));

    crate::util::info(format!(
        "packaging lightweight server bundle for '{}'...",
        inst.instance.name
    ));

    pack_tar_gz(&dir, &dest_path)?;

    let size = std::fs::metadata(&dest_path)?.len();
    crate::util::info(format!(
        "server bundle created: {} ({:.2} KB)",
        dest_path.display(),
        size as f64 / 1024.0
    ));

    Ok(dest_path)
}

/// Deploy instance configuration & lockfile to a remote server via SSH/SCP
pub async fn deploy(
    target: String,
    remote_dir: Option<String>,
    port: Option<u16>,
    identity: Option<String>,
    run_remote: bool,
    memory: String,
) -> Result<()> {
    let dir = std::env::current_dir()?;
    let _ = Instance::load(&dir)?;

    // Parse target: [user@]host[:path]. A purely numeric suffix is a port, not a path
    // (`root@1.2.3.4:2222` must not create a remote directory literally named "2222").
    let mut port = port;
    let (ssh_host, remote_path) = match target.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
            if port.is_none() {
                port = p.parse::<u16>().ok();
            }
            let rp = remote_dir.unwrap_or_else(|| "~/mc-server".to_string());
            (h.to_string(), rp)
        }
        Some((h, p)) => (h.to_string(), p.to_string()),
        None => {
            let rp = remote_dir.unwrap_or_else(|| "~/mc-server".to_string());
            (target, rp)
        }
    };

    crate::util::info(format!(
        "deploying instance to remote host '{ssh_host}' (path: {remote_path}{})...",
        port.map(|p| format!(", port: {p}")).unwrap_or_default()
    ));

    // 1. Pack local bundle to temporary tar.gz
    let tmp_bundle =
        std::env::temp_dir().join(format!("mcv-deploy-{}.tar.gz", crate::util::uuid_v4()));
    pack_tar_gz(&dir, &tmp_bundle)?;

    // 2. Build ssh/scp command args
    let mut scp_args = Vec::new();
    let mut ssh_args = Vec::new();

    // Non-interactive deploy: accept a previously unseen host key instead of blocking on
    // an interactive prompt (a changed key is still refused by ssh itself), and fail fast
    // rather than hanging when the host is unreachable.
    for args in [&mut ssh_args, &mut scp_args] {
        args.push("-o".to_string());
        args.push("StrictHostKeyChecking=accept-new".to_string());
        args.push("-o".to_string());
        args.push("ConnectTimeout=15".to_string());
    }

    if let Some(p) = port {
        scp_args.push("-P".to_string());
        scp_args.push(p.to_string());
        ssh_args.push("-p".to_string());
        ssh_args.push(p.to_string());
    }
    if let Some(ref i) = identity {
        scp_args.push("-i".to_string());
        scp_args.push(i.clone());
        ssh_args.push("-i".to_string());
        ssh_args.push(i.clone());
    }

    // 3. Ensure remote directory exists
    let mkdir_cmd = format!("mkdir -p {}", shell_quote(&remote_path));
    let mut ssh_mkdir = std::process::Command::new("ssh");
    ssh_mkdir.args(&ssh_args).arg(&ssh_host).arg(&mkdir_cmd);
    let st = ssh_mkdir.status().context("failed to execute ssh mkdir")?;
    if !st.success() {
        bail!("failed to create remote directory '{remote_path}' via ssh");
    }

    // 4. Upload bundle via scp
    let remote_bundle_dest = format!("{ssh_host}:{remote_path}/.mcv-deploy.tar.gz");
    let mut scp_cmd = std::process::Command::new("scp");
    scp_cmd
        .args(&scp_args)
        .arg(tmp_bundle.to_string_lossy().to_string())
        .arg(&remote_bundle_dest);
    crate::util::info("uploading configuration bundle via scp...");
    let scp_st = scp_cmd.status().context("failed to execute scp")?;
    if !scp_st.success() {
        bail!("failed to upload bundle via scp");
    }

    // 5. Unpack on remote host
    let unpack_cmd = format!(
        "tar -xzf {} -C {} && rm -f {}",
        shell_quote(&format!("{remote_path}/.mcv-deploy.tar.gz")),
        shell_quote(&remote_path),
        shell_quote(&format!("{remote_path}/.mcv-deploy.tar.gz"))
    );
    let mut ssh_unpack = std::process::Command::new("ssh");
    ssh_unpack.args(&ssh_args).arg(&ssh_host).arg(&unpack_cmd);
    crate::util::info("unpacking configuration bundle on remote host...");
    let st_unpack = ssh_unpack
        .status()
        .context("failed to unpack bundle on remote host")?;
    if !st_unpack.success() {
        bail!("failed to unpack configuration on remote host");
    }

    // Clean up local temporary file
    let _ = std::fs::remove_file(&tmp_bundle);

    crate::util::info(format!(
        "deployment complete! Server configuration is ready at {ssh_host}:{remote_path}"
    ));

    let quoted = shell_quote(&remote_path);
    // 6. Optional: start the server on the remote host
    if run_remote {
        crate::util::info("launching server on remote host...");
        // Detached: the server is a long-running process, so it must not hold the ssh
        // session (and the caller's terminal) open. Log and pid files let the user
        // follow it and stop it later.
        // Quote for the remote shell instead of assuming the path has no apostrophe, and
        // confirm the pid is alive rather than trusting the subshell to have succeeded.
        let quoted = shell_quote(&remote_path);
        let remote_run_cmd = format!(
            "cd {quoted} && mcv server init --agree-eula && (setsid nohup mcv server run --memory {memory} > server.log 2>&1 < /dev/null & echo $! > server.pid) && sleep 2 && \
             if kill -0 \"$(cat server.pid)\" 2>/dev/null; then echo launched; else echo 'remote: server exited immediately'; tail -20 server.log; exit 1; fi"
        );
        let mut ssh_run = std::process::Command::new("ssh");
        ssh_run.args(&ssh_args).arg(&ssh_host).arg(&remote_run_cmd);
        let status = ssh_run
            .status()
            .context("failed to start server on remote host")?;
        if !status.success() {
            crate::util::warn(format!(
                "remote init/launch returned a non-zero status ({status}); the server may not have started"
            ));
        } else {
            crate::util::info("server launched in the background on the remote host.");
            crate::util::info(format!(
                "follow the log:  ssh {ssh_host} \"tail -f {remote_path}/server.log\""
            ));
            crate::util::info(format!(
                "stop the server: ssh {ssh_host} \"kill $(cat {remote_path}/server.pid)\""
            ));
        }
    } else {
        crate::util::info(format!(
            "to start the server on remote host, run:\n  ssh {ssh_host} \"cd {quoted} && mcv server init --agree-eula && mcv server run\""
        ));
    }

    Ok(())
}

fn pack_tar_gz(src_dir: &Path, out_file: &Path) -> Result<()> {
    if let Some(parent) = out_file.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let file = File::create(out_file)?;
    let enc = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    let mut tar = tar::Builder::new(enc);

    // 1. Pack mcv.toml and mcv.lock
    for fname in &["mcv.toml", "mcv.lock"] {
        let fpath = src_dir.join(fname);
        if fpath.is_file() {
            let mut f = File::open(&fpath)?;
            tar.append_file(fname, &mut f)?;
        }
    }

    // 2. Pack config/ directory and the server's own settings, so the remote init keeps the
    //    port/motd this instance was prepared with instead of falling back to defaults.
    let config_dir = src_dir.join("config");
    if config_dir.is_dir() {
        tar.append_dir_all("config", &config_dir)?;
    }
    if src_dir.join("server.properties").is_file() {
        let mut f = File::open(src_dir.join("server.properties"))?;
        tar.append_file("server.properties", &mut f)?;
    }

    // 3. Pack local mods (without download url)
    if let Ok(lock) = Lock::load(src_dir) {
        for m in &lock.mods {
            if m.url.is_empty() {
                let local_path = src_dir.join(&m.path).join(&m.filename);
                if local_path.is_file() {
                    let mut f = File::open(&local_path)?;
                    let tar_rel = format!("{}/{}", m.path.trim_end_matches('/'), m.filename);
                    tar.append_file(&tar_rel, &mut f)?;
                }
            }
        }
    }

    tar.finish()?;
    Ok(())
}

fn resolve_server_java(dir: &Path) -> Result<PathBuf> {
    if let Ok(inst) = Instance::load(dir) {
        let lock = crate::core::lock::Lock::load(dir).ok();
        let target_ver = lock
            .map(|l| l.minecraft.id)
            .unwrap_or(inst.instance.minecraft);
        if let Ok(chain) = crate::launch::load_chain(&target_ver)
            && let Ok(merged) = crate::launch::merge(&chain)
            && let Some(jv) = merged.java_version
        {
            return crate::java::resolve_java(jv.major_version);
        }
    }

    if let Some((path, _)) = crate::java::detect_system_java() {
        return Ok(path);
    }
    if let Some((major, _)) = crate::java::installed_list().last() {
        let p = crate::java::java_bin(&crate::java::installed_root(*major));
        if p.exists() {
            return Ok(p);
        }
    }
    bail!("no suitable Java runtime found to run server. Run 'mcv java install 21'")
}

/// Remember which loader build this instance is on, so `update --target loader` has something
/// to compare against and `mcv export` can name the loader in the pack.
fn record_loader_version(dir: &Path, loader: &str, version: &str) {
    let Ok(mut inst) = Instance::load(dir) else {
        return;
    };
    let changed =
        inst.instance.loader != loader || inst.instance.loader_version.as_deref() != Some(version);
    if !changed {
        return;
    }
    inst.instance.loader = loader.to_string();
    inst.instance.loader_version = Some(version.to_string());
    if let Err(e) = inst.save(dir) {
        crate::util::warn(format!(
            "failed to record the loader version in mcv.toml: {e:#}"
        ));
    }
}

/// POSIX-quote a value for a remote shell: wrap in single quotes and escape embedded ones.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
