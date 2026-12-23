use crate::config::{absolutize_path, strip_windows_verbatim_prefix};
use crate::executor::{CommandExecutor, ExecutionResult};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{watch, RwLock};
use tokio::time::{sleep, Duration};
use tracing::{info, warn};
use url::Url;

const MAX_GIT_NETWORK_ATTEMPTS: usize = 3;
const GIT_RETRY_BACKOFF_SECONDS: [u64; 2] = [2, 5];
const GIT_FETCH_TIMEOUT_SECONDS: u64 = 300;
const GIT_LOCAL_TIMEOUT_SECONDS: u64 = 300;
const MAX_SLUG_LENGTH: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedRef {
    pub commit_sha: String,
    pub is_branch: bool,
    pub local_branch_name: Option<String>,
}

pub struct RepoCache {
    cache_root: PathBuf,
    locks: Mutex<HashMap<String, Arc<RwLock<()>>>>,
}

impl RepoCache {
    pub fn new(cache_root: PathBuf) -> Self {
        let normalized_root = absolutize_path(&cache_root);
        let _ = fs::create_dir_all(&normalized_root);
        Self {
            cache_root: normalized_root,
            locks: Mutex::new(HashMap::new()),
        }
    }

    pub fn cache_root(&self) -> &Path {
        &self.cache_root
    }

    pub fn bare_repo_path(&self, repo_url: &str) -> PathBuf {
        self.cache_root.join(repo_cache_key(repo_url))
    }

    fn lock_for_key(&self, cache_key: &str) -> Arc<RwLock<()>> {
        let mut guard = self.locks.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .entry(cache_key.to_string())
            .or_insert_with(|| Arc::new(RwLock::new(())))
            .clone()
    }

    pub async fn clone_into_workspace<F, Fut>(
        &self,
        executor: &CommandExecutor,
        base_environment: &HashMap<String, String>,
        repo_url: &str,
        target_path: &Path,
        ref_name: &str,
        token: Option<&str>,
        on_output: Option<F>,
        cancel_receiver: Option<watch::Receiver<bool>>,
    ) -> ExecutionResult
    where
        F: Fn(String, bool) -> Fut + Send + Clone + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let cache_key = repo_cache_key(repo_url);
        let bare_path = self.cache_root.join(&cache_key);
        let repo_lock = self.lock_for_key(&cache_key);

        let prepared = {
            let _write_guard = repo_lock.write().await;
            match self
                .prepare_bare_cache_locked(
                    executor,
                    base_environment,
                    &cache_key,
                    &bare_path,
                    repo_url,
                    ref_name,
                    token,
                    on_output.clone(),
                    cancel_receiver.clone(),
                )
                .await
            {
                Ok(prepared_ref) => prepared_ref,
                Err(failure) => return failure,
            }
        };

        let first_attempt = {
            let _read_guard = repo_lock.read().await;
            clone_from_bare_once(
                executor,
                base_environment,
                &bare_path,
                repo_url,
                target_path,
                &prepared,
                on_output.clone(),
                cancel_receiver.clone(),
            )
            .await
        };

        if first_attempt.exit_code == 0 || first_attempt.cancelled {
            return first_attempt;
        }

        warn!(
            "从本地裸仓库缓存克隆失败，尝试重建缓存后重试: {:?}, stderr={}",
            bare_path, first_attempt.stderr
        );

        let rebuilt = {
            let _write_guard = repo_lock.write().await;
            if let Err(error) = remove_dir_all_force(&bare_path) {
                warn!("清理损坏裸仓库缓存失败 {:?}: {}", bare_path, error);
            }
            match self
                .prepare_bare_cache_locked(
                    executor,
                    base_environment,
                    &cache_key,
                    &bare_path,
                    repo_url,
                    ref_name,
                    token,
                    on_output.clone(),
                    cancel_receiver.clone(),
                )
                .await
            {
                Ok(prepared_ref) => prepared_ref,
                Err(failure) => return failure,
            }
        };

