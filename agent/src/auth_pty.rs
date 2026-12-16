use crate::client::ClientMessage;
use crate::config::user_home_dir;
use crate::error::{AgentError, Result};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::{mpsc, RwLock};
use tracing::warn;

struct ActiveAuthSession {
    writer: Arc<StdMutex<Box<dyn Write + Send>>>,
    killer: Arc<StdMutex<Box<dyn portable_pty::ChildKiller + Send + Sync>>>,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Clone)]
pub struct AuthPtyManager {
    sessions: Arc<RwLock<HashMap<String, ActiveAuthSession>>>,
    modules_bin: PathBuf,
    outbound: mpsc::UnboundedSender<ClientMessage>,
}

impl AuthPtyManager {
    pub fn new(modules_bin: PathBuf, outbound: mpsc::UnboundedSender<ClientMessage>) -> Self {
        Self {
            sessions: Arc::new(RwLock::new(HashMap::new())),
            modules_bin,
            outbound,
        }
    }

    pub async fn start(
        &self,
        session_id: String,
        argv: Vec<String>,
        home: String,
        env: HashMap<String, String>,
        timeout_seconds: u64,
    ) {
        if let Err(error) = self
            .start_inner(session_id.clone(), argv, home, env, timeout_seconds)
            .await
        {
            let _ = self.outbound.send(ClientMessage::AuthSessionExit {
                session_id,
                return_code: None,
                status: "failed".to_string(),
                error: error.to_string(),
            });
        }
    }

    async fn start_inner(
        &self,
        session_id: String,
        argv: Vec<String>,
        home: String,
        env: HashMap<String, String>,
        timeout_seconds: u64,
    ) -> Result<()> {
        if argv.is_empty() {
            return Err(AgentError::Execution("登录命令不能为空".to_string()));
        }
        let resolved_home = resolve_auth_home(&home)?;
        std::fs::create_dir_all(&resolved_home)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&resolved_home)?.permissions();
            perms.set_mode(0o700);
            std::fs::set_permissions(&resolved_home, perms)?;
        }

        let effective_path = build_path_with_modules(&self.modules_bin);
        let executable = resolve_executable(&argv[0], &effective_path)?;
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 36,
                cols: 120,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| AgentError::Execution(format!("创建 PTY 失败: {}", error)))?;

        let mut command = if cfg!(windows)
            && executable
                .to_lowercase()
                .ends_with(".cmd")
        {
            let mut builder = CommandBuilder::new("cmd");
            builder.arg("/c");
            builder.arg(&executable);
            for arg in &argv[1..] {
                builder.arg(arg);
            }
            builder
        } else {
            let mut builder = CommandBuilder::new(&executable);
            for arg in &argv[1..] {
                builder.arg(arg);
            }
            builder
        };
        command.cwd(&resolved_home);
        command.env("PATH", &effective_path);
        command.env("HOME", &resolved_home);
        #[cfg(windows)]
        command.env("USERPROFILE", &resolved_home);
        command.env("TERM", "xterm-256color");
        command.env("NO_BROWSER", "true");
        command.env("NO_OPEN_BROWSER", "1");
        command.env("BROWSER", "");
        for (key, value) in env {
            if key != "BROWSER" && key != "HOME" && key != "PATH" {
                command.env(key, value);
            }
        }

        let mut child = pair
            .slave
            .spawn_command(command)
            .map_err(|error| AgentError::Execution(format!("启动登录进程失败: {}", error)))?;
        drop(pair.slave);

        let killer = Arc::new(StdMutex::new(child.clone_killer()));
        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|error| AgentError::Execution(format!("获取 PTY 输出失败: {}", error)))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|error| AgentError::Execution(format!("获取 PTY 输入失败: {}", error)))?;
        let writer = Arc::new(StdMutex::new(writer));
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let timed_out = Arc::new(std::sync::atomic::AtomicBool::new(false));

        self.sessions.write().await.insert(
            session_id.clone(),
            ActiveAuthSession {
                writer,
                killer: killer.clone(),
                cancelled: cancelled.clone(),
            },
        );

        let timeout_killer = killer.clone();
        let timeout_flag = timed_out.clone();
        let timeout_sessions = self.sessions.clone();
        let timeout_id = session_id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(timeout_seconds.max(30))).await;
            if timeout_sessions.read().await.contains_key(&timeout_id) {
                timeout_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                if let Ok(mut guard) = timeout_killer.lock() {
                    let _ = guard.kill();
                }
            }
        });

        let read_outbound = self.outbound.clone();
        let read_id = session_id.clone();
        std::thread::spawn(move || {
            let mut reader = reader;
            let mut buffer = [0u8; 4096];
            let mut offset: usize = 0;
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => {
                        let chunk = String::from_utf8_lossy(&buffer[..count]).into_owned();
                        let chunk_len = chunk.chars().count();
                        let _ = read_outbound.send(ClientMessage::AuthSessionOutput {
                            session_id: read_id.clone(),
                            offset,
                            chunk,
                        });
                        offset += chunk_len;
                    }
                    Err(_) => break,
                }
            }
        });

        let wait_sessions = self.sessions.clone();
        let wait_outbound = self.outbound.clone();
        let wait_id = session_id.clone();
        let handle = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            let _master = pair.master;
            let exit_result = child.wait();
            handle.block_on(async {
                wait_sessions.write().await.remove(&wait_id);
            });
            let is_cancelled = cancelled.load(std::sync::atomic::Ordering::SeqCst);
            let is_timed_out = timed_out.load(std::sync::atomic::Ordering::SeqCst);
            let (return_code, status, error) = match exit_result {
                Ok(exit_status) => {
                    let code = exit_status.exit_code() as i32;
                    let status = if is_cancelled {
                        "cancelled"
                    } else if is_timed_out {
                        "timeout"
                    } else if exit_status.success() {
                        "succeeded"
                    } else {
                        "failed"
                    };
                    (Some(code), status.to_string(), String::new())
                }
                Err(error) => (None, "failed".to_string(), error.to_string()),
            };
            let _ = wait_outbound.send(ClientMessage::AuthSessionExit {
                session_id: wait_id,
                return_code,
                status,
                error,
            });
        });

        Ok(())
    }

    pub async fn send_input(&self, session_id: &str, data: &str) {
        let writer = self
            .sessions
            .read()
            .await
            .get(session_id)
            .map(|session| session.writer.clone());
        let Some(writer) = writer else {
            return;
        };
        if let Ok(mut guard) = writer.lock() {
            if let Err(error) = guard.write_all(data.as_bytes()).and_then(|_| guard.flush()) {
                warn!("写入登录会话 {} 输入失败: {}", session_id, error);
            }
        };
    }

    pub async fn cancel(&self, session_id: &str) {
        let session = self.sessions.write().await.remove(session_id);
        let Some(session) = session else {
            return;
        };
        session
            .cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut guard) = session.killer.lock() {
            let _ = guard.kill();
        };
    }
}

