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
    loader_version: Option<String>,
    java_path: Option<String>,
    memory: String,
    agree_eula: bool,
    port: u16,
) -> Result<()> {
    use crate::server_pack::{
        launch::ServerLaunch,
        models::{LoaderType, ServerContext},
        ops::{generator, installer},
        sources::MinecraftSource,
        utils::{OutputLock, safe_destination},
    };
    let dir = std::env::current_dir()?;
    let _guard = OutputLock::acquire(&dir)?;
    let instance_path =
        crate::server_pack::utils::checked_destination(&dir, Path::new("mcv.toml"))?;
    let mut inst = if instance_path.exists() {
        Some(Instance::load(&dir)?)
    } else {
        None
    };
    let target_loader = loader
        .or_else(|| inst.as_ref().map(|i| i.instance.loader.clone()))
        .unwrap_or_else(|| "none".to_owned());
    let target_mc = mc
        .or_else(|| inst.as_ref().map(|i| i.instance.minecraft.clone()))
        .unwrap_or_else(|| "latest-release".to_owned());
    let loader_type = match target_loader.as_str() {
        "none" => LoaderType::Vanilla,
        "fabric" => LoaderType::Fabric,
        "forge" => LoaderType::Forge,
        "quilt" => LoaderType::Quilt,
        "neoforge" => LoaderType::NeoForge,
        _ => bail!("Unknown server loader {target_loader}"),
    };
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);
    let version = crate::mc::version::ensure_manifest(&dl, &target_mc, None).await?;
    let concrete_mc = version.id.clone();
    let loader_version = if loader_type == LoaderType::Vanilla {
        if loader_version.is_some() {
            bail!("Vanilla servers do not use a loader version");
        }
        String::new()
    } else if let Some(v) = loader_version.or_else(|| {
        inst.as_ref()
            .filter(|i| i.instance.loader == target_loader)
            .and_then(|i| i.instance.loader_version.clone())
    }) {
        v
    } else {
        crate::mc::version::latest_loader_version(&dl, &concrete_mc, &target_loader)
            .await
            .with_context(|| {
                format!("Specify the exact {target_loader} version with --loader-version")
            })?
    };
    let context = ServerContext {
        minecraft_version: concrete_mc.clone(),
        loader_type,
        loader_version,
        override_dirs: vec![],
    };
    let mut lock = Lock::load_or_new(&dir)?;
    if !lock.mods.is_empty() && !lock.minecraft.id.is_empty() && lock.minecraft.id != concrete_mc {
        bail!(
            "The instance is locked to Minecraft {}; initialize a separate server or update its lock before changing Minecraft",
            lock.minecraft.id
        );
    }
    if !lock.mods.is_empty()
        && inst
            .as_ref()
            .is_some_and(|i| i.instance.loader != target_loader)
    {
        bail!("The instance has locked mods for a different loader; initialize a separate server");
    }
    let java = match java_path {
        Some(java) => java,
        None => match version.java_version.as_ref() {
            Some(jv) => crate::java::resolve_java(jv.major_version)?
                .to_string_lossy()
                .into_owned(),
            None => resolve_server_java(&dir)?.to_string_lossy().into_owned(),
        },
    };
    let proxy = (!cfg.proxy_url.is_empty()).then_some(cfg.proxy_url.as_str());
    let prior_launch = ServerLaunch::load(&dir).ok().filter(|launch| {
        launch.minecraft == concrete_mc
            && launch.loader == target_loader
            && launch.loader_version == context.loader_version
    });
    // Reuse only an installation whose recorded loader and version agree.
    let artifact = if let Some(launch) = prior_launch.as_ref() {
        match &launch.target {
            crate::server_pack::launch::LaunchTarget::Jar { path } => path.clone(),
            crate::server_pack::launch::LaunchTarget::Args { .. } => "run.sh".to_owned(),
        }
    } else {
        installer::install_loader(
            &context,
            &dir,
            &java,
            false,
            None,
            proxy,
            MinecraftSource::from_config(&cfg),
        )
        .await?
    };
    let props = safe_destination(&dir, Path::new("server.properties"))?;
    if !props.exists() {
        std::fs::write(
            props,
            format!(
                "server-port={port}\nmotd=A Minecraft Server managed by mcvx\nmax-players=20\nonline-mode=true\npvp=true\ndifficulty=easy\n"
            ),
        )?;
    }
    let keep_client = prior_launch
        .as_ref()
        .is_some_and(|launch| launch.keep_client);
    lock.minecraft.id = concrete_mc.clone();
    if let Some(client) = version.downloads.client.as_ref() {
        // Preserve the lockfile's client artifact hash convention even in a server instance.
        lock.minecraft.sha1 = client.sha1.clone();
    }
    safe_destination(&dir, Path::new("mcv.lock"))?;
    lock.save(&dir)?;
    sync_server_mods(&dir, &dl, keep_client).await?;
    let mut inst = inst.take().unwrap_or_else(|| {
        Instance::new(
            dir.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            concrete_mc.clone(),
            target_loader.clone(),
        )
    });
    inst.instance.minecraft = concrete_mc.clone();
    inst.instance.loader = target_loader;
    inst.instance.loader_version =
        (!context.loader_version.is_empty()).then_some(context.loader_version.clone());
    safe_destination(&dir, Path::new("mcv.toml"))?;
    inst.save(&dir)?;
    // Only the caller or an already accepted local EULA can preserve acceptance on init.
    let eula = safe_destination(&dir, Path::new("eula.txt"))?;
    let agree_eula = agree_eula
        || std::fs::read_to_string(eula)
            .is_ok_and(|text| text.lines().any(|line| line.trim() == "eula=true"));
    let (_, launch) = generator::generate_server_files(
        &context,
        &dir,
        &memory,
        &artifact,
        &java,
        agree_eula,
        keep_client,
    )
    .await?;
    launch.save(&dir)?;
    crate::util::info(format!(
        "server initialized for Minecraft {concrete_mc}. Run 'mcvx run' to start."
    ));
    Ok(())
}

