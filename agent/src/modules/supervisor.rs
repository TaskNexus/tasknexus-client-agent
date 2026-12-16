use crate::error::{AgentError, Result};
use crate::modules::installer::{render_template, resolve_bin_target, DesiredModule};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{watch, RwLock};
use tokio::time::{sleep, Duration};
use tracing::{info, warn};

const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Clone)]
struct RunningService {
    version: String,
    config_digest: String,
    stop_tx: watch::Sender<bool>,
    health_probe: Option<Value>,
}

#[derive(Clone, Default)]
pub struct ServiceSupervisor {
    services: Arc<RwLock<HashMap<String, RunningService>>>,
    http_client: reqwest::Client,
}

impl ServiceSupervisor {
    pub fn new() -> Self {
        Self {
            services: Arc::new(RwLock::new(HashMap::new())),
            http_client: reqwest::Client::new(),
        }
    }

    pub async fn ensure_running(
        &self,
        modules_root: &Path,
        version_dir: &Path,
        module: &DesiredModule,
        vars: &BTreeMap<String, String>,
    ) -> Result<()> {
        if module.entry.is_empty() {
            return Err(AgentError::Execution(format!("服务模块 {} 缺少 entry 启动命令", module.id)));
        }
        let needs_restart = {
            let guard = self.services.read().await;
            match guard.get(&module.id) {
                Some(running) => {
                    running.version != module.version || running.config_digest != module.config_digest
                }
                None => true,
            }
        };
        if !needs_restart {
            return Ok(());
        }
        self.stop(&module.id).await;

        let program_raw = render_template(&module.entry[0], vars);
        let program_path = if Path::new(&program_raw).is_absolute() {
            PathBuf::from(&program_raw)
        } else {
            resolve_bin_target(version_dir, &program_raw)?
        };
        let args = module.entry[1..]
            .iter()
            .map(|item| render_template(item, vars))
            .collect::<Vec<_>>();
        let workdir = modules_root.join(&module.id).join("data");
        fs::create_dir_all(&workdir)?;
        let log_path = modules_root.join(&module.id).join("service.log");
        let modules_bin = modules_root.join("bin");

        let (stop_tx, mut stop_rx) = watch::channel(false);
        let module_id = module.id.clone();
        self.services.write().await.insert(
            module_id.clone(),
            RunningService {
                version: module.version.clone(),
                config_digest: module.config_digest.clone(),
                stop_tx,
                health_probe: module.health_probe.clone(),
            },
        );

        let token_file = modules_root.join(&module_id).join("token");
        let config_dir = modules_root.join(&module_id).join("config");
        tokio::spawn(async move {
            let mut backoff_secs = 1u64;
            loop {
                if *stop_rx.borrow() {
                    break;
                }
                let sep = if cfg!(windows) { ";" } else { ":" };
                let current_path = std::env::var("PATH").unwrap_or_default();
                let effective_path = if current_path.is_empty() {
                    modules_bin.to_string_lossy().into_owned()
                } else {
                    format!("{}{}{}", modules_bin.to_string_lossy(), sep, current_path)
                };
                let mut cmd = Command::new(&program_path);
                cmd.args(&args)
                    .current_dir(&workdir)
                    .env("PATH", &effective_path)
                    .env("TASKNEXUS_MODULE_TOKEN_FILE", &token_file)
                    .env("TASKNEXUS_MODULE_CONFIG_DIR", &config_dir)
                    .env("TASKNEXUS_MODULE_DATA_DIR", &workdir)
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .kill_on_drop(true);

                match cmd.spawn() {
                    Ok(mut child) => {
                        info!("服务模块 {} 已启动（PID={:?}）", module_id, child.id());
                        if let Some(stdout) = child.stdout.take() {
                            spawn_log_pump(stdout, log_path.clone());
                        }
                        if let Some(stderr) = child.stderr.take() {
                            spawn_log_pump(stderr, log_path.clone());
                        }
                        let started = tokio::time::Instant::now();
                        tokio::select! {
                            status = child.wait() => {
                                warn!("服务模块 {} 已退出: {:?}", module_id, status);
                                if started.elapsed() > Duration::from_secs(30) {
                                    backoff_secs = 1;
                                }
                            }
                            _ = stop_rx.changed() => {
                                if *stop_rx.borrow() {
                                    let _ = child.kill().await;
                                    info!("服务模块 {} 已停止", module_id);
                                    break;
                                }
                            }
                        }
                    }
                    Err(error) => {
                        warn!("启动服务模块 {} 失败: {}", module_id, error);
                        append_log_line(&log_path, &format!("[supervisor] spawn failed: {}", error));
                    }
                }
                if *stop_rx.borrow() {
                    break;
                }
                tokio::select! {
                    _ = sleep(Duration::from_secs(backoff_secs)) => {}
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            break;
                        }
                    }
                }
                backoff_secs = (backoff_secs * 2).min(60);
            }
        });

        Ok(())
    }

    pub async fn stop(&self, module_id: &str) {
        if let Some(running) = self.services.write().await.remove(module_id) {
            let _ = running.stop_tx.send(true);
        }
    }

    pub async fn stop_except(&self, keep: &[String]) {
        let to_stop = {
            let guard = self.services.read().await;
            guard
                .keys()
                .filter(|id| !keep.contains(id))
                .cloned()
                .collect::<Vec<_>>()
        };
        for id in to_stop {
            self.stop(&id).await;
        }
    }

    pub async fn shutdown_all(&self) {
        self.stop_except(&[]).await;
    }

    pub async fn is_running(&self, module_id: &str) -> bool {
        self.services.read().await.contains_key(module_id)
    }

    pub async fn probe_health(&self, module_id: &str) -> Option<Value> {
        let probe = self
            .services
            .read()
            .await
            .get(module_id)
            .and_then(|svc| svc.health_probe.clone())?;
        if probe.get("type").and_then(Value::as_str) != Some("mihomo_controller") {
            return None;
        }
        let controller_url = probe.get("controller_url")?.as_str()?.trim_end_matches('/');
        let secret = probe.get("secret").and_then(Value::as_str).unwrap_or("");
        let group = probe.get("group").and_then(Value::as_str).unwrap_or("出口");
        let encoded_group = url::form_urlencoded::byte_serialize(group.as_bytes()).collect::<String>();
        let url = format!("{}/proxies/{}", controller_url, encoded_group.replace('+', "%20"));
        let response = self
            .http_client
            .get(&url)
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {}", secret))
            .timeout(Duration::from_secs(5))
            .send()
            .await;
        match response {
            Ok(resp) if resp.status().is_success() => {
                let body = resp.text().await.unwrap_or_default();
                let parsed: Value = serde_json::from_str(&body).unwrap_or_default();
                let current_node = parsed.get("now").and_then(Value::as_str).unwrap_or("");
                let delay_ms = if !current_node.is_empty() {
                    let test_url = probe
                        .get("test_url")
                        .and_then(Value::as_str)
                        .unwrap_or("https://www.gstatic.com/generate_204");
                    self.measure_mihomo_delay(controller_url, secret, current_node, test_url, 5000)
                        .await
                } else {
                    None
                };
                Some(json!({
                    "ok": true,
                    "node": current_node,
                    "delay_ms": delay_ms,
                }))
            }
            Ok(resp) => Some(json!({
                "ok": false,
                "error": format!("mihomo 控制接口返回 HTTP {}", resp.status()),
            })),
            Err(error) => Some(json!({
                "ok": false,
                "error": error.to_string(),
            })),
        }
    }

    pub async fn invoke_action(&self, module_id: &str, action: &str, params: &Value) -> Result<Value> {
        let probe = self
            .services
            .read()
            .await
            .get(module_id)
            .and_then(|svc| svc.health_probe.clone())
            .ok_or_else(|| AgentError::Execution(format!("模块 {} 未运行或不支持动作", module_id)))?;
        if probe.get("type").and_then(Value::as_str) == Some("mihomo_controller") && action == "test_delays" {
            let controller_url = probe
                .get("controller_url")
                .and_then(Value::as_str)
                .ok_or_else(|| AgentError::Execution("缺少 controller_url".to_string()))?
                .trim_end_matches('/');
            let secret = probe.get("secret").and_then(Value::as_str).unwrap_or("");
            let test_url = params
                .get("test_url")
                .and_then(Value::as_str)
                .or_else(|| probe.get("test_url").and_then(Value::as_str))
                .unwrap_or("https://www.gstatic.com/generate_204");
            let timeout_ms = params.get("timeout_ms").and_then(Value::as_u64).unwrap_or(5000);
            let nodes = params
                .get("nodes")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let mut delays = serde_json::Map::new();
            for node in nodes {
                let delay = self
                    .measure_mihomo_delay(controller_url, secret, &node, test_url, timeout_ms)
                    .await;
                delays.insert(node, match delay {
                    Some(ms) => json!(ms),
                    None => Value::Null,
                });
            }
            return Ok(json!({ "delays": delays }));
        }
        Err(AgentError::Execution(format!("不支持的模块动作: {}.{}", module_id, action)))
    }

    async fn measure_mihomo_delay(
        &self,
        controller_url: &str,
        secret: &str,
        node: &str,
        test_url: &str,
        timeout_ms: u64,
    ) -> Option<u64> {
        let encoded_node = url::form_urlencoded::byte_serialize(node.as_bytes())
            .collect::<String>()
            .replace('+', "%20");
        let encoded_target = url::form_urlencoded::byte_serialize(test_url.as_bytes()).collect::<String>();
        let url = format!(
            "{}/proxies/{}/delay?url={}&timeout={}",
            controller_url, encoded_node, encoded_target, timeout_ms
        );
        let resp = self
            .http_client
            .get(&url)
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {}", secret))
            .timeout(Duration::from_millis(timeout_ms + 2000))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let body = resp.text().await.ok()?;
        let parsed: Value = serde_json::from_str(&body).ok()?;
        parsed.get("delay").and_then(Value::as_u64)
    }
}

fn spawn_log_pump<R: tokio::io::AsyncRead + Unpin + Send + 'static>(reader: R, log_path: PathBuf) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            append_log_line(&log_path, &line);
        }
    });
}

fn append_log_line(log_path: &Path, line: &str) {
    if let Ok(meta) = fs::metadata(log_path) {
        if meta.len() >= MAX_LOG_BYTES {
            let backup2 = log_path.with_extension("log.2");
            let backup1 = log_path.with_extension("log.1");
            let _ = fs::remove_file(&backup2);
            if backup1.exists() {
                let _ = fs::rename(&backup1, &backup2);
            }
            let _ = fs::rename(log_path, &backup1);
        }
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(log_path) {
        let _ = writeln!(file, "{}", line);
    }
}
