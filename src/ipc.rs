use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::net::UnixStream;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IpcCommand {
    Toggle,
    Retranslate,
    Dismiss,
    Status,
    Quit,
}

impl IpcCommand {
    pub fn as_line(self) -> &'static str {
        match self {
            IpcCommand::Toggle => "toggle",
            IpcCommand::Retranslate => "retranslate",
            IpcCommand::Dismiss => "dismiss",
            IpcCommand::Status => "status",
            IpcCommand::Quit => "quit",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "toggle" => Some(IpcCommand::Toggle),
            "retranslate" => Some(IpcCommand::Retranslate),
            "dismiss" => Some(IpcCommand::Dismiss),
            "status" => Some(IpcCommand::Status),
            "quit" => Some(IpcCommand::Quit),
            _ => None,
        }
    }
}

pub fn socket_path() -> PathBuf {
    if let Some(dir) = dirs::runtime_dir() {
        return dir.join("omalate.sock");
    }
    let uid = std::env::var("UID").unwrap_or_else(|_| "1000".to_string());
    PathBuf::from(format!("/tmp/omalate-{uid}.sock"))
}

/// Bind the Unix socket listener, removing a stale socket file if no daemon answers.
pub fn bind_listener() -> Result<StdUnixListener> {
    let path = socket_path();
    if path.exists() {
        if StdUnixStream::connect(&path).is_ok() {
            anyhow::bail!("omalate daemon is already running at {}", path.display());
        }
        let _ = fs::remove_file(&path);
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let listener = StdUnixListener::bind(&path)
        .with_context(|| format!("failed to bind Unix socket {}", path.display()))?;
    listener
        .set_nonblocking(true)
        .context("failed to set Unix socket listener nonblocking")?;
    Ok(listener)
}

pub fn send_command(cmd: IpcCommand) -> Result<String> {
    let path = socket_path();
    let mut stream = StdUnixStream::connect(&path)
        .with_context(|| format!("failed to connect to {}", path.display()))?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    writeln!(stream, "{}", cmd.as_line())?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let _ = reader.read_line(&mut line);
    Ok(line.trim().to_string())
}

pub async fn handle_connection(
    stream: UnixStream,
    on_cmd: impl FnOnce(IpcCommand) -> String,
) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = TokioBufReader::new(read_half);
    let mut line = String::new();
    let n = reader.read_line(&mut line).await?;
    if n == 0 {
        return Ok(());
    }
    let resp = match IpcCommand::parse(&line) {
        Some(cmd) => on_cmd(cmd),
        None => "error: unknown command".to_string(),
    };
    write_half.write_all(resp.as_bytes()).await?;
    write_half.write_all(b"\n").await?;
    write_half.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_command_names() {
        for cmd in [
            IpcCommand::Toggle,
            IpcCommand::Retranslate,
            IpcCommand::Dismiss,
            IpcCommand::Status,
            IpcCommand::Quit,
        ] {
            assert_eq!(IpcCommand::parse(cmd.as_line()), Some(cmd));
        }
        assert_eq!(IpcCommand::parse("  TOGGLE\n"), Some(IpcCommand::Toggle));
        assert_eq!(IpcCommand::parse("bogus"), None);
    }
}
