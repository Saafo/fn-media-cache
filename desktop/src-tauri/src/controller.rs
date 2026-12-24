use crate::config::{
    Config, ensure_mount_available, is_cache_file_name, private_dir, private_file,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Child,
    sync::watch,
};

pub struct Controller {
    root: PathBuf,
    default_cache_root: PathBuf,
    daemon: PathBuf,
    development: bool,
    child: tokio::sync::Mutex<Option<Child>>,
    quitting: watch::Sender<bool>,
    error: Mutex<Option<String>>,
    lan_ip_cache: Mutex<Option<(Instant, Option<Ipv4Addr>)>>,
    client: reqwest::Client,
}

fn default_admin_port() -> u16 {
    28006
}

fn generate_passcode() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let entropy_a = RandomState::new().build_hasher().finish();
    let entropy_b = RandomState::new().build_hasher().finish();
    let mut hasher = Sha256::new();
    hasher.update(entropy_a.to_le_bytes());
    hasher.update(entropy_b.to_le_bytes());
    hasher.update(nanos.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    let digest = hasher.finalize();
    let value = u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]) % 10_000;
    format!("{value:04}")
}

fn local_dial_address(mut address: SocketAddr) -> SocketAddr {
    if address.ip().is_unspecified() {
        address.set_ip(match address.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        });
    }
    address
}

fn is_real_lan_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    let is_benchmark_or_fake = a == 198 && (b == 18 || b == 19);
    let is_cgnat = a == 100 && (64..=127).contains(&b);
    ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_unspecified()
        && !is_benchmark_or_fake
        && !is_cgnat
}

#[cfg(target_os = "macos")]
fn detect_lan_ipv4_from_interfaces() -> Option<Ipv4Addr> {
    let output = Command::new("/sbin/ifconfig").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut current_name = String::new();
    let mut current_valid = false;
    let mut candidates: Vec<(u8, Ipv4Addr)> = Vec::new();
    for line in text.lines() {
        if !line.starts_with('\t') && !line.starts_with(' ') {
            current_name.clear();
            current_valid = false;
            if let Some((name, rest)) = line.split_once(':') {
                let ignored = [
                    "lo",
                    "utun",
                    "tun",
                    "tap",
                    "ppp",
                    "awdl",
                    "llw",
                    "anpi",
                    "ap",
                    "gif",
                    "stf",
                    "bridge",
                    "pktap",
                    "feth",
                    "vmenet",
                    "docker",
                    "tailscale",
                ]
                .iter()
                .any(|prefix| name.starts_with(prefix));
                let has_flags = rest.contains("UP")
                    && rest.contains("RUNNING")
                    && rest.contains("BROADCAST")
                    && !rest.contains("POINTOPOINT");
                if !ignored && has_flags {
                    current_name = name.to_owned();
                    current_valid = true;
                }
            }
            continue;
        }
        if !current_valid {
            continue;
        }
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("inet ")
            && let Some(token) = rest.split_whitespace().next()
            && let Ok(ip) = token.parse::<Ipv4Addr>()
            && is_real_lan_ipv4(ip)
        {
            let iface_rank = if current_name == "en0" {
                0
            } else if current_name.starts_with("en") {
                2
            } else {
                4
            };
            let subnet_rank = if ip.octets()[0] == 192 && ip.octets()[1] == 168 {
                0
            } else {
                1
            };
            candidates.push((iface_rank + subnet_rank, ip));
        }
    }
    candidates.sort_by_key(|(rank, _)| *rank);
    candidates.first().map(|(_, ip)| *ip)
}