        let _read_guard = repo_lock.read().await;
        clone_from_bare_once(
            executor,
            base_environment,
            &bare_path,
            repo_url,
            target_path,
            &rebuilt,
            on_output,
            cancel_receiver,
        )
        .await
    }

    async fn prepare_bare_cache_locked<F, Fut>(
        &self,
        executor: &CommandExecutor,
        base_environment: &HashMap<String, String>,
        cache_key: &str,
        bare_path: &Path,
        repo_url: &str,
        ref_name: &str,
        token: Option<&str>,
        on_output: Option<F>,
        cancel_receiver: Option<watch::Receiver<bool>>,
    ) -> Result<PreparedRef, ExecutionResult>
    where
        F: Fn(String, bool) -> Fut + Send + Clone + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        if let Err(error) = fs::create_dir_all(&self.cache_root) {
            return Err(error_result(format!(
                "创建裸仓库缓存根目录失败 {:?}: {}",
                self.cache_root, error
            )));
        }

        let environment = build_git_environment_for_repo(base_environment, repo_url, token);
        let auth_url = inject_token_into_url(repo_url, token);
        let clean_url = strip_credentials_from_url(repo_url);
        let ref_hash = short_sha256(ref_name);
        let internal_ref = format!("refs/tasknexus/heads/{}", ref_hash);

        if bare_path.exists() {
            let valid = is_valid_bare_repo(executor, &environment, bare_path).await;
            if !valid {
                warn!("检测到损坏的裸仓库缓存，准备重建: {:?}", bare_path);
                if let Err(error) = remove_dir_all_force(bare_path) {
                    return Err(error_result(format!(
                        "清理损坏裸仓库缓存失败 {:?}: {}",
                        bare_path, error
                    )));
                }
            }
        }

        if !bare_path.exists() {
            let staging_path = build_staging_path(&self.cache_root, cache_key);
            let staging_string = path_for_git(&staging_path);
            let init_arguments = vec![
                "init".to_string(),
                "--bare".to_string(),
                staging_string.clone(),
            ];
            let init_result = executor
                .execute_program(
                    "git",
                    &init_arguments,
                    &format!("git init --bare {}", staging_string),
                    Some(&self.cache_root),
                    Some(&environment),
                    Some(GIT_LOCAL_TIMEOUT_SECONDS),
                    None::<fn(String, bool) -> std::future::Ready<()>>,
                    cancel_receiver.clone(),
                )
                .await;

            if init_result.exit_code != 0 {
                let _ = remove_dir_all_force(&staging_path);
                return Err(init_result);
            }

            info!("初始化裸仓库缓存并拉取 {}: {} -> {:?}", ref_name, clean_url, bare_path);
            let fetch_result = run_git_fetch_with_retry(
                executor,
                &environment,
                &staging_path,
                &auth_url,
                &clean_url,
                ref_name,
                token,
                on_output,
                cancel_receiver.clone(),
            )
            .await;

            if fetch_result.exit_code != 0 {
                let _ = remove_dir_all_force(&staging_path);
                return Err(fetch_result);
            }

            let prepared = match finalize_fetched_bare_repo(
                executor,
                &environment,
                &staging_path,
                ref_name,
                &internal_ref,
                cancel_receiver,
            )
            .await
            {
                Ok(prepared_ref) => prepared_ref,
                Err(failure) => {
                    let _ = remove_dir_all_force(&staging_path);
                    return Err(failure);
                }
            };

            if bare_path.exists() {
                let _ = remove_dir_all_force(bare_path);
            }
            if let Err(error) = fs::rename(&staging_path, bare_path) {
                let _ = remove_dir_all_force(&staging_path);
                return Err(error_result(format!(
                    "提交裸仓库缓存失败 {:?} -> {:?}: {}",
                    staging_path, bare_path, error
                )));
            }

            return Ok(prepared);
        }

        info!("命中裸仓库缓存，执行增量同步 {}: {:?}", ref_name, bare_path);
        let fetch_result = run_git_fetch_with_retry(
            executor,
            &environment,
            bare_path,
            &auth_url,
            &clean_url,
            ref_name,
            token,
            on_output,
            cancel_receiver.clone(),
        )
        .await;

        if fetch_result.exit_code != 0 {
            return Err(fetch_result);
        }

        finalize_fetched_bare_repo(
            executor,
            &environment,
            bare_path,
            ref_name,
            &internal_ref,
            cancel_receiver,
        )
        .await
    }
}

async fn is_valid_bare_repo(
    executor: &CommandExecutor,
    environment: &HashMap<String, String>,
    bare_path: &Path,
) -> bool {
    if !bare_path.join("HEAD").is_file() || !bare_path.join("objects").is_dir() {
        return false;
    }

    let arguments = vec![
        "rev-parse".to_string(),
        "--is-bare-repository".to_string(),
    ];
    let result = executor
        .execute_program(
            "git",
            &arguments,
            "git rev-parse --is-bare-repository",
            Some(bare_path),
            Some(environment),
            Some(30),
            None::<fn(String, bool) -> std::future::Ready<()>>,
            None,
        )
        .await;

    result.exit_code == 0 && result.stdout.trim() == "true"
}

