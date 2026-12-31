use chrono::Local;
use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use tokio::time::{Duration, Instant};

use crate::log_ansi::LogAnsiSanitizer;
use tasknexus_agent::client::AgentClient;

pub(crate) const MAX_LOG_CHUNK_BYTES: usize = 256 * 1024;
pub(crate) const LOG_APPEND_INTERVAL_MS: u64 = 200;
pub(crate) const LOG_SYNC_INTERVAL_MS: u64 = 25;
pub(crate) const LOG_ACTIVE_DEBOUNCE_MS: u64 = 80;
pub(crate) const LOG_APPEND_ACK_TIMEOUT_MS: u64 = 1000;
pub(crate) const LOG_FINAL_SYNC_TIMEOUT_MS: u64 = 5000;
pub(crate) const MAX_STORED_OUTPUT_CHARS: usize = 16 * 1024;
pub(crate) const TASK_LOG_DIR_NAME: &str = ".tasknexus_task_logs";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VisibleLine {
    pub(crate) text: String,
    pub(crate) is_stderr: bool,
}

#[derive(Clone, Debug)]
pub(crate) enum PendingActiveEventKind {
    Set(VisibleLine),
    Clear,
}

#[derive(Clone, Debug)]
pub(crate) struct PendingActiveEvent {
    pub(crate) seq: u64,
    pub(crate) kind: PendingActiveEventKind,
}

pub(crate) struct InflightAppend {
    pub(crate) start_offset: u64,
    pub(crate) end_offset: u64,
    pub(crate) sent_at: Instant,
    pub(crate) connection_generation: u64,
}

pub(crate) struct TaskLogSyncState {
    pub(crate) task_id: i64,
    pub(crate) local_log_path: PathBuf,
    writer: BufWriter<File>,
    pub(crate) committed_offset: u64,
    pub(crate) acked_offset: u64,
    line_timestamp: Option<String>,
    line_buffer: String,
    line_is_stderr: bool,
    ansi_sanitizer: LogAnsiSanitizer,
    active_display: Option<VisibleLine>,
    pending_active_event: Option<PendingActiveEvent>,
    inflight_append: Option<InflightAppend>,
    next_active_seq: u64,
    last_append_flush: Instant,
    last_active_change: Option<Instant>,
}

impl TaskLogSyncState {
    pub(crate) fn new(workspaces_path: &PathBuf, task_id: i64) -> std::io::Result<Self> {
        let log_dir = workspaces_path.join(TASK_LOG_DIR_NAME);
        fs::create_dir_all(&log_dir)?;
        let local_log_path = log_dir.join(format!("task_{}.log", task_id));
        let file = File::create(&local_log_path)?;

        Ok(Self {
            task_id,
            local_log_path,
            writer: BufWriter::new(file),
            committed_offset: 0,
            acked_offset: 0,
            line_timestamp: None,
            line_buffer: String::new(),
            line_is_stderr: false,
            ansi_sanitizer: LogAnsiSanitizer::new(),
            active_display: None,
            pending_active_event: None,
            inflight_append: None,
            next_active_seq: 0,
            last_append_flush: Instant::now(),
            last_active_change: None,
        })
    }

    pub(crate) fn ingest_chunk(&mut self, chunk: &str, is_stderr: bool) -> std::io::Result<()> {
        let sanitized = self.ansi_sanitizer.push(chunk);
        let mut rest = sanitized.as_str();
        let mut dirty_active = false;
        while !rest.is_empty() {
            match rest.find(['\r', '\n']) {
                Some(index) => {
                    let segment = &rest[..index];
                    if !segment.is_empty() {
                        self.ensure_line_timestamp();
                        if self.line_buffer.is_empty() {
                            self.line_is_stderr = is_stderr;
                        }
                        self.line_buffer.push_str(segment);
                        dirty_active = true;
                    }
                    let delimiter = rest.as_bytes()[index];
                    rest = &rest[index + 1..];
                    if delimiter == b'\r' {
                        if !self.line_buffer.is_empty() {
                            self.refresh_active_from_buffer();
                            self.line_buffer.clear();
                            dirty_active = false;
                        }
                    } else {
                        if !self.line_buffer.is_empty() {
                            let visible = self
                                .build_visible_from_buffer()
                                .unwrap_or_else(|| self.build_blank_visible(is_stderr));
                            self.commit_visible_line(visible)?;
                        } else if let Some(visible) = self.active_display.clone() {
                            self.commit_visible_line(visible)?;
                        } else {
                            let visible = self.build_blank_visible(is_stderr);
                            self.commit_visible_line(visible)?;
                        }
                        self.reset_line_state();
                        dirty_active = false;
                    }
                }
                None => {
                    self.ensure_line_timestamp();
                    if self.line_buffer.is_empty() {
                        self.line_is_stderr = is_stderr;
                    }
                    self.line_buffer.push_str(rest);
                    dirty_active = true;
                    break;
                }
            }
        }
        if dirty_active && !self.line_buffer.is_empty() {
            self.refresh_active_from_buffer();
        }
        Ok(())
    }