#[cfg(target_os = "windows")]
fn detect_lan_ipv4_from_interfaces() -> Option<Ipv4Addr> {
    use std::os::windows::process::CommandExt;
    let output = Command::new("ipconfig")
        .creation_flags(0x08000000)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut skip_adapter = false;
    let mut candidates: Vec<(u8, Ipv4Addr)> = Vec::new();
    for line in text.lines() {
        if !line.starts_with(' ') && !line.starts_with('\t') && line.ends_with(':') {
            let lower = line.to_ascii_lowercase();
            skip_adapter = [
                "virtual",
                "wsl",
                "hyper-v",
                "loopback",
                "tap",
                "tun",
                "clash",
                "tailscale",
                "zerotier",
                "vmware",
                "virtualbox",
                "vethernet",
            ]
            .iter()
            .any(|bad| lower.contains(bad));
            continue;
        }
        if skip_adapter {
            continue;
        }
        if line.contains("IPv4")
            && let Some((_, rhs)) = line.rsplit_once(':')
            && let Some(token) = rhs
                .trim()
                .split(|c: char| !c.is_ascii_digit() && c != '.')
                .next()
            && let Ok(ip) = token.parse::<Ipv4Addr>()
            && is_real_lan_ipv4(ip)
        {
            let rank = if ip.octets()[0] == 192 && ip.octets()[1] == 168 {
                0
            } else {
                1
            };
            candidates.push((rank, ip));
        }
    }
    candidates.sort_by_key(|(rank, _)| *rank);
    candidates.first().map(|(_, ip)| *ip)
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn detect_lan_ipv4_from_interfaces() -> Option<Ipv4Addr> {
    None
}

fn detect_lan_ipv4() -> Option<Ipv4Addr> {
    if let Some(ip) = detect_lan_ipv4_from_interfaces() {
        return Some(ip);
    }
    for target in [
        "192.168.1.1:80",
        "192.168.0.1:80",
        "10.0.0.1:80",
        "172.16.0.1:80",
        "223.5.5.5:80",
        "1.1.1.1:80",
    ] {
        if let Ok(socket) = UdpSocket::bind("0.0.0.0:0")
            && socket.connect(target).is_ok()
            && let Ok(SocketAddr::V4(addr)) = socket.local_addr()
        {
            let ip = *addr.ip();
            if is_real_lan_ipv4(ip) {
                return Some(ip);
            }
        }
    }
    None
}

fn display_address(listen: SocketAddr, lan_ip: Option<Ipv4Addr>) -> String {
    if !listen.ip().is_loopback()
        && let Some(ip) = lan_ip
    {
        return format!("http://{ip}:{}", listen.port());
    }
    format!("http://{}", local_dial_address(listen))
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Settings {
    pub upstream: String,
    pub upstream_alternates: Vec<String>,
    pub proxy_port: u16,
    #[serde(default = "default_admin_port")]
    pub admin_port: u16,
    pub lan_access: bool,
    #[serde(default)]
    pub admin_passcode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_dir: Option<String>,
    pub log_max_megabytes: u64,
    pub log_keep_files: usize,
}

#[derive(Serialize)]
pub struct Status {
    pub configured: bool,
    pub running: bool,
    pub settings: Settings,
    pub lan_ip: Option<String>,
    pub proxy_address: String,
    pub admin_address: String,
    pub local_proxy_address: String,
    pub local_admin_address: String,
    pub cache_dir: String,
    pub default_cache_dir: String,
    pub custom_cache_dir: bool,
    pub last_error: Option<String>,
}

#[derive(Serialize)]
pub struct AdminResponse {
    pub status: u16,
    pub body: serde_json::Value,
}

fn digest(value: &[u8]) -> String {
    Sha256::digest(value)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let temp = path.with_extension("new");
    fs::write(&temp, bytes)?;
    private_file(&temp)?;
    fs::rename(temp, path)?;
    Ok(())
}

impl Controller {
    fn audit(&self, message: &str) {
        let config = self.config().ok();
        let directory = config
            .as_ref()
            .map(|c| c.data_dir.join("logs"))
            .unwrap_or_else(|| self.root.join("logs"));
        if private_dir(&directory).is_err() {
            return;
        }
        let maximum = config
            .as_ref()
            .map(|c| c.log_max_bytes)
            .unwrap_or(8 * 1048576);
        let path = directory.join("desktop.log");
        if fs::metadata(&path).is_ok_and(|m| m.len() > maximum) {
            let _ = fs::rename(&path, directory.join("desktop.log.1"));
        }
        if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = private_file(&path);
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let _ = writeln!(file, "{timestamp} {message}");
        }
    }
    pub fn new(
        root: PathBuf,
        default_cache_root: PathBuf,
        daemon: PathBuf,
        development: bool,
    ) -> Result<Self> {
        let root = std::path::absolute(root)?;
        let default_cache_root = std::path::absolute(default_cache_root)?;
        private_dir(&root)?;
        Ok(Self {
            root,
            default_cache_root,
            daemon,
            development,
            child: tokio::sync::Mutex::new(None),
            quitting: watch::Sender::new(false),
            error: Mutex::new(None),
            lan_ip_cache: Mutex::new(None),
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
        })
    }
    fn config_path(&self) -> PathBuf {
        crate::config::configuration_path(&self.root)
    }
    fn config(&self) -> Result<Config> {
        Config::load(&self.config_path())
    }
    fn cached_lan_ipv4(&self) -> Option<Ipv4Addr> {
        let mut cache = self.lan_ip_cache.lock().unwrap();
        let now = Instant::now();
        if let Some((at, ip)) = *cache
            && now.duration_since(at) < Duration::from_secs(10)
        {
            return ip;
        }
        let ip = detect_lan_ipv4();
        *cache = Some((now, ip));
        ip
    }

    pub async fn status(&self) -> Status {
        self.status_locked(&mut *self.child.lock().await)
    }
    fn status_locked(&self, child: &mut Option<Child>) -> Status {
        if let Some(process) = child
            && let Ok(Some(status)) = process.try_wait()
        {
            self.audit(&format!("service exited unexpectedly: {status}"));
            *self.error.lock().unwrap() = Some("后台已退出，请检查日志后重新打开应用。".into());
            *child = None;
        }
        let config = self.config().ok();
        let settings = config
            .as_ref()
            .map(|c| Settings {
                upstream: c.upstream.clone(),
                upstream_alternates: c.upstream_alternates.clone(),
                proxy_port: c.proxy_listen.port(),
                admin_port: c.admin_listen.port(),
                lan_access: !c.proxy_listen.ip().is_loopback()
                    || !c.admin_listen.ip().is_loopback(),
                admin_passcode: c.admin_passcode.clone().unwrap_or_default(),
                cache_dir: None,
                log_max_megabytes: c.log_max_bytes / 1048576,
                log_keep_files: c.log_keep_files,
            })
            .unwrap_or(Settings {
                upstream: String::new(),
                upstream_alternates: vec![],
                proxy_port: 28005,
                admin_port: 28006,
                lan_access: false,
                admin_passcode: String::new(),
                cache_dir: None,
                log_max_megabytes: 8,
                log_keep_files: 3,
            });
        let lan_ip = settings
            .lan_access
            .then(|| self.cached_lan_ipv4())
            .flatten();
        Status {
            configured: config.is_some(),
            running: child.is_some(),
            lan_ip: lan_ip.map(|ip| ip.to_string()),
            proxy_address: config
                .as_ref()
                .map(|c| display_address(c.proxy_listen, lan_ip))
                .unwrap_or_default(),
            admin_address: config
                .as_ref()
                .map(|c| display_address(c.admin_listen, lan_ip))
                .unwrap_or_default(),
            local_proxy_address: config
                .as_ref()
                .map(|c| format!("http://{}", local_dial_address(c.proxy_listen)))
                .unwrap_or_default(),
            local_admin_address: config
                .as_ref()
                .map(|c| format!("http://{}", local_dial_address(c.admin_listen)))
                .unwrap_or_default(),
            cache_dir: config
                .as_ref()
                .map(|c| {
                    c.cache_dir
                        .as_ref()
                        .unwrap_or(&self.default_cache_root)
                        .to_string_lossy()
                        .into_owned()
                })
                .unwrap_or_else(|| self.default_cache_root.to_string_lossy().into_owned()),
            default_cache_dir: self.default_cache_root.to_string_lossy().into_owned(),
            custom_cache_dir: config
                .as_ref()
                .and_then(|c| c.cache_dir.as_ref())
                .is_some_and(|dir| dir != &self.default_cache_root),
            settings,
            last_error: self.error.lock().unwrap().clone(),
        }
    }
    pub async fn save(&self, input: Settings) -> Result<Status> {
        let mut child = self.child.lock().await;
        if *self.quitting.borrow() {
            bail!("应用正在退出");
        }
        let result = self.save_locked(input, &mut child).await;
        if result.is_err() {
            *self.error.lock().unwrap() =
                Some("配置或后台启动失败，请检查地址、端口与日志。".into());
        }
        result
    }
    async fn save_locked(&self, input: Settings, child: &mut Option<Child>) -> Result<Status> {
        let admin_port = if input.admin_port == 0 {
            default_admin_port()
        } else {
            input.admin_port
        };
        if input.proxy_port == 0 || input.proxy_port == admin_port {
            bail!("代理端口和管理端口无效或相同");
        }
        let mut config = self.config().unwrap_or_default();
        if let Some(raw_cache_dir) = input.cache_dir {
            let trimmed = raw_cache_dir.trim();
            if trimmed.is_empty() {
                config.cache_dir = Some(self.default_cache_root.clone());
            } else {
                let candidate = std::path::absolute(PathBuf::from(trimmed))?;
                ensure_mount_available(&candidate)?;
                config.cache_dir = Some(candidate);
            }
        } else if config.cache_dir.is_none() {
            config.cache_dir = Some(self.default_cache_root.clone());
        }
        let old = config.upstream.clone();
        config.upstream = input.upstream.trim().trim_end_matches('/').to_owned();
        config.upstream_alternates = input
            .upstream_alternates
            .into_iter()
            .map(|s| s.trim().trim_end_matches('/').to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        let host = if input.lan_access {
            "0.0.0.0"
        } else {
            "127.0.0.1"
        };
        config.proxy_listen = format!("{host}:{}", input.proxy_port).parse()?;
        config.admin_listen = format!("{host}:{admin_port}").parse()?;
        let passcode = input.admin_passcode.trim().to_owned();
        config.admin_passcode = if !passcode.is_empty() {
            Some(passcode)
        } else if input.lan_access {
            Some(generate_passcode())
        } else {
            None
        };
        config.log_max_bytes = input
            .log_max_megabytes
            .checked_mul(1048576)
            .context("日志大小无效")?;
        config.log_keep_files = input.log_keep_files;
        config.validate()?;
        let origins = config.download_origins();
        config.upstream = origins[0].clone();
        config.upstream_alternates = origins[1..].to_vec();
        let profiles = self.root.join("data-profiles.json");
        let mut paths: BTreeMap<String, PathBuf> = fs::read(&profiles)
            .ok()
            .and_then(|s| serde_json::from_slice(&s).ok())
            .unwrap_or_default();
        if self.config_path().exists() {
            paths.entry(old.clone()).or_insert(config.data_dir.clone());
        }
        if config.upstream != old || !self.config_path().exists() {
            config.data_dir = paths.get(&config.upstream).cloned().unwrap_or_else(|| {
                self.root
                    .join("servers")
                    .join(&digest(config.upstream.as_bytes())[..16])
                    .join("data")
            });
        }
        config.validate()?;
        paths.insert(config.upstream.clone(), config.data_dir.clone());
        self.stop_child(child).await?;
        write_private(&profiles, &serde_json::to_vec_pretty(&paths)?)?;
        write_private(
            &self.config_path(),
            toml::to_string_pretty(&config)?.as_bytes(),
        )?;
        self.start_child(child).await?;
        *self.lan_ip_cache.lock().unwrap() = None;
        self.audit("configuration saved and service started");
        Ok(self.status_locked(child))
    }
    pub async fn start_on_launch(&self) {
        let mut child = self.child.lock().await;
        if !self.config_path().exists() || child.is_some() || *self.quitting.borrow() {
            return;
        }
        if let Ok(mut config) = self.config() {
            let lan_enabled = !config.proxy_listen.ip().is_loopback();
            let mut updated = false;
            if lan_enabled && config.admin_listen.ip().is_loopback() {
                config.admin_listen = SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                    config.admin_listen.port(),
                );
                updated = true;
            }
            if lan_enabled && config.admin_passcode.is_none() {
                config.admin_passcode = Some(generate_passcode());
                updated = true;
            }
            if config.cache_dir.is_none() {
                let legacy_dir = config.effective_cache_dir();
                config.cache_dir = Some(self.default_cache_root.clone());
                let target_dir = config.effective_cache_dir();
                if fs::create_dir_all(&target_dir).is_ok() {
                    if legacy_dir.is_dir() && legacy_dir != target_dir {
                        if migrate_cache_files(&legacy_dir, &target_dir).is_ok() {
                            updated = true;
                        } else {
                            config.cache_dir = None;
                        }
                    } else {
                        updated = true;
                    }
                } else {
                    config.cache_dir = None;
                }
            }
            if updated && let Ok(serialized) = toml::to_string_pretty(&config) {
                let _ = write_private(&self.config_path(), serialized.as_bytes());
            }
        }
        if let Err(error) = self.start_child(&mut child).await {
            self.audit(&format!("service startup failed: {error}"));
            *self.error.lock().unwrap() = Some(format!("后台启动失败：{error}"));
        }
    }
    async fn start_child(&self, child: &mut Option<Child>) -> Result<()> {
        let mut quitting = self.quitting.subscribe();
        if *quitting.borrow() {
            bail!("应用正在退出");
        }
        self.config()?;
        if !self.daemon.is_file() {
            bail!("安装包缺少后台程序");
        }
        #[cfg(target_os = "macos")]
        if !self.development {
            self.retire_launch_agent().await?;
        }
        let mut command = tokio::process::Command::new(&self.daemon);
        command
            .args(["serve", "--parent-pipe", "--config"])
            .arg(self.config_path())
            .current_dir(&self.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
        let mut process = command.spawn().context("无法启动安装包内的后台程序")?;
        let mut stdout = BufReader::new(process.stdout.take().expect("child stdout pipe"));
        let mut line = String::new();
        let ready = tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(8), stdout.read_line(&mut line)) => {
                result.is_ok_and(|read| read.is_ok()) && line.trim_end() == "ready"
            }
            _ = quitting.wait_for(|quitting| *quitting) => false,
        };
        *child = Some(process);
        if !ready {
            self.stop_child(child).await?;
            bail!("后台未能启动，请检查配置、端口占用与日志");
        }
        *self.error.lock().unwrap() = None;
        self.audit("service ready");
        Ok(())
    }

    pub fn begin_quit(&self) -> bool {
        !self.quitting.send_replace(true)
    }

    pub async fn shutdown(&self) {
        if let Err(error) = self.stop_child(&mut *self.child.lock().await).await {
            self.audit(&format!("service shutdown failed: {error}"));
        }
    }

    async fn stop_child(&self, child: &mut Option<Child>) -> Result<()> {
        let Some(mut process) = child.take() else {
            return Ok(());
        };
        drop(process.stdin.take());
        match tokio::time::timeout(Duration::from_secs(7), process.wait()).await {
            Ok(status) => self.audit(&format!("service stopped: {}", status?)),
            Err(_) => {
                process.kill().await?;
                self.audit("service exceeded shutdown deadline and was terminated");
            }
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    async fn retire_launch_agent(&self) -> Result<()> {
        let label = if self.root.file_name().is_some_and(|name| name == "FN Media") {
            "local.fn-media"
        } else {
            "local.fn-media-cache"
        };
        let home = PathBuf::from(std::env::var_os("HOME").context("找不到用户目录")?);
        let plist = home
            .join("Library/LaunchAgents")
            .join(format!("{label}.plist"));
        if !plist.try_exists()? {
            return Ok(());
        }
        let output = tokio::process::Command::new("/usr/bin/id")
            .arg("-u")
            .output()
            .await?;
        let uid = String::from_utf8(output.stdout)?.trim().parse::<u32>()?;
        let service = format!("gui/{uid}/{label}");
        let launchctl = |action: &str| {
            let mut command = tokio::process::Command::new("/bin/launchctl");
            command
                .args([action, &service])
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            command
        };
        if launchctl("print").status().await?.success()
            && !launchctl("bootout").status().await?.success()
        {
            bail!("无法停止旧版后台任务");
        }
        fs::rename(&plist, self.root.join("previous-launch-agent.plist"))
            .context("无法移出旧版后台的启动项")?;
        self.audit("legacy launch agent retired");
        Ok(())
    }

    pub async fn admin(
        &self,
        path: String,
        body: Option<serde_json::Value>,
    ) -> Result<AdminResponse> {
        let group = path.trim_start_matches('/').split('/').next().unwrap_or("");
        if !path.starts_with('/')
            || path.contains(['?', '#'])
            || path.len() > 1024
            || ![
                "stats",
                "observations",
                "proxy-requests",
                "downloads",
                "routes",
                "sessions",
                "library",
                "automation",
                "managed",
                "diagnostics",
                "connection",
                "qr-ticket",
            ]
            .contains(&group)
        {
            bail!("不支持的管理请求");
        }
        let config = self.config()?;
        let token = fs::read_to_string(config.data_dir.join("admin-token"))?;
        let url = format!(
            "http://{}/api{path}",
            local_dial_address(config.admin_listen)
        );
        let request = if let Some(body) = body {
            self.client.post(url).json(&body)
        } else {
            self.client.get(url)
        };
        let response = request
            .bearer_auth(token.trim())
            .timeout(Duration::from_secs(180))
            .send()
            .await
            .context("后台连接失败")?;
        let status = response.status().as_u16();
        let bytes = response.bytes().await?;
        let body = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            serde_json::Value::String(String::from_utf8_lossy(&bytes).into_owned())
        });
        Ok(AdminResponse { status, body })
    }
    #[cfg(target_os = "macos")]
    pub async fn prevent_idle_sleep(&self, enabled: Option<bool>) -> Result<bool> {
        let child = self.child.lock().await;
        if child.is_none() || *self.quitting.borrow() {
            bail!("后台未运行");
        }
        let response = tokio::time::timeout(
            Duration::from_secs(2),
            self.admin(
                "/automation/prevent-idle-sleep".into(),
                enabled.map(|enabled| serde_json::json!({ "enabled": enabled })),
            ),
        )
        .await??;
        if response.status != 200 {
            bail!("无法获取或保存防止休眠偏好");
        }
        response.body["enabled"]
            .as_bool()
            .context("后台未返回防止休眠状态")
    }

    pub fn open_logs(&self) -> Result<()> {
        let directory = self.config()?.data_dir.join("logs");
        private_dir(&directory)?;
        open_directory_in_os(&directory)
    }

    pub fn open_cache_dir(&self) -> Result<()> {
        let config = self.config()?;
        let root = config
            .cache_dir
            .unwrap_or_else(|| self.default_cache_root.clone());
        ensure_mount_available(&root)?;
        fs::create_dir_all(&root)?;
        open_directory_in_os(&root)
    }

    pub fn pick_cache_dir(&self) -> Result<Option<String>> {
        let initial = self
            .config()
            .ok()
            .and_then(|c| c.cache_dir)
            .unwrap_or_else(|| self.default_cache_root.clone());
        pick_directory_in_os(Some(&initial))
    }

    pub async fn change_cache_dir(&self, next: Option<String>, migrate: bool) -> Result<Status> {
        let mut child = self.child.lock().await;
        if *self.quitting.borrow() {
            bail!("应用正在退出");
        }
        let mut config = self.config()?;
        let previous_config = config.clone();
        let old_effective = config.effective_cache_dir();
        let new_root = next
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.default_cache_root.clone());

        if !new_root.is_absolute() {
            bail!("请选择有效的绝对路径");
        }
        if new_root == config.data_dir {
            bail!("缓存目录不能与数据目录相同");
        }
        ensure_mount_available(&new_root)?;

        config.cache_dir = Some(new_root.clone());
        let new_effective = config.effective_cache_dir();
        if new_effective == old_effective {
            if previous_config.cache_dir != config.cache_dir {
                write_private(
                    &self.config_path(),
                    toml::to_string_pretty(&config)?.as_bytes(),
                )?;
            }
            return Ok(self.status_locked(&mut child));
        }

        fs::create_dir_all(&new_effective).context("无法创建目标缓存目录")?;
        verify_dir_writable(&new_effective)?;

        let was_running = child.is_some();
        self.stop_child(&mut child).await?;

        let migration = if migrate && old_effective.is_dir() {
            let from = old_effective.clone();
            let to = new_effective.clone();
            tokio::task::spawn_blocking(move || migrate_cache_files(&from, &to))
                .await
                .context("迁移任务异常中止")?
        } else {
            Ok(0)
        };
        if let Err(error) = migration {
            if was_running {
                let _ = self.start_child(&mut child).await;
            }
            return Err(error);
        }

        config.validate()?;
        write_private(
            &self.config_path(),
            toml::to_string_pretty(&config)?.as_bytes(),
        )?;
        if let Err(error) = self.start_child(&mut child).await {
            let _ = write_private(
                &self.config_path(),
                toml::to_string_pretty(&previous_config)?.as_bytes(),
            );
            if was_running {
                let _ = self.start_child(&mut child).await;
            }
            return Err(error);
        }
        self.audit("cache directory changed and service restarted");
        Ok(self.status_locked(&mut child))
    }
}

