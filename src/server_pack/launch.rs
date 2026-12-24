use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::models::{LoaderType, ServerContext};
use super::ops::installer::forge_args_file;
use super::utils::{safe_destination, validate_relative_path};

pub const FILE: &str = ".mcvx-launch.toml";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum LaunchTarget {
    Jar {
        path: String,
    },
    Args {
        jvm: String,
        unix: String,
        windows: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerLaunch {
    version: u32,
    pub minecraft: String,
    pub loader: String,
    pub loader_version: String,
    pub java: String,
    pub memory: String,
    #[serde(default)]
    pub keep_client: bool,
    pub target: LaunchTarget,
}

pub fn loader_name(loader: &LoaderType) -> &'static str {
    match loader {
        LoaderType::Vanilla => "none",
        LoaderType::Fabric => "fabric",
        LoaderType::Forge => "forge",
        LoaderType::Quilt => "quilt",
        LoaderType::NeoForge => "neoforge",
    }
}

impl ServerLaunch {
    pub fn installed(context: &ServerContext, artifact: &str, java: &str, memory: &str) -> Self {
        let target = if matches!(
            context.loader_type,
            LoaderType::Forge | LoaderType::NeoForge
        ) && artifact == "run.sh"
        {
            LaunchTarget::Args {
                jvm: "user_jvm_args.txt".to_owned(),
                unix: forge_args_file(context, false),
                windows: forge_args_file(context, true),
            }
        } else {
            LaunchTarget::Jar {
                path: artifact.to_owned(),
            }
        };
        Self {
            version: 1,
            minecraft: context.minecraft_version.clone(),
            loader: loader_name(&context.loader_type).to_owned(),
            loader_version: context.loader_version.clone(),
            java: java.to_owned(),
            memory: memory.to_owned(),
            keep_client: false,
            target,
        }
    }

    pub fn load(root: &Path) -> Result<Self> {
        let path = root.join(FILE);
        let metadata = std::fs::symlink_metadata(&path).with_context(|| {
            format!("No managed server launch description. Run 'mcvx install <pack>' or 'mcvx init' first ({})", path.display())
        })?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            bail!(
                "Refusing invalid server launch description: {}",
                path.display()
            );
        }
        let launch: Self = toml::from_str(&std::fs::read_to_string(&path)?)
            .context("Invalid server launch description")?;
        launch.validate(root)?;
        Ok(launch)
    }

    pub fn save(&self, root: &Path) -> Result<()> {
        self.validate(root)?;
        let dest = safe_destination(root, Path::new(FILE))?;
        let mut file = tempfile::NamedTempFile::new_in(root)?;
        use std::io::Write;
        file.write_all(toml::to_string_pretty(self)?.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(dest)?;
        Ok(())
    }

    fn validate(&self, root: &Path) -> Result<()> {
        if self.version != 1 {
            bail!(
                "Unsupported server launch description version {}",
                self.version
            );
        }
        super::verify_java_path(&self.java).map_err(anyhow::Error::msg)?;
        super::verify_memory_format(&self.memory).map_err(anyhow::Error::msg)?;
        match &self.target {
            LaunchTarget::Jar { path } => {
                regular_installation_file(root, path)?;
            }
            LaunchTarget::Args { jvm, unix, windows } => {
                regular_installation_file(root, jvm)?;
                regular_installation_file(root, unix)?;
                regular_installation_file(root, windows)?;
            }
        }
        Ok(())
    }

    pub fn target_file(&self, windows: bool) -> &str {
        match &self.target {
            LaunchTarget::Jar { path } => path,
            LaunchTarget::Args {
                unix, windows: win, ..
            } => {
                if windows {
                    win
                } else {
                    unix
                }
            }
        }
    }

    pub fn args(
        &self,
        memory: Option<&str>,
        extra_jvm: &[String],
        nogui: bool,
        windows: bool,
    ) -> Vec<String> {
        let mut args = Vec::new();
        match &self.target {
            LaunchTarget::Jar { path } => {
                args.push(format!("-Xmx{}", memory.unwrap_or(&self.memory)));
                args.extend(extra_jvm.iter().cloned());
                args.extend(["-jar".to_owned(), path.clone()]);
            }
            LaunchTarget::Args {
                jvm,
                unix,
                windows: win,
            } => {
                args.push(format!("@{jvm}"));
                // mcvx run --memory overrides the pack's default heap setting;
                // generated scripts keep the pack's JVM argument file authoritative.
                if let Some(memory) = memory {
                    args.push(format!("-Xmx{memory}"));
                }
                args.extend(extra_jvm.iter().cloned());
                args.push(format!("@{}", if windows { win } else { unix }));
            }
        }
        if nogui {
            args.push("nogui".to_owned());
        }
        args
    }
}

fn regular_installation_file(root: &Path, relative: &str) -> Result<PathBuf> {
    let relative = validate_relative_path(relative)?;
    let mut path = root.to_path_buf();
    let mut parts = relative.components().peekable();
    while let Some(component) = parts.next() {
        path.push(component.as_os_str());
        let metadata = std::fs::symlink_metadata(&path)
            .with_context(|| format!("Missing installed launcher artifact: {}", path.display()))?;
        let last = parts.peek().is_none();
        if metadata.file_type().is_symlink()
            || (last && (!metadata.is_file() || metadata.len() == 0))
            || (!last && !metadata.is_dir())
        {
            bail!("Invalid installed launcher artifact: {}", path.display());
        }
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(loader_type: LoaderType, version: &str) -> ServerContext {
        ServerContext {
            minecraft_version: "1.20.1".into(),
            loader_type,
            loader_version: version.into(),
            override_dirs: vec![],
        }
    }

    #[test]
    fn launch_description_round_trips_with_exact_args_file() {
        let dir = tempfile::tempdir().unwrap();
        let launch = ServerLaunch::installed(
            &context(LoaderType::Forge, "47.3.0"),
            "run.sh",
            "java",
            "4G",
        );
        for name in [
            "user_jvm_args.txt",
            "libraries/net/minecraftforge/forge/1.20.1-47.3.0/unix_args.txt",
            "libraries/net/minecraftforge/forge/1.20.1-47.3.0/win_args.txt",
        ] {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "test").unwrap();
        }
        launch.save(dir.path()).unwrap();
        let loaded = ServerLaunch::load(dir.path()).unwrap();
        assert_eq!(loaded, launch);
        assert_eq!(
            loaded.args(Some("2G"), &["-Dfoo=bar".to_owned()], true, false),
            [
                "@user_jvm_args.txt",
                "-Xmx2G",
                "-Dfoo=bar",
                "@libraries/net/minecraftforge/forge/1.20.1-47.3.0/unix_args.txt",
                "nogui",
            ]
        );
    }

    #[test]
    fn refuses_to_fall_back_to_vanilla_when_quilt_launcher_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("server.jar"), "vanilla").unwrap();
        let launch = ServerLaunch::installed(
            &context(LoaderType::Quilt, "0.27.0"),
            "quilt-server-launch.jar",
            "java",
            "4G",
        );
        assert!(launch.save(dir.path()).is_err());
        assert!(!dir.path().join(FILE).exists());
    }
}