    pub(crate) fn finalize_pending(&mut self) -> std::io::Result<()> {
        if !self.line_buffer.is_empty() {
            if let Some(visible) = self.build_visible_from_buffer() {
                self.commit_visible_line(visible)?;
            }
            self.reset_line_state();
            return Ok(());
        }
        if let Some(visible) = self.active_display.clone() {
            self.commit_visible_line(visible)?;
            self.reset_line_state();
        }
        Ok(())
    }

    pub(crate) fn apply_server_ack(&mut self, server_offset: u64) {
        if server_offset < self.acked_offset {
            self.acked_offset = server_offset;
            self.inflight_append = None;
            return;
        }
        if server_offset > self.acked_offset {
            self.acked_offset = server_offset;
        }
        if self
            .inflight_append
            .as_ref()
            .map(|inflight| self.acked_offset >= inflight.end_offset)
            .unwrap_or(false)
        {
            self.inflight_append = None;
        }
    }

    pub(crate) async fn sync_with_server(
        &mut self,
        client: &AgentClient,
        force_append: bool,
        force_active: bool,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.reconcile_ack(client).await;
        self.retry_inflight_append_if_needed(client).await?;

        let backlog = self.committed_offset.saturating_sub(self.acked_offset);
        let should_flush_append = backlog > 0
            && (force_append
                || backlog >= MAX_LOG_CHUNK_BYTES as u64
                || self.last_append_flush.elapsed()
                    >= Duration::from_millis(LOG_APPEND_INTERVAL_MS));

        if self.inflight_append.is_none() && should_flush_append {
            self.flush_local_log_writer()?;
            let (content, byte_len) =
                read_utf8_chunk(&self.local_log_path, self.acked_offset, MAX_LOG_CHUNK_BYTES)?;
            if byte_len > 0 && !content.is_empty() {
                let connection_generation = client.connection_generation();
                client
                    .send_task_log_append(self.task_id, self.acked_offset, content)
                    .await?;
                self.inflight_append = Some(InflightAppend {
                    start_offset: self.acked_offset,
                    end_offset: self.acked_offset + byte_len as u64,
                    sent_at: Instant::now(),
                    connection_generation,
                });
                self.last_append_flush = Instant::now();
            }
        }

        self.reconcile_ack(client).await;
        if self.inflight_append.is_some() || self.acked_offset != self.committed_offset {
            return Ok(());
        }

        let should_flush_active = if let Some(last_change) = self.last_active_change {
            force_active || last_change.elapsed() >= Duration::from_millis(LOG_ACTIVE_DEBOUNCE_MS)
        } else {
            false
        };

        if !should_flush_active {
            return Ok(());
        }

        let pending = match self.pending_active_event.clone() {
            Some(value) => value,
            None => return Ok(()),
        };

        match pending.kind {
            PendingActiveEventKind::Set(visible) => {
                client
                    .send_task_log_active(
                        self.task_id,
                        pending.seq,
                        self.acked_offset,
                        visible.text.clone(),
                        visible.is_stderr,
                    )
                    .await?;
            }
            PendingActiveEventKind::Clear => {
                client
                    .send_task_log_active_clear(self.task_id, pending.seq, self.acked_offset)
                    .await?;
            }
        }

        self.pending_active_event = None;
        self.last_active_change = None;
        Ok(())
    }

    fn ensure_line_timestamp(&mut self) {
        if self.line_timestamp.is_none() {
            self.line_timestamp = Some(Local::now().format("%Y-%m-%dT%H:%M:%S%.3f").to_string());
        }
    }

