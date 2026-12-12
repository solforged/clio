use serde_json::{Value, json};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::OwnedWriteHalf;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Error)]
pub enum BackendError {
    #[error("failed to launch mpv: {0}")]
    Spawn(String),
    #[error("mpv IPC error: {0}")]
    Ipc(String),
    #[error("audio file not found: {0}")]
    FileMissing(PathBuf),
}

#[derive(Debug, Clone)]
pub enum BackendEvent {
    TrackEnded,
    PositionMs(u64),
    Paused(bool),
    Error(String),
}

/// Pluggable playback output seam (`docs/design.md` §7 & §9).
pub trait AudioBackend: Send {
    fn name(&self) -> &'static str;
    fn load_file<'a>(
        &'a mut self,
        path: &'a Path,
        start_ms: u64,
    ) -> BoxFuture<'a, Result<(), BackendError>>;
    fn set_paused<'a>(&'a mut self, paused: bool) -> BoxFuture<'a, Result<(), BackendError>>;
    fn seek_ms<'a>(&'a mut self, position_ms: u64) -> BoxFuture<'a, Result<(), BackendError>>;
    fn set_volume<'a>(&'a mut self, volume: f64) -> BoxFuture<'a, Result<(), BackendError>>;
    fn stop<'a>(&'a mut self) -> BoxFuture<'a, Result<(), BackendError>>;
    fn shutdown<'a>(&'a mut self) -> BoxFuture<'a, ()>;
}

/// Silent in-memory backend for headless tests without `mpv` or audio hardware.
pub struct NullBackend {
    paused: bool,
    position_ms: u64,
    volume: f64,
}

impl NullBackend {
    pub fn new() -> Self {
        Self {
            paused: false,
            position_ms: 0,
            volume: 1.0,
        }
    }
}

impl Default for NullBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioBackend for NullBackend {
    fn name(&self) -> &'static str {
        "null"
    }

    fn load_file<'a>(
        &'a mut self,
        path: &'a Path,
        start_ms: u64,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            if !path.is_file() {
                return Err(BackendError::FileMissing(path.to_path_buf()));
            }
            self.position_ms = start_ms;
            self.paused = false;
            Ok(())
        })
    }

    fn set_paused<'a>(&'a mut self, paused: bool) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            self.paused = paused;
            Ok(())
        })
    }

    fn seek_ms<'a>(&'a mut self, position_ms: u64) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            self.position_ms = position_ms;
            Ok(())
        })
    }

    fn set_volume<'a>(&'a mut self, volume: f64) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            self.volume = volume.clamp(0.0, 1.0);
            Ok(())
        })
    }

    fn stop<'a>(&'a mut self) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            self.paused = false;
            self.position_ms = 0;
            Ok(())
        })
    }

    fn shutdown<'a>(&'a mut self) -> BoxFuture<'a, ()> {
        Box::pin(async move {})
    }
}

/// Delegates audio decoding and output to a lazy-spawned `mpv` subprocess over JSON IPC.
pub struct MpvBackend {
    ipc_path: PathBuf,
    event_tx: mpsc::UnboundedSender<BackendEvent>,
    child: Option<Child>,
    writer: Option<OwnedWriteHalf>,
    reader_task: Option<tokio::task::JoinHandle<()>>,
    volume: f64,
    next_id: AtomicU64,
}

impl MpvBackend {
    pub fn new(ipc_path: PathBuf, event_tx: mpsc::UnboundedSender<BackendEvent>) -> Self {
        Self {
            ipc_path,
            event_tx,
            child: None,
            writer: None,
            reader_task: None,
            volume: 1.0,
            next_id: AtomicU64::new(1),
        }
    }

    async fn ensure_running(&mut self) -> Result<(), BackendError> {
        if let Some(child) = &mut self.child
            && child.try_wait().ok().flatten().is_none()
            && self.writer.is_some()
        {
            return Ok(());
        }

        self.cleanup_child().await;

        if let Some(parent) = self.ipc_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::remove_file(&self.ipc_path);

        let mut cmd = Command::new("mpv");
        cmd.arg("--no-video")
            .arg("--idle=yes")
            .arg("--gapless-audio=yes")
            .arg("--audio-display=no")
            .arg("--no-terminal")
            .arg("--keep-open=no")
            .arg(format!("--input-ipc-server={}", self.ipc_path.display()));

        if let Ok(ao) = std::env::var("CLIO_MPV_AO")
            && !ao.trim().is_empty()
        {
            cmd.arg(format!("--ao={ao}"));
        }

        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let child = cmd
            .spawn()
            .map_err(|e| BackendError::Spawn(format!("{e} (is `mpv` installed on PATH?)")))?;
        self.child = Some(child);

        // Wait briefly for mpv to create its IPC socket.
        let mut stream = None;
        for _ in 0..60 {
            match UnixStream::connect(&self.ipc_path).await {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
        let stream = stream.ok_or_else(|| {
            BackendError::Ipc(format!(
                "timed out connecting to mpv IPC socket at {}",
                self.ipc_path.display()
            ))
        })?;

        let (read_half, write_half) = stream.into_split();
        self.writer = Some(write_half);

        let tx = self.event_tx.clone();
        self.reader_task = Some(tokio::spawn(async move {
            let mut lines = BufReader::new(read_half).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Ok(val) = serde_json::from_str::<Value>(&line) {
                    handle_mpv_message(&val, &tx);
                }
            }
        }));

        // Observe position and pause state + sync initial volume.
        self.send_cmd(json!(["observe_property", 1, "time-pos"]))
            .await?;
        self.send_cmd(json!(["observe_property", 2, "pause"]))
            .await?;
        let vol = (self.volume.clamp(0.0, 1.0) * 100.0).round();
        self.send_cmd(json!(["set_property", "volume", vol]))
            .await?;

        Ok(())
    }

    async fn send_cmd(&mut self, command: Value) -> Result<(), BackendError> {
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| BackendError::Ipc("mpv IPC writer not connected".into()))?;
        let req_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({ "command": command, "request_id": req_id });
        let mut line =
            serde_json::to_string(&payload).map_err(|e| BackendError::Ipc(e.to_string()))?;
        line.push('\n');
        writer
            .write_all(line.as_bytes())
            .await
            .map_err(|e| BackendError::Ipc(e.to_string()))?;
        writer
            .flush()
            .await
            .map_err(|e| BackendError::Ipc(e.to_string()))?;
        Ok(())
    }

