use std::{
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub fn configuration_path(root: &Path) -> PathBuf {
    let current = root.join("fn-media-cache.toml");
    let legacy = root.join("fn-media.toml");
    if !current.exists() && legacy.exists() {
        legacy
    } else {
        current
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub upstream: String,
    pub upstream_alternates: Vec<String>,
    pub proxy_listen: SocketAddr,
    pub admin_listen: SocketAddr,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin_passcode: Option<String>,
    pub data_dir: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_dir: Option<PathBuf>,
    pub max_cache_bytes: u64,
    pub read_timeout_seconds: u64,
    pub log_max_bytes: u64,
    pub log_keep_files: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            upstream: "https://media.example.com".into(),
            upstream_alternates: Vec::new(),
            proxy_listen: "127.0.0.1:28005".parse().unwrap(),
            admin_listen: "127.0.0.1:28006".parse().unwrap(),
            admin_passcode: None,
            data_dir: "data".into(),
            cache_dir: None,
            max_cache_bytes: 20 * 1024 * 1024 * 1024,
            read_timeout_seconds: 30,
            log_max_bytes: 8 * 1024 * 1024,
            log_keep_files: 3,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let input = fs::read_to_string(path).context("cannot read configuration")?;
        // Do not echo TOML parse errors: configuration may contain private addresses.
        let mut config: Self =
            toml::from_str(&input).map_err(|_| anyhow::anyhow!("invalid configuration TOML"))?;
        config.validate()?;
        if config.data_dir.is_relative() {
            config.data_dir = path
                .parent()
                .unwrap_or(Path::new("."))
                .join(&config.data_dir);
        }
        if let Some(cache_dir) = &config.cache_dir
            && cache_dir.is_relative()
        {
            config.cache_dir = Some(path.parent().unwrap_or(Path::new(".")).join(cache_dir));
        }
        Ok(config)
    }

    pub fn effective_cache_dir(&self) -> PathBuf {
        match &self.cache_dir {
            Some(root) => root.join(server_cache_key(&self.upstream)),
            None => self.data_dir.join("cache"),
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.upstream_alternates.len() > 7 {
            bail!("at most seven alternate upstreams are supported");
        }
        for value in std::iter::once(&self.upstream).chain(&self.upstream_alternates) {
            let origin =
                Url::parse(value).map_err(|_| anyhow::anyhow!("invalid upstream origin"))?;
            if !matches!(origin.scheme(), "http" | "https")
                || origin.host_str().is_none()
                || !origin.username().is_empty()
                || origin.password().is_some()
                || origin.path() != "/"
                || origin.query().is_some()
                || origin.fragment().is_some()
            {
                bail!("upstream must be an HTTP(S) origin without a path or credentials");
            }
        }
        if let Some(passcode) = &self.admin_passcode
            && (!(4..=6).contains(&passcode.len())
                || !passcode.bytes().all(|byte| byte.is_ascii_graphic()))
        {
            bail!("管理密码需要 4 到 6 位数字、字母或符号");
        }
        if self.proxy_listen == self.admin_listen
            || (self.proxy_listen.port() == self.admin_listen.port()
                && (self.proxy_listen.ip().is_unspecified()
                    || self.admin_listen.ip().is_unspecified()))
        {
            bail!("proxy and management listeners must use different addresses");
        }
        if let Some(cache_dir) = &self.cache_dir {
            if cache_dir.as_os_str().is_empty() {
                bail!("缓存目录不能为空");
            }
            if cache_dir == &self.data_dir {
                bail!("缓存目录不能与数据目录相同");
            }
        }
        if self.max_cache_bytes == 0
            || self.max_cache_bytes > i64::MAX as u64
            || self.read_timeout_seconds == 0
        {
            bail!("cache size and timeout must be positive and in range");
        }
        if !(1024..=1024 * 1024 * 1024).contains(&self.log_max_bytes)
            || !(1..=20).contains(&self.log_keep_files)
        {
            bail!("invalid log size or retention");
        }
        Ok(())
    }

    pub fn download_origins(&self) -> Vec<String> {
        let mut origins = Vec::new();
        for value in std::iter::once(&self.upstream).chain(&self.upstream_alternates) {
            let origin = Url::parse(value)
                .expect("validated origin")
                .origin()
                .ascii_serialization();
            if !origins.contains(&origin) {
                origins.push(origin);
            }
        }
        origins
    }
}

pub fn private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn server_cache_key(upstream: &str) -> String {
    let normalized = Url::parse(upstream)
        .ok()
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_else(|| upstream.trim().trim_end_matches('/').to_owned());
    Sha256::digest(normalized.as_bytes())
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[allow(dead_code)]
pub fn ensure_cache_dir_ready(config: &Config) -> Result<PathBuf> {
    let dir = config.effective_cache_dir();
    let Some(root) = &config.cache_dir else {
        private_dir(&dir)?;
        return Ok(dir);
    };
    ensure_mount_available(root)?;
    fs::create_dir_all(&dir).context("无法创建缓存目录，请检查目录权限或磁盘连接")?;
    Ok(dir)
}

pub fn ensure_mount_available(dir: &Path) -> Result<()> {
    if dir.exists() {
        if !dir.is_dir() {
            bail!("缓存路径不是目录");
        }
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        let mut components = dir.components();
        if matches!(components.next(), Some(std::path::Component::RootDir))
            && let Some(std::path::Component::Normal(first)) = components.next()
            && first == "Volumes"
        {
            let Some(std::path::Component::Normal(volume)) = components.next() else {
                bail!("不能直接将 /Volumes 作为缓存目录");
            };
            let mount = Path::new("/Volumes").join(volume);
            if !mount.is_dir() {
                bail!("缓存目录所在外接硬盘未挂载，请检查连接或更换目录");
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(std::path::Component::Prefix(prefix)) = dir.components().next() {
            let mut root = PathBuf::from(prefix.as_os_str());
            root.push(std::path::MAIN_SEPARATOR_STR);
            if !root.exists() {
                bail!("缓存目录所在磁盘不可用，请检查硬盘连接或更换目录");
            }
        }
    }
    Ok(())
}

#[allow(dead_code)]
pub fn is_cache_file_name(name: &str) -> bool {
    let is_hex64 = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
    if let Some(stem) = name
        .strip_suffix(".bin")
        .or_else(|| name.strip_suffix(".part"))
    {
        return is_hex64(stem);
    }
    if let Some(stem) = name.strip_suffix(".seg")
        && let Some((id, _)) = stem.split_once('-')
    {
        return is_hex64(id);
    }
    false
}

pub fn private_file(_path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(_path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_admin_passcode_and_lan_admin_listen() {
        let mut config = Config {
            admin_listen: "0.0.0.0:28006".parse().unwrap(),
            admin_passcode: Some("2468".into()),
            ..Config::default()
        };
        assert!(config.validate().is_ok());

        config.admin_passcode = Some("a1B2c3".into());
        assert!(config.validate().is_ok());

        for bad in ["123", "1234567", "12 34", ""] {
            config.admin_passcode = Some(bad.into());
            assert!(config.validate().is_err(), "expected {bad:?} to fail");
        }

        config.admin_passcode = None;
        config.proxy_listen = "0.0.0.0:28006".parse().unwrap();
        assert!(config.validate().is_err());
    }

    #[test]
    fn validates_cache_dir_and_matches_cache_filenames() {
        let mut config = Config::default();
        assert_eq!(config.effective_cache_dir(), config.data_dir.join("cache"));

        config.cache_dir = Some(config.data_dir.clone());
        assert!(config.validate().is_err());

        config.cache_dir = Some(PathBuf::from("/tmp/custom-cache"));
        assert!(config.validate().is_ok());
        assert_eq!(
            config.effective_cache_dir(),
            PathBuf::from("/tmp/custom-cache").join(server_cache_key(&config.upstream))
        );

        let id = "a".repeat(64);
        assert!(is_cache_file_name(&format!("{id}.bin")));
        assert!(is_cache_file_name(&format!("{id}.part")));
        assert!(is_cache_file_name(&format!("{id}-0-abc.seg")));
        assert!(!is_cache_file_name("movie.mkv"));
        assert!(!is_cache_file_name("short.bin"));
    }
}
