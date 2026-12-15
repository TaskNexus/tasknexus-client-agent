use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

const MAX_READ_LINES: usize = 400;
const MAX_READ_BYTES: usize = 128 * 1024;
const MAX_GREP_MATCHES: usize = 100;
const MAX_GREP_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_GREP_LINE_CHARS: usize = 400;
const MAX_LIST_ENTRIES: usize = 500;
const MAX_GLOB_RESULTS: usize = 500;
const BINARY_PROBE_BYTES: usize = 8192;
const MAX_REGEX_STEPS: usize = 20_000;

const DENIED_DIR_NAMES: &[&str] = &[
    ".git",
    "publish",
    "usersettings",
    "library",
    "temp",
    "obj",
    "builds",
];

const DENIED_EXTENSIONS: &[&str] = &["keystore", "jks", "p12", "pem"];

const DEFAULT_GIT_SUBREPOS: &[&str] = &[
    "",
    "main",
    "main/Assets/scripts",
    "main/Assets/engine",
    "main/Assets/framework",
    "main/Assets/config",
];

pub fn execute_workspace_mcp_tool(
    workspaces_path: &Path,
    workspace_name: &str,
    tool: &str,
    arguments: &Value,
) -> Result<Value, String> {
    let workspace_root = resolve_workspace_root(workspaces_path, workspace_name)?;
    let args = arguments.as_object();
    match tool {
        "workspace_list_dir" => tool_list_dir(&workspace_root, args),
        "workspace_glob" => tool_glob(&workspace_root, args),
        "workspace_grep" => tool_grep(&workspace_root, args),
        "workspace_read_file" => tool_read_file(&workspace_root, args),
        "workspace_git_info" => tool_git_info(&workspace_root, args),
        _ => Err(format!("不支持的工作区工具：{}", tool)),
    }
}

fn resolve_workspace_root(workspaces_path: &Path, workspace_name: &str) -> Result<PathBuf, String> {
    let trimmed = workspace_name.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
    {
        return Err(format!("无效的工作区名称：{}", workspace_name));
    }
    let joined = workspaces_path.join(trimmed);
    let canonical = fs::canonicalize(&joined)
        .map_err(|_| format!("工作区目录不存在：{}", trimmed))?;
    if !canonical.is_dir() {
        return Err(format!("工作区路径不是目录：{}", trimmed));
    }
    Ok(canonical)
}

fn normalize_relative_display(workspace_root: &Path, target: &Path) -> Result<String, String> {
    let relative = target
        .strip_prefix(workspace_root)
        .map_err(|_| "禁止访问工作区外路径".to_string())?;
    let parts: Vec<String> = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    Ok(parts.join("/"))
}

fn is_sensitive_relative_path(relative: &Path) -> bool {
    let components: Vec<String> = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    for part in &components {
        if DENIED_DIR_NAMES.contains(&part.as_str()) {
            return true;
        }
        if part == ".env" || part.starts_with(".env.") {
            return true;
        }
        if let Some((_, ext)) = part.rsplit_once('.') {
            if DENIED_EXTENSIONS.contains(&ext) {
                return true;
            }
        }
    }
    false
}

fn is_sensitive_absolute_path(workspace_root: &Path, canonical: &Path) -> bool {
    match canonical.strip_prefix(workspace_root) {
        Ok(relative) => is_sensitive_relative_path(relative),
        Err(_) => true,
    }
}

fn resolve_safe_path(workspace_root: &Path, raw_relative: &str) -> Result<PathBuf, String> {
    let cleaned = raw_relative.trim().replace('\\', "/");
    let trimmed = cleaned.trim_start_matches("./");
    if trimmed.is_empty() || trimmed == "." {
        return Ok(workspace_root.to_path_buf());
    }
    let candidate_rel = Path::new(trimmed);
    if candidate_rel.is_absolute() || trimmed.starts_with('/') {
        return Err(format!("禁止使用绝对路径：{}", raw_relative));
    }
    for component in candidate_rel.components() {
        match component {
            Component::ParentDir | Component::Prefix(_) | Component::RootDir => {
                return Err(format!("禁止访问工作区外路径：{}", raw_relative));
            }
            _ => {}
        }
    }
    if is_sensitive_relative_path(candidate_rel) {
        return Err(format!("禁止访问敏感路径：{}", trimmed));
    }
    let joined = workspace_root.join(candidate_rel);
    let canonical = fs::canonicalize(&joined)
        .map_err(|_| format!("路径不存在：{}", trimmed))?;
    if !canonical.starts_with(workspace_root) {
        return Err(format!("禁止访问工作区外路径：{}", trimmed));
    }
    if is_sensitive_absolute_path(workspace_root, &canonical) {
        return Err(format!("禁止访问敏感路径：{}", trimmed));
    }
    Ok(canonical)
}