async fn finalize_fetched_bare_repo(
    executor: &CommandExecutor,
    environment: &HashMap<String, String>,
    bare_path: &Path,
    ref_name: &str,
    internal_ref: &str,
    cancel_receiver: Option<watch::Receiver<bool>>,
) -> Result<PreparedRef, ExecutionResult> {
    let rev_parse_arguments = vec![
        "rev-parse".to_string(),
        "--verify".to_string(),
        "FETCH_HEAD^{commit}".to_string(),
    ];
    let rev_parse_result = executor
        .execute_program(
            "git",
            &rev_parse_arguments,
            "git rev-parse --verify FETCH_HEAD^{commit}",
            Some(bare_path),
            Some(environment),
            Some(30),
            None::<fn(String, bool) -> std::future::Ready<()>>,
            cancel_receiver.clone(),
        )
        .await;

    if rev_parse_result.exit_code != 0 {
        return Err(rev_parse_result);
    }

    let commit_sha = rev_parse_result.stdout.trim().to_string();
    let is_branch = detect_fetched_branch(bare_path, ref_name);
    let local_branch_name = if is_branch {
        Some(
            ref_name
                .trim()
                .strip_prefix("refs/heads/")
                .unwrap_or(ref_name.trim())
                .to_string(),
        )
    } else {
        None
    };

    let update_internal_arguments = vec![
        "update-ref".to_string(),
        internal_ref.to_string(),
        commit_sha.clone(),
    ];
    let update_internal = executor
        .execute_program(
            "git",
            &update_internal_arguments,
            &format!("git update-ref {} {}", internal_ref, commit_sha),
            Some(bare_path),
            Some(environment),
            Some(30),
            None::<fn(String, bool) -> std::future::Ready<()>>,
            cancel_receiver.clone(),
        )
        .await;
    if update_internal.exit_code != 0 {
        return Err(update_internal);
    }

    let update_head_arguments = vec![
        "update-ref".to_string(),
        "--no-deref".to_string(),
        "HEAD".to_string(),
        commit_sha.clone(),
    ];
    let update_head = executor
        .execute_program(
            "git",
            &update_head_arguments,
            &format!("git update-ref --no-deref HEAD {}", commit_sha),
            Some(bare_path),
            Some(environment),
            Some(30),
            None::<fn(String, bool) -> std::future::Ready<()>>,
            cancel_receiver,
        )
        .await;
    if update_head.exit_code != 0 {
        return Err(update_head);
    }

    Ok(PreparedRef {
        commit_sha,
        is_branch,
        local_branch_name,
    })
}

async fn clone_from_bare_once<F, Fut>(
    executor: &CommandExecutor,
    base_environment: &HashMap<String, String>,
    bare_path: &Path,
    repo_url: &str,
    target_path: &Path,
    prepared: &PreparedRef,
    on_output: Option<F>,
    cancel_receiver: Option<watch::Receiver<bool>>,
) -> ExecutionResult
where
    F: Fn(String, bool) -> Fut + Send + Clone + 'static,
    Fut: std::future::Future<Output = ()> + Send,
{
    if target_path.exists() {
        if let Err(error) = remove_dir_all_force(target_path) {
            return error_result(format!(
                "清理残留仓库目录失败 {:?}: {}",
                target_path, error
            ));
        }
    }

    let workspace_directory = match target_path.parent() {
        Some(parent) => parent,
        None => {
            return error_result(format!("无效的目标仓库路径: {:?}", target_path));
        }
    };
    let repo_name = target_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("repo");

    let environment = build_git_environment(base_environment);
    let bare_path_string = path_for_git(bare_path);
    let clean_url = strip_credentials_from_url(repo_url);

    let clone_arguments = vec![
        "clone".to_string(),
        "--local".to_string(),
        "--no-checkout".to_string(),
        bare_path_string.clone(),
        repo_name.to_string(),
    ];
    let clone_result = executor
        .execute_program(
            "git",
            &clone_arguments,
            &format!("git clone --local --no-checkout {} {}", bare_path_string, repo_name),
            Some(workspace_directory),
            Some(&environment),
            Some(GIT_LOCAL_TIMEOUT_SECONDS),
            on_output.clone(),
            cancel_receiver.clone(),
        )
        .await;

    if clone_result.exit_code != 0 {
        let _ = remove_dir_all_force(target_path);
        return clone_result;
    }

    let set_url_arguments = vec![
        "remote".to_string(),
        "set-url".to_string(),
        "origin".to_string(),
        clean_url.clone(),
    ];
    let set_url_result = executor
        .execute_program(
            "git",
            &set_url_arguments,
            &format!("git remote set-url origin {}", clean_url),
            Some(target_path),
            Some(&environment),
            Some(30),
            None::<fn(String, bool) -> std::future::Ready<()>>,
            cancel_receiver.clone(),
        )
        .await;

    if set_url_result.exit_code != 0 {
        let _ = remove_dir_all_force(target_path);
        return set_url_result;
    }

    let (checkout_arguments, checkout_display) = match &prepared.local_branch_name {
        Some(branch_name) if prepared.is_branch => (
            vec![
                "checkout".to_string(),
                "--force".to_string(),
                "-B".to_string(),
                branch_name.clone(),
                prepared.commit_sha.clone(),
            ],
            format!(
                "git checkout --force -B {} {}",
                branch_name, prepared.commit_sha
            ),
        ),
        _ => (
            vec![
                "checkout".to_string(),
                "--force".to_string(),
                "--detach".to_string(),
                prepared.commit_sha.clone(),
            ],
            format!("git checkout --force --detach {}", prepared.commit_sha),
        ),
    };

    let checkout_result = executor
        .execute_program(
            "git",
            &checkout_arguments,
            &checkout_display,
            Some(target_path),
            Some(&environment),
            Some(GIT_LOCAL_TIMEOUT_SECONDS),
            on_output,
            cancel_receiver,
        )
        .await;

    if checkout_result.exit_code != 0 {
        let _ = remove_dir_all_force(target_path);
        return checkout_result;
    }

    checkout_result
}