pub async fn run_server(
    memory: Option<String>,
    nogui: bool,
    jvm_args: Vec<String>,
    log_level: Option<String>,
) -> Result<()> {
    let dir = std::env::current_dir()?;

    // 1. Check eula.txt
    let eula_file = crate::server_pack::utils::checked_destination(&dir, Path::new("eula.txt"))?;
    if !eula_file.exists() {
        bail!("eula.txt not found. Run 'mcvx init --agree-eula' first.");
    }
    let eula_content = std::fs::read_to_string(&eula_file)?;
    if !eula_content.lines().any(|line| line.trim() == "eula=true") {
        bail!(
            "you must accept the Minecraft EULA in eula.txt (set eula=true) before launching the server."
        );
    }

    // The installed launch description is authoritative: never guess from a leftover
    // vanilla server.jar after a Forge, NeoForge or Quilt conversion.
    let launch = crate::server_pack::launch::ServerLaunch::load(&dir)?;
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);
    let log_level = crate::logfilter::resolve(log_level.as_deref(), &cfg.log_level)?;
    sync_server_mods(&dir, &dl, launch.keep_client).await?;
    let java_bin = PathBuf::from(&launch.java);
    let target_jar = dir.join(launch.target_file(cfg!(windows)));
    crate::util::info(format!(
        "starting dedicated server with {} (Java: {})...",
        launch.target_file(cfg!(windows)),
        java_bin.display()
    ));
    let mut cmd = std::process::Command::new(&java_bin);
    cmd.current_dir(&dir);
    cmd.env_remove("CURSEFORGE_API_KEY");
    cmd.args(launch.args(memory.as_deref(), &jvm_args, nogui, cfg!(windows)));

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
        .env_remove("CURSEFORGE_API_KEY")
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
pub async fn sync_server_mods(dir: &Path, dl: &Downloader, keep_client: bool) -> Result<usize> {
    if !crate::core::lock::lock_file(dir).exists() {
        return Ok(0);
    }
    let lock = Lock::load(dir)?;

    let plan = crate::mc::modsync::ModSync::plan_sync(
        dir,
        &lock,
        if keep_client {
            crate::mc::modsync::SideFilter::All
        } else {
            crate::mc::modsync::SideFilter::ServerOnly
        },
    )?;
    let report = crate::mc::modsync::ModSync::apply(dl, dir, &plan).await?;
    Ok(report
        .target_mod_count
        .saturating_sub(report.filtered_client_mods))
}