fn is_binary_file(path: &Path) -> Result<bool, String> {
    let mut file = File::open(path).map_err(|err| format!("读取文件失败：{}", err))?;
    let mut buffer = [0u8; BINARY_PROBE_BYTES];
    let bytes_read = file
        .read(&mut buffer)
        .map_err(|err| format!("读取文件失败：{}", err))?;
    Ok(buffer[..bytes_read].contains(&0))
}

fn get_string_arg(args: Option<&serde_json::Map<String, Value>>, key: &str) -> String {
    args.and_then(|map| map.get(key))
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string()
}

fn get_usize_arg(
    args: Option<&serde_json::Map<String, Value>>,
    key: &str,
    default_value: usize,
) -> usize {
    args.and_then(|map| map.get(key))
        .and_then(|value| value.as_u64())
        .map(|value| value as usize)
        .unwrap_or(default_value)
}

fn get_bool_arg(
    args: Option<&serde_json::Map<String, Value>>,
    key: &str,
    default_value: bool,
) -> bool {
    args.and_then(|map| map.get(key))
        .and_then(|value| value.as_bool())
        .unwrap_or(default_value)
}

fn tool_list_dir(
    workspace_root: &Path,
    args: Option<&serde_json::Map<String, Value>>,
) -> Result<Value, String> {
    let raw_path = get_string_arg(args, "path");
    let max_entries = get_usize_arg(args, "max_entries", 200).clamp(1, MAX_LIST_ENTRIES);
    let target_dir = resolve_safe_path(workspace_root, &raw_path)?;
    if !target_dir.is_dir() {
        return Err(format!("目标路径不是目录：{}", raw_path));
    }
    let read_dir = fs::read_dir(&target_dir)
        .map_err(|err| format!("读取目录失败：{}", err))?;
    let mut items: Vec<(bool, String, String, u64)> = Vec::new();
    for entry_result in read_dir {
        let entry = match entry_result {
            Ok(item) => item,
            Err(_) => continue,
        };
        let entry_path = entry.path();
        let canonical = match fs::canonicalize(&entry_path) {
            Ok(resolved) => resolved,
            Err(_) => continue,
        };
        if !canonical.starts_with(workspace_root) {
            continue;
        }
        if is_sensitive_absolute_path(workspace_root, &canonical) {
            continue;
        }
        let metadata = match fs::metadata(&canonical) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let display_path = match normalize_relative_display(workspace_root, &canonical) {
            Ok(rel) => rel,
            Err(_) => continue,
        };
        let is_dir = metadata.is_dir();
        let size = if is_dir { 0 } else { metadata.len() };
        items.push((!is_dir, name, display_path, size));
    }
    items.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    let total = items.len();
    let truncated = total > max_entries;
    let entries: Vec<Value> = items
        .into_iter()
        .take(max_entries)
        .map(|(is_file, name, path, size)| {
            json!({
                "name": name,
                "path": path,
                "type": if is_file { "file" } else { "dir" },
                "size": size,
            })
        })
        .collect();
    let rel_dir = normalize_relative_display(workspace_root, &target_dir)?;
    Ok(json!({
        "path": rel_dir,
        "entries": entries,
        "total": total,
        "truncated": truncated,
    }))
}

