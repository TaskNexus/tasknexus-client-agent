use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::{normalized_arch, normalized_os, AgentConfig};
use crate::error::{AgentError, Result};

const STATE_DIR_NAME: &str = ".tasknexus_agent";
const STATE_FILE_NAME: &str = "agent_state.json";
const IDENTITY_FILE_NAME: &str = "identity.json";
const CURRENT_STATE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentIdentity {
    pub agent_id: i64,
    pub name: String,
    pub credential: String,
    pub signing_public_key: String,
}

pub fn set_owner_only_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(path)?.permissions();
        permissions.set_mode(0o600);
        fs::set_permissions(path, permissions)?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub fn load_identity(state_dir: &Path) -> Result<Option<AgentIdentity>> {
    let path = state_dir.join(IDENTITY_FILE_NAME);
    if !path.exists() {
        return Ok(None);
    }
    let content = fs::read_to_string(&path)?;
    let identity: AgentIdentity = serde_json::from_str(&content)?;
    if identity.credential.trim().is_empty() || identity.signing_public_key.trim().is_empty() {
        return Err(AgentError::Config("身份凭证文件缺少必要字段".to_string()));
    }
    Ok(Some(identity))
}

pub fn save_identity(state_dir: &Path, identity: &AgentIdentity) -> Result<()> {
    fs::create_dir_all(state_dir)?;
    let path = state_dir.join(IDENTITY_FILE_NAME);
    let temp_path = state_dir.join(format!("{}.tmp", IDENTITY_FILE_NAME));
    let serialized = serde_json::to_string_pretty(identity)?;
    fs::write(&temp_path, serialized)?;
    set_owner_only_permissions(&temp_path)?;
    fs::rename(&temp_path, &path)?;
    set_owner_only_permissions(&path)?;
    Ok(())
}

pub fn verify_ed25519(public_key_b64: &str, message: &[u8], signature_b64: &str) -> Result<()> {
    let key_bytes = BASE64
        .decode(public_key_b64.trim())
        .map_err(|error| AgentError::Execution(format!("平台公钥 Base64 解码失败: {}", error)))?;
    let key_array: [u8; 32] = key_bytes
        .try_into()
        .map_err(|_| AgentError::Execution("平台公钥长度必须为 32 字节".to_string()))?;
    let verifying_key = VerifyingKey::from_bytes(&key_array)
        .map_err(|error| AgentError::Execution(format!("平台公钥无效: {}", error)))?;
    let sig_bytes = BASE64
        .decode(signature_b64.trim())
        .map_err(|error| AgentError::Execution(format!("签名 Base64 解码失败: {}", error)))?;
    let sig_array: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| AgentError::Execution("签名长度必须为 64 字节".to_string()))?;
    let signature = Signature::from_bytes(&sig_array);
    verifying_key
        .verify(message, &signature)
        .map_err(|_| AgentError::Execution("Ed25519 签名校验失败".to_string()))
}

pub async fn ensure_enrolled(config: &AgentConfig, config_path: &Path) -> Result<AgentIdentity> {
    let state_dir = config.resolved_state_dir();
    if let Some(identity) = load_identity(&state_dir)? {
        return Ok(identity);
    }
    let token = config
        .enrollment_token
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            AgentError::Config("未找到已保存的 Agent 凭证，请在配置中提供 enrollment_token 完成注册".to_string())
        })?;
    let base_url = config.http_base_url()?;
    let url = format!("{}/api/client-agents/enroll/", base_url);
    let host_name = hostname::get()
        .map(|host| host.to_string_lossy().into_owned())
        .unwrap_or_default();
    let payload = serde_json::json!({
        "token": token,
        "name": config.name.as_deref().unwrap_or("").trim(),
        "platform": normalized_os(),
        "arch": normalized_arch(),
        "hostname": host_name,
        "agent_version": env!("CARGO_PKG_VERSION"),
    });
    let client = reqwest::Client::builder()
        .build()
        .map_err(|error| AgentError::Connection(format!("初始化 HTTP 客户端失败: {}", error)))?;
    let response = client
        .post(&url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(payload.to_string())
        .send()
        .await
        .map_err(|error| AgentError::Connection(format!("请求注册接口 '{}' 失败: {}", url, error)))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|error| AgentError::Connection(format!("读取注册响应失败: {}", error)))?;
    if !status.is_success() {
        return Err(AgentError::AuthRejected(format!(
            "Agent 注册失败（HTTP {}）: {}",
            status, body
        )));
    }
    let identity: AgentIdentity = serde_json::from_str(&body)?;
    save_identity(&state_dir, &identity)?;
    clear_enrollment_token_from_config(config_path);
    Ok(identity)
}