pub async fn run_git_fetch_with_retry<F, Fut>(
    executor: &CommandExecutor,
    environment: &HashMap<String, String>,
    working_directory: &Path,
    auth_url: &str,
    clean_url: &str,
    ref_name: &str,
    token: Option<&str>,
    on_output: Option<F>,
    cancel_receiver: Option<watch::Receiver<bool>>,
) -> ExecutionResult
where
    F: Fn(String, bool) -> Fut + Send + Clone + 'static,
    Fut: std::future::Future<Output = ()> + Send,
{
    let arguments = vec![
        "fetch".to_string(),
        "--progress".to_string(),
        auth_url.to_string(),
        ref_name.to_string(),
    ];
    let display_command = format!("git fetch --progress {} {}", clean_url, ref_name);

    run_git_network_with_retry(
        executor,
        environment,
        Some(working_directory),
        &arguments,
        &display_command,
        token,
        GIT_FETCH_TIMEOUT_SECONDS,
        on_output,
        cancel_receiver,
    )
    .await
}

pub async fn run_git_network_with_retry<F, Fut>(
    executor: &CommandExecutor,
    environment: &HashMap<String, String>,
    working_directory: Option<&Path>,
    arguments: &[String],
    display_command: &str,
    token: Option<&str>,
    timeout_seconds: u64,
    on_output: Option<F>,
    cancel_receiver: Option<watch::Receiver<bool>>,
) -> ExecutionResult
where
    F: Fn(String, bool) -> Fut + Send + Clone + 'static,
    Fut: std::future::Future<Output = ()> + Send,
{
    let mut last_result = error_result("Git 命令未执行".to_string());
    let should_isolate_credentials = token.is_some_and(|value| !value.is_empty())
        || arguments
            .iter()
            .any(|argument| has_embedded_credentials(argument));
    let effective_arguments: Vec<String> = if should_isolate_credentials {
        let mut isolated = Vec::with_capacity(arguments.len() + 2);
        isolated.push("-c".to_string());
        isolated.push("credential.helper=".to_string());
        isolated.extend(arguments.iter().cloned());
        isolated
    } else {
        arguments.to_vec()
    };

    for attempt in 1..=MAX_GIT_NETWORK_ATTEMPTS {
        if is_cancelled(&cancel_receiver) {
            return ExecutionResult {
                exit_code: -1,
                stdout: String::new(),
                stderr: "任务已取消".to_string(),
                timed_out: false,
                cancelled: true,
                result: HashMap::new(),
            };
        }

        let mut result = executor
            .execute_program(
                "git",
                &effective_arguments,
                display_command,
                working_directory,
                Some(environment),
                Some(timeout_seconds),
                on_output.clone(),
                cancel_receiver.clone(),
            )
            .await;

        result.stdout = redact_git_secrets(&result.stdout, token);
        result.stderr = redact_git_secrets(&result.stderr, token);

        if result.exit_code == 0 || result.cancelled {
            return result;
        }

        let should_retry = attempt < MAX_GIT_NETWORK_ATTEMPTS
            && (result.timed_out || is_retryable_git_failure(&result.stderr));

        last_result = result;
        if !should_retry {
            return last_result;
        }

        let backoff_seconds = GIT_RETRY_BACKOFF_SECONDS
            .get(attempt - 1)
            .copied()
            .unwrap_or(5);
        warn!(
            "Git 网络操作第 {}/{} 次失败，{} 秒后重试: {}",
            attempt, MAX_GIT_NETWORK_ATTEMPTS, backoff_seconds, display_command
        );

        if wait_for_retry_backoff(backoff_seconds, cancel_receiver.clone()).await {
            return ExecutionResult {
                exit_code: -1,
                stdout: String::new(),
                stderr: "任务已取消".to_string(),
                timed_out: false,
                cancelled: true,
                result: HashMap::new(),
            };
        }
    }

    last_result
}

async fn wait_for_retry_backoff(
    backoff_seconds: u64,
    cancel_receiver: Option<watch::Receiver<bool>>,
) -> bool {
    if let Some(mut receiver) = cancel_receiver {
        if *receiver.borrow() {
            return true;
        }
        tokio::select! {
            _ = sleep(Duration::from_secs(backoff_seconds)) => false,
            _ = receiver.changed() => true,
        }
    } else {
        sleep(Duration::from_secs(backoff_seconds)).await;
        false
    }
}

fn is_cancelled(cancel_receiver: &Option<watch::Receiver<bool>>) -> bool {
    cancel_receiver
        .as_ref()
        .map(|receiver| *receiver.borrow())
        .unwrap_or(false)
}

pub fn build_git_environment(base_environment: &HashMap<String, String>) -> HashMap<String, String> {
    let mut environment = base_environment.clone();
    environment.insert("GIT_TERMINAL_PROMPT".to_string(), "0".to_string());
    environment
}

fn has_embedded_credentials(repo_url: &str) -> bool {
    let trimmed = repo_url.trim();
    if let Ok(parsed) = Url::parse(trimmed) {
        return !parsed.username().is_empty() || parsed.password().is_some();
    }
    false
}

pub fn build_git_environment_for_repo(
    base_environment: &HashMap<String, String>,
    repo_url: &str,
    token: Option<&str>,
) -> HashMap<String, String> {
    let mut environment = build_git_environment(base_environment);
    let has_token = token.is_some_and(|value| !value.is_empty());
    if has_token || has_embedded_credentials(repo_url) {
        let count = environment
            .get("GIT_CONFIG_COUNT")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        environment.insert(
            format!("GIT_CONFIG_KEY_{}", count),
            "credential.helper".to_string(),
        );
        environment.insert(format!("GIT_CONFIG_VALUE_{}", count), String::new());
        environment.insert("GIT_CONFIG_COUNT".to_string(), (count + 1).to_string());
        environment.insert("GCM_INTERACTIVE".to_string(), "never".to_string());
    }
    environment
}