fn tool_glob(
    workspace_root: &Path,
    args: Option<&serde_json::Map<String, Value>>,
) -> Result<Value, String> {
    let pattern = get_string_arg(args, "pattern").trim().replace('\\', "/");
    if pattern.is_empty() {
        return Err("缺少必填参数 pattern".to_string());
    }
    let raw_base = get_string_arg(args, "path");
    let limit = get_usize_arg(args, "limit", 200).clamp(1, MAX_GLOB_RESULTS);
    let base_dir = resolve_safe_path(workspace_root, &raw_base)?;
    if !base_dir.is_dir() {
        return Err(format!("目标路径不是目录：{}", raw_base));
    }

    let mut visited_dirs: HashSet<PathBuf> = HashSet::new();
    let mut stack: Vec<PathBuf> = vec![base_dir.clone()];
    let mut matched: Vec<String> = Vec::new();
    let mut truncated = false;

    while let Some(dir) = stack.pop() {
        if !visited_dirs.insert(dir.clone()) {
            continue;
        }
        let entries = match fs::read_dir(&dir) {
            Ok(iter) => iter,
            Err(_) => continue,
        };
        let mut children: Vec<PathBuf> = entries
            .filter_map(|item| item.ok().map(|entry| entry.path()))
            .collect();
        children.sort();
        for child in children.into_iter().rev() {
            let canonical = match fs::canonicalize(&child) {
                Ok(resolved) => resolved,
                Err(_) => continue,
            };
            if !canonical.starts_with(workspace_root) {
                continue;
            }
            if is_sensitive_absolute_path(workspace_root, &canonical) {
                continue;
            }
            if canonical.is_dir() {
                stack.push(canonical);
                continue;
            }
            let rel_to_base = match normalize_relative_display(&base_dir, &canonical) {
                Ok(rel) => rel,
                Err(_) => continue,
            };
            let rel_to_root = match normalize_relative_display(workspace_root, &canonical) {
                Ok(rel) => rel,
                Err(_) => continue,
            };
            if glob_matches(&pattern, &rel_to_base) || glob_matches(&pattern, &rel_to_root) {
                if matched.len() >= limit {
                    truncated = true;
                    break;
                }
                matched.push(rel_to_root);
            }
        }
        if truncated {
            break;
        }
    }

    matched.sort();
    let rel_base = normalize_relative_display(workspace_root, &base_dir)?;
    Ok(json!({
        "pattern": pattern,
        "base_path": rel_base,
        "files": matched,
        "count": matched.len(),
        "truncated": truncated,
    }))
}