fn clear_enrollment_token_from_config(config_path: &Path) {
    let Ok(content) = fs::read_to_string(config_path) else {
        return;
    };
    let filtered = content
        .lines()
        .filter(|line| !line.trim_start().starts_with("enrollment_token:"))
        .collect::<Vec<_>>()
        .join("\n");
    let _ = fs::write(config_path, format!("{}\n", filtered));
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PersistedTaskStateKind {
    Running,
    CompletedPendingSync,
    FailedPendingSync,
    LostOnRestart,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PersistedFinalPayload {
    #[serde(default)]
    pub payload_type: String,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default)]
    pub result: HashMap<String, serde_json::Value>,
    #[serde(default)]
    pub error: String,
}

impl PersistedFinalPayload {
    pub fn completed(
        exit_code: i32,
        stdout: String,
        stderr: String,
        result: HashMap<String, serde_json::Value>,
    ) -> Self {
        Self {
            payload_type: "task_completed".to_string(),
            exit_code: Some(exit_code),
            stdout,
            stderr,
            result,
            error: String::new(),
        }
    }

    pub fn failed(error: String) -> Self {
        Self {
            payload_type: "task_failed".to_string(),
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            result: HashMap::new(),
            error,
        }
    }

    pub fn to_state_sync_payload(&self) -> serde_json::Value {
        let mut payload = serde_json::Map::new();
        if !self.payload_type.is_empty() {
            payload.insert(
                "type".to_string(),
                serde_json::Value::String(self.payload_type.clone()),
            );
        }
        if let Some(exit_code) = self.exit_code {
            payload.insert(
                "exit_code".to_string(),
                serde_json::Value::Number(serde_json::Number::from(exit_code)),
            );
        }
        if !self.stdout.is_empty() {
            payload.insert(
                "stdout".to_string(),
                serde_json::Value::String(self.stdout.clone()),
            );
        }
        if !self.stderr.is_empty() {
            payload.insert(
                "stderr".to_string(),
                serde_json::Value::String(self.stderr.clone()),
            );
        }
        if !self.result.is_empty() {
            payload.insert(
                "result".to_string(),
                serde_json::Value::Object(self.result.clone().into_iter().collect()),
            );
        }
        if !self.error.is_empty() {
            payload.insert(
                "error".to_string(),
                serde_json::Value::String(self.error.clone()),
            );
        }
        serde_json::Value::Object(payload)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedTaskState {
    pub task_id: i64,
    pub local_state: PersistedTaskStateKind,
    #[serde(default)]
    pub workspace_name: String,
    #[serde(default)]
    pub final_payload: PersistedFinalPayload,
    #[serde(default)]
    pub local_log_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedStateFile {
    version: u32,
    #[serde(default)]
    tasks: Vec<PersistedTaskState>,
}

impl Default for PersistedStateFile {
    fn default() -> Self {
        Self {
            version: CURRENT_STATE_VERSION,
            tasks: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PersistedStateStore {
    state_file_path: PathBuf,
    tasks: HashMap<i64, PersistedTaskState>,
}

impl PersistedStateStore {
    pub fn load(state_dir_or_workspaces: &Path) -> Result<Self> {
        let state_file_path = state_dir_or_workspaces.join(STATE_FILE_NAME);
        let legacy_path = state_dir_or_workspaces.join(STATE_DIR_NAME).join(STATE_FILE_NAME);
        let target_path = if state_file_path.exists() {
            state_file_path.clone()
        } else if legacy_path.exists() {
            legacy_path
        } else {
            return Ok(Self {
                state_file_path,
                tasks: HashMap::new(),
            });
        };

        let content = fs::read_to_string(&target_path).map_err(|e| {
            AgentError::Execution(format!(
                "Failed to read persisted agent state '{}': {}",
                target_path.display(),
                e
            ))
        })?;
        let decoded: PersistedStateFile = serde_json::from_str(&content).map_err(|e| {
            AgentError::Execution(format!(
                "Failed to parse persisted agent state '{}': {}",
                target_path.display(),
                e
            ))
        })?;

        let tasks = decoded
            .tasks
            .into_iter()
            .map(|task| (task.task_id, task))
            .collect::<HashMap<_, _>>();

        Ok(Self {
            state_file_path,
            tasks,
        })
    }

    pub fn recover_after_restart(&mut self) -> bool {
        let mut changed = false;
        for task in self.tasks.values_mut() {
            if task.local_state == PersistedTaskStateKind::Running {
                task.local_state = PersistedTaskStateKind::LostOnRestart;
                changed = true;
            }
        }
        changed
    }

    pub fn upsert_running(
        &mut self,
        task_id: i64,
        workspace_name: String,
        local_log_path: PathBuf,
    ) {
        self.tasks.insert(
            task_id,
            PersistedTaskState {
                task_id,
                local_state: PersistedTaskStateKind::Running,
                workspace_name,
                final_payload: PersistedFinalPayload::default(),
                local_log_path: local_log_path.to_string_lossy().into_owned(),
            },
        );
    }

    pub fn mark_completed(
        &mut self,
        task_id: i64,
        workspace_name: String,
        local_log_path: PathBuf,
        exit_code: i32,
        stdout: String,
        stderr: String,
        result: HashMap<String, serde_json::Value>,
    ) {
        self.tasks.insert(
            task_id,
            PersistedTaskState {
                task_id,
                local_state: PersistedTaskStateKind::CompletedPendingSync,
                workspace_name,
                final_payload: PersistedFinalPayload::completed(exit_code, stdout, stderr, result),
                local_log_path: local_log_path.to_string_lossy().into_owned(),
            },
        );
    }

    pub fn mark_failed(
        &mut self,
        task_id: i64,
        workspace_name: String,
        local_log_path: PathBuf,
        error: String,
    ) {
        self.tasks.insert(
            task_id,
            PersistedTaskState {
                task_id,
                local_state: PersistedTaskStateKind::FailedPendingSync,
                workspace_name,
                final_payload: PersistedFinalPayload::failed(error),
                local_log_path: local_log_path.to_string_lossy().into_owned(),
            },
        );
    }

    pub fn remove(&mut self, task_id: i64) -> Option<PersistedTaskState> {
        self.tasks.remove(&task_id)
    }

    pub fn get(&self, task_id: i64) -> Option<&PersistedTaskState> {
        self.tasks.get(&task_id)
    }

    pub fn snapshot(&self) -> Vec<PersistedTaskState> {
        let mut entries = self.tasks.values().cloned().collect::<Vec<_>>();
        entries.sort_by_key(|item| item.task_id);
        entries
    }

    pub fn save(&self) -> Result<()> {
        let parent = self.state_file_path.parent().ok_or_else(|| {
            AgentError::Execution("Persisted agent state path has no parent directory".to_string())
        })?;
        fs::create_dir_all(parent).map_err(|e| {
            AgentError::Execution(format!(
                "Failed to create persisted agent state directory '{}': {}",
                parent.display(),
                e
            ))
        })?;

        let payload = PersistedStateFile {
            version: CURRENT_STATE_VERSION,
            tasks: self.snapshot(),
        };
        let serialized = serde_json::to_string_pretty(&payload).map_err(|e| {
            AgentError::Execution(format!("Failed to serialize persisted agent state: {}", e))
        })?;
        fs::write(&self.state_file_path, serialized).map_err(|e| {
            AgentError::Execution(format!(
                "Failed to write persisted agent state '{}': {}",
                self.state_file_path.display(),
                e
            ))
        })?;
        Ok(())
    }
}