pub fn inject_token_into_url(repo_url: &str, token: Option<&str>) -> String {
    match token {
        Some(value) if !value.is_empty() => {
            if let Some(rest) = repo_url.strip_prefix("https://") {
                format!("https://oauth2:{}@{}", value, rest)
            } else if let Some(rest) = repo_url.strip_prefix("http://") {
                format!("http://oauth2:{}@{}", value, rest)
            } else {
                repo_url.to_string()
            }
        }
        _ => repo_url.to_string(),
    }
}

pub fn strip_credentials_from_url(repo_url: &str) -> String {
    let trimmed = repo_url.trim();
    if let Ok(mut parsed) = Url::parse(trimmed) {
        if !parsed.username().is_empty() || parsed.password().is_some() {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            return parsed.to_string();
        }
    }
    trimmed.to_string()
}

pub fn normalize_repo_url(repo_url: &str) -> String {
    let trimmed = repo_url.trim();
    if let Ok(mut parsed) = Url::parse(trimmed) {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        let cleaned_path = parsed
            .path()
            .trim_end_matches('/')
            .trim_end_matches(".git")
            .to_string();
        parsed.set_path(&cleaned_path);
        return parsed.to_string().trim_end_matches('/').to_string();
    }

    let is_windows_drive_path =
        trimmed.len() >= 2 && trimmed.as_bytes()[0].is_ascii_alphabetic() && trimmed.as_bytes()[1] == b':';

    if !is_windows_drive_path {
        if let Some((host_part, path_part)) = trimmed.split_once(':') {
            if !host_part.contains('/') && !host_part.contains('\\') {
                let normalized_host = host_part
                    .rsplit('@')
                    .next()
                    .unwrap_or(host_part)
                    .to_ascii_lowercase();
                let normalized_path = path_part
                    .trim_start_matches('/')
                    .trim_end_matches('/')
                    .trim_end_matches(".git");
                return format!("ssh://{}/{}", normalized_host, normalized_path);
            }
        }
    }

    strip_windows_verbatim_prefix(Path::new(trimmed))
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .to_string()
}

pub fn repo_cache_key(repo_url: &str) -> String {
    let normalized = normalize_repo_url(repo_url);
    let raw_name = normalized
        .rsplit(['/', ':'])
        .next()
        .unwrap_or("repo");
    let mut slug: String = raw_name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect();
    slug = slug.trim_matches('_').to_string();
    if slug.is_empty() {
        slug = "repo".to_string();
    }
    if slug.len() > MAX_SLUG_LENGTH {
        slug.truncate(MAX_SLUG_LENGTH);
    }

    format!("{}-{}.git", slug, short_sha256(&normalized))
}

pub fn is_retryable_git_failure(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    let permanent_markers = [
        "authentication failed",
        "could not read username",
        "could not read password",
        "repository not found",
        "couldn't find remote ref",
        "does not appear to be a git repository",
        "permission denied",
        "invalid username or password",
        "access denied",
        "remote branch",
        "fatal: bad object",
        "not a valid object name",
    ];
    if permanent_markers.iter().any(|marker| lower.contains(marker)) {
        return false;
    }

    let retryable_markers = [
        "rpc failed",
        "curl 18",
        "curl 56",
        "curl 28",
        "curl 52",
        "curl 35",
        "curl 7",
        "early eof",
        "unexpected disconnect",
        "invalid index-pack output",
        "transfer closed",
        "connection reset",
        "connection timed out",
        "timed out",
        "recv failure",
        "tls",
        "ssl",
        "http2",
        "could not resolve host",
        "unable to access",
        "the remote end hung up unexpectedly",
        "internal server error",
        "bad gateway",
        "service unavailable",
        "gateway timeout",
    ];
    retryable_markers.iter().any(|marker| lower.contains(marker))
}

pub fn redact_git_secrets(text: &str, token: Option<&str>) -> String {
    match token {
        Some(secret) if !secret.is_empty() => text.replace(secret, "***"),
        _ => text.to_string(),
    }
}

pub fn remove_dir_all_force(path: &Path) -> std::io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    clear_readonly_recursive(path)?;
    fs::remove_dir_all(path)
}

fn clear_readonly_recursive(path: &Path) -> std::io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Ok(());
    }

    let mut permissions = metadata.permissions();
    if permissions.readonly() {
        permissions.set_readonly(false);
        let _ = fs::set_permissions(path, permissions);
    }

    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            clear_readonly_recursive(&entry.path())?;
        }
    }
    Ok(())
}