    fn refresh_active_from_buffer(&mut self) {
        self.line_timestamp = Some(Local::now().format("%Y-%m-%dT%H:%M:%S%.3f").to_string());
        let visible = self.build_visible_from_buffer();
        self.update_active_display(visible);
    }

    fn build_visible_from_buffer(&self) -> Option<VisibleLine> {
        let timestamp = self.line_timestamp.as_ref()?;
        Some(VisibleLine {
            text: format!("[{}] {}", timestamp, self.line_buffer),
            is_stderr: self.line_is_stderr,
        })
    }

    fn build_blank_visible(&self, is_stderr: bool) -> VisibleLine {
        let timestamp = self
            .line_timestamp
            .clone()
            .unwrap_or_else(|| Local::now().format("%Y-%m-%dT%H:%M:%S%.3f").to_string());
        VisibleLine {
            text: format!("[{}] ", timestamp),
            is_stderr,
        }
    }

    fn commit_visible_line(&mut self, visible: VisibleLine) -> std::io::Result<()> {
        let record = format!("{}\n", visible.text);
        let bytes = record.as_bytes();
        self.writer.write_all(bytes)?;
        self.committed_offset += bytes.len() as u64;
        self.update_active_display(None);
        Ok(())
    }

    fn reset_line_state(&mut self) {
        self.line_timestamp = None;
        self.line_buffer.clear();
        self.line_is_stderr = false;
    }

    fn update_active_display(&mut self, next: Option<VisibleLine>) {
        if self.active_display == next {
            return;
        }
        self.active_display = next.clone();
        self.next_active_seq += 1;
        self.pending_active_event = Some(PendingActiveEvent {
            seq: self.next_active_seq,
            kind: match next {
                Some(visible) => PendingActiveEventKind::Set(visible),
                None => PendingActiveEventKind::Clear,
            },
        });
        self.last_active_change = Some(Instant::now());
    }

    pub(crate) fn flush_local_log_writer(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }

    async fn reconcile_ack(&mut self, client: &AgentClient) {
        if let Some(acked_offset) = client.get_task_log_ack_opt(self.task_id).await {
            self.apply_server_ack(acked_offset);
        }
    }

    async fn retry_inflight_append_if_needed(
        &mut self,
        client: &AgentClient,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let Some((start_offset, end_offset, previous_generation, previous_sent_at)) =
            self.inflight_append.as_ref().map(|inflight| {
                (
                    inflight.start_offset,
                    inflight.end_offset,
                    inflight.connection_generation,
                    inflight.sent_at,
                )
            })
        else {
            return Ok(());
        };

        if !client.is_connected().await {
            return Ok(());
        }

        let connection_generation = client.connection_generation();
        let should_resend = connection_generation != previous_generation
            || previous_sent_at.elapsed() >= Duration::from_millis(LOG_APPEND_ACK_TIMEOUT_MS);
        if !should_resend {
            return Ok(());
        }

        self.flush_local_log_writer()?;
        let max_bytes = end_offset.saturating_sub(start_offset) as usize;
        let (content, byte_len) = read_utf8_chunk(&self.local_log_path, start_offset, max_bytes)?;
        if byte_len == 0 || content.is_empty() {
            return Ok(());
        }

        client
            .send_task_log_append(self.task_id, start_offset, content)
            .await?;
        if let Some(inflight) = self.inflight_append.as_mut() {
            inflight.sent_at = Instant::now();
            inflight.connection_generation = connection_generation;
        }
        Ok(())
    }

    pub(crate) fn is_fully_synced(&self) -> bool {
        self.acked_offset == self.committed_offset
            && self.inflight_append.is_none()
            && self.pending_active_event.is_none()
    }
}

pub(crate) fn trim_output_for_storage(content: String) -> String {
    let char_count = content.chars().count();
    if char_count <= MAX_STORED_OUTPUT_CHARS {
        return content;
    }
    let tail: String = content
        .chars()
        .skip(char_count - MAX_STORED_OUTPUT_CHARS)
        .collect();
    format!(
        "[task output truncated, showing last {} chars]\n{}",
        MAX_STORED_OUTPUT_CHARS, tail
    )
}

