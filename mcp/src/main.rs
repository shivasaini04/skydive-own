mod skyd;
mod tools;

use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use percept::ReadOptions;
use serde_json::{json, Value};
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tools::AppState;

const PROTOCOL_VERSION: &str = "2024-11-05";

async fn run_selftest() -> Result<()> {
    let mut state = AppState::new();
    let sock = skyd::default_socket_path();

    let (ping_resp, ping_ms) = state.skyd.ping().await?;
    println!(
        "ping ok: sock={} session={} fps={} ping_ms={:.2}",
        sock.display(),
        ping_resp["session"].as_str().unwrap_or("unknown"),
        ping_resp["fps"].as_f64().unwrap_or(0.0),
        ping_ms
    );

    // Warm-up + measured screen grab (960x540 default)
    let _ = state
        .skyd
        .frame(tools::DEFAULT_MAX_W as u32, tools::DEFAULT_QUALITY as u8, None)
        .await?;
    let (frame, capture_ms) = state
        .skyd
        .frame(tools::DEFAULT_MAX_W as u32, tools::DEFAULT_QUALITY as u8, None)
        .await?;
    let b64_len = frame.jpeg_b64.as_ref().map_or(0, |s| s.len());
    println!(
        "screen ok: frame_id={} w={} h={} scale={} age_ms={} capture_ms={:.2} b64_bytes={}",
        frame.frame_id, frame.w, frame.h, frame.scale, frame.age_ms, capture_ms, b64_len
    );

    match state.atspi.snapshot(&ReadOptions::default()).await {
        Ok(snap) => {
            println!(
                "read ok: windows={} elements={} read_ms={:.2}",
                snap.windows.len(),
                snap.elements.len(),
                snap.elapsed_ms
            );
        }
        Err(e) => {
            println!("read warn: {:#}", e);
        }
    }

    Ok(())
}

async fn run_cli_call(args: &[String]) -> Result<()> {
    if args.is_empty() {
        bail!("usage: skymcp call <tool> ['<json>'] [--out <image_path>]");
    }
    let tool = &args[0];
    let mut json_arg: Option<String> = None;
    let mut out_path: Option<PathBuf> = std::env::var("SKYMCP_OUT")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let mut i = 1;
    while i < args.len() {
        let a = &args[i];
        if a == "--out" || a == "-o" {
            i += 1;
            let p = args.get(i).context("--out requires a path")?;
            out_path = Some(PathBuf::from(p));
        } else if let Some(p) = a.strip_prefix("--out=") {
            out_path = Some(PathBuf::from(p));
        } else if json_arg.is_none() {
            json_arg = Some(a.clone());
        } else {
            bail!("unexpected argument '{}'", a);
        }
        i += 1;
    }

    let parsed_args: Value = match json_arg {
        Some(ref s) if !s.trim().is_empty() => {
            serde_json::from_str(s).with_context(|| format!("invalid JSON args: {}", s))?
        }
        _ => json!({}),
    };

    let mut state = AppState::new();
    let resp = tools::call_tool(&mut state, tool, &parsed_args).await;
    let is_err = resp
        .get("isError")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let mut img_idx = 0usize;
    if let Some(items) = resp.get("content").and_then(|v| v.as_array()) {
        for item in items {
            match item.get("type").and_then(|v| v.as_str()) {
                Some("text") => {
                    if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                        println!("{}", t);
                    }
                }
                Some("image") => {
                    if let Some(b64) = item.get("data").and_then(|v| v.as_str()) {
                        let bytes = B64.decode(b64).context("decode returned image base64")?;
                        let path = match (&out_path, img_idx) {
                            (Some(p), 0) => p.clone(),
                            (Some(p), n) => {
                                let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("img");
                                let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("jpg");
                                p.with_file_name(format!("{}_{}.{}", stem, n, ext))
                            }
                            (None, 0) => PathBuf::from("/tmp/skymcp_out.jpg"),
                            (None, n) => PathBuf::from(format!("/tmp/skymcp_out_{}.jpg", n)),
                        };
                        std::fs::write(&path, &bytes)
                            .with_context(|| format!("write image to {}", path.display()))?;
                        println!("image_saved={} bytes={}", path.display(), bytes.len());
                        img_idx += 1;
                    }
                }
                _ => {}
            }
        }
    }

    if is_err {
        std::process::exit(1);
    }
    Ok(())
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_err(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

async fn handle_rpc(state: &mut AppState, msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = match msg.get("method").and_then(|v| v.as_str()) {
        Some(m) => m,
        None => {
            return id.map(|i| jsonrpc_err(i, -32600, "missing method"));
        }
    };

    if id.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let id = id.unwrap();
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    let resp = match method {
        "initialize" => jsonrpc_ok(
            id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "skymcp",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        ),
        "ping" => jsonrpc_ok(id, json!({})),
        "tools/list" => jsonrpc_ok(id, tools::tools_list()),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if name.is_empty() {
                jsonrpc_err(id, -32602, "missing tool name")
            } else {
                let res = tools::call_tool(state, name, &args).await;
                jsonrpc_ok(id, res)
            }
        }
        other => jsonrpc_err(id, -32601, &format!("method not found: {}", other)),
    };

    Some(resp)
}

async fn run_mcp_stdio() -> Result<()> {
    let mut state = AppState::new();
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut lines = BufReader::new(stdin).lines();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = jsonrpc_err(Value::Null, -32700, &format!("parse error: {}", e));
                let mut out = serde_json::to_string(&err)?;
                out.push('\n');
                stdout.write_all(out.as_bytes()).await?;
                stdout.flush().await?;
                continue;
            }
        };

        if let Some(resp) = handle_rpc(&mut state, &msg).await {
            let mut out = serde_json::to_string(&resp)?;
            out.push('\n');
            stdout.write_all(out.as_bytes()).await?;
            stdout.flush().await?;
        }
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--selftest") {
        return run_selftest().await;
    }
    if args.first().map(|s| s.as_str()) == Some("call") {
        return run_cli_call(&args[1..]).await;
    }
    run_mcp_stdio().await
}
