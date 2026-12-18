use crate::skyd::{default_socket_path, FrameResp, SkydClient};
use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use jpeg_encoder::{ColorType, Encoder};
use percept::{
    diff_snapshots, format_compact, resolve_ref, resolve_text, AtspiClient, ReadOptions,
    TreeSnapshot,
};
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::time::Instant;

pub const DEFAULT_MAX_W: u64 = 960;
pub const DEFAULT_QUALITY: u64 = 55;

pub struct AppState {
    pub skyd: SkydClient,
    pub atspi: AtspiClient,
    pub last_snap: Option<TreeSnapshot>,
    snap_cache: PathBuf,
}

impl AppState {
    pub fn new() -> Self {
        let uid = unsafe { libc::getuid() };
        let run_dir = PathBuf::from(format!("/run/user/{}", uid));
        let snap_cache = if run_dir.exists() {
            run_dir.join("skymcp_snap.json")
        } else {
            PathBuf::from(format!("/tmp/skymcp_snap_{}.json", uid))
        };
        Self {
            skyd: SkydClient::new(default_socket_path()),
            atspi: AtspiClient::new(),
            last_snap: None,
            snap_cache,
        }
    }

    pub fn load_snap_if_needed(&mut self) -> Option<&TreeSnapshot> {
        if self.last_snap.is_none() {
            if let Ok(bytes) = std::fs::read(&self.snap_cache) {
                if let Ok(snap) = serde_json::from_slice::<TreeSnapshot>(&bytes) {
                    self.last_snap = Some(snap);
                }
            }
        }
        self.last_snap.as_ref()
    }

    pub fn save_snap(&mut self, snap: TreeSnapshot) {
        if let Ok(bytes) = serde_json::to_vec(&snap) {
            let _ = std::fs::write(&self.snap_cache, bytes);
        }
        self.last_snap = Some(snap);
    }
}

