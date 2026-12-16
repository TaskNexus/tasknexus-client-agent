use crate::error::{AgentError, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use sysinfo::System;
use url::Url;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    pub server: String,
    pub api_base_url: Option<String>,
    pub name: Option<String>,
    pub enrollment_token: Option<String>,
    pub state_dir: Option<PathBuf>,
    pub workspaces_path: PathBuf,
    pub log_level: String,
    pub log_file: Option<PathBuf>,
    pub heartbeat_interval: u64,
    pub reconnect_interval: u64,
    pub max_reconnect_attempts: i32,
    pub task_timeout: u64,
    pub http_proxy: Option<String>,
    pub https_proxy: Option<String>,
    pub no_proxy: Option<String>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            server: String::new(),
            api_base_url: None,
            name: None,
            enrollment_token: None,
            state_dir: None,
            workspaces_path: PathBuf::from("./workspaces"),
            log_level: "INFO".to_string(),
            log_file: None,
            heartbeat_interval: 30,
            reconnect_interval: 5,
            max_reconnect_attempts: -1,
            task_timeout: 3600,
            http_proxy: None,
            https_proxy: None,
            no_proxy: None,
        }
    }
}

pub fn normalized_os() -> &'static str {
    match std::env::consts::OS {
        "windows" => "windows",
        "macos" => "darwin",
        _ => "linux",
    }
}

pub fn normalized_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        _ => "x64",
    }
}

pub fn absolutize_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(unix)]
fn unix_passwd_home_dir() -> Option<PathBuf> {
    use std::ffi::CStr;
    use std::os::unix::ffi::OsStrExt;

    let uid = unsafe { libc::geteuid() };
    let mut buffer_size = 1024usize;
    loop {
        let mut passwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut buffer = vec![0u8; buffer_size];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let status = unsafe {
            libc::getpwuid_r(
                uid,
                passwd.as_mut_ptr(),
                buffer.as_mut_ptr() as *mut libc::c_char,
                buffer.len(),
                &mut result,
            )
        };
        if status == 0 {
            if result.is_null() {
                return None;
            }
            let dir_ptr = unsafe { (*result).pw_dir };
            if dir_ptr.is_null() {
                return None;
            }
            let bytes = unsafe { CStr::from_ptr(dir_ptr) }.to_bytes();
            if bytes.is_empty() {
                return None;
            }
            return Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)));
        }
        if status == libc::ERANGE && buffer_size < 65536 {
            buffer_size *= 2;
            continue;
        }
        return None;
    }
}

