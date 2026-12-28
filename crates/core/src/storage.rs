use crate::paths::{AppPaths, ensure_private_dir};
use anyhow::{Context, Result};
use iroh::EndpointId;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
#[cfg(not(unix))]
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::warn;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Sender {
    Me,
    Peer,
}

/// Exact append-only JSONL record format stored in `~/.local/share/gander/history.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum HistoryRecord {
    Msg {
        id: Uuid,
        ts: u64,
        sender: Sender,
        body: String,
    },
    Ack {
        id: Uuid,
        ts: u64,
    },
}

/// In-memory view of a chat message reconstructed from `history.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    pub id: Uuid,
    pub ts: u64,
    pub sender: Sender,
    pub body: String,
    pub acked: bool,
}

/// Append-only JSONL chat history store with an in-memory offline outbox queue.
pub struct ChatStore {
    path: PathBuf,
    file: File,
    messages: Vec<ChatMessage>,
    index_by_id: HashMap<Uuid, usize>,
    outbox: VecDeque<Uuid>,
}

impl ChatStore {
    /// Open (or create) `history.jsonl`, replay all records, reconstruct state, and populate
    /// the `Outbox` with every outgoing message lacking a matching `ack` record.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            ensure_private_dir(parent)?;
        }

        let mut messages = Vec::new();
        let mut index_by_id = HashMap::new();

        if path.exists() {
            let reader_file = File::open(&path)
                .with_context(|| format!("failed to open history log {}", path.display()))?;
            let reader = BufReader::new(reader_file);

            for (line_no, line_res) in reader.lines().enumerate() {
                let line = match line_res {
                    Ok(l) => l,
                    Err(e) => {
                        warn!("skipping unreadable line {} in {}: {e}", line_no + 1, path.display());
                        continue;
                    }
                };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<HistoryRecord>(trimmed) {
                    Ok(HistoryRecord::Msg {
                        id,
                        ts,
                        sender,
                        body,
                    }) => {
                        if index_by_id.contains_key(&id) {
                            continue;
                        }
                        let idx = messages.len();
                        messages.push(ChatMessage {
                            id,
                            ts,
                            sender,
                            body,
                            acked: sender == Sender::Peer,
                        });
                        index_by_id.insert(id, idx);
                    }
                    Ok(HistoryRecord::Ack { id, .. }) => {
                        if let Some(&idx) = index_by_id.get(&id) {
                            messages[idx].acked = true;
                        }
                    }
                    Err(e) => {
                        warn!(
                            "ignoring malformed JSONL record on line {} of {}: {e}",
                            line_no + 1,
                            path.display()
                        );
                    }
                }
            }
        }

        let mut outbox = VecDeque::new();
        for msg in &messages {
            if msg.sender == Sender::Me && !msg.acked {
                outbox.push_back(msg.id);
            }
        }

        let mut open_opts = OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open_opts.create(true).append(true).mode(0o600);
        }
        // On Windows, `OpenOptions::append(true)` grants only `FILE_APPEND_DATA` (without
        // `FILE_WRITE_DATA`), causing `File::set_len` rollback to fail with `ERROR_ACCESS_DENIED`.
        // Open with `.write(true)` and seek to EOF before each append so truncation rollback works.
        #[cfg(not(unix))]
        {
            open_opts.create(true).write(true);
        }
        let file = open_opts
            .open(&path)
            .with_context(|| format!("failed to open {} for append", path.display()))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }

        Ok(Self {
            path,
            file,
            messages,
            index_by_id,
            outbox,
        })
    }

    /// Open (or create) the per-contact JSONL log at `<data_dir>/chats/<peer_id>.jsonl`.
    pub fn open_for_peer(paths: &AppPaths, peer_id: EndpointId) -> Result<Self> {
        Self::open(paths.chat_history_path(peer_id))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn messages(&self) -> &[ChatMessage] {
        &self.messages
    }

    pub fn latest_message(&self) -> Option<&ChatMessage> {
        self.messages.last()
    }

    pub fn last_message_ts(&self) -> Option<u64> {
        self.messages.last().map(|m| m.ts)
    }

    pub fn latest_preview(&self) -> Option<&str> {
        self.messages.last().map(|m| m.body.as_str())
    }

    pub fn outbox_len(&self) -> usize {
        self.outbox.len()
    }

    /// Return pending un-acked outgoing messages in FIFO order.
    pub fn pending_outbox(&self) -> Vec<ChatMessage> {
        self.outbox
            .iter()
            .filter_map(|id| self.index_by_id.get(id).map(|&idx| self.messages[idx].clone()))
            .collect()
    }

    /// Append a new outgoing message (`sender = "me"`) with a fresh UUIDv7 and place it in `Outbox`.
    pub fn append_outgoing(&mut self, body: impl Into<String>) -> Result<ChatMessage> {
        let id = Uuid::now_v7();
        let ts = now_unix_secs();
        let body = body.into();

        self.write_record(&HistoryRecord::Msg {
            id,
            ts,
            sender: Sender::Me,
            body: body.clone(),
        })?;

        let msg = ChatMessage {
            id,
            ts,
            sender: Sender::Me,
            body,
            acked: false,
        };
        let idx = self.messages.len();
        self.messages.push(msg.clone());
        self.index_by_id.insert(id, idx);
        self.outbox.push_back(id);
        Ok(msg)
    }

    /// Handle an incoming peer message, deduplicating by `id`.
    ///
    /// Returns `(is_new, ack_ts)`. Even when `is_new == false`, the caller should still reply
    /// with an `Ack` so a lost receipt cannot stall the peer's outbox.
    pub fn receive_incoming(&mut self, id: Uuid, ts: u64, body: String) -> Result<(bool, u64)> {
        let ack_ts = now_unix_secs();
        if self.index_by_id.contains_key(&id) {
            return Ok((false, ack_ts));
        }

        self.write_record(&HistoryRecord::Msg {
            id,
            ts,
            sender: Sender::Peer,
            body: body.clone(),
        })?;

        let idx = self.messages.len();
        self.messages.push(ChatMessage {
            id,
            ts,
            sender: Sender::Peer,
            body,
            acked: true,
        });
        self.index_by_id.insert(id, idx);
        Ok((true, ack_ts))
    }

    /// Record an `Ack` for an outgoing message and remove it from `Outbox`.
    /// Returns `true` if the message transitioned from pending to acked.
    pub fn mark_acked(&mut self, id: Uuid, ts: u64) -> Result<bool> {
        let Some(&idx) = self.index_by_id.get(&id) else {
            return Ok(false);
        };
        if self.messages[idx].acked {
            return Ok(false);
        }

        self.write_record(&HistoryRecord::Ack { id, ts })?;
        self.messages[idx].acked = true;
        self.outbox.retain(|queued_id| *queued_id != id);
        Ok(true)
    }

    fn write_record(&mut self, record: &HistoryRecord) -> Result<()> {
        let mut line = serde_json::to_string(record).context("failed to serialize JSONL record")?;
        line.push('\n');
        #[cfg(unix)]
        let prev_len = self.file.metadata().map(|m| m.len()).ok();
        #[cfg(not(unix))]
        let prev_len = Some(
            self.file
                .seek(SeekFrom::End(0))
                .with_context(|| format!("failed to seek {}", self.path.display()))?,
        );
        let res = self
            .file
            .write_all(line.as_bytes())
            .with_context(|| format!("failed to append to {}", self.path.display()))
            .and_then(|()| {
                self.file
                    .flush()
                    .with_context(|| format!("failed to flush {}", self.path.display()))
            });
        if let Err(e) = res {
            if let Some(len) = prev_len {
                let _ = self.file.set_len(len);
            }
            return Err(e);
        }
        Ok(())
    }
}

pub fn delete_peer_history(paths: &AppPaths, peer_id: EndpointId) -> Result<bool> {
    let path = paths.chat_history_path(peer_id);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("failed to remove {}", path.display())),
    }
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