pub fn tools_list() -> Value {
    json!({
        "tools": [
            {
                "name": "read",
                "description": "Read the focused/active window's UI accessibility tree (AT-SPI) as a compact text list of visible interactive elements and text with [ref] IDs and screen coordinates (Wayland workarea-adjusted to match screenshot/act screen space). Pass `all: true` or `window: \"*\"` to read all desktop windows. Much faster and cheaper than an image.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "app": { "type": "string", "description": "Optional app name filter (case-insensitive substring)." },
                        "window": { "type": "string", "description": "Optional window title filter (case-insensitive substring), or \"*\" / \"all\" for all desktop windows. Omit to read only the focused/active window." },
                        "all": { "type": "boolean", "default": false, "description": "Include all visible desktop windows instead of only the focused/active window." },
                        "interactive_only": { "type": "boolean", "default": false, "description": "Only return interactive elements (buttons, inputs, links, etc.)." },
                        "max_elements": { "type": "integer", "default": 120, "description": "Max elements to return (default 120)." },
                        "format": { "type": "string", "enum": ["compact", "json"], "default": "compact" }
                    }
                }
            },
            {
                "name": "screen",
                "description": "Capture the current screen as a JPEG image (default 960x540). Coordinates in `act` default to this same 960x540 image space when using x,y. Prefer `read` when AT-SPI text is sufficient.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "max_w": { "type": "integer", "default": 960, "description": "Max output width in pixels (default 960 gives 960x540)." },
                        "quality": { "type": "integer", "default": 55, "description": "JPEG quality 1-100 (default 55)." },
                        "only_if_changed": { "type": "boolean", "default": false, "description": "If true and the screen has not changed since the last frame, omit the image." },
                        "region": {
                            "type": "object",
                            "description": "Optional crop rectangle {x, y, w, h} in 960x540 image coordinates (or screen pixels if space='screen'). Crops from full-res.",
                            "properties": {
                                "x": { "type": "number" },
                                "y": { "type": "number" },
                                "w": { "type": "number" },
                                "h": { "type": "number" }
                            },
                            "required": ["x", "y", "w", "h"]
                        },
                        "space": { "type": "string", "enum": ["image", "screen"], "default": "image", "description": "Coordinate space for `region` (default 'image' = 960x540)." }
                    }
                }
            },
            {
                "name": "act",
                "description": "Execute a batch of input actions in a single round trip. Actions can target elements by `ref` (from `read`), `text` (visible label), or `x,y` (960x540 image space). Returns a compact AT-SPI text diff by default; set `then_screen: true` only when you need an image.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "actions": {
                            "type": "array",
                            "description": "Sequence of actions to execute in order.",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "t": {
                                        "type": "string",
                                        "enum": ["click", "double_click", "right_click", "move", "type", "key", "scroll", "drag", "wait_change", "wait_stable", "open_url"]
                                    },
                                    "ref": { "type": "integer", "description": "Element ref ID from `read`." },
                                    "target": { "type": "string", "description": "Optional visible text target (e.g. for `type` with `ref`/`target` + `text`)." },
                                    "x": { "type": "number" },
                                    "y": { "type": "number" },
                                    "x1": { "type": "number" },
                                    "y1": { "type": "number" },
                                    "x2": { "type": "number" },
                                    "y2": { "type": "number" },
                                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                                    "n": { "type": "integer" },
                                    "text": { "type": "string", "description": "For `type`: text to type. For `click`/`move`/etc.: visible label to target if `x,y` and `ref` are omitted." },
                                    "keys": { "type": "string", "description": "Key or combo like 'Return', 'ctrl+t', 'alt+Tab'." },
                                    "url": { "type": "string", "description": "URL for `open_url`." },
                                    "dx": { "type": "integer" },
                                    "dy": { "type": "integer" },
                                    "quiet_ms": { "type": "integer" },
                                    "timeout_ms": { "type": "integer" },
                                    "space": { "type": "string", "enum": ["image", "screen"] }
                                },
                                "required": ["t"]
                            }
                        },
                        "window": { "type": "string", "description": "Window title filter used to find `text` targets. Use it when `read` picks the wrong window. The window must be in front: clicks go to whatever is on screen." },
                        "then_read": { "type": "boolean", "default": true, "description": "Return a compact AT-SPI text diff after executing the batch (default true)." },
                        "then_screen": { "type": "boolean", "default": false, "description": "Return a fresh screen image after executing the batch (default false)." },
                        "settle_ms": { "type": "integer", "default": 900, "description": "Max ms to wait for frame-diff settle when explicitly specified (0 skips extra wait)." },
                        "max_w": { "type": "integer", "default": 960 },
                        "quality": { "type": "integer", "default": 55 }
                    },
                    "required": ["actions"]
                }
            },
            {
                "name": "batch_screens",
                "description": "Execute actions step-by-step and return a small low-res (640x360) image after each step to observe transitions.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "actions": {
                            "type": "array",
                            "items": { "type": "object" }
                        },
                        "window": { "type": "string", "description": "Window title filter used to find `text` targets." },
                        "every": { "type": "boolean", "default": true, "description": "Capture a small frame after every action (default true)." }
                    },
                    "required": ["actions"]
                }
            }
        ]
    })
}

fn ensure_image_space(obj: &mut Map<String, Value>) {
    if !obj.contains_key("space") {
        obj.insert("space".to_string(), json!("image"));
    }
}

async fn resolve_target_coords(
    state: &mut AppState,
    ref_id: Option<usize>,
    text_query: Option<&str>,
    window: Option<&str>,
) -> Result<(i32, i32)> {
    state.load_snap_if_needed();
    if let Some(r) = ref_id {
        if let Some(snap) = &state.last_snap {
            if let Some(el) = resolve_ref(snap, r) {
                return Ok((el.cx, el.cy));
            }
        }
        let snap = state.atspi.snapshot(&ReadOptions::default()).await?;
        let found = resolve_ref(&snap, r).map(|el| (el.cx, el.cy));
        state.save_snap(snap);
        return found.with_context(|| format!("element ref {} not found in AT-SPI tree", r));
    }

    if let Some(q) = text_query {
        // A named window is always read fresh: the cached snapshot may be another window.
        if let Some(snap) = state.last_snap.as_ref().filter(|_| window.is_none()) {
            if let Some(el) = resolve_text(snap, q) {
                return Ok((el.cx, el.cy));
            }
        }
        let opts = ReadOptions {
            window: window.map(str::to_string),
            ..ReadOptions::default()
        };
        let snap = state.atspi.snapshot(&opts).await?;
        let found = resolve_text(&snap, q).map(|el| (el.cx, el.cy));
        state.save_snap(snap);
        return found.with_context(|| format!("element matching text {:?} not found in AT-SPI tree", q));
    }

    bail!("missing target ref, text, or x/y coordinates")
}