fn tool_grep(
    workspace_root: &Path,
    args: Option<&serde_json::Map<String, Value>>,
) -> Result<Value, String> {
    let pattern = get_string_arg(args, "pattern");
    if pattern.is_empty() {
        return Err("缺少必填参数 pattern".to_string());
    }
    let raw_path = get_string_arg(args, "path");
    let file_glob = get_string_arg(args, "glob").trim().replace('\\', "/");
    let case_sensitive = get_bool_arg(args, "case_sensitive", false);
    let is_regex = get_bool_arg(args, "is_regex", false);
    let limit = get_usize_arg(args, "limit", 50).clamp(1, MAX_GREP_MATCHES);
    let target = resolve_safe_path(workspace_root, &raw_path)?;

    let compiled_regex = if is_regex {
        Some(SimpleRegex::compile(&pattern, case_sensitive)?)
    } else {
        None
    };
    let needle_lower = if case_sensitive {
        String::new()
    } else {
        pattern.to_lowercase()
    };

    let mut matches: Vec<Value> = Vec::new();
    let mut truncated = false;
    let mut scanned_files: usize = 0;

    let mut file_queue: Vec<PathBuf> = Vec::new();
    if target.is_file() {
        file_queue.push(target.clone());
    } else {
        let mut visited_dirs: HashSet<PathBuf> = HashSet::new();
        let mut dir_stack: Vec<PathBuf> = vec![target.clone()];
        while let Some(dir) = dir_stack.pop() {
            if !visited_dirs.insert(dir.clone()) {
                continue;
            }
            let entries = match fs::read_dir(&dir) {
                Ok(iter) => iter,
                Err(_) => continue,
            };
            let mut children: Vec<PathBuf> = entries
                .filter_map(|item| item.ok().map(|entry| entry.path()))
                .collect();
            children.sort();
            for child in children.into_iter().rev() {
                let canonical = match fs::canonicalize(&child) {
                    Ok(resolved) => resolved,
                    Err(_) => continue,
                };
                if !canonical.starts_with(workspace_root) {
                    continue;
                }
                if is_sensitive_absolute_path(workspace_root, &canonical) {
                    continue;
                }
                if canonical.is_dir() {
                    dir_stack.push(canonical);
                } else if canonical.is_file() {
                    file_queue.push(canonical);
                }
            }
        }
    }

    for file_path in file_queue {
        let rel_path = match normalize_relative_display(workspace_root, &file_path) {
            Ok(rel) => rel,
            Err(_) => continue,
        };
        if !file_glob.is_empty() {
            let file_name = file_path
                .file_name()
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !glob_matches(&file_glob, &rel_path) && !glob_matches(&file_glob, &file_name) {
                continue;
            }
        }
        let metadata = match fs::metadata(&file_path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if metadata.len() > MAX_GREP_FILE_BYTES {
            continue;
        }
        if matches!(is_binary_file(&file_path), Ok(true) | Err(_)) {
            continue;
        }
        let file = match File::open(&file_path) {
            Ok(handle) => handle,
            Err(_) => continue,
        };
        scanned_files += 1;
        let reader = BufReader::new(file);
        for (index, line_result) in reader.lines().enumerate() {
            let line = match line_result {
                Ok(text) => text,
                Err(_) => break,
            };
            let matched_line = if let Some(regex) = &compiled_regex {
                regex.is_match(&line)
            } else if case_sensitive {
                line.contains(&pattern)
            } else {
                line.to_lowercase().contains(&needle_lower)
            };
            if matched_line {
                if matches.len() >= limit {
                    truncated = true;
                    break;
                }
                matches.push(json!({
                    "path": rel_path,
                    "line": index + 1,
                    "text": truncate_chars(&line, MAX_GREP_LINE_CHARS),
                }));
            }
        }
        if truncated {
            break;
        }
    }

    let rel_target = normalize_relative_display(workspace_root, &target)?;
    Ok(json!({
        "pattern": pattern,
        "path": rel_target,
        "matches": matches,
        "count": matches.len(),
        "scanned_files": scanned_files,
        "truncated": truncated,
    }))
}

fn tool_read_file(
    workspace_root: &Path,
    args: Option<&serde_json::Map<String, Value>>,
) -> Result<Value, String> {
    let raw_path = get_string_arg(args, "path");
    if raw_path.trim().is_empty() {
        return Err("缺少必填参数 path".to_string());
    }
    let target = resolve_safe_path(workspace_root, &raw_path)?;
    if !target.is_file() {
        return Err(format!("目标路径不是文件：{}", raw_path));
    }
    let rel_path = normalize_relative_display(workspace_root, &target)?;
    if is_binary_file(&target)? {
        return Err(format!("不支持读取二进制文件：{}", rel_path));
    }

    let start_line = get_usize_arg(args, "start_line", 1).max(1);
    let requested_end = get_usize_arg(args, "end_line", start_line + MAX_READ_LINES - 1);
    let effective_end = requested_end.max(start_line).min(start_line + MAX_READ_LINES - 1);

    let raw_bytes = fs::read(&target).map_err(|err| format!("读取文件失败：{}", err))?;
    let text = String::from_utf8_lossy(&raw_bytes);
    let all_lines: Vec<&str> = text.lines().collect();
    let total_lines = all_lines.len();

    let mut collected = String::new();
    let mut actual_end = start_line.saturating_sub(1);
    let mut truncated_by_budget = false;

    if start_line <= total_lines {
        let slice_end = effective_end.min(total_lines);
        for line_number in start_line..=slice_end {
            let line = all_lines[line_number - 1];
            let formatted = format!("{}: {}\n", line_number, line);
            if collected.len() + formatted.len() > MAX_READ_BYTES {
                if collected.is_empty() {
                    let allowed = MAX_READ_BYTES.saturating_sub(16);
                    collected.push_str(&truncate_bytes(&formatted, allowed));
                    actual_end = line_number;
                }
                truncated_by_budget = true;
                break;
            }
            collected.push_str(&formatted);
            actual_end = line_number;
        }
    }

    let truncated = truncated_by_budget || effective_end < total_lines;
    Ok(json!({
        "path": rel_path,
        "start_line": start_line,
        "end_line": actual_end,
        "total_lines": total_lines,
        "truncated": truncated,
        "content": collected,
    }))
}

fn tool_git_info(
    workspace_root: &Path,
    args: Option<&serde_json::Map<String, Value>>,
) -> Result<Value, String> {
    let raw_repo_path = get_string_arg(args, "repo_path");
    let candidates: Vec<PathBuf> = if !raw_repo_path.trim().is_empty() {
        let resolved = resolve_safe_path(workspace_root, &raw_repo_path)?;
        if !resolved.is_dir() {
            return Err(format!("仓库路径不是目录：{}", raw_repo_path));
        }
        vec![resolved]
    } else {
        DEFAULT_GIT_SUBREPOS
            .iter()
            .filter_map(|rel| resolve_safe_path(workspace_root, rel).ok())
            .filter(|dir| dir.join(".git").exists())
            .collect()
    };

    let mut repos: Vec<Value> = Vec::new();
    for repo_dir in candidates {
        if !repo_dir.join(".git").exists() {
            continue;
        }
        let rel_path = normalize_relative_display(workspace_root, &repo_dir)?;
        let branch = run_fixed_git(&repo_dir, &["rev-parse", "--abbrev-ref", "HEAD"])
            .unwrap_or_default();
        let commit = run_fixed_git(&repo_dir, &["rev-parse", "--short", "HEAD"])
            .unwrap_or_default();
        let log_raw = run_fixed_git(
            &repo_dir,
            &["log", "-n", "5", "--pretty=format:%h|%an|%ad|%s", "--date=short"],
        )
        .unwrap_or_default();
        let recent_commits: Vec<Value> = log_raw
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let mut parts = line.splitn(4, '|');
                json!({
                    "hash": parts.next().unwrap_or(""),
                    "author": parts.next().unwrap_or(""),
                    "date": parts.next().unwrap_or(""),
                    "subject": parts.next().unwrap_or(""),
                })
            })
            .collect();
        repos.push(json!({
            "path": if rel_path.is_empty() { "." } else { &rel_path },
            "branch": branch,
            "commit": commit,
            "recent_commits": recent_commits,
        }));
    }

    Ok(json!({
        "repos": repos,
    }))
}