/// Export lightweight server bundle archive (toml + lock + config + local mods) without online jars
pub async fn export_bundle(output: Option<&str>) -> Result<PathBuf> {
    let dir = std::env::current_dir()?;
    crate::server_pack::utils::checked_destination(&dir, Path::new("mcv.toml"))?;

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
    agree_eula: bool,
    memory: String,
) -> Result<()> {
    let dir = std::env::current_dir()?;
    crate::server_pack::utils::checked_destination(&dir, Path::new("mcv.toml"))?;

    let _ = Instance::load(&dir)?;

    let (ssh_host, scp_host, remote_path, port) =
        parse_deployment_target(&target, remote_dir.as_deref(), port)?;
    let (quoted, scp_path) = deployment_paths(&remote_path)?;

    crate::util::info(format!(
        "deploying instance to remote host '{ssh_host}' (path: {remote_path}{})...",
        port.map(|p| format!(", port: {p}")).unwrap_or_default()
    ));

    // 1. Pack local bundle to temporary tar.gz
    let staging = tempfile::tempdir()?;
    let bundle_name = format!(".mcv-deploy-{}.tar.gz", crate::util::uuid_v4());
    let tmp_bundle = staging.path().join(&bundle_name);
    pack_tar_gz(&dir, &tmp_bundle)?;

    // 2. Build ssh/scp command args
    // Force the modern SFTP transport. Legacy SCP invokes a remote shell and
    // does not preserve a literal path with whitespace or shell punctuation.
    let mut scp_args = vec!["-s".to_owned()];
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
    let mkdir_cmd = format!("mkdir -p {quoted}");
    let mut ssh_mkdir = std::process::Command::new("ssh");
    ssh_mkdir.env_remove("CURSEFORGE_API_KEY");
    ssh_mkdir
        .args(&ssh_args)
        .arg("--")
        .arg(&ssh_host)
        .arg(&mkdir_cmd);
    let st = ssh_mkdir.status().context("failed to execute ssh mkdir")?;
    if !st.success() {
        bail!("failed to create remote directory '{remote_path}' via ssh");
    }

    // 4. Upload bundle via scp
    let remote_bundle_dest = format!("{scp_host}:{scp_path}/{bundle_name}");
    let mut scp_cmd = std::process::Command::new("scp");
    scp_cmd.env_remove("CURSEFORGE_API_KEY");
    scp_cmd
        .args(&scp_args)
        .arg("--")
        .arg(&tmp_bundle)
        .arg(&remote_bundle_dest);
    crate::util::info("uploading configuration bundle via scp...");
    let scp_st = scp_cmd.status().context("failed to execute scp")?;
    if !scp_st.success() {
        bail!("failed to upload bundle via scp");
    }

    // 5. Unpack on remote host
    let remote_bundle = format!("{quoted}/{bundle_name}");
    let unpack_cmd = format!("tar -xzf {remote_bundle} -C {quoted} && rm -f {remote_bundle}");
    let mut ssh_unpack = std::process::Command::new("ssh");
    ssh_unpack.env_remove("CURSEFORGE_API_KEY");
    ssh_unpack
        .args(&ssh_args)
        .arg("--")
        .arg(&ssh_host)
        .arg(&unpack_cmd);
    crate::util::info("unpacking configuration bundle on remote host...");
    let st_unpack = ssh_unpack
        .status()
        .context("failed to unpack bundle on remote host")?;
    if !st_unpack.success() {
        bail!("failed to unpack configuration on remote host");
    }

    crate::util::info(format!(
        "deployment complete! Server configuration is ready at {ssh_host}:{remote_path}"
    ));

    // 6. Optional: start the server on the remote host
    if run_remote {
        crate::util::info("launching server on remote host...");
        // Detached: the server is a long-running process, so it must not hold the ssh
        // session (and the caller's terminal) open. Log and pid files let the user
        // follow process startup; a live PID does not prove Minecraft is ready.
        // Quote for the remote shell instead of assuming the path has no apostrophe, and
        // confirm the pid is alive rather than trusting the subshell to have succeeded.
        let acceptance = if agree_eula { " --agree-eula" } else { "" };
        let remote_run_cmd = format!(
            "cd {quoted} && mcvx init{acceptance} && (nohup mcvx run --memory {memory} > server.log 2>&1 < /dev/null & echo $! > server.pid) && sleep 2 && \
             if kill -0 \"$(cat server.pid)\" 2>/dev/null; then echo launched; else echo 'remote: server exited immediately'; tail -20 server.log; exit 1; fi"
        );
        let mut ssh_run = std::process::Command::new("ssh");
        ssh_run.env_remove("CURSEFORGE_API_KEY");
        ssh_run
            .args(&ssh_args)
            .arg("--")
            .arg(&ssh_host)
            .arg(&remote_run_cmd);
        let status = ssh_run
            .status()
            .context("failed to start server on remote host")?;
        if !status.success() {
            bail!(
                "remote init/launch failed ({status}); configuration was transferred but the server did not start"
            );
        }
        crate::util::info("remote server process is running; check the log for readiness.");
        crate::util::info(format!(
            "follow the log: {}",
            deployment_command(
                &ssh_args,
                &ssh_host,
                &format!("tail -f {quoted}/server.log")
            )
        ));
    } else {
        crate::util::info(format!(
            "to initialize and run the remote server, accept its EULA first, then run:\n  {}",
            deployment_command(
                &ssh_args,
                &ssh_host,
                &format!("cd {quoted} && mcvx init && mcvx run")
            )
        ));
    }

    Ok(())
}