pub async fn translate_actions(state: &mut AppState, raw_actions: &[Value],
    window: Option<&str>,
) -> Result<Vec<Value>> {
    let mut out_list = Vec::with_capacity(raw_actions.len());
    for act in raw_actions {
        let obj = act
            .as_object()
            .context("each action must be a JSON object")?;
        let t = obj
            .get("t")
            .and_then(|v| v.as_str())
            .context("action missing string field 't'")?;

        if t == "type" {
            let ref_id = obj.get("ref").and_then(|v| v.as_u64()).map(|n| n as usize);
            let target_txt = obj.get("target").and_then(|v| v.as_str());
            if ref_id.is_some() || target_txt.is_some() {
                let (cx, cy) = resolve_target_coords(state, ref_id, target_txt, window).await?;
                out_list.push(json!({
                    "t": "click",
                    "x": cx,
                    "y": cy,
                    "button": "left",
                    "n": 1,
                    "space": "screen"
                }));
            }
            let mut out = obj.clone();
            out.remove("ref");
            out.remove("target");
            out_list.push(Value::Object(out));
            continue;
        }

        let mut out = obj.clone();
        match t {
            "double_click" | "right_click" | "click" | "move" | "scroll" => {
                let ref_id = obj.get("ref").and_then(|v| v.as_u64()).map(|n| n as usize);
                let text_q = obj.get("text").and_then(|v| v.as_str());
                if ref_id.is_some() || (text_q.is_some() && !obj.contains_key("x")) {
                    let (cx, cy) = resolve_target_coords(state, ref_id, text_q, window).await?;
                    out.insert("x".to_string(), json!(cx));
                    out.insert("y".to_string(), json!(cy));
                    out.insert("space".to_string(), json!("screen"));
                    out.remove("ref");
                    out.remove("text");
                } else {
                    ensure_image_space(&mut out);
                }

                if t == "double_click" {
                    out.insert("t".to_string(), json!("click"));
                    out.insert("button".to_string(), json!("left"));
                    out.insert("n".to_string(), json!(2));
                } else if t == "right_click" {
                    out.insert("t".to_string(), json!("click"));
                    out.insert("button".to_string(), json!("right"));
                    out.insert("n".to_string(), json!(1));
                }
            }
            "drag" => {
                ensure_image_space(&mut out);
            }
            "key" | "wait_change" | "wait_stable" | "open_url" => {}
            other => bail!("unsupported action type '{}'", other),
        }
        out_list.push(Value::Object(out));
    }
    Ok(out_list)
}

fn crop_region_from_b64(
    b64: &str,
    rx: u32,
    ry: u32,
    rw: u32,
    rh: u32,
    quality: u8,
) -> Result<(String, u32, u32, u32, u32, u32, u32)> {
    let bytes = B64.decode(b64).context("decode full-res base64 jpeg")?;
    let img = image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg)
        .context("decode full-res jpeg")?;
    let full_w = img.width();
    let full_h = img.height();

    let x = rx.min(full_w.saturating_sub(1));
    let y = ry.min(full_h.saturating_sub(1));
    let w = rw.max(1).min(full_w - x);
    let h = rh.max(1).min(full_h - y);

    let cropped = img.crop_imm(x, y, w, h).to_rgb8();
    let cw = cropped.width();
    let ch = cropped.height();
    let mut out = Vec::with_capacity((cw * ch) as usize / 2);
    let enc = Encoder::new(&mut out, quality.clamp(1, 100));
    enc.encode(cropped.as_raw(), cw as u16, ch as u16, ColorType::Rgb)
        .context("encode cropped jpeg")?;
    Ok((B64.encode(out), cw, ch, x, y, full_w, full_h))
}

fn image_block(b64: String) -> Value {
    json!({
        "type": "image",
        "data": b64,
        "mimeType": "image/jpeg"
    })
}

fn text_block(text: String) -> Value {
    json!({
        "type": "text",
        "text": text
    })
}

fn format_frame_meta(f: &FrameResp, capture_ms: f64) -> String {
    format!(
        "frame_id={} w={} h={} scale={} age_ms={} capture_ms={:.2}",
        f.frame_id, f.w, f.h, f.scale, f.age_ms, capture_ms
    )
}

