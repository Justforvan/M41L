//! Bounded size-rotating log sink.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tracing_subscriber::fmt::MakeWriter;

use super::{MAX_LOG_FILES, MAX_LOG_FILE_BYTES};
use crate::error::CoreError;

const LOG_FILE_NAME: &str = "m41-mail.log";

#[derive(Debug)]
pub(super) struct RotatingState {
    dir: PathBuf,
    base_name: String,
    max_bytes: u64,
    max_files: usize,
    current_size: u64,
    file: Option<File>,
}

/// Thread-safe bounded size-rotating log sink (`<= max_bytes * max_files`).
#[derive(Debug, Clone)]
pub struct RotatingLogWriter {
    pub(super) state: Arc<Mutex<RotatingState>>,
}

impl RotatingLogWriter {
    /// Creates a rotating log writer in `dir` with the production `5 MB x 3` cap.
    pub fn new(dir: impl Into<PathBuf>) -> Result<Self, CoreError> {
        Self::with_limits(dir, MAX_LOG_FILE_BYTES, MAX_LOG_FILES)
    }

    /// Creates a rotating log writer with explicit byte and file count limits.
    pub fn with_limits(
        dir: impl Into<PathBuf>,
        max_bytes: u64,
        max_files: usize,
    ) -> Result<Self, CoreError> {
        let dir = dir.into();
        fs::create_dir_all(&dir).map_err(|err| CoreError::from_io("create_logs_dir", &err))?;

        let active_path = dir.join(LOG_FILE_NAME);
        let current_size = fs::metadata(&active_path).map(|m| m.len()).unwrap_or(0);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&active_path)
            .map_err(|err| CoreError::from_io("open_log_file", &err))?;

        Ok(Self {
            state: Arc::new(Mutex::new(RotatingState {
                dir,
                base_name: LOG_FILE_NAME.to_string(),
                max_bytes: max_bytes.max(128),
                max_files: max_files.max(1),
                current_size,
                file: Some(file),
            })),
        })
    }

    /// Writes a single redacted line atomically under one lock acquisition (used by the panic hook).
    pub fn write_line(&self, line: &str) {
        let mut line_bytes = Vec::with_capacity(line.len() + 1);
        line_bytes.extend_from_slice(line.as_bytes());
        line_bytes.push(b'\n');

        let mut guard = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let _ = guard.write_bounded(&line_bytes);
        if let Some(file) = guard.file.as_mut() {
            let _ = file.flush();
        }
    }

    /// Returns the path to the active log file.
    pub fn active_log_path(&self) -> PathBuf {
        let guard = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.dir.join(&guard.base_name)
    }
}

/// Guard implementing `std::io::Write` for `tracing_subscriber`.
pub struct RotatingLogGuard {
    state: Arc<Mutex<RotatingState>>,
}

impl<'a> MakeWriter<'a> for RotatingLogWriter {
    type Writer = RotatingLogGuard;

    fn make_writer(&'a self) -> Self::Writer {
        RotatingLogGuard {
            state: Arc::clone(&self.state),
        }
    }
}

impl Write for RotatingLogGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Recover from poisoned mutex so panic diagnostics still land on disk.
        let mut guard = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Err(_err) = guard.write_bounded(buf) {
            // Never panic or propagate fatal errors from diagnostic log sinks.
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut guard = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(file) = guard.file.as_mut() {
            let _ = file.flush();
        }
        Ok(())
    }
}

impl RotatingState {
    fn write_bounded(&mut self, buf: &[u8]) -> io::Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let max_bytes = self.max_bytes as usize;
        let payload = if buf.len() > max_bytes {
            let mut end = max_bytes;
            while end > 0 && (buf[end] & 0xC0) == 0x80 {
                end -= 1;
            }
            if end == 0 { &buf[..max_bytes] } else { &buf[..end] }
        } else {
            buf
        };

        if self.current_size > 0
            && self.current_size.saturating_add(payload.len() as u64) > self.max_bytes
        {
            self.rotate()?;
        }

        if self.file.is_none() {
            let active = self.dir.join(&self.base_name);
            self.file = Some(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(active)?,
            );
        }

        if let Some(file) = self.file.as_mut() {
            file.write_all(payload)?;
            self.current_size = self.current_size.saturating_add(payload.len() as u64);
        }
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        if let Some(mut file) = self.file.take() {
            let _ = file.flush();
        }

        if self.max_files <= 1 {
            let active = self.dir.join(&self.base_name);
            self.file = Some(
                OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(active)?,
            );
            self.current_size = 0;
            return Ok(());
        }

        // Propagate remove/rename errors before opening active with `truncate(true)` so locked backups never wipe active logs.
        let oldest = self.backup_path(self.max_files - 1);
        if oldest.exists() {
            fs::remove_file(&oldest)?;
        }

        for idx in (1..self.max_files - 1).rev() {
            let src = self.backup_path(idx);
            let dst = self.backup_path(idx + 1);
            if src.exists() {
                fs::rename(&src, &dst)?;
            }
        }

        let active = self.dir.join(&self.base_name);
        if active.exists() {
            let first_backup = self.backup_path(1);
            fs::rename(&active, &first_backup)?;
        }
        // Active log was moved away; reset size before reopening so an open error cannot cause repeated rotations.
        self.current_size = 0;

        self.file = Some(
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(active)?,
        );
        Ok(())
    }

    fn backup_path(&self, index: usize) -> PathBuf {
        self.dir.join(format!("{}.{index}", self.base_name))
    }
}
