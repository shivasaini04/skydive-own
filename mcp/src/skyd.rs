use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;

pub fn default_socket_path() -> PathBuf {
    if let Ok(p) = std::env::var("SKYD_SOCK") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/run/user/{}/skyd.sock", uid))
}

#[derive(Debug, Clone, Deserialize)]
pub struct FrameResp {
    pub frame_id: u64,
    pub w: u32,
    pub h: u32,
    pub scale: f64,
    pub changed: bool,
    pub age_ms: u64,
    pub jpeg_b64: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TimingsMs {
    pub inject: f64,
    pub settle: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ActResp {
    pub done: usize,
    pub timings_ms: TimingsMs,
    pub frame: Option<FrameResp>,
}

struct SkydConn {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl SkydConn {
    async fn connect(path: &PathBuf) -> Result<Self> {
        let stream = UnixStream::connect(path).await.with_context(|| {
            if path.exists() {
                format!(
                    "failed to connect to skyd at {} (socket exists but skyd is not running; start with `(setsid nohup target/release/skyd > hands/skyd.log 2>&1 &)`)",
                    path.display()
                )
            } else {
                format!(
                    "failed to connect to skyd at {} (not running; start with `(setsid nohup target/release/skyd > hands/skyd.log 2>&1 &)`)",
                    path.display()
                )
            }
        })?;
        let (r, writer) = stream.into_split();
        Ok(Self {
            reader: BufReader::new(r),
            writer,
        })
    }

    async fn roundtrip(&mut self, line: &str) -> Result<String> {
        self.writer.write_all(line.as_bytes()).await?;
        self.writer.write_all(b"\n").await?;
        self.writer.flush().await?;
        let mut resp = String::new();
        let n = self.reader.read_line(&mut resp).await?;
        if n == 0 {
            bail!("skyd closed connection");
        }
        Ok(resp)
    }
}

pub struct SkydClient {
    sock_path: PathBuf,
    conn: Option<SkydConn>,
    pub last_frame_id: Option<u64>,
    pub last_scale: f64,
}

impl SkydClient {
    pub fn new(sock_path: PathBuf) -> Self {
        Self {
            sock_path,
            conn: None,
            last_frame_id: None,
            last_scale: 1.5,
        }
    }

    async fn ensure_conn(&mut self) -> Result<&mut SkydConn> {
        if self.conn.is_none() {
            self.conn = Some(SkydConn::connect(&self.sock_path).await?);
        }
        Ok(self.conn.as_mut().unwrap())
    }

    pub async fn request(&mut self, payload: &Value) -> Result<Value> {
        let line = serde_json::to_string(payload)?;
        for attempt in 0..2 {
            let conn = self.ensure_conn().await?;
            match conn.roundtrip(&line).await {
                Ok(resp_line) => {
                    let v: Value = serde_json::from_str(resp_line.trim())
                        .with_context(|| "invalid JSON from skyd")?;
                    if v.get("ok").and_then(|b| b.as_bool()) != Some(true) {
                        let err = v
                            .get("error")
                            .and_then(|e| e.as_str())
                            .unwrap_or("unknown skyd error");
                        return Err(anyhow!("skyd error: {}", err));
                    }
                    return Ok(v);
                }
                Err(e) if attempt == 0 => {
                    self.conn = None;
                    let _ = e;
                }
                Err(e) => {
                    self.conn = None;
                    return Err(e);
                }
            }
        }
        unreachable!()
    }

    pub async fn ping(&mut self) -> Result<(Value, f64)> {
        let t0 = Instant::now();
        let resp = self.request(&json!({ "op": "ping" })).await?;
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok((resp, ms))
    }

    pub async fn frame(
        &mut self,
        max_w: u32,
        quality: u8,
        since: Option<u64>,
    ) -> Result<(FrameResp, f64)> {
        let t0 = Instant::now();
        let req = json!({
            "op": "frame",
            "max_w": max_w,
            "quality": quality,
            "since": since,
        });
        let resp = self.request(&req).await?;
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let frame: FrameResp = serde_json::from_value(resp)?;
        self.last_frame_id = Some(frame.frame_id);
        if frame.scale > 0.0 {
            self.last_scale = frame.scale;
        }
        Ok((frame, ms))
    }

    pub async fn act(
        &mut self,
        actions: &[Value],
        return_frame: bool,
        max_w: u32,
        quality: u8,
    ) -> Result<(ActResp, f64)> {
        let t0 = Instant::now();
        let req = json!({
            "op": "act",
            "actions": actions,
            "return_frame": return_frame,
            "max_w": max_w,
            "quality": quality,
        });
        let resp = self.request(&req).await?;
        let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let act_resp: ActResp = serde_json::from_value(resp)?;
        if let Some(f) = &act_resp.frame {
            self.last_frame_id = Some(f.frame_id);
            if f.scale > 0.0 {
                self.last_scale = f.scale;
            }
        }
        Ok((act_resp, total_ms))
    }
}