pub async fn handle_read(state: &mut AppState, args: &Value) -> Result<Value> {
    let opts = ReadOptions {
        app: args.get("app").and_then(|v| v.as_str()).map(str::to_string),
        window: args.get("window").and_then(|v| v.as_str()).map(str::to_string),
        all_windows: args.get("all").and_then(|v| v.as_bool()).unwrap_or(false),
        interactive_only: args
            .get("interactive_only")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        max_elements: args
            .get("max_elements")
            .and_then(|v| v.as_u64())
            .unwrap_or(120) as usize,
        max_depth: 22,
    };
    let format = args
        .get("format")
        .and_then(|v| v.as_str())
        .unwrap_or("compact");

    let snap = state.atspi.snapshot(&opts).await?;
    let out = if format == "json" {
        serde_json::to_string(&snap)?
    } else {
        format_compact(&snap)
    };
    state.save_snap(snap);

    Ok(json!({
        "content": [text_block(out)],
        "isError": false
    }))
}

pub async fn handle_screen(state: &mut AppState, args: &Value) -> Result<Value> {
    let max_w = args
        .get("max_w")
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_MAX_W) as u32;
    let quality = args
        .get("quality")
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_QUALITY) as u8;
    let only_if_changed = args
        .get("only_if_changed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let space = args
        .get("space")
        .and_then(|v| v.as_str())
        .unwrap_or("image");

    if let Some(reg) = args.get("region").and_then(|v| v.as_object()) {
        let rx = reg.get("x").and_then(|v| v.as_f64()).context("region.x required")?;
        let ry = reg.get("y").and_then(|v| v.as_f64()).context("region.y required")?;
        let rw = reg.get("w").and_then(|v| v.as_f64()).context("region.w required")?;
        let rh = reg.get("h").and_then(|v| v.as_f64()).context("region.h required")?;

        let t0 = Instant::now();
        let (frame, _) = state.skyd.frame(0, quality.max(80), None).await?;
        let b64 = frame.jpeg_b64.context("skyd returned no image for full-res frame")?;

        let (sx, sy, sw, sh) = if space == "screen" {
            let factor = 1.0 / frame.scale.max(0.01);
            (
                (rx * factor).round().max(0.0) as u32,
                (ry * factor).round().max(0.0) as u32,
                (rw * factor).round().max(1.0) as u32,
                (rh * factor).round().max(1.0) as u32,
            )
        } else {
            let factor = frame.w as f64 / max_w.max(1) as f64;
            (
                (rx * factor).round().max(0.0) as u32,
                (ry * factor).round().max(0.0) as u32,
                (rw * factor).round().max(1.0) as u32,
                (rh * factor).round().max(1.0) as u32,
            )
        };

        let (crop_b64, cw, ch, cx, cy, fw, fh) =
            tokio::task::spawn_blocking(move || crop_region_from_b64(&b64, sx, sy, sw, sh, quality))
                .await??;
        let capture_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let info = format!(
            "frame_id={} w={} h={} scale=1.0 crop=({},{},{},{}) full={}x{} age_ms={} capture_ms={:.2}",
            frame.frame_id, cw, ch, cx, cy, cw, ch, fw, fh, frame.age_ms, capture_ms
        );
        return Ok(json!({
            "content": [image_block(crop_b64), text_block(info)],
            "isError": false
        }));
    }

    let since = if only_if_changed {
        state.skyd.last_frame_id
    } else {
        None
    };

    let (frame, capture_ms) = state.skyd.frame(max_w, quality, since).await?;
    if !frame.changed {
        let info = format!("unchanged {}", format_frame_meta(&frame, capture_ms));
        return Ok(json!({
            "content": [text_block(info)],
            "isError": false
        }));
    }

    let b64 = frame
        .jpeg_b64
        .clone()
        .context("skyd returned changed=true without jpeg_b64")?;
    let info = format_frame_meta(&frame, capture_ms);
    Ok(json!({
        "content": [image_block(b64), text_block(info)],
        "isError": false
    }))
}