fn run_fixed_git(repo_dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(repo_dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut result = String::new();
    for (index, ch) in text.chars().enumerate() {
        if index >= max_chars {
            result.push_str("...");
            break;
        }
        result.push(ch);
    }
    result
}

fn truncate_bytes(text: &str, max_bytes: usize) -> String {
    let mut end = 0;
    for (index, ch) in text.char_indices() {
        let next = index + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    text[..end].to_string()
}

fn glob_matches(pattern: &str, path: &str) -> bool {
    let pat_chars: Vec<char> = pattern.chars().collect();
    let path_chars: Vec<char> = path.chars().collect();
    glob_match_slice(&pat_chars, &path_chars)
}

fn glob_match_slice(pattern: &[char], text: &[char]) -> bool {
    if pattern.is_empty() {
        return text.is_empty();
    }
    if pattern.len() >= 2 && pattern[0] == '*' && pattern[1] == '*' {
        let rest = if pattern.len() >= 3 && pattern[2] == '/' {
            &pattern[3..]
        } else {
            &pattern[2..]
        };
        if glob_match_slice(rest, text) {
            return true;
        }
        for index in 0..text.len() {
            if glob_match_slice(rest, &text[index + 1..]) {
                return true;
            }
        }
        return false;
    }
    match pattern[0] {
        '*' => {
            if glob_match_slice(&pattern[1..], text) {
                return true;
            }
            for (index, ch) in text.iter().enumerate() {
                if *ch == '/' {
                    break;
                }
                if glob_match_slice(&pattern[1..], &text[index + 1..]) {
                    return true;
                }
            }
            false
        }
        '?' => {
            !text.is_empty() && text[0] != '/' && glob_match_slice(&pattern[1..], &text[1..])
        }
        '[' => {
            if text.is_empty() || text[0] == '/' {
                return false;
            }
            if let Some(close_pos) = pattern[1..].iter().position(|ch| *ch == ']') {
                let class_slice = &pattern[1..1 + close_pos];
                let (negated, items) = if class_slice.first() == Some(&'!') || class_slice.first() == Some(&'^') {
                    (true, &class_slice[1..])
                } else {
                    (false, class_slice)
                };
                let mut matched = false;
                let mut index = 0;
                while index < items.len() {
                    if index + 2 < items.len() && items[index + 1] == '-' {
                        if text[0] >= items[index] && text[0] <= items[index + 2] {
                            matched = true;
                        }
                        index += 3;
                    } else {
                        if text[0] == items[index] {
                            matched = true;
                        }
                        index += 1;
                    }
                }
                if matched != negated {
                    return glob_match_slice(&pattern[2 + close_pos..], &text[1..]);
                }
                return false;
            }
            !text.is_empty() && text[0] == '[' && glob_match_slice(&pattern[1..], &text[1..])
        }
        literal => {
            !text.is_empty() && text[0] == literal && glob_match_slice(&pattern[1..], &text[1..])
        }
    }
}

enum RegexAtom {
    Any,
    Literal(char),
    Digit,
    Word,
    Space,
    Class(bool, Vec<(char, char)>),
}

enum RegexQuant {
    One,
    ZeroOrMore,
    OneOrMore,
    ZeroOrOne,
}

struct RegexNode {
    atom: RegexAtom,
    quant: RegexQuant,
}

struct RegexBranch {
    anchor_start: bool,
    anchor_end: bool,
    nodes: Vec<RegexNode>,
}

struct SimpleRegex {
    case_sensitive: bool,
    branches: Vec<RegexBranch>,
}

impl SimpleRegex {
    fn compile(pattern: &str, case_sensitive: bool) -> Result<Self, String> {
        let mut branches = Vec::new();
        for raw_branch in split_top_level_branches(pattern) {
            branches.push(parse_branch(&raw_branch, case_sensitive)?);
        }
        Ok(Self {
            case_sensitive,
            branches,
        })
    }

    fn is_match(&self, text: &str) -> bool {
        let chars: Vec<char> = if self.case_sensitive {
            text.chars().collect()
        } else {
            text.to_lowercase().chars().collect()
        };
        for branch in &self.branches {
            let mut steps = 0usize;
            if branch.anchor_start {
                if match_nodes(&branch.nodes, &chars, 0, branch.anchor_end, &mut steps) {
                    return true;
                }
            } else {
                for start in 0..=chars.len() {
                    if steps >= MAX_REGEX_STEPS {
                        break;
                    }
                    if match_nodes(&branch.nodes, &chars, start, branch.anchor_end, &mut steps) {
                        return true;
                    }
                }
            }
        }
        false
    }
}

fn split_top_level_branches(pattern: &str) -> Vec<String> {
    let mut branches = Vec::new();
    let mut current = String::new();
    let mut in_class = false;
    let mut escaped = false;
    for ch in pattern.chars() {
        if escaped {
            current.push('\\');
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '[' && !in_class {
            in_class = true;
            current.push(ch);
            continue;
        }
        if ch == ']' && in_class {
            in_class = false;
            current.push(ch);
            continue;
        }
        if ch == '|' && !in_class {
            branches.push(std::mem::take(&mut current));
            continue;
        }
        current.push(ch);
    }
    if escaped {
        current.push('\\');
    }
    branches.push(current);
    branches
}

fn parse_branch(raw: &str, case_sensitive: bool) -> Result<RegexBranch, String> {
    let chars: Vec<char> = raw.chars().collect();
    let mut index = 0;
    let mut anchor_start = false;
    let mut anchor_end = false;
    if chars.first() == Some(&'^') {
        anchor_start = true;
        index += 1;
    }
    let mut end_limit = chars.len();
    if end_limit > index && chars[end_limit - 1] == '$' {
        let mut backslashes = 0usize;
        let mut cursor = end_limit - 1;
        while cursor > index && chars[cursor - 1] == '\\' {
            backslashes += 1;
            cursor -= 1;
        }
        if backslashes % 2 == 0 {
            anchor_end = true;
            end_limit -= 1;
        }
    }
    let mut nodes = Vec::new();
    while index < end_limit {
        let atom = match chars[index] {
            '.' => {
                index += 1;
                RegexAtom::Any
            }
            '\\' => {
                index += 1;
                if index >= end_limit {
                    return Err("正则表达式转义符不完整".to_string());
                }
                let escaped = chars[index];
                index += 1;
                match escaped {
                    'd' => RegexAtom::Digit,
                    'w' => RegexAtom::Word,
                    's' => RegexAtom::Space,
                    other => RegexAtom::Literal(normalize_char(other, case_sensitive)),
                }
            }
            '[' => {
                index += 1;
                let negated = index < end_limit && chars[index] == '^';
                if negated {
                    index += 1;
                }
                let mut ranges = Vec::new();
                let mut closed = false;
                while index < end_limit {
                    if chars[index] == ']' {
                        index += 1;
                        closed = true;
                        break;
                    }
                    let start_ch = normalize_char(chars[index], case_sensitive);
                    if index + 2 < end_limit && chars[index + 1] == '-' && chars[index + 2] != ']' {
                        let end_ch = normalize_char(chars[index + 2], case_sensitive);
                        ranges.push((start_ch, end_ch));
                        index += 3;
                    } else {
                        ranges.push((start_ch, start_ch));
                        index += 1;
                    }
                }
                if !closed {
                    return Err("正则表达式字符集缺少闭合 ]".to_string());
                }
                RegexAtom::Class(negated, ranges)
            }
            ch => {
                index += 1;
                RegexAtom::Literal(normalize_char(ch, case_sensitive))
            }
        };
        let quant = if index < end_limit {
            match chars[index] {
                '*' => {
                    index += 1;
                    RegexQuant::ZeroOrMore
                }
                '+' => {
                    index += 1;
                    RegexQuant::OneOrMore
                }
                '?' => {
                    index += 1;
                    RegexQuant::ZeroOrOne
                }
                _ => RegexQuant::One,
            }
        } else {
            RegexQuant::One
        };
        nodes.push(RegexNode { atom, quant });
    }
    Ok(RegexBranch {
        anchor_start,
        anchor_end,
        nodes,
    })
}

fn normalize_char(ch: char, case_sensitive: bool) -> char {
    if case_sensitive {
        ch
    } else {
        ch.to_lowercase().next().unwrap_or(ch)
    }
}

fn atom_matches(atom: &RegexAtom, ch: char) -> bool {
    match atom {
        RegexAtom::Any => true,
        RegexAtom::Literal(expected) => *expected == ch,
        RegexAtom::Digit => ch.is_ascii_digit(),
        RegexAtom::Word => ch.is_ascii_alphanumeric() || ch == '_',
        RegexAtom::Space => ch.is_whitespace(),
        RegexAtom::Class(negated, ranges) => {
            let hit = ranges.iter().any(|(low, high)| ch >= *low && ch <= *high);
            hit != *negated
        }
    }
}

fn match_nodes(
    nodes: &[RegexNode],
    chars: &[char],
    position: usize,
    anchor_end: bool,
    steps: &mut usize,
) -> bool {
    *steps += 1;
    if *steps > MAX_REGEX_STEPS {
        return false;
    }
    if nodes.is_empty() {
        return !anchor_end || position == chars.len();
    }
    let first = &nodes[0];
    let rest = &nodes[1..];
    match first.quant {
        RegexQuant::One => {
            position < chars.len()
                && atom_matches(&first.atom, chars[position])
                && match_nodes(rest, chars, position + 1, anchor_end, steps)
        }
        RegexQuant::ZeroOrOne => {
            if position < chars.len()
                && atom_matches(&first.atom, chars[position])
                && match_nodes(rest, chars, position + 1, anchor_end, steps)
            {
                return true;
            }
            match_nodes(rest, chars, position, anchor_end, steps)
        }
        RegexQuant::ZeroOrMore => {
            let mut max_end = position;
            while max_end < chars.len() && atom_matches(&first.atom, chars[max_end]) {
                max_end += 1;
            }
            for cursor in (position..=max_end).rev() {
                if match_nodes(rest, chars, cursor, anchor_end, steps) {
                    return true;
                }
            }
            false
        }
        RegexQuant::OneOrMore => {
            if position >= chars.len() || !atom_matches(&first.atom, chars[position]) {
                return false;
            }
            let mut max_end = position + 1;
            while max_end < chars.len() && atom_matches(&first.atom, chars[max_end]) {
                max_end += 1;
            }
            for cursor in (position + 1..=max_end).rev() {
                if match_nodes(rest, chars, cursor, anchor_end, steps) {
                    return true;
                }
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_root(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("tn_ws_mcp_{}_{}", label, nanos));
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn list_glob_grep_read_and_blacklist_work() {
        let root = make_temp_root("basic");
        let workspace = root.join("android_ws");
        fs::create_dir_all(workspace.join("main/Assets/scripts")).unwrap();
        fs::create_dir_all(workspace.join("main/.git")).unwrap();
        fs::create_dir_all(workspace.join("main/publish")).unwrap();
        fs::create_dir_all(workspace.join("main/Library")).unwrap();

        fs::write(
            workspace.join("main/Assets/scripts/BattleManager.cs"),
            "public class BattleManager {\n    void Update() { Tick(); }\n    void Tick() {}\n}\n",
        )
        .unwrap();
        fs::write(workspace.join("main/.git/config"), "secret").unwrap();
        fs::write(workspace.join("main/publish/release.keystore"), "secret").unwrap();
        fs::write(workspace.join("main/Assets/scripts/.env.local"), "TOKEN=123").unwrap();
        fs::write(workspace.join("main/Assets/scripts/cert.pem"), "PEM").unwrap();
        fs::write(workspace.join("main/Assets/scripts/raw.bin"), b"\x00\x01\x02hello").unwrap();

        let listed = execute_workspace_mcp_tool(
            &root,
            "android_ws",
            "workspace_list_dir",
            &json!({"path": "main"}),
        )
        .unwrap();
        let names: Vec<&str> = listed["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["Assets"]);

        let globbed = execute_workspace_mcp_tool(
            &root,
            "android_ws",
            "workspace_glob",
            &json!({"pattern": "**/*.cs"}),
        )
        .unwrap();
        assert_eq!(
            globbed["files"],
            json!(["main/Assets/scripts/BattleManager.cs"])
        );

        let grepped = execute_workspace_mcp_tool(
            &root,
            "android_ws",
            "workspace_grep",
            &json!({"pattern": "Tick\\(\\)", "is_regex": true}),
        )
        .unwrap();
        assert_eq!(grepped["count"], json!(2));

        let read_res = execute_workspace_mcp_tool(
            &root,
            "android_ws",
            "workspace_read_file",
            &json!({"path": "main/Assets/scripts/BattleManager.cs", "start_line": 2, "end_line": 3}),
        )
        .unwrap();
        assert!(read_res["content"].as_str().unwrap().contains("2:     void Update()"));
        assert_eq!(read_res["total_lines"], json!(4));

        assert!(execute_workspace_mcp_tool(
            &root,
            "android_ws",
            "workspace_read_file",
            &json!({"path": "main/.git/config"}),
        )
        .is_err());
        assert!(execute_workspace_mcp_tool(
            &root,
            "android_ws",
            "workspace_read_file",
            &json!({"path": "main/Assets/scripts/.env.local"}),
        )
        .is_err());
        assert!(execute_workspace_mcp_tool(
            &root,
            "android_ws",
            "workspace_read_file",
            &json!({"path": "main/Assets/scripts/cert.pem"}),
        )
        .is_err());
        assert!(execute_workspace_mcp_tool(
            &root,
            "android_ws",
            "workspace_read_file",
            &json!({"path": "main/Assets/scripts/raw.bin"}),
        )
        .is_err());
        assert!(execute_workspace_mcp_tool(
            &root,
            "android_ws",
            "workspace_read_file",
            &json!({"path": "../outside.txt"}),
        )
        .is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn enforces_read_line_and_grep_match_caps() {
        let root = make_temp_root("caps");
        let workspace = root.join("ws1");
        fs::create_dir_all(&workspace).unwrap();
        let mut big = String::new();
        for index in 1..=600 {
            big.push_str(&format!("line {} match_token\n", index));
        }
        fs::write(workspace.join("big.cs"), &big).unwrap();

        let read_res = execute_workspace_mcp_tool(
            &root,
            "ws1",
            "workspace_read_file",
            &json!({"path": "big.cs", "start_line": 1, "end_line": 600}),
        )
        .unwrap();
        assert_eq!(read_res["end_line"], json!(400));
        assert_eq!(read_res["truncated"], json!(true));

        let grep_res = execute_workspace_mcp_tool(
            &root,
            "ws1",
            "workspace_grep",
            &json!({"pattern": "match_token", "limit": 250}),
        )
        .unwrap();
        assert_eq!(grep_res["count"], json!(100));
        assert_eq!(grep_res["truncated"], json!(true));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_symlink_escape() {
        let root = make_temp_root("symlink");
        let workspace = root.join("ws_sym");
        fs::create_dir_all(&workspace).unwrap();
        let outside = root.join("secret.txt");
        fs::write(&outside, "top-secret").unwrap();
        let link_path = workspace.join("escape.txt");

        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, &link_path).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&outside, &link_path).is_ok();

        if linked {
            let result = execute_workspace_mcp_tool(
                &root,
                "ws_sym",
                "workspace_read_file",
                &json!({"path": "escape.txt"}),
            );
            assert!(result.is_err());

            let listed = execute_workspace_mcp_tool(
                &root,
                "ws_sym",
                "workspace_list_dir",
                &json!({"path": ""}),
            )
            .unwrap();
            assert_eq!(listed["entries"].as_array().unwrap().len(), 0);
        }

        let _ = fs::remove_dir_all(&root);
    }
}
