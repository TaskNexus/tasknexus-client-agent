use crate::error::{AgentError, Result};
use std::path::Path;
use tracing::{info, warn};

pub struct SelfUpdateResult {
    pub target_version: String,
}

pub fn apply_verified_binary(binary_path: &Path, target_version: &str) -> Result<SelfUpdateResult> {
    if !binary_path.is_file() {
        return Err(AgentError::Execution(format!(
            "待替换的可执行文件不存在: {}",
            binary_path.display()
        )));
    }
    ensure_executable(binary_path)?;
    replace_current_binary(binary_path)?;
    Ok(SelfUpdateResult {
        target_version: target_version.to_string(),
    })
}

pub fn cleanup_previous_update() {
    if let Ok(current_exe) = std::env::current_exe() {
        let file_name = current_exe
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        if file_name.is_empty() {
            return;
        }
        if let Some(parent) = current_exe.parent() {
            let backup_path = parent.join(format!("{}.bak", file_name));
            if backup_path.exists() {
                match std::fs::remove_file(&backup_path) {
                    Ok(_) => info!("已清理上次更新备份: {:?}", backup_path),
                    Err(error) => warn!("清理更新备份 {:?} 失败: {}", backup_path, error),
                }
            }
        }
    }
}

fn replace_current_binary(new_binary: &Path) -> Result<()> {
    let current_exe = std::env::current_exe()
        .map_err(|error| AgentError::Execution(format!("无法获取当前可执行文件路径: {}", error)))?;
    let parent = current_exe
        .parent()
        .ok_or_else(|| AgentError::Execution("当前可执行文件缺少父目录".to_string()))?;
    let file_name = current_exe
        .file_name()
        .ok_or_else(|| AgentError::Execution("当前可执行文件缺少文件名".to_string()))?
        .to_string_lossy()
        .to_string();

    let staged = parent.join(format!("{}.new", file_name));
    let backup = parent.join(format!("{}.bak", file_name));

    let _ = std::fs::remove_file(&staged);
    let _ = std::fs::remove_file(&backup);

    std::fs::copy(new_binary, &staged).map_err(|error| {
        AgentError::Execution(format!("复制新版本到暂存路径 '{}' 失败: {}", staged.display(), error))
    })?;
    ensure_executable(&staged)?;

    std::fs::rename(&current_exe, &backup).map_err(|error| {
        let _ = std::fs::remove_file(&staged);
        AgentError::Execution(format!("备份当前可执行文件到 '{}' 失败: {}", backup.display(), error))
    })?;

    if let Err(error) = std::fs::rename(&staged, &current_exe) {
        let _ = std::fs::rename(&backup, &current_exe);
        return Err(AgentError::Execution(format!(
            "替换当前可执行文件 '{}' 失败: {}",
            current_exe.display(),
            error
        )));
    }

    info!("可执行文件替换成功: {:?}", current_exe);
    Ok(())
}

pub fn ensure_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(path)?.permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions)?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