fn detect_fetched_branch(bare_path: &Path, ref_name: &str) -> bool {
    let trimmed_ref = ref_name.trim();
    if trimmed_ref.starts_with("refs/heads/") {
        return true;
    }
    if trimmed_ref.starts_with("refs/tags/") {
        return false;
    }

    if let Ok(content) = fs::read_to_string(bare_path.join("FETCH_HEAD")) {
        if let Some(first_line) = content.lines().find(|line| !line.trim().is_empty()) {
            let parts: Vec<&str> = first_line.splitn(3, '\t').collect();
            if let Some(description) = parts.get(2) {
                return description.starts_with("branch '");
            }
        }
    }

    false
}

fn short_sha256(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        hex.push_str(&format!("{:02x}", byte));
    }
    hex
}

fn build_staging_path(cache_root: &Path, cache_key: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    cache_root.join(format!(
        ".staging-{}-{}-{}",
        cache_key,
        std::process::id(),
        nanos
    ))
}

fn path_for_git(path: &Path) -> String {
    strip_windows_verbatim_prefix(path)
        .to_string_lossy()
        .into_owned()
}

fn error_result(message: String) -> ExecutionResult {
    ExecutionResult {
        exit_code: -1,
        stdout: String::new(),
        stderr: message,
        timed_out: false,
        cancelled: false,
        result: HashMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_git_environment_for_repo, is_retryable_git_failure, normalize_repo_url,
        redact_git_secrets, remove_dir_all_force, repo_cache_key, strip_credentials_from_url,
        RepoCache,
    };
    use crate::executor::CommandExecutor;
    use std::collections::HashMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command as StdCommand;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let directory =
            std::env::temp_dir().join(format!("{}_{}_{}", prefix, std::process::id(), nanos));
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    fn run_git_checked(working_directory: &Path, arguments: &[&str]) -> String {
        let output = StdCommand::new("git")
            .args(arguments)
            .current_dir(working_directory)
            .output()
            .expect("git 命令启动失败");
        assert!(
            output.status.success(),
            "git {:?} 执行失败: {}",
            arguments,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn create_remote_fixture(root: &Path) -> (PathBuf, PathBuf, String) {
        let remote_bare = root.join("remote.git");
        let work_seed = root.join("seed");
        fs::create_dir_all(&remote_bare).unwrap();
        fs::create_dir_all(&work_seed).unwrap();

        run_git_checked(&remote_bare, &["init", "--bare"]);
        run_git_checked(
            &remote_bare,
            &["config", "uploadpack.allowReachableSHA1InWant", "true"],
        );

        run_git_checked(&work_seed, &["init", "-b", "main"]);
        run_git_checked(&work_seed, &["config", "user.email", "test@example.com"]);
        run_git_checked(&work_seed, &["config", "user.name", "Tester"]);
        fs::write(work_seed.join("app.txt"), "version-1").unwrap();
        run_git_checked(&work_seed, &["add", "."]);
        run_git_checked(&work_seed, &["commit", "-m", "initial"]);
        let first_sha = run_git_checked(&work_seed, &["rev-parse", "HEAD"]);
        run_git_checked(
            &work_seed,
            &["remote", "add", "origin", remote_bare.to_str().unwrap()],
        );
        run_git_checked(&work_seed, &["push", "origin", "main"]);

        (remote_bare, work_seed, first_sha)
    }

    #[test]
    fn normalize_and_key_ignore_credentials_trailing_slash_and_git_suffix() {
        let key_plain = repo_cache_key("http://git.gem.io/tasknexus/tasknexus-gem.git");
        let key_no_suffix = repo_cache_key("http://GIT.GEM.IO/tasknexus/tasknexus-gem/");
        let key_with_token =
            repo_cache_key("http://oauth2:secret-token@git.gem.io/tasknexus/tasknexus-gem.git");

        assert_eq!(key_plain, key_no_suffix);
        assert_eq!(key_plain, key_with_token);
        assert!(key_plain.starts_with("tasknexus-gem-"));
        assert!(key_plain.ends_with(".git"));
        assert!(!key_plain.contains("secret-token"));
        assert_eq!(
            normalize_repo_url("https://oauth2:abc@Git.Example.com/Org/Repo.git/"),
            "https://git.example.com/Org/Repo"
        );
        assert_eq!(
            strip_credentials_from_url("https://oauth2:abc@git.example.com/org/repo.git"),
            "https://git.example.com/org/repo.git"
        );
    }

    #[test]
    fn retryable_classification_and_secret_redaction_work() {
        assert!(is_retryable_git_failure(
            "error: RPC failed; curl 18 transfer closed with outstanding read data remaining"
        ));
        assert!(is_retryable_git_failure("fatal: early EOF"));
        assert!(!is_retryable_git_failure("fatal: Authentication failed for 'http://git'"));
        assert!(!is_retryable_git_failure("fatal: couldn't find remote ref missing-branch"));

        let redacted = redact_git_secrets(
            "fatal: unable to access 'http://oauth2:glpat_123456@git.gem.io/a/b.git/'",
            Some("glpat_123456"),
        );
        assert!(!redacted.contains("glpat_123456"));
        assert!(redacted.contains("oauth2:***@git.gem.io"));
    }

    #[test]
    fn remove_dir_all_force_removes_readonly_files() {
        let directory = unique_temp_dir("tasknexus_force_remove");
        let nested = directory.join("objects").join("pack");
        fs::create_dir_all(&nested).unwrap();
        let readonly_file = nested.join("sample.pack");
        fs::write(&readonly_file, "packdata").unwrap();
        let mut permissions = fs::metadata(&readonly_file).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&readonly_file, permissions).unwrap();

        remove_dir_all_force(&directory).unwrap();
        assert!(!directory.exists());
    }

    #[tokio::test]
    async fn bare_cache_supports_cold_warm_incremental_delete_isolation_and_rebuild() {
        let root = unique_temp_dir("tasknexus_bare_cache_e2e");
        let (remote_bare, work_seed, first_sha) = create_remote_fixture(&root);
        let cache = RepoCache::new(root.join(".tasknexus_repo_cache"));
        let executor = CommandExecutor::new(60);
        let base_environment = HashMap::new();
        let remote_url = remote_bare.to_str().unwrap();

        let sandbox_one = root.join("sandbox_1");
        fs::create_dir_all(&sandbox_one).unwrap();
        let target_one = sandbox_one.join("demo_repo");
        let result_one = cache
            .clone_into_workspace(
                &executor,
                &base_environment,
                remote_url,
                &target_one,
                "main",
                None,
                None::<fn(String, bool) -> std::future::Ready<()>>,
                None,
            )
            .await;
        assert_eq!(result_one.exit_code, 0, "stderr={}", result_one.stderr);
        assert_eq!(
            fs::read_to_string(target_one.join("app.txt")).unwrap(),
            "version-1"
        );
        assert_eq!(run_git_checked(&target_one, &["rev-parse", "HEAD"]), first_sha);
        assert_eq!(
            run_git_checked(&target_one, &["branch", "--show-current"]),
            "main"
        );
        assert!(!target_one
            .join(".git")
            .join("objects")
            .join("info")
            .join("alternates")
            .exists());

        remove_dir_all_force(&sandbox_one).unwrap();
        assert!(cache.bare_repo_path(remote_url).exists());

        fs::write(work_seed.join("app.txt"), "version-2").unwrap();
        run_git_checked(&work_seed, &["add", "."]);
        run_git_checked(&work_seed, &["commit", "-m", "second"]);
        let second_sha = run_git_checked(&work_seed, &["rev-parse", "HEAD"]);
        run_git_checked(&work_seed, &["push", "origin", "main"]);

        let sandbox_two = root.join("sandbox_2");
        fs::create_dir_all(&sandbox_two).unwrap();
        let target_two = sandbox_two.join("demo_repo");
        let result_two = cache
            .clone_into_workspace(
                &executor,
                &base_environment,
                remote_url,
                &target_two,
                "main",
                None,
                None::<fn(String, bool) -> std::future::Ready<()>>,
                None,
            )
            .await;
        assert_eq!(result_two.exit_code, 0, "stderr={}", result_two.stderr);
        assert_eq!(
            fs::read_to_string(target_two.join("app.txt")).unwrap(),
            "version-2"
        );
        assert_eq!(run_git_checked(&target_two, &["rev-parse", "HEAD"]), second_sha);

        let bare_path = cache.bare_repo_path(remote_url);
        fs::remove_file(bare_path.join("HEAD")).unwrap();

        let sandbox_three = root.join("sandbox_3");
        fs::create_dir_all(&sandbox_three).unwrap();
        let target_three = sandbox_three.join("demo_repo");
        let result_three = cache
            .clone_into_workspace(
                &executor,
                &base_environment,
                remote_url,
                &target_three,
                "main",
                None,
                None::<fn(String, bool) -> std::future::Ready<()>>,
                None,
            )
            .await;
        assert_eq!(result_three.exit_code, 0, "stderr={}", result_three.stderr);
        assert_eq!(
            run_git_checked(&target_three, &["rev-parse", "HEAD"]),
            second_sha
        );

        let _ = remove_dir_all_force(&root);
    }

    #[tokio::test]
    async fn bare_cache_supports_annotated_tag_commit_sha_and_concurrent_clones() {
        let root = unique_temp_dir("tasknexus_bare_cache_refs");
        let (remote_bare, work_seed, first_sha) = create_remote_fixture(&root);
        run_git_checked(&work_seed, &["tag", "-a", "v1.0.0", "-m", "release v1"]);
        run_git_checked(&work_seed, &["push", "origin", "v1.0.0"]);

        fs::write(work_seed.join("app.txt"), "version-after-tag").unwrap();
        run_git_checked(&work_seed, &["add", "."]);
        run_git_checked(&work_seed, &["commit", "-m", "after tag"]);
        let second_sha = run_git_checked(&work_seed, &["rev-parse", "HEAD"]);
        run_git_checked(&work_seed, &["push", "origin", "main"]);

        let cache = RepoCache::new(root.join(".tasknexus_repo_cache"));
        let executor = CommandExecutor::new(60);
        let base_environment = HashMap::new();
        let remote_url = remote_bare.to_str().unwrap();

        let tag_workspace = root.join("sandbox_tag");
        let sha_workspace = root.join("sandbox_sha");
        let main_workspace = root.join("sandbox_main");
        fs::create_dir_all(&tag_workspace).unwrap();
        fs::create_dir_all(&sha_workspace).unwrap();
        fs::create_dir_all(&main_workspace).unwrap();

        let tag_target = tag_workspace.join("demo_repo");
        let sha_target = sha_workspace.join("demo_repo");
        let main_target = main_workspace.join("demo_repo");

        let (tag_result, sha_result, main_result) = tokio::join!(
            cache.clone_into_workspace(
                &executor,
                &base_environment,
                remote_url,
                &tag_target,
                "v1.0.0",
                None,
                None::<fn(String, bool) -> std::future::Ready<()>>,
                None,
            ),
            cache.clone_into_workspace(
                &executor,
                &base_environment,
                remote_url,
                &sha_target,
                &first_sha,
                None,
                None::<fn(String, bool) -> std::future::Ready<()>>,
                None,
            ),
            cache.clone_into_workspace(
                &executor,
                &base_environment,
                remote_url,
                &main_target,
                "main",
                None,
                None::<fn(String, bool) -> std::future::Ready<()>>,
                None,
            ),
        );

        assert_eq!(tag_result.exit_code, 0, "stderr={}", tag_result.stderr);
        assert_eq!(sha_result.exit_code, 0, "stderr={}", sha_result.stderr);
        assert_eq!(main_result.exit_code, 0, "stderr={}", main_result.stderr);

        assert_eq!(run_git_checked(&tag_target, &["rev-parse", "HEAD"]), first_sha);
        assert_eq!(run_git_checked(&sha_target, &["rev-parse", "HEAD"]), first_sha);
        assert_eq!(
            run_git_checked(&main_target, &["rev-parse", "HEAD"]),
            second_sha
        );

        let _ = remove_dir_all_force(&root);
    }

    #[test]
    fn build_git_environment_for_repo_isolates_credential_helper_only_when_credentials_present() {
        let base_environment = HashMap::new();

        let plain_environment = build_git_environment_for_repo(
            &base_environment,
            "http://git.gem.io/fir/demo.git",
            None,
        );
        assert_eq!(
            plain_environment.get("GIT_TERMINAL_PROMPT").map(String::as_str),
            Some("0")
        );
        assert!(!plain_environment.contains_key("GIT_CONFIG_COUNT"));
        assert!(!plain_environment.contains_key("GCM_INTERACTIVE"));

        let token_environment = build_git_environment_for_repo(
            &base_environment,
            "http://git.gem.io/fir/demo.git",
            Some("token-value"),
        );
        assert_eq!(
            token_environment.get("GIT_CONFIG_COUNT").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            token_environment.get("GIT_CONFIG_KEY_0").map(String::as_str),
            Some("credential.helper")
        );
        assert_eq!(
            token_environment.get("GIT_CONFIG_VALUE_0").map(String::as_str),
            Some("")
        );
        assert_eq!(
            token_environment.get("GCM_INTERACTIVE").map(String::as_str),
            Some("never")
        );

        let embedded_environment = build_git_environment_for_repo(
            &base_environment,
            "http://oauth2:inline-secret@git.gem.io/fir/demo.git",
            None,
        );
        assert_eq!(
            embedded_environment.get("GIT_CONFIG_COUNT").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            embedded_environment.get("GIT_CONFIG_KEY_0").map(String::as_str),
            Some("credential.helper")
        );
        assert_eq!(
            embedded_environment.get("GIT_CONFIG_VALUE_0").map(String::as_str),
            Some("")
        );

        let mut existing_config = HashMap::new();
        existing_config.insert("GIT_CONFIG_COUNT".to_string(), "1".to_string());
        existing_config.insert("GIT_CONFIG_KEY_0".to_string(), "http.sslVerify".to_string());
        existing_config.insert("GIT_CONFIG_VALUE_0".to_string(), "false".to_string());
        let appended_environment = build_git_environment_for_repo(
            &existing_config,
            "https://git.gem.io/fir/demo.git",
            Some("token-value"),
        );
        assert_eq!(
            appended_environment.get("GIT_CONFIG_COUNT").map(String::as_str),
            Some("2")
        );
        assert_eq!(
            appended_environment.get("GIT_CONFIG_KEY_0").map(String::as_str),
            Some("http.sslVerify")
        );
        assert_eq!(
            appended_environment.get("GIT_CONFIG_KEY_1").map(String::as_str),
            Some("credential.helper")
        );
        assert_eq!(
            appended_environment.get("GIT_CONFIG_VALUE_1").map(String::as_str),
            Some("")
        );
    }

    #[tokio::test]
    async fn isolated_git_environment_resets_credential_helper_in_subprocess() {
        let executor = CommandExecutor::new(30);
        let environment = build_git_environment_for_repo(
            &HashMap::new(),
            "http://git.gem.io/fir/demo.git",
            Some("token-value"),
        );
        let arguments = vec![
            "config".to_string(),
            "--get-all".to_string(),
            "credential.helper".to_string(),
        ];
        let result = executor
            .execute_program(
                "git",
                &arguments,
                "git config --get-all credential.helper",
                None,
                Some(&environment),
                Some(15),
                None::<fn(String, bool) -> std::future::Ready<()>>,
                None,
            )
            .await;
        assert_eq!(result.exit_code, 0, "stderr={}", result.stderr);
        assert_eq!(result.stdout.lines().last(), Some(""));
    }
}
