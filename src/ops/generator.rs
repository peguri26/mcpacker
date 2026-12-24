use crate::models::{LoaderType, ServerContext};
use anyhow::{Context, Result};
use std::path::Path;
use tokio::fs::{File, OpenOptions};
use tokio::io::AsyncWriteExt;
use zip::ZipArchive;

use crate::ui::print_step;
use crate::utils::{safe_destination, validate_relative_path};
use std::collections::HashSet;

pub async fn generate_server_files(
    context: &ServerContext,
    output_dir: &Path,
    memory: &str,
    server_jar: &str,
    java_path: &str,
    accept_eula: bool,
) -> Result<String> {
    print_step("Generating eula.txt");
    let eula_path = safe_destination(output_dir, Path::new("eula.txt"))?;
    let mut eula_file = File::create(eula_path).await?;
    if accept_eula {
        eula_file.write_all(b"eula=true\n").await?;
    } else {
        eula_file.write_all(b"eula=false\n").await?;
    }

    print_step("Generating start scripts");
    let script_name =
        generate_start_scripts(context, output_dir, memory, server_jar, java_path).await?;

    Ok(script_name)
}

pub async fn extract_overrides(
    pack_path: &Path,
    output_dir: &Path,
    override_dirs: &[String],
) -> Result<()> {
    let pack_path = pack_path.to_path_buf();
    let output_dir = output_dir.to_path_buf();
    let override_dirs = override_dirs.to_owned();

    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(&pack_path)
            .with_context(|| format!("Failed to open pack file: {:?}", pack_path))?;
        let mut archive = ZipArchive::new(file)?;
        for root in override_dirs {
            validate_relative_path(&root)?;
            let prefix = format!("{}/", root);
            let mut seen = HashSet::new();
            for i in 0..archive.len() {
                let mut entry = archive.by_index(i)?;
                let entry_name = entry.name();
                let Some(relative) = entry_name.strip_prefix(&prefix) else {
                    continue;
                };
                if relative.is_empty() {
                    continue;
                }
                let path = validate_relative_path(relative.trim_end_matches('/'))?;
                if entry
                    .unix_mode()
                    .is_some_and(|mode| mode & 0o170000 == 0o120000)
                {
                    anyhow::bail!("Symbolic link in modpack overrides: {}", entry_name);
                }
                if entry.is_dir() {
                    continue;
                }
                if !seen.insert(relative.to_lowercase()) {
                    anyhow::bail!("Conflicting override path: {}", entry_name);
                }

                let dest = safe_destination(&output_dir, &path)?;
                let mut temporary = tempfile::NamedTempFile::new_in(
                    dest.parent().context("Missing output parent")?,
                )?;
                std::io::copy(&mut entry, temporary.as_file_mut())?;
                temporary.persist(&dest)?;
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await??;

    Ok(())
}

pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

pub fn batch_quote(value: &str) -> String {
    format!("\"{}\"", value.replace('%', "%%"))
}

async fn generate_start_scripts(
    context: &ServerContext,
    output_dir: &Path,
    memory: &str,
    server_jar: &str,
    java_path: &str,
) -> Result<String> {
    let modern_forge = matches!(
        context.loader_type,
        LoaderType::Forge | LoaderType::NeoForge
    ) && server_jar == "run.sh";
    let (bat_args, sh_args) = if modern_forge {
        let args_path = safe_destination(output_dir, Path::new("user_jvm_args.txt"))?;
        let args_content = tokio::fs::read_to_string(&args_path).await?;
        if !args_content
            .lines()
            .map(str::trim)
            .any(|line| line.starts_with("-Xmx"))
        {
            let memory_arg = format!("\n# McPacker Memory Setting\n-Xmx{}\n", memory);
            let mut args_file = OpenOptions::new().append(true).open(&args_path).await?;
            args_file.write_all(memory_arg.as_bytes()).await?;
        }
        let win_args = format!("@{}", crate::ops::installer::forge_args_file(context, true));
        let unix_args = format!(
            "@{}",
            crate::ops::installer::forge_args_file(context, false)
        );
        (
            format!("@user_jvm_args.txt {} nogui", batch_quote(&win_args)),
            format!("@user_jvm_args.txt {} nogui", shell_quote(&unix_args)),
        )
    } else {
        (
            format!("-Xmx{} -jar {} nogui", memory, batch_quote(server_jar)),
            format!("-Xmx{} -jar {} nogui", memory, shell_quote(server_jar)),
        )
    };

    let bat_content = format!(
        "@echo off\nsetlocal DisableDelayedExpansion\nset CURSEFORGE_API_KEY=\ncd /d \"%~dp0\"\n{} {}\npause\n",
        batch_quote(java_path),
        bat_args
    );
    let bat_path = safe_destination(output_dir, Path::new("start.bat"))?;
    let mut bat_file = File::create(bat_path).await?;
    bat_file.write_all(bat_content.as_bytes()).await?;

    let sh_content = format!(
        "#!/bin/sh\nunset CURSEFORGE_API_KEY\ncd \"$(dirname \"$0\")\"\nexec {} {}\n",
        shell_quote(java_path),
        sh_args
    );
    let sh_path = safe_destination(output_dir, Path::new("start.sh"))?;
    let mut sh_file = File::create(&sh_path).await?;
    sh_file.write_all(sh_content.as_bytes()).await?;
    crate::ops::utils::make_executable(&sh_path)?;

    Ok(if cfg!(windows) {
        "start.bat".into()
    } else {
        "start.sh".into()
    })
}

#[cfg(test)]
mod tests {
    use super::extract_overrides;
    use crate::utils::write_fixture_archive;

    #[tokio::test]
    async fn modern_forge_scripts_use_configured_java_and_its_versioned_args() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::models::ServerContext {
            minecraft_version: "1.20.1".into(),
            loader_type: crate::models::LoaderType::Forge,
            loader_version: "47.3.0".into(),
            override_dirs: vec![],
        };
        std::fs::write(dir.path().join("user_jvm_args.txt"), "# -Xmx4G\n").unwrap();
        let name = super::generate_start_scripts(
            &context,
            dir.path(),
            "768M",
            "run.sh",
            "/some path/java",
        )
        .await
        .unwrap();
        assert_eq!(
            name,
            if cfg!(windows) {
                "start.bat"
            } else {
                "start.sh"
            }
        );
        let sh = std::fs::read_to_string(dir.path().join("start.sh")).unwrap();
        let bat = std::fs::read_to_string(dir.path().join("start.bat")).unwrap();
        assert!(sh.contains("exec '/some path/java' @user_jvm_args.txt '@libraries/net/minecraftforge/forge/1.20.1-47.3.0/unix_args.txt' nogui"));
        assert!(bat.contains("\"/some path/java\" @user_jvm_args.txt \"@libraries/net/minecraftforge/forge/1.20.1-47.3.0/win_args.txt\" nogui"));
        assert!(
            std::fs::read_to_string(dir.path().join("user_jvm_args.txt"))
                .unwrap()
                .contains("\n-Xmx768M\n")
        );
    }

    #[tokio::test]
    async fn extracts_shared_then_server_overrides_regardless_of_zip_order() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("test.mrpack");
        let output = dir.path().join("out");
        std::fs::create_dir(&output).unwrap();
        std::fs::create_dir(output.join("config")).unwrap();
        std::fs::write(output.join("config/value"), b"downloaded").unwrap();
        write_fixture_archive(
            &pack,
            &[
                ("server-overrides/config/value", b"server"),
                ("client-overrides/config/client", b"client only"),
                ("overrides/config/value", b"shared"),
                ("overrides/overrides/nested", b"retain prefix inside root"),
                ("overrides/shared.txt", b"shared"),
            ],
        );
        extract_overrides(
            &pack,
            &output,
            &["overrides".into(), "server-overrides".into()],
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(output.join("config/value")).unwrap(),
            b"server"
        );
        assert_eq!(std::fs::read(output.join("shared.txt")).unwrap(), b"shared");
        assert_eq!(
            std::fs::read(output.join("overrides/nested")).unwrap(),
            b"retain prefix inside root"
        );
        assert!(!output.join("config/client").exists());
    }

    #[tokio::test]
    async fn rejects_unsafe_override_paths() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("test.mrpack");
        let output = dir.path().join("out");
        std::fs::create_dir(&output).unwrap();
        write_fixture_archive(&pack, &[("overrides/../escaped", b"must not be written")]);
        assert!(
            extract_overrides(&pack, &output, &["overrides".into()])
                .await
                .is_err()
        );
        assert!(!dir.path().join("escaped").exists());
    }

    #[tokio::test]
    async fn extracts_only_declared_curseforge_override_directory() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("test.zip");
        let output = dir.path().join("out");
        std::fs::create_dir(&output).unwrap();
        write_fixture_archive(
            &pack,
            &[
                ("custom/root/config/x", b"expected"),
                ("overrides/config/x", b"must ignore"),
                ("custom/root-other/config/y", b"must ignore"),
            ],
        );
        extract_overrides(&pack, &output, &["custom/root".into()])
            .await
            .unwrap();
        assert_eq!(std::fs::read(output.join("config/x")).unwrap(), b"expected");
        assert!(!output.join("config/y").exists());
    }
}
