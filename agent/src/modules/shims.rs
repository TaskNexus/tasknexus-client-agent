use crate::error::{AgentError, Result};
#[cfg(not(windows))]
use crate::self_update::ensure_executable;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

pub fn rebuild_shims(modules_root: &Path, active_bins: &BTreeMap<String, PathBuf>) -> Result<()> {
    let bin_dir = modules_root.join("bin");
    fs::create_dir_all(&bin_dir)?;
    let bin_dir_str = bin_dir.to_string_lossy().into_owned();
    let mut expected_files: HashSet<String> = HashSet::new();

    for (name, target) in active_bins {
        if !is_safe_bin_name(name) {
            return Err(AgentError::Execution(format!("非法的命令名: {}", name)));
        }
        let target_str = target.to_string_lossy().into_owned();
        #[cfg(windows)]
        {
            let file_name = format!("{}.cmd", name);
            let shim_path = bin_dir.join(&file_name);
            let content = if target_str.to_lowercase().ends_with(".cmd")
                || target_str.to_lowercase().ends_with(".bat")
            {
                format!(
                    "@echo off\r\nset \"PATH={};%PATH%\"\r\ncall \"{}\" %*\r\n",
                    bin_dir_str, target_str
                )
            } else {
                format!(
                    "@echo off\r\nset \"PATH={};%PATH%\"\r\n\"{}\" %*\r\n",
                    bin_dir_str, target_str
                )
            };
            fs::write(&shim_path, content)?;
            expected_files.insert(file_name);
        }
        #[cfg(not(windows))]
        {
            let shim_path = bin_dir.join(name);
            let escaped_bin = bin_dir_str.replace('\'', "'\\''");
            let escaped_target = target_str.replace('\'', "'\\''");
            let content = format!(
                "#!/bin/sh\nexport PATH='{}':\"$PATH\"\nexec '{}' \"$@\"\n",
                escaped_bin, escaped_target
            );
            fs::write(&shim_path, content)?;
            ensure_executable(&shim_path)?;
            expected_files.insert(name.clone());
        }
    }

    for entry in fs::read_dir(&bin_dir)? {
        let entry = entry?;
        let file_name = entry.file_name().to_string_lossy().into_owned();
        if !expected_files.contains(&file_name) {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(())
}

fn is_safe_bin_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
        && name != "."
        && name != ".."
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn generates_and_executes_shim_and_removes_stale() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("tn-shim-test-{}", stamp));
        fs::create_dir_all(&root).unwrap();

        #[cfg(windows)]
        let target = {
            let script = root.join("hello.cmd");
            fs::write(&script, "@echo off\r\necho hello-%1\r\n").unwrap();
            script
        };
        #[cfg(not(windows))]
        let target = {
            let script = root.join("hello.sh");
            fs::write(&script, "#!/bin/sh\necho hello-$1\n").unwrap();
            ensure_executable(&script).unwrap();
            script
        };

        let mut bins = BTreeMap::new();
        bins.insert("demo-tool".to_string(), target);
        rebuild_shims(&root, &bins).unwrap();

        #[cfg(windows)]
        let output = Command::new("cmd")
            .args(["/c", root.join("bin").join("demo-tool.cmd").to_str().unwrap(), "world"])
            .output()
            .unwrap();
        #[cfg(not(windows))]
        let output = Command::new(root.join("bin").join("demo-tool"))
            .arg("world")
            .output()
            .unwrap();

        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "hello-world");

        rebuild_shims(&root, &BTreeMap::new()).unwrap();
        assert_eq!(fs::read_dir(root.join("bin")).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&root);
    }
}