    async fn cleanup_child(&mut self) {
        if self.writer.is_some() {
            let _ = self.send_cmd(json!(["quit"])).await;
        }
        self.writer = None;
        if let Some(handle) = self.reader_task.take() {
            handle.abort();
        }
        if let Some(mut child) = self.child.take() {
            let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
            let _ = child.kill().await;
        }
        let _ = std::fs::remove_file(&self.ipc_path);
    }
}

impl AudioBackend for MpvBackend {
    fn name(&self) -> &'static str {
        "mpv"
    }

    fn load_file<'a>(
        &'a mut self,
        path: &'a Path,
        start_ms: u64,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            if !path.is_file() {
                return Err(BackendError::FileMissing(path.to_path_buf()));
            }
            self.ensure_running().await?;
            let path_str = path.to_string_lossy().into_owned();
            // Load unpaused, then seek if resuming partway through a track.
            self.send_cmd(json!(["set_property", "pause", false]))
                .await?;
            if start_ms > 0 {
                let start_secs = format!("start={:.3}", start_ms as f64 / 1000.0);
                self.send_cmd(json!(["loadfile", path_str, "replace", -1, start_secs]))
                    .await?;
            } else {
                self.send_cmd(json!(["loadfile", path_str, "replace"]))
                    .await?;
            }
            Ok(())
        })
    }

    fn set_paused<'a>(&'a mut self, paused: bool) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            if self.writer.is_some() {
                self.send_cmd(json!(["set_property", "pause", paused]))
                    .await?;
            }
            Ok(())
        })
    }

    fn seek_ms<'a>(&'a mut self, position_ms: u64) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            if self.writer.is_some() {
                let secs = position_ms as f64 / 1000.0;
                self.send_cmd(json!(["seek", secs, "absolute"])).await?;
            }
            Ok(())
        })
    }

    fn set_volume<'a>(&'a mut self, volume: f64) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            self.volume = volume.clamp(0.0, 1.0);
            if self.writer.is_some() {
                let pct = (self.volume * 100.0).round();
                self.send_cmd(json!(["set_property", "volume", pct]))
                    .await?;
            }
            Ok(())
        })
    }

    fn stop<'a>(&'a mut self) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            if self.writer.is_some() {
                self.send_cmd(json!(["stop"])).await?;
            }
            Ok(())
        })
    }

    fn shutdown<'a>(&'a mut self) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.cleanup_child().await;
        })
    }
}

impl Drop for MpvBackend {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.ipc_path);
    }
}

fn handle_mpv_message(val: &Value, tx: &mpsc::UnboundedSender<BackendEvent>) {
    let Some(event) = val.get("event").and_then(Value::as_str) else {
        return;
    };
    match event {
        "property-change" => {
            let name = val.get("name").and_then(Value::as_str).unwrap_or("");
            match name {
                "time-pos" => {
                    if let Some(secs) = val.get("data").and_then(Value::as_f64)
                        && secs >= 0.0
                    {
                        let _ = tx.send(BackendEvent::PositionMs((secs * 1000.0) as u64));
                    }
                }
                "pause" => {
                    if let Some(paused) = val.get("data").and_then(Value::as_bool) {
                        let _ = tx.send(BackendEvent::Paused(paused));
                    }
                }
                _ => {}
            }
        }
        "end-file" => {
            let reason = val.get("reason").and_then(Value::as_str).unwrap_or("");
            if reason == "eof" {
                let _ = tx.send(BackendEvent::TrackEnded);
            } else if reason == "error" {
                let err = val
                    .get("file_error")
                    .and_then(Value::as_str)
                    .unwrap_or("playback error");
                let _ = tx.send(BackendEvent::Error(err.to_string()));
            }
        }
        _ => {}
    }
}
