use crate::error::{AgentError, Result};
use crate::persisted_state::{set_owner_only_permissions, verify_ed25519};
use crate::self_update::ensure_executable;
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Cursor;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};
use tar::Archive;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModuleConfigFile {
    pub path: String,
    pub content: String,
    #[serde(default = "default_file_mode")]
    pub mode: String,
    #[serde(default)]
    pub secret: bool,
}

fn default_file_mode() -> String {
    "0600".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesiredModule {
    pub id: String,
    pub kind: String,
    pub version: String,
    pub os: String,
    pub arch: String,
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
    pub artifact_signature: String,
    pub download_path: String,
    #[serde(default)]
    pub bins: BTreeMap<String, String>,
    #[serde(default)]
    pub entry: Vec<String>,
    #[serde(default)]
    pub check: Vec<String>,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub config_files: Vec<ModuleConfigFile>,
    #[serde(default)]
    pub config_digest: String,
    #[serde(default)]
    pub module_token: String,
    #[serde(default)]
    pub health_probe: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesiredPayload {
    pub agent_id: i64,
    pub digest: String,
    pub modules: Vec<DesiredModule>,
}

pub fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(&mut output, "{:02x}", byte);
    }
    output
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    bytes_to_hex(&hasher.finalize())
}

pub fn verify_and_parse_desired(
    public_key_b64: &str,
    expected_agent_id: i64,
    payload: &str,
    signature_b64: &str,
) -> Result<DesiredPayload> {
    verify_ed25519(public_key_b64, payload.as_bytes(), signature_b64)?;
    let parsed: DesiredPayload = serde_json::from_str(payload)?;
    if parsed.agent_id != expected_agent_id {
        return Err(AgentError::Execution(format!(
            "期望状态目标 Agent（{}）与本机（{}）不匹配",
            parsed.agent_id, expected_agent_id
        )));
    }
    Ok(parsed)
}

pub fn verify_artifact_bytes(
    public_key_b64: &str,
    module: &DesiredModule,
    archive_bytes: &[u8],
) -> Result<()> {
    let actual_sha = sha256_hex(archive_bytes);
    if actual_sha != module.sha256.trim().to_lowercase() {
        return Err(AgentError::Execution(format!(
            "模块 {}@{} SHA256 校验失败",
            module.id, module.version
        )));
    }
    let signing_message = format!(
        "{}|{}|{}|{}|{}",
        module.id, module.version, module.os, module.arch, actual_sha
    );
    verify_ed25519(public_key_b64, signing_message.as_bytes(), &module.artifact_signature)
        .map_err(|_| {
            AgentError::Execution(format!("模块 {}@{} 制品签名校验失败", module.id, module.version))
        })
}

pub fn is_safe_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 128
        && segment
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '+'))
        && segment != "."
        && segment != ".."
}

fn validate_relative_path(raw: &str) -> Result<PathBuf> {
    let path = Path::new(raw);
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => clean.push(part),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(AgentError::Execution(format!("非法相对路径: {}", raw)));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(AgentError::Execution("相对路径不能为空".to_string()));
    }
    Ok(clean)
}