/// SSH expects an IPv6 literal without brackets; SCP needs brackets to
/// distinguish the address colons from its path separator.
fn parse_deployment_target(
    target: &str,
    remote_dir: Option<&str>,
    mut port: Option<u16>,
) -> Result<(String, String, String, Option<u16>)> {
    let bracket = target
        .find('[')
        .filter(|&open| target.find(':').is_none_or(|colon| open < colon));
    let (ssh_host, scp_host, suffix) = if let Some(open) = bracket {
        let prefix = &target[..open];
        if !prefix.is_empty() && !prefix.ends_with('@') {
            bail!("invalid bracketed SSH destination");
        }
        let (address, tail) = target[open + 1..]
            .split_once(']')
            .context("missing closing bracket in IPv6 destination")?;
        let ip: std::net::Ipv6Addr = address.parse().context("invalid IPv6 destination")?;
        let suffix = if tail.is_empty() {
            None
        } else {
            Some(
                tail.strip_prefix(':')
                    .context("invalid bracketed SSH destination suffix")?,
            )
        };
        (format!("{prefix}{ip}"), format!("{prefix}[{ip}]"), suffix)
    } else {
        let (host, suffix) = match target.split_once(':') {
            Some((host, suffix)) => (host, Some(suffix)),
            None => (target, None),
        };
        if host.contains(['[', ']']) {
            bail!("unmatched bracket in SSH destination");
        }
        (host.to_owned(), host.to_owned(), suffix)
    };
    // OpenSSH local configuration may interpolate host/user tokens into shell
    // commands. Restrict both components before passing them to SSH or SCP.
    let safe_component = |value: &str| {
        !value.is_empty()
            && !value.starts_with('-')
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    let (user, host) = match ssh_host.split_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (None, ssh_host.as_str()),
    };
    if user.is_some_and(|name| !safe_component(name))
        || if bracket.is_some() {
            host.parse::<std::net::Ipv6Addr>().is_err()
        } else {
            !safe_component(host)
        }
    {
        bail!("invalid SSH destination");
    }
    let mut directory = remote_dir.map(str::to_owned);
    if let Some(suffix) = suffix {
        if suffix.is_empty() || suffix.contains(':') {
            bail!(
                "ambiguous SSH destination; bracket IPv6 addresses and specify colon-containing paths with --remote-dir"
            );
        }
        if suffix.bytes().all(|b| b.is_ascii_digit()) {
            let requested: u16 = suffix.parse().context("invalid SSH port")?;
            if requested == 0 || port.is_some_and(|p| p != requested) {
                bail!("invalid or conflicting SSH port");
            }
            port = Some(requested);
        } else {
            if directory.as_deref().is_some_and(|dir| dir != suffix) {
                bail!("conflicting remote directories");
            }
            directory = Some(suffix.to_owned());
        }
    }
    if port == Some(0) {
        bail!("invalid SSH port");
    }
    Ok((
        ssh_host,
        scp_host,
        directory.unwrap_or_else(|| "~/mc-server".into()),
        port,
    ))
}

/// Shell and SFTP paths must agree. Tilde in a quoted shell word is literal,
/// whereas SFTP resolves relative paths against the user's remote home.
fn deployment_paths(path: &str) -> Result<(String, String)> {
    if path.is_empty() || path.starts_with('-') || path.chars().any(char::is_control) {
        bail!("invalid remote directory");
    }
    if path == "~" || path == "~/" || path == "." || path == "./" {
        return Ok(("\"$HOME\"".into(), ".".into()));
    }
    if path.starts_with('/') {
        return Ok((shell_quote(path), path.into()));
    }
    let relative = if let Some(rest) = path.strip_prefix("~/") {
        rest
    } else if path.starts_with('~') {
        bail!("only the current user's home directory (~ or ~/) is supported");
    } else {
        path.strip_prefix("./").unwrap_or(path)
    };
    if relative
        .split('/')
        .any(|part| part.is_empty() || matches!(part, "." | ".."))
    {
        bail!("invalid home-relative remote directory");
    }
    // Force a relative SFTP path even for a literal leading tilde such as ~/~tmp.
    Ok((
        format!("\"$HOME\"/{}", shell_quote(relative)),
        format!("./{relative}"),
    ))
}