pub(crate) fn read_utf8_chunk(
    path: &PathBuf,
    start_offset: u64,
    max_bytes: usize,
) -> std::io::Result<(String, usize)> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(start_offset))?;

    let mut raw = vec![0u8; max_bytes];
    let bytes_read = file.read(&mut raw)?;
    raw.truncate(bytes_read);
    if raw.is_empty() {
        return Ok((String::new(), 0));
    }

    let mut valid_len = raw.len();
    while valid_len > 0 && std::str::from_utf8(&raw[..valid_len]).is_err() {
        valid_len -= 1;
    }
    if valid_len == 0 {
        return Ok((String::new(), 0));
    }

    let content = String::from_utf8(raw[..valid_len].to_vec())
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err.to_string()))?;

    Ok((content, valid_len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Instant as StdInstant, SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("{prefix}_{}_{nanos}", std::process::id()))
    }

    #[test]
    fn ingests_ten_thousand_burst_lines_linearly_without_truncation() {
        let dir = unique_temp_dir("tn_agent_burst");
        let mut state = TaskLogSyncState::new(&dir, 42).unwrap();
        let mut payload = String::with_capacity(12_000 * 64);
        for index in 0..12_000 {
            payload.push_str(&format!("frame-{index}: stack trace line with payload data\n"));
        }
        let started = StdInstant::now();
        state.ingest_chunk(&payload, false).unwrap();
        state.finalize_pending().unwrap();
        state.flush_local_log_writer().unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));

        let written = fs::read_to_string(&state.local_log_path).unwrap();
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), 12_000);
        assert!(lines[0].contains("frame-0:"));
        assert!(lines[11_999].contains("frame-11999:"));
        assert_eq!(state.committed_offset, written.len() as u64);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn handles_carriage_return_overwrite_lines() {
        let dir = unique_temp_dir("tn_agent_cr");
        let mut state = TaskLogSyncState::new(&dir, 43).unwrap();
        state.ingest_chunk("progress 10%\rprogress 50%\rprogress 100%\n", false).unwrap();
        state.flush_local_log_writer().unwrap();
        let written = fs::read_to_string(&state.local_log_path).unwrap();
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].ends_with("progress 100%"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn handles_ansi_same_line_progress_overwrites() {
        let dir = unique_temp_dir("tn_agent_ansi");
        let mut state = TaskLogSyncState::new(&dir, 45).unwrap();
        state
            .ingest_chunk("\x1b[36mDownloading 25%\x1b[0m\x1b[2K\x1b[1GDownloading 100%\n", false)
            .unwrap();
        state.flush_local_log_writer().unwrap();
        let written = fs::read_to_string(&state.local_log_path).unwrap();
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].ends_with("Downloading 100%"));
        assert!(!lines[0].contains('\x1b'));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_256kb_utf8_chunks_safely_on_multibyte_boundaries() {
        let dir = unique_temp_dir("tn_agent_utf8");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("multi.log");
        let unit = "中文日志行测试数据\n";
        let repeated = unit.repeat(12_000);
        fs::write(&path, &repeated).unwrap();

        let mut offset = 0u64;
        let mut reconstructed = String::new();
        while offset < repeated.len() as u64 {
            let (chunk, len) = read_utf8_chunk(&path, offset, MAX_LOG_CHUNK_BYTES).unwrap();
            assert!(len > 0 && len <= MAX_LOG_CHUNK_BYTES);
            reconstructed.push_str(&chunk);
            offset += len as u64;
        }
        assert_eq!(reconstructed, repeated);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rewinds_acked_offset_and_clears_inflight_when_server_reports_smaller_offset() {
        let dir = unique_temp_dir("tn_agent_rewind");
        let mut state = TaskLogSyncState::new(&dir, 44).unwrap();
        state.acked_offset = 1024;
        state.inflight_append = Some(InflightAppend {
            start_offset: 1024,
            end_offset: 2048,
            sent_at: Instant::now(),
            connection_generation: 1,
        });

        state.apply_server_ack(512);
        assert_eq!(state.acked_offset, 512);
        assert!(state.inflight_append.is_none());

        state.apply_server_ack(768);
        assert_eq!(state.acked_offset, 768);
        let _ = fs::remove_dir_all(&dir);
    }
}
