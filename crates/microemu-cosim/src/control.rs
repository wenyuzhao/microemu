use anyhow::{Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

/// Client for `esp-emu --control-tcp` newline-delimited host control channel.
#[derive(Debug, Clone)]
pub struct ControlClient {
    addr: String,
}

impl ControlClient {
    pub fn new(addr: impl Into<String>) -> Self {
        Self { addr: addr.into() }
    }

    pub async fn command(&self, cmd: &str) -> Result<String> {
        let stream = TcpStream::connect(&self.addr)
            .await
            .with_context(|| format!("connecting to esp-emu control TCP at {}", self.addr))?;
        let _ = stream.set_nodelay(true);
        let (reader, mut writer) = stream.into_split();
        writer.write_all(cmd.trim_end().as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;

        let mut buf_reader = BufReader::new(reader);
        let mut line = String::new();
        buf_reader.read_line(&mut line).await?;
        Ok(line.trim().to_string())
    }

    pub async fn ping(&self) -> Result<String> {
        self.command("ping").await
    }

    pub async fn reset(&self, soft: bool) -> Result<String> {
        if soft {
            self.command("reset --soft").await
        } else {
            self.command("reset").await
        }
    }

    pub async fn set_en(&self, high: bool) -> Result<String> {
        self.command(if high { "en high" } else { "en low" }).await
    }

    pub async fn sd_eject(&self, target: Option<&str>) -> Result<String> {
        match target {
            Some(t) => self.command(&format!("sd eject {t}")).await,
            None => self.command("sd eject").await,
        }
    }

    pub async fn sd_insert(&self, spec: &str) -> Result<String> {
        self.command(&format!("sd insert {spec}")).await
    }
}