fn deployment_command(args: &[String], host: &str, script: &str) -> String {
    std::iter::once("ssh".to_owned())
        .chain(args.iter().map(|arg| shell_quote(arg)))
        .chain(["--".into(), shell_quote(host), shell_quote(script)])
        .collect::<Vec<_>>()
        .join(" ")
}

fn collect_archive_files(
    root: &Path,
    relative: &Path,
    files: &mut std::collections::BTreeSet<PathBuf>,
) -> Result<()> {
    let path = root.join(relative);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    if metadata.file_type().is_symlink() {
        bail!(
            "Refusing symbolic path in server export: {}",
            relative.display()
        );
    }
    if metadata.is_file() {
        crate::server_pack::utils::checked_destination(root, relative)?;
        files.insert(relative.to_path_buf());
    } else if metadata.is_dir() {
        for entry in std::fs::read_dir(&path)? {
            let entry = entry?;
            collect_archive_files(root, &relative.join(entry.file_name()), files)?;
        }
    } else {
        bail!(
            "Refusing special file in server export: {}",
            relative.display()
        );
    }
    Ok(())
}

fn pack_tar_gz(src_dir: &Path, out_file: &Path) -> Result<()> {
    use crate::server_pack::utils::{check_output_root, checked_destination};
    check_output_root(src_dir)?;
    let lock = Lock::load(src_dir)?;
    let mut files = std::collections::BTreeSet::new();
    for name in ["mcv.toml", "config", "server.properties"] {
        collect_archive_files(src_dir, Path::new(name), &mut files)?;
    }

    // Do not package a registry's files as local copies. CurseForge can be authorized anew
    // at the destination from the locked numeric IDs, without distributing protected jars.
    for m in &lock.mods {
        if !m.can_download() && !m.is_curseforge() {
            let relative = m.relative_path()?;
            if m.destination(src_dir)?.is_file() {
                files.insert(relative);
            }
        }
    }

    // Preflight all input paths before touching the output. The compressed archive is staged
    // beside the destination, so an error can never replace a previously successful export.
    let parent = out_file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let temp = tempfile::NamedTempFile::new_in(parent)?;
    {
        let enc = flate2::write::GzEncoder::new(temp.as_file(), flate2::Compression::default());
        let mut tar = tar::Builder::new(enc);
        // Serialize the validated and credential-free lock instead of copying legacy
        // bytes that may still contain a signed CurseForge URL.
        let safe_lock = toml::to_string_pretty(&lock)?;
        let mut header = tar::Header::new_gnu();
        header.set_size(safe_lock.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, "mcv.lock", safe_lock.as_bytes())?;
        for relative in files {
            let path = checked_destination(src_dir, &relative)?;
            let mut file = File::open(&path)?;
            tar.append_file(&relative, &mut file)?;
        }
        let enc = tar.into_inner()?;
        enc.finish()?;
    }
    temp.as_file().sync_all()?;
    temp.persist(out_file).map_err(|e| e.error)?;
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

/// POSIX-quote a value for a remote shell: wrap in single quotes and escape embedded ones.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(all(test, unix))]
mod archive_tests {
    use super::*;
    #[test]
    fn server_export_refuses_external_symlinks_without_touching_output() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("server");
        let outside = temp.path().join("outside.txt");
        let output = temp.path().join("already.tar.gz");
        std::fs::create_dir_all(root.join("config")).unwrap();
        std::fs::write(&outside, b"private sentinel").unwrap();
        std::fs::write(&output, b"previous export").unwrap();
        Lock::new("1.21.1", "").save(&root).unwrap();
        symlink(&outside, root.join("config/sneaky.txt")).unwrap();
        assert!(pack_tar_gz(&root, &output).is_err());
        assert_eq!(std::fs::read(&output).unwrap(), b"previous export");
        assert_eq!(std::fs::read(&outside).unwrap(), b"private sentinel");
    }
}
