pub mod installer;
pub mod shims;
pub mod supervisor;

use crate::config::{absolutize_path, AgentConfig};
use crate::error::Result;
use crate::persisted_state::AgentIdentity;
use crate::self_update;
use installer::{
    atomic_install_archive, download_artifact, resolve_bin_target, run_module_check,
    verify_and_parse_desired, verify_artifact_bytes, write_current_version, write_module_configs,
    DesiredModule,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use supervisor::ServiceSupervisor;
use tokio::sync::{Mutex, RwLock};
use tracing::{error, info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportedModuleStatus {
    pub id: String,
    pub version: String,
    pub state: String,
    #[serde(default)]
    pub error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct LocalManifest {
    digest: String,
    modules: Vec<DesiredModule>,
}

#[derive(Clone)]
pub struct ModuleManager {
    config: AgentConfig,
    identity: AgentIdentity,
    modules_root: PathBuf,
    http_client: reqwest::Client,
    supervisor: ServiceSupervisor,
    reconcile_lock: Arc<Mutex<()>>,
    state: Arc<RwLock<(String, Vec<ReportedModuleStatus>)>>,
    installed_modules: Arc<RwLock<Vec<DesiredModule>>>,
}

impl ModuleManager {
    pub fn new(config: AgentConfig, identity: AgentIdentity) -> Self {
        let modules_root = absolutize_path(&config.modules_root_dir());
        let manager = Self {
            config,
            identity,
            modules_root,
            http_client: reqwest::Client::new(),
            supervisor: ServiceSupervisor::new(),
            reconcile_lock: Arc::new(Mutex::new(())),
            state: Arc::new(RwLock::new((String::new(), Vec::new()))),
            installed_modules: Arc::new(RwLock::new(Vec::new())),
        };
        manager
    }

    pub fn modules_bin(&self) -> PathBuf {
        self.modules_root.join("bin")
    }

    pub async fn snapshot(&self) -> (String, Vec<Value>) {
        let guard = self.state.read().await;
        let values = guard
            .1
            .iter()
            .filter_map(|item| serde_json::to_value(item).ok())
            .collect();
        (guard.0.clone(), values)
    }

    pub async fn reconcile(
        &self,
        payload: &str,
        signature: &str,
        has_running_tasks: bool,
    ) -> Result<(String, Vec<Value>, bool)> {
        let _guard = self.reconcile_lock.lock().await;
        let desired = verify_and_parse_desired(
            &self.identity.signing_public_key,
            self.identity.agent_id,
            payload,
            signature,
        )?;
        fs::create_dir_all(&self.modules_root)?;
        let base_url = self.config.http_base_url()?;
        let modules_bin = self.modules_bin();

        let desired_ids: HashSet<String> = desired.modules.iter().map(|item| item.id.clone()).collect();
        let service_ids: Vec<String> = desired
            .modules
            .iter()
            .filter(|item| item.kind == "service")
            .map(|item| item.id.clone())
            .collect();
        self.supervisor.stop_except(&service_ids).await;

        let mut active_bins: BTreeMap<String, PathBuf> = BTreeMap::new();
        let mut reported: Vec<ReportedModuleStatus> = Vec::new();
        let mut succeeded_modules: Vec<DesiredModule> = Vec::new();
        let mut all_ok = true;
        let mut restart_required = false;

        for module in &desired.modules {
            let outcome = self
                .install_or_sync_one(&base_url, &modules_bin, module, &mut active_bins, has_running_tasks)
                .await;
            match outcome {
                Ok((state_name, health, needs_restart)) => {
                    if needs_restart {
                        restart_required = true;
                    }
                    if state_name == "installing" {
                        all_ok = false;
                    }
                    reported.push(ReportedModuleStatus {
                        id: module.id.clone(),
                        version: module.version.clone(),
                        state: state_name,
                        error: String::new(),
                        health,
                    });
                    succeeded_modules.push(module.clone());
                }
                Err(error) => {
                    all_ok = false;
                    error!("模块 {}@{} 对齐失败: {}", module.id, module.version, error);
                    reported.push(ReportedModuleStatus {
                        id: module.id.clone(),
                        version: module.version.clone(),
                        state: "failed".to_string(),
                        error: error.to_string(),
                        health: None,
                    });
                }
            }
        }

        if let Err(error) = shims::rebuild_shims(&self.modules_root, &active_bins) {
            warn!("重建模块启动脚本失败: {}", error);
        }

        if !has_running_tasks {
            cleanup_removed_modules(&self.modules_root, &desired_ids);
        }

        let committed_digest = if all_ok {
            desired.digest.clone()
        } else {
            String::new()
        };
        let manifest = LocalManifest {
            digest: committed_digest.clone(),
            modules: succeeded_modules.clone(),
        };
        if let Ok(serialized) = serde_json::to_string_pretty(&manifest) {
            let _ = fs::write(self.modules_root.join("manifest.json"), serialized);
        }

        *self.installed_modules.write().await = succeeded_modules;
        *self.state.write().await = (committed_digest.clone(), reported.clone());
        let values = reported
            .iter()
            .filter_map(|item| serde_json::to_value(item).ok())
            .collect();
        Ok((committed_digest, values, restart_required))
    }

    async fn install_or_sync_one(
        &self,
        base_url: &str,
        modules_bin: &Path,
        module: &DesiredModule,
        active_bins: &mut BTreeMap<String, PathBuf>,
        has_running_tasks: bool,
    ) -> Result<(String, Option<Value>, bool)> {
        if module.id == "agent.core" && module.version == env!("CARGO_PKG_VERSION") {
            return Ok(("installed".to_string(), None, false));
        }

        let version_dir = self
            .modules_root
            .join(&module.id)
            .join("versions")
            .join(&module.version);
        if !version_dir.join("module.json").is_file() {
            info!("正在下载模块 {}@{}", module.id, module.version);
            let archive_bytes = download_artifact(
                &self.http_client,
                base_url,
                &self.identity.credential,
                &module.download_path,
            )
            .await?;
            verify_artifact_bytes(&self.identity.signing_public_key, module, &archive_bytes)?;
            atomic_install_archive(&self.modules_root, &module.id, &module.version, &archive_bytes)?;
        }

        if module.id == "agent.core" {
            if has_running_tasks {
                return Ok(("installing".to_string(), None, false));
            }
            let binary_name = if cfg!(windows) {
                "tasknexus-agent.exe"
            } else {
                "tasknexus-agent"
            };
            let binary_path = version_dir.join(binary_name);
            self_update::apply_verified_binary(&binary_path, &module.version)?;
            write_current_version(&self.modules_root, &module.id, &module.version)?;
            return Ok(("installed".to_string(), None, true));
        }

        write_current_version(&self.modules_root, &module.id, &module.version)?;
        let module_root = self.modules_root.join(&module.id);
        let mut vars = BTreeMap::new();
        vars.insert("MODULE_DIR".to_string(), normalize_path_for_config(&version_dir));
        vars.insert("CONFIG_DIR".to_string(), normalize_path_for_config(&module_root.join("config")));
        vars.insert("DATA_DIR".to_string(), normalize_path_for_config(&module_root.join("data")));
        vars.insert("TOKEN_FILE".to_string(), normalize_path_for_config(&module_root.join("token")));
        vars.insert("AGENT_NAME".to_string(), self.identity.name.clone());
        let ws_origin = base_url
            .replacen("https://", "wss://", 1)
            .replacen("http://", "ws://", 1);
        vars.insert("WS_ORIGIN".to_string(), ws_origin);
        vars.insert("SERVER_WS".to_string(), self.config.server.clone());
        vars.insert("API_BASE_URL".to_string(), base_url.to_string());
        vars.insert("MODULES_BIN".to_string(), normalize_path_for_config(modules_bin));
        write_module_configs(&self.modules_root, module, &vars)?;

        for (bin_name, rel_target) in &module.bins {
            let target = resolve_bin_target(&version_dir, rel_target)?;
            active_bins.insert(bin_name.clone(), target);
        }
        shims::rebuild_shims(&self.modules_root, active_bins)?;

        if !module.check.is_empty() {
            let _ = run_module_check(modules_bin, &module.check)?;
        }

        if !has_running_tasks {
            cleanup_old_versions(&module_root.join("versions"), &module.version);
        }

        if module.kind == "service" {
            self.supervisor
                .ensure_running(&self.modules_root, &version_dir, module, &vars)
                .await?;
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            let health = self.supervisor.probe_health(&module.id).await;
            return Ok(("running".to_string(), health, false));
        }

        Ok(("installed".to_string(), None, false))
    }

    pub async fn refresh_health(&self) {
        let service_ids = {
            self.installed_modules
                .read()
                .await
                .iter()
                .filter(|item| item.kind == "service" && item.health_probe.is_some())
                .map(|item| item.id.clone())
                .collect::<Vec<_>>()
        };
        if service_ids.is_empty() {
            return;
        }
        let mut updates: BTreeMap<String, Value> = BTreeMap::new();
        for id in service_ids {
            if let Some(health) = self.supervisor.probe_health(&id).await {
                updates.insert(id, health);
            }
        }
        if updates.is_empty() {
            return;
        }
        let mut guard = self.state.write().await;
        for item in &mut guard.1 {
            if let Some(health) = updates.get(&item.id) {
                item.health = Some(health.clone());
            }
        }
    }

    pub async fn invoke_action(&self, module_id: &str, action: &str, params: &Value) -> Result<Value> {
        self.supervisor.invoke_action(module_id, action, params).await
    }

    pub async fn shutdown_all(&self) {
        self.supervisor.shutdown_all().await;
    }
}

fn normalize_path_for_config(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn cleanup_old_versions(versions_dir: &Path, keep_version: &str) {
    let Ok(entries) = fs::read_dir(versions_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name != keep_version {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn cleanup_removed_modules(modules_root: &Path, keep_ids: &HashSet<String>) {
    let Ok(entries) = fs::read_dir(modules_root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "bin" || name == "manifest.json" || keep_ids.contains(&name) {
            continue;
        }
        if entry.path().is_dir() {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}