pub fn extract_tar_gz_safely(archive_bytes: &[u8], destination: &Path) -> Result<()> {
    fs::create_dir_all(destination)?;
    let decoder = GzDecoder::new(Cursor::new(archive_bytes));
    let mut archive = Archive::new(decoder);
    let entries = archive
        .entries()
        .map_err(|error| AgentError::Execution(format!("读取模块压缩包失败: {}", error)))?;
    for entry_result in entries {
        let mut entry = entry_result
            .map_err(|error| AgentError::Execution(format!("读取压缩包条目失败: {}", error)))?;
        let entry_path = entry
            .path()
            .map_err(|error| AgentError::Execution(format!("解析条目路径失败: {}", error)))?;
        let entry_path_str = entry_path.to_string_lossy().into_owned();
        if entry_path_str == "." || entry_path_str == "./" {
            continue;
        }
        let relative = validate_relative_path(&entry_path_str)?;
        let target = destination.join(&relative);
        let entry_type = entry.header().entry_type();
        if entry_type.is_symlink() || entry_type.is_hard_link() {
            if let Ok(Some(link_name)) = entry.link_name() {
                let link_str = link_name.to_string_lossy().into_owned();
                validate_relative_path(&link_str)?;
            } else {
                return Err(AgentError::Execution(format!("压缩包包含无效链接: {}", entry_path_str)));
            }
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        if entry_type.is_dir() {
            fs::create_dir_all(&target)?;
        } else {
            entry
                .unpack(&target)
                .map_err(|error| AgentError::Execution(format!("解压 '{}' 失败: {}", entry_path_str, error)))?;
        }
    }
    Ok(())
}

pub fn atomic_install_archive(
    modules_root: &Path,
    module_id: &str,
    version: &str,
    archive_bytes: &[u8],
) -> Result<PathBuf> {
    if !is_safe_segment(module_id) || !is_safe_segment(version) {
        return Err(AgentError::Execution(format!(
            "非法的模块标识或版本: {}@{}",
            module_id, version
        )));
    }
    let module_root = modules_root.join(module_id);
    let versions_dir = module_root.join("versions");
    fs::create_dir_all(&versions_dir)?;
    let target_dir = versions_dir.join(version);
    if target_dir.join("module.json").is_file() {
        return Ok(target_dir);
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let staging_dir = versions_dir.join(format!(".staging-{}-{}", version, stamp));
    if let Err(error) = extract_tar_gz_safely(archive_bytes, &staging_dir) {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(error);
    }
    if !staging_dir.join("module.json").is_file() {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(AgentError::Execution(format!("模块 {}@{} 缺少 module.json", module_id, version)));
    }
    let backup_dir = versions_dir.join(format!(".backup-{}-{}", version, stamp));
    let had_target = target_dir.exists();
    if had_target {
        if let Err(error) = fs::rename(&target_dir, &backup_dir) {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(AgentError::Execution(format!("备份旧版本目录失败: {}", error)));
        }
    }
    if let Err(error) = fs::rename(&staging_dir, &target_dir) {
        if had_target {
            let _ = fs::rename(&backup_dir, &target_dir);
        }
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(AgentError::Execution(format!("切换到新版本目录失败: {}", error)));
    }
    if had_target {
        let _ = fs::remove_dir_all(&backup_dir);
    }
    Ok(target_dir)
}

pub fn write_current_version(modules_root: &Path, module_id: &str, version: &str) -> Result<()> {
    let module_root = modules_root.join(module_id);
    fs::create_dir_all(&module_root)?;
    let temp = module_root.join("current.txt.tmp");
    let target = module_root.join("current.txt");
    fs::write(&temp, format!("{}\n", version))?;
    fs::rename(&temp, &target)?;
    Ok(())
}

pub fn render_template(raw: &str, vars: &BTreeMap<String, String>) -> String {
    let mut rendered = raw.to_string();
    for (key, value) in vars {
        rendered = rendered.replace(&format!("{{{{{}}}}}", key), value);
    }
    rendered
}

pub fn write_module_configs(
    modules_root: &Path,
    module: &DesiredModule,
    vars: &BTreeMap<String, String>,
) -> Result<(PathBuf, PathBuf)> {
    let module_root = modules_root.join(&module.id);
    let config_dir = module_root.join("config");
    let data_dir = module_root.join("data");
    fs::create_dir_all(&config_dir)?;
    fs::create_dir_all(&data_dir)?;
    for file in &module.config_files {
        let rel = validate_relative_path(&file.path)?;
        let target = config_dir.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let rendered = render_template(&file.content, vars);
        let temp = target.with_extension("tmp");
        fs::write(&temp, rendered)?;
        if file.secret || file.mode == "0600" {
            set_owner_only_permissions(&temp)?;
        }
        fs::rename(&temp, &target)?;
    }
    if !module.module_token.is_empty() {
        let token_path = module_root.join("token");
        let temp = module_root.join("token.tmp");
        fs::write(&temp, &module.module_token)?;
        set_owner_only_permissions(&temp)?;
        fs::rename(&temp, &token_path)?;
    }
    Ok((config_dir, data_dir))
}

pub fn resolve_bin_target(version_dir: &Path, relative_target: &str) -> Result<PathBuf> {
    let rel = validate_relative_path(relative_target)?;
    let full = version_dir.join(&rel);
    #[cfg(windows)]
    {
        if !full.is_file() {
            for ext in ["cmd", "exe", "bat"] {
                let with_ext = PathBuf::from(format!("{}.{}", full.to_string_lossy(), ext));
                if with_ext.is_file() {
                    return Ok(with_ext);
                }
            }
        }
    }
    if full.is_file() {
        let _ = ensure_executable(&full);
    }
    Ok(full)
}

pub fn run_module_check(modules_bin: &Path, check_argv: &[String]) -> Result<String> {
    if check_argv.is_empty() {
        return Ok(String::new());
    }
    let sep = if cfg!(windows) { ";" } else { ":" };
    let current_path = std::env::var("PATH").unwrap_or_default();
    let effective_path = if current_path.is_empty() {
        modules_bin.to_string_lossy().into_owned()
    } else {
        format!("{}{}{}", modules_bin.to_string_lossy(), sep, current_path)
    };
    let program = &check_argv[0];
    let mut resolved = program.clone();
    let candidate = modules_bin.join(if cfg!(windows) {
        format!("{}.cmd", program)
    } else {
        program.clone()
    });
    if candidate.is_file() {
        resolved = candidate.to_string_lossy().into_owned();
    }
    let output = if cfg!(windows) && resolved.to_lowercase().ends_with(".cmd") {
        Command::new("cmd")
            .arg("/c")
            .arg(&resolved)
            .args(&check_argv[1..])
            .env("PATH", &effective_path)
            .output()
    } else {
        Command::new(&resolved)
            .args(&check_argv[1..])
            .env("PATH", &effective_path)
            .output()
    }
    .map_err(|error| AgentError::Execution(format!("执行模块检查命令 '{}' 失败: {}", program, error)))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(AgentError::Execution(format!(
            "模块检查失败（退出码 {:?}）: {}",
            output.status.code(),
            stderr
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub async fn download_artifact(
    http_client: &reqwest::Client,
    base_url: &str,
    credential: &str,
    download_path: &str,
) -> Result<Vec<u8>> {
    let url = format!("{}{}", base_url.trim_end_matches('/'), download_path);
    let response = http_client
        .get(&url)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {}", credential))
        .send()
        .await
        .map_err(|error| AgentError::Connection(format!("下载模块制品 '{}' 失败: {}", url, error)))?;
    let status = response.status();
    if !status.is_success() {
        return Err(AgentError::Connection(format!(
            "下载模块制品 '{}' 失败（HTTP {}）",
            url, status
        )));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|error| AgentError::Connection(format!("读取模块制品响应失败: {}", error)))?;
    Ok(bytes.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
    use ed25519_dalek::{Signer, SigningKey};
    use flate2::write::GzEncoder;
    use flate2::Compression;

    fn make_archive(manifest: &str, file_name: &str, content: &[u8]) -> Vec<u8> {
        let encoder = GzEncoder::new(Vec::new(), Compression::default());
        let mut builder = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        header.set_size(manifest.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, "module.json", manifest.as_bytes()).unwrap();

        let mut f_header = tar::Header::new_gnu();
        f_header.set_size(content.len() as u64);
        f_header.set_mode(0o755);
        f_header.set_cksum();
        builder.append_data(&mut f_header, file_name, content).unwrap();

        builder.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn rejects_tampered_artifact_and_installs_valid() {
        let signing_key = SigningKey::from_bytes(&[7u8; 32]);
        let public_key_b64 = BASE64.encode(signing_key.verifying_key().to_bytes());
        let archive = make_archive(r#"{"kind":"tool"}"#, "bin/demo", b"ok");
        let digest = sha256_hex(&archive);
        let sig_msg = format!("ai.demo|1.0.0|linux|x64|{}", digest);
        let sig_b64 = BASE64.encode(signing_key.sign(sig_msg.as_bytes()).to_bytes());

        let module = DesiredModule {
            id: "ai.demo".to_string(),
            kind: "tool".to_string(),
            version: "1.0.0".to_string(),
            os: "linux".to_string(),
            arch: "x64".to_string(),
            sha256: digest,
            size: archive.len() as u64,
            artifact_signature: sig_b64,
            download_path: "/api/client-agents/modules/artifacts/1/download/".to_string(),
            bins: BTreeMap::new(),
            entry: Vec::new(),
            check: Vec::new(),
            requires: Vec::new(),
            config_files: Vec::new(),
            config_digest: String::new(),
            module_token: String::new(),
            health_probe: None,
        };

        assert!(verify_artifact_bytes(&public_key_b64, &module, &archive).is_ok());

        let mut tampered = archive.clone();
        tampered[0] ^= 0xff;
        assert!(verify_artifact_bytes(&public_key_b64, &module, &tampered).is_err());

        let mut bad_sig_module = module.clone();
        bad_sig_module.artifact_signature = BASE64.encode([0u8; 64]);
        assert!(verify_artifact_bytes(&public_key_b64, &bad_sig_module, &archive).is_err());

        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("tn-install-test-{}", stamp));
        let installed = atomic_install_archive(&root, "ai.demo", "1.0.0", &archive).unwrap();
        assert!(installed.join("bin").join("demo").is_file());

        let missing_manifest = {
            let encoder = GzEncoder::new(Vec::new(), Compression::default());
            let mut builder = tar::Builder::new(encoder);
            let mut header = tar::Header::new_gnu();
            header.set_size(2);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, "bin/x", b"no".as_slice()).unwrap();
            builder.into_inner().unwrap().finish().unwrap()
        };
        assert!(atomic_install_archive(&root, "ai.demo", "2.0.0", &missing_manifest).is_err());
        assert!(!root.join("ai.demo").join("versions").join("2.0.0").exists());
        assert!(installed.join("bin").join("demo").is_file());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_wrong_agent_or_bad_desired_signature() {
        let signing_key = SigningKey::from_bytes(&[9u8; 32]);
        let public_key_b64 = BASE64.encode(signing_key.verifying_key().to_bytes());
        let payload = r#"{"agent_id":5,"digest":"abc","modules":[]}"#;
        let sig_b64 = BASE64.encode(signing_key.sign(payload.as_bytes()).to_bytes());
        assert!(verify_and_parse_desired(&public_key_b64, 5, payload, &sig_b64).is_ok());
        assert!(verify_and_parse_desired(&public_key_b64, 6, payload, &sig_b64).is_err());
        assert!(verify_and_parse_desired(&public_key_b64, 5, &format!("{} ", payload), &sig_b64).is_err());
    }
}