fn verify_dir_writable(dir: &Path) -> Result<()> {
    let probe = dir.join(format!(
        ".fn-media-cache-write-probe-{}",
        std::process::id()
    ));
    fs::write(&probe, b"ok").context("目标目录不可写，请检查权限")?;
    let _ = fs::remove_file(&probe);
    Ok(())
}

fn migrate_cache_files(from: &Path, to: &Path) -> Result<usize> {
    let mut files = Vec::new();
    for entry in fs::read_dir(from).context("无法读取旧缓存目录")? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !is_cache_file_name(&name_str) {
            continue;
        }
        let meta = entry.metadata()?;
        if meta.is_file() {
            files.push((entry.path(), to.join(&name), meta.len()));
        }
    }
    if files.is_empty() {
        return Ok(0);
    }

    let mut copied_sources: Vec<PathBuf> = Vec::new();
    let mut created_dests: Vec<PathBuf> = Vec::new();
    let mut moved_pairs: Vec<(PathBuf, PathBuf)> = Vec::new();

    for (src, dst, expected_len) in &files {
        if dst.exists() {
            continue;
        }
        if fs::rename(src, dst).is_ok() {
            moved_pairs.push((src.clone(), dst.clone()));
            continue;
        }
        let temp = dst.with_extension("migrating");
        let copy_result = fs::copy(src, &temp).and_then(|copied| {
            if copied != *expected_len {
                return Err(std::io::Error::other("copied byte length mismatch"));
            }
            fs::rename(&temp, dst)
        });
        if let Err(error) = copy_result {
            let _ = fs::remove_file(&temp);
            for path in created_dests.into_iter().rev() {
                let _ = fs::remove_file(path);
            }
            for (orig_src, moved_dst) in moved_pairs.into_iter().rev() {
                let _ = fs::rename(moved_dst, orig_src);
            }
            bail!("迁移缓存文件失败（可能是目标磁盘空间不足）：{error}");
        }
        created_dests.push(dst.clone());
        copied_sources.push(src.clone());
    }

    for src in copied_sources {
        let _ = fs::remove_file(src);
    }
    Ok(files.len())
}