fn resolve_auth_home(raw_home: &str) -> Result<PathBuf> {
    let prefix = "~/.tasknexus/ai-auth/";
    let segment = raw_home
        .strip_prefix(prefix)
        .ok_or_else(|| AgentError::Execution(format!("非法的登录目录: {}", raw_home)))?;
    if segment.is_empty()
        || segment.len() > 64
        || !segment
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
        || segment == "."
        || segment == ".."
    {
        return Err(AgentError::Execution(format!("非法的厂商目录名: {}", segment)));
    }
    Ok(user_home_dir()
        .join(".tasknexus")
        .join("ai-auth")
        .join(segment))
}

fn build_path_with_modules(modules_bin: &Path) -> String {
    let sep = if cfg!(windows) { ";" } else { ":" };
    let current = std::env::var("PATH").unwrap_or_default();
    if current.is_empty() {
        modules_bin.to_string_lossy().into_owned()
    } else {
        format!("{}{}{}", modules_bin.to_string_lossy(), sep, current)
    }
}

fn resolve_executable(token: &str, path_env: &str) -> Result<String> {
    let candidate = Path::new(token);
    if candidate.is_absolute() && candidate.is_file() {
        return Ok(token.to_string());
    }
    for dir in std::env::split_paths(path_env) {
        let direct = dir.join(token);
        if direct.is_file() {
            return Ok(direct.to_string_lossy().into_owned());
        }
        #[cfg(windows)]
        {
            for ext in ["cmd", "exe", "bat"] {
                let with_ext = dir.join(format!("{}.{}", token, ext));
                if with_ext.is_file() {
                    return Ok(with_ext.to_string_lossy().into_owned());
                }
            }
        }
    }
    Err(AgentError::Execution(format!("未找到可执行文件: {}", token)))
}
