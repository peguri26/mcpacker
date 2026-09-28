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