pub fn user_home_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return absolutize_path(Path::new(trimmed));
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let trimmed = profile.trim();
        if !trimmed.is_empty() {
            return absolutize_path(Path::new(trimmed));
        }
    }
    #[cfg(unix)]
    if let Some(passwd_home) = unix_passwd_home_dir() {
        return absolutize_path(&passwd_home);
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

impl AgentConfig {
    pub fn from_file(path: &PathBuf) -> Result<Self> {
        let content = std::fs::read_to_string(path)?;
        let config: AgentConfig = serde_yaml::from_str(&content)?;
        Ok(config)
    }

    pub fn from_env() -> Self {
        let mut config = Self::default();
        if let Ok(server) = std::env::var("TASKNEXUS_SERVER") {
            config.server = server;
        }
        if let Ok(api_base_url) = std::env::var("TASKNEXUS_API_BASE_URL") {
            config.api_base_url = Some(api_base_url);
        }
        if let Ok(name) = std::env::var("TASKNEXUS_AGENT_NAME") {
            config.name = Some(name);
        }
        if let Ok(token) = std::env::var("TASKNEXUS_ENROLLMENT_TOKEN") {
            config.enrollment_token = Some(token);
        }
        if let Ok(state_dir) = std::env::var("TASKNEXUS_STATE_DIR") {
            config.state_dir = Some(PathBuf::from(state_dir));
        }
        if let Ok(path) = std::env::var("TASKNEXUS_WORKSPACES_PATH") {
            config.workspaces_path = PathBuf::from(path);
        }
        if let Ok(level) = std::env::var("TASKNEXUS_LOG_LEVEL") {
            config.log_level = level;
        }
        if let Ok(interval) = std::env::var("TASKNEXUS_HEARTBEAT_INTERVAL") {
            if let Ok(value) = interval.parse() {
                config.heartbeat_interval = value;
            }
        }
        if let Ok(proxy) = std::env::var("HTTP_PROXY") {
            config.http_proxy = Some(proxy);
        }
        if let Ok(proxy) = std::env::var("HTTPS_PROXY") {
            config.https_proxy = Some(proxy);
        }
        if let Ok(proxy) = std::env::var("NO_PROXY") {
            config.no_proxy = Some(proxy);
        }
        config
    }

    pub fn validate(&self) -> std::result::Result<(), Vec<String>> {
        let mut errors = Vec::new();
        if self.server.trim().is_empty() {
            errors.push("必须配置 server WebSocket 地址".to_string());
        } else if !self.server.starts_with("ws://") && !self.server.starts_with("wss://") {
            errors.push("server 地址必须以 ws:// 或 wss:// 开头".to_string());
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    pub fn resolved_state_dir(&self) -> PathBuf {
        if let Some(dir) = &self.state_dir {
            return dir.clone();
        }
        self.workspaces_path.join(".tasknexus_agent")
    }

    pub fn modules_root_dir(&self) -> PathBuf {
        user_home_dir().join(".tasknexus").join("modules")
    }

    pub fn http_base_url(&self) -> Result<String> {
        if let Some(explicit) = &self.api_base_url {
            let trimmed = explicit.trim().trim_end_matches('/');
            if !trimmed.is_empty() {
                return Ok(trimmed.to_string());
            }
        }
        let parsed = Url::parse(&self.server)?;
        let scheme = match parsed.scheme() {
            "wss" => "https",
            "ws" => "http",
            other => {
                return Err(AgentError::Config(format!("不支持的协议: {}", other)));
            }
        };
        let host = parsed
            .host_str()
            .ok_or_else(|| AgentError::Config("server 地址缺少主机名".to_string()))?;
        let base = match parsed.port() {
            Some(port) => format!("{}://{}:{}", scheme, host, port),
            None => format!("{}://{}", scheme, host),
        };
        Ok(base)
    }

    pub fn get_system_info(&self) -> SystemInfo {
        let mut system = System::new_all();
        system.refresh_all();

        SystemInfo {
            hostname: hostname::get()
                .map(|host| host.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "unknown".to_string()),
            platform: normalized_os().to_string(),
            arch: normalized_arch().to_string(),
            platform_version: System::os_version().unwrap_or_else(|| "unknown".to_string()),
            platform_release: System::kernel_version().unwrap_or_else(|| "unknown".to_string()),
            architecture: std::env::consts::ARCH.to_string(),
            agent_version: env!("CARGO_PKG_VERSION").to_string(),
            ip_address: get_local_ip(),
        }
    }

    pub fn get_workspace_path(&self, workspace_name: &str) -> PathBuf {
        self.workspaces_path.join(workspace_name)
    }

    pub fn proxy_env(&self) -> HashMap<String, String> {
        let mut env = HashMap::new();
        if let Some(proxy) = &self.http_proxy {
            env.insert("HTTP_PROXY".to_string(), proxy.clone());
            env.insert("http_proxy".to_string(), proxy.clone());
        }
        if let Some(proxy) = &self.https_proxy {
            env.insert("HTTPS_PROXY".to_string(), proxy.clone());
            env.insert("https_proxy".to_string(), proxy.clone());
        }
        if let Some(proxy) = &self.no_proxy {
            env.insert("NO_PROXY".to_string(), proxy.clone());
            env.insert("no_proxy".to_string(), proxy.clone());
        }
        env
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SystemInfo {
    pub hostname: String,
    pub platform: String,
    pub arch: String,
    pub platform_version: String,
    pub platform_release: String,
    pub architecture: String,
    pub agent_version: String,
    pub ip_address: String,
}

fn get_local_ip() -> String {
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|socket| {
            socket.connect("8.8.8.8:80")?;
            socket.local_addr()
        })
        .map(|addr| addr.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".to_string())
}

pub fn load_config(config_file: PathBuf) -> Result<AgentConfig> {
    if !config_file.exists() {
        return Err(AgentError::Config(format!("配置文件不存在: {:?}", config_file)));
    }
    AgentConfig::from_file(&config_file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolutize_path_resolves_relative_and_keeps_absolute() {
        let relative = Path::new(".tasknexus/modules");
        let resolved = absolutize_path(relative);
        assert!(resolved.is_absolute());
        assert!(resolved.ends_with(relative));

        let cwd = std::env::current_dir().unwrap();
        assert_eq!(absolutize_path(&cwd), cwd);
    }

    #[test]
    fn user_home_dir_returns_absolute_path() {
        assert!(user_home_dir().is_absolute());
    }
}