pub async fn handle_act(state: &mut AppState, args: &Value) -> Result<Value> {
    let raw_actions = args
        .get("actions")
        .and_then(|v| v.as_array())
        .context("act requires 'actions' array")?;
    let then_read = args
        .get("then_read")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let window = args.get("window").and_then(|v| v.as_str());
    let then_screen = args
        .get("then_screen")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let explicit_settle = args.get("settle_ms").and_then(|v| v.as_u64());
    let max_w = args
        .get("max_w")
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_MAX_W) as u32;
    let quality = args
        .get("quality")
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_QUALITY) as u8;

    let translated = translate_actions(state, raw_actions, window).await?;
    let pre_snap = state.load_snap_if_needed().cloned();
    let pre_frame_id = state.skyd.last_frame_id;

    let (mut resp, mut total_ms) = state
        .skyd
        .act(&translated, then_screen, max_w, quality)
        .await?;

    if then_screen {
        if let Some(target_settle) = explicit_settle {
            let changed_already = match (pre_frame_id, &resp.frame) {
                (Some(pre), Some(f)) => f.frame_id != pre,
                _ => false,
            };
            let last_was_wait = matches!(
                translated
                    .last()
                    .and_then(|v| v.get("t"))
                    .and_then(|v| v.as_str()),
                Some("wait_change" | "wait_stable" | "open_url")
            );
            if !changed_already && !last_was_wait && target_settle > 120 {
                let extra = target_settle - 120;
                let (wait_resp, extra_ms) = state
                    .skyd
                    .act(
                        &[json!({ "t": "wait_change", "timeout_ms": extra })],
                        true,
                        max_w,
                        quality,
                    )
                    .await?;
                resp.timings_ms.settle +=
                    wait_resp.timings_ms.inject + wait_resp.timings_ms.settle;
                resp.frame = wait_resp.frame;
                total_ms += extra_ms;
            }
        }
    }

    let capture_ms = (total_ms - resp.timings_ms.inject - resp.timings_ms.settle).max(0.0);
    let mut content = Vec::new();
    let frame_info = if let Some(f) = resp.frame {
        let meta = format!(
            "frame_id={} w={} h={} scale={} age_ms={}",
            f.frame_id, f.w, f.h, f.scale, f.age_ms
        );
        if let Some(b64) = f.jpeg_b64 {
            content.push(image_block(b64));
        }
        meta
    } else {
        "frame=none".to_string()
    };

    let mut summary = format!(
        "done={} inject_ms={:.2} settle_ms={:.2} capture_ms={:.2} total_ms={:.2} {}",
        resp.done,
        resp.timings_ms.inject,
        resp.timings_ms.settle,
        capture_ms,
        total_ms,
        frame_info
    );

    if then_read {
        let opts = ReadOptions {
            window: window.map(str::to_string),
            ..ReadOptions::default()
        };
        if let Ok(curr_snap) = state.atspi.snapshot(&opts).await {
            let diff = diff_snapshots(pre_snap.as_ref(), &curr_snap);
            state.save_snap(curr_snap);
            summary.push('\n');
            summary.push_str(&diff);
        }
    }

    content.push(text_block(summary));

    Ok(json!({
        "content": content,
        "isError": false
    }))
}

pub async fn handle_batch_screens(state: &mut AppState, args: &Value) -> Result<Value> {
    let raw_actions = args
        .get("actions")
        .and_then(|v| v.as_array())
        .context("batch_screens requires 'actions' array")?;
    let every = args
        .get("every")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let mut content = Vec::new();
    let mut total_inject = 0.0;
    let mut total_settle = 0.0;
    let mut total_ms = 0.0;
    let count = raw_actions.len();

    let window = args.get("window").and_then(|v| v.as_str());
    let translated = translate_actions(state, raw_actions, window).await?;
    for (idx, act) in translated.into_iter().enumerate() {
        let want_frame = every || idx + 1 == count;
        let (resp, step_ms) = state.skyd.act(&[act], want_frame, 640, 45).await?;
        total_inject += resp.timings_ms.inject;
        total_settle += resp.timings_ms.settle;
        total_ms += step_ms;
        if let Some(f) = resp.frame {
            if let Some(b64) = f.jpeg_b64 {
                content.push(image_block(b64));
            }
        }
    }

    let capture_ms = (total_ms - total_inject - total_settle).max(0.0);
    content.push(text_block(format!(
        "steps={} inject_ms={:.2} settle_ms={:.2} capture_ms={:.2} total_ms={:.2}",
        count, total_inject, total_settle, capture_ms, total_ms
    )));

    Ok(json!({
        "content": content,
        "isError": false
    }))
}

pub async fn call_tool(state: &mut AppState, name: &str, args: &Value) -> Value {
    let res = match name {
        "read" => handle_read(state, args).await,
        "screen" => handle_screen(state, args).await,
        "act" => handle_act(state, args).await,
        "batch_screens" => handle_batch_screens(state, args).await,
        other => Err(anyhow::anyhow!("unknown tool '{}'", other)),
    };

    match res {
        Ok(v) => v,
        Err(e) => json!({
            "content": [text_block(format!("error: {:#}", e))],
            "isError": true
        }),
    }
}