fn open_directory_in_os(directory: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        Command::new("/usr/bin/open").arg(directory).spawn()?;
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("explorer").arg(directory).spawn()?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn pick_directory_in_os(initial: Option<&Path>) -> Result<Option<String>> {
    let mut script = String::from("POSIX path of (choose folder with prompt \"选择缓存目录\"");
    if let Some(dir) = initial.filter(|d| d.is_dir()) {
        let escaped = dir
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        script.push_str(&format!(" default location (POSIX file \"{escaped}\")"));
    }
    script.push(')');
    let output = Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .output()
        .context("无法打开系统文件夹选择器")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("-128") || stderr.contains("canceled") || stderr.contains("取消") {
            return Ok(None);
        }
        bail!("文件夹选择失败");
    }
    let chosen = String::from_utf8_lossy(&output.stdout)
        .trim()
        .trim_end_matches('/')
        .to_owned();
    Ok((!chosen.is_empty()).then_some(chosen))
}

#[cfg(target_os = "windows")]
fn pick_directory_in_os(initial: Option<&Path>) -> Result<Option<String>> {
    use std::os::windows::process::CommandExt;
    let init_line = initial
        .filter(|d| d.is_dir())
        .map(|d| {
            format!(
                "$d.SelectedPath = '{}';",
                d.to_string_lossy().replace('\'', "''")
            )
        })
        .unwrap_or_default();
    let script = format!(
        "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
         Add-Type -AssemblyName System.Windows.Forms; \
         $d = New-Object System.Windows.Forms.FolderBrowserDialog; \
         $d.Description = '选择缓存目录'; \
         $d.UseDescriptionForTitle = $true; \
         {init_line} \
         if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {{ Write-Output $d.SelectedPath }}"
    );
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-STA", "-Command", &script])
        .creation_flags(0x08000000)
        .output()
        .context("无法打开系统文件夹选择器")?;
    if !output.status.success() {
        bail!("文件夹选择失败");
    }
    let chosen = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok((!chosen.is_empty()).then_some(chosen))
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn pick_directory_in_os(_initial: Option<&Path>) -> Result<Option<String>> {
    bail!("当前系统暂不支持目录选择弹窗")
}
