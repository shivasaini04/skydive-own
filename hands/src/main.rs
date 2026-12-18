mod frame;
mod keysym;
mod portal;

use anyhow::{bail, Context, Result};
use frame::{spawn_gst_capture, FrameResponse, SharedFrame};
use portal::{PortalSession, SessionStatus};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, Notify, RwLock};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    Ping,
    Abort,
    Frame {
        #[serde(default = "default_max_w")]
        max_w: u32,
        #[serde(default = "default_quality")]
        quality: u8,
        #[serde(default)]
        since: Option<u64>,
    },
    Act {
        actions: Vec<Action>,
        #[serde(default = "default_true")]
        return_frame: bool,
        #[serde(default = "default_max_w")]
        max_w: u32,
        #[serde(default = "default_quality")]
        quality: u8,
    },
}

fn default_max_w() -> u32 {
    1280
}
fn default_quality() -> u8 {
    70
}
fn default_true() -> bool {
    true
}
fn default_button() -> String {
    "left".to_string()
}
fn default_n() -> u32 {
    1
}
fn default_timeout_ms() -> u64 {
    800
}
fn default_quiet_ms() -> u64 {
    300
}
fn default_wait_stable_timeout_ms() -> u64 {
    8000
}

const DEFAULT_STABLE_THRESHOLD: u32 = 12;

#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Action {
    Move {
        x: f64,
        y: f64,
        #[serde(default)]
        space: Option<String>,
    },
    Click {
        x: f64,
        y: f64,
        #[serde(default = "default_button")]
        button: String,
        #[serde(default = "default_n")]
        n: u32,
        #[serde(default)]
        space: Option<String>,
    },
    Type {
        text: String,
    },
    Key {
        keys: String,
    },
    Scroll {
        x: f64,
        y: f64,
        #[serde(default)]
        dy: i32,
        #[serde(default)]
        dx: i32,
        #[serde(default)]
        space: Option<String>,
    },
    Drag {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        #[serde(default = "default_button")]
        button: String,
        #[serde(default)]
        space: Option<String>,
    },
    WaitChange {
        #[serde(default = "default_timeout_ms")]
        timeout_ms: u64,
    },
    WaitStable {
        #[serde(default = "default_quiet_ms")]
        quiet_ms: u64,
        #[serde(default = "default_wait_stable_timeout_ms")]
        timeout_ms: u64,
    },
    OpenUrl {
        url: String,
        #[serde(default = "default_quiet_ms")]
        quiet_ms: u64,
        #[serde(default = "default_wait_stable_timeout_ms")]
        timeout_ms: u64,
    },
}

#[derive(Serialize)]
struct TimingsMs {
    inject: f64,
    settle: f64,
}

#[derive(Serialize)]
struct ActResponse {
    ok: bool,
    done: usize,
    timings_ms: TimingsMs,
    #[serde(skip_serializing_if = "Option::is_none")]
    frame: Option<FrameResponse>,
}

struct AppState {
    mock: bool,
    status: Arc<RwLock<SessionStatus>>,
    shared_frame: Arc<SharedFrame>,
    portal: RwLock<Option<Arc<PortalSession>>>,
    input_lock: Mutex<()>,
    mock_tick: Mutex<u64>,
    abort_seq: AtomicU64,
    abort_notify: Notify,
}

fn socket_path() -> PathBuf {
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/run/user/{}/skyd.sock", uid))
}

fn button_code(name: &str) -> i32 {
    match name.to_ascii_lowercase().as_str() {
        "right" => 273,
        "middle" => 274,
        _ => 272, // left
    }
}

async fn push_mock_frame(shared: &SharedFrame, tick: u64) {
    let w = 1280u32;
    let h = 720u32;
    let mut rgb = vec![24u8; (w * h * 3) as usize];
    // Draw a moving indicator bar so frames differ on mock actions
    let bar_x = ((tick * 47) % (w - 120) as u64) as usize;
    let bar_y = ((tick * 31) % (h - 60) as u64) as usize;
    for y in bar_y..bar_y + 60 {
        for x in bar_x..bar_x + 120 {
            let idx = (y * w as usize + x) * 3;
            rgb[idx] = 40;
            rgb[idx + 1] = 180;
            rgb[idx + 2] = 240;
        }
    }
    shared.push_frame(rgb, w, h, 1920, 1080).await;
}

async fn resolve_coords(
    x: f64,
    y: f64,
    space: &Option<String>,
    shared: &SharedFrame,
    max_w: u32,
) -> (f64, f64) {
    let guard = shared.latest.read().await;
    let (screen_w, screen_h, sx, sy) = if let Some(f) = &*guard {
        if space.as_deref() == Some("image") {
            let (out_w, out_h) = frame::scaled_dims(f.w, f.h, max_w);
            let scale_x = f.screen_w as f64 / out_w as f64;
            let scale_y = f.screen_h as f64 / out_h as f64;
            (f.screen_w, f.screen_h, x * scale_x, y * scale_y)
        } else {
            (f.screen_w, f.screen_h, x, y)
        }
    } else if space.as_deref() == Some("image") {
        (1920, 1080, x * 1.5, y * 1.5)
    } else {
        (1920, 1080, x, y)
    };
    let cx = sx.clamp(0.0, (screen_w.saturating_sub(1)) as f64);
    let cy = sy.clamp(0.0, (screen_h.saturating_sub(1)) as f64);
    (cx, cy)
}

fn is_direct_ascii(ch: char) -> bool {
    matches!(ch, ' '..='~' | '\n' | '\r' | '\t' | '\x08' | '\x1b')
}

struct SavedClipboard {
    mime: String,
    data: Vec<u8>,
}

async fn save_clipboard() -> Option<SavedClipboard> {
    let types_out = tokio::process::Command::new("wl-paste")
        .arg("--list-types")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    if !types_out.status.success() {
        return None;
    }
    let types_str = String::from_utf8_lossy(&types_out.stdout);
    let types: Vec<&str> = types_str
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect();
    if types.is_empty() {
        return None;
    }
    let preferred = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "STRING"];
    let mime = preferred
        .iter()
        .find(|&&p| types.contains(&p))
        .copied()
        .unwrap_or(types[0])
        .to_string();

    let data_out = tokio::process::Command::new("wl-paste")
        .arg("--no-newline")
        .arg("--type")
        .arg(&mime)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    if !data_out.status.success() {
        return None;
    }
    Some(SavedClipboard {
        mime,
        data: data_out.stdout,
    })
}

async fn write_clipboard(mime: &str, data: &[u8]) -> Result<()> {
    let mut child = tokio::process::Command::new("wl-copy")
        .arg("--type")
        .arg(mime)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("failed to spawn wl-copy")?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(data).await;
    }
    let _ = child.wait().await;
    Ok(())
}

async fn restore_clipboard(saved: Option<SavedClipboard>) {
    match saved {
        Some(s) => {
            let _ = write_clipboard(&s.mime, &s.data).await;
        }
        None => {
            if let Ok(mut child) = tokio::process::Command::new("wl-copy")
                .arg("--clear")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                let _ = child.wait().await;
            }
        }
    }
}

async fn paste_unicode_text(
    portal: &PortalSession,
    shared_frame: &SharedFrame,
    text: &str,
) -> Result<()> {
    write_clipboard("text/plain;charset=utf-8", text.as_bytes()).await?;
    tokio::time::sleep(Duration::from_millis(10)).await;
    let pre_id = shared_frame.current_id().await;
    // Ctrl+V
    portal.keysym(0xffe3, true).await?;
    tokio::time::sleep(Duration::from_millis(4)).await;
    portal.keysym(0x0076, true).await?;
    portal.keysym(0x0076, false).await?;
    tokio::time::sleep(Duration::from_millis(2)).await;
    portal.keysym(0xffe3, false).await?;
    // Wait for paste to render (or fallback) before clipboard is restored/overwritten
    if shared_frame.wait_for_change(pre_id, 100).await {
        tokio::time::sleep(Duration::from_millis(25)).await;
    } else {
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    Ok(())
}

async fn type_ascii_chars(
    portal: &PortalSession,
    held_keys: &mut Vec<i32>,
    is_aborted: &(dyn Fn() -> bool + Sync),
    text: &str,
) -> Result<()> {
    for ch in text.chars() {
        if is_aborted() {
            return Ok(());
        }
        let sym = keysym::char_to_keysym(ch);
        portal.keysym(sym, true).await?;
        held_keys.push(sym);
        portal.keysym(sym, false).await?;
        held_keys.pop();
    }
    Ok(())
}

async fn type_text(
    portal: &PortalSession,
    shared_frame: &SharedFrame,
    held_keys: &mut Vec<i32>,
    is_aborted: &(dyn Fn() -> bool + Sync),
    text: &str,
) -> Result<()> {
    if text.chars().all(is_direct_ascii) {
        return type_ascii_chars(portal, held_keys, is_aborted, text).await;
    }

    let saved_clip = save_clipboard().await;
    let is_ctrl_char = |ch: char| matches!(ch, '\n' | '\r' | '\t' | '\x08' | '\x1b');
    let mut chars = text.chars().peekable();
    let mut buf = String::new();
    let res: Result<()> = async {
        while let Some(&c) = chars.peek() {
            if is_aborted() {
                return Ok(());
            }
            let ctrl_mode = is_ctrl_char(c);
            buf.clear();
            while let Some(&nc) = chars.peek() {
                if is_ctrl_char(nc) == ctrl_mode {
                    buf.push(nc);
                    chars.next();
                } else {
                    break;
                }
            }
            if ctrl_mode {
                type_ascii_chars(portal, held_keys, is_aborted, &buf).await?;
            } else {
                paste_unicode_text(portal, shared_frame, &buf).await?;
            }
        }
        Ok(())
    }
    .await;
    restore_clipboard(saved_clip).await;
    res
}

fn is_focus_changing_key(keys: &str) -> bool {
    let parts: Vec<String> = keys
        .split('+')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return false;
    }
    let has_mod = parts[..parts.len() - 1].iter().any(|p| {
        matches!(
            p.as_str(),
            "ctrl" | "control" | "control_l" | "control_r" | "alt" | "alt_l" | "alt_r" | "super" | "super_l" | "super_r" | "meta" | "win"
        )
    });
    if has_mod {
        return true;
    }
    matches!(
        parts.last().map(|s| s.as_str()),
        Some(
            "tab"
                | "return"
                | "enter"
                | "escape"
                | "esc"
                | "f1"
                | "f2"
                | "f3"
                | "f4"
                | "f5"
                | "f6"
                | "f7"
                | "f8"
                | "f9"
                | "f10"
                | "f11"
                | "f12"
                | "super"
                | "super_l"
                | "super_r"
                | "meta"
                | "win"
        )
    )
}

async fn wait_focus_settle(shared_frame: &SharedFrame, pre_id: u64) {
    if shared_frame.wait_for_change(pre_id, 160).await {
        let _ = shared_frame.wait_stable(110, 320, 4).await;
    }
}

async fn wait_type_settle(shared_frame: &SharedFrame) {
    let _ = shared_frame.wait_stable(120, 600, 1).await;
}

/// Runs a wait, returning early if an abort arrives after `my_seq` was read.
async fn unless_aborted<F: std::future::Future>(state: &AppState, my_seq: u64, wait: F) {
    let notified = state.abort_notify.notified();
    tokio::pin!(notified);
    // Register before checking the counter so an abort in between is not missed.
    notified.as_mut().enable();
    if state.abort_seq.load(Ordering::Acquire) != my_seq {
        return;
    }
    tokio::select! {
        _ = notified => {}
        _ = wait => {}
    }
}

async fn release_held(portal: &PortalSession, held_buttons: &mut Vec<i32>, held_keys: &mut Vec<i32>) {
    for &k in held_keys.iter().rev() {
        let _ = portal.keysym(k, false).await;
    }
    held_keys.clear();
    for &b in held_buttons.iter().rev() {
        let _ = portal.button(b, false).await;
    }
    held_buttons.clear();
}

async fn send_key_combo(
    portal: &PortalSession,
    held_keys: &mut Vec<i32>,
    keys: &str,
) -> Result<()> {
    let parts: Vec<&str> = keys
        .split('+')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        bail!("empty key sequence");
    }
    let mut syms = Vec::with_capacity(parts.len());
    for p in &parts {
        let sym = keysym::key_name_to_keysym(p)
            .with_context(|| format!("unknown key name: {}", p))?;
        syms.push(sym);
    }
    let (mods, main_key) = (&syms[..syms.len() - 1], syms[syms.len() - 1]);
    for &m in mods {
        portal.keysym(m, true).await?;
        held_keys.push(m);
    }
    if !mods.is_empty() {
        tokio::time::sleep(Duration::from_millis(4)).await;
    }
    portal.keysym(main_key, true).await?;
    held_keys.push(main_key);
    portal.keysym(main_key, false).await?;
    held_keys.pop();
    if !mods.is_empty() {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    for &m in mods.iter().rev() {
        portal.keysym(m, false).await?;
        held_keys.pop();
    }
    Ok(())
}

async fn execute_actions(
    state: &AppState,
    actions: &[Action],
    max_w: u32,
    return_frame: bool,
) -> Result<(usize, f64, f64, bool)> {
    let _guard = state.input_lock.lock().await;
    let my_seq = state.abort_seq.load(Ordering::Acquire);
    let is_aborted = || state.abort_seq.load(Ordering::Acquire) != my_seq;

    let pre_frame_id = state.shared_frame.current_id().await;
    let t_inject_start = Instant::now();
    let mut done = 0usize;

    if state.mock {
        for act in actions {
            if is_aborted() {
                let inject_ms = (t_inject_start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
                return Ok((done, inject_ms, 0.0, true));
            }
            match act {
                Action::WaitChange { timeout_ms } => {
                    let cur = state.shared_frame.current_id().await;
                    unless_aborted(state, my_seq, state.shared_frame.wait_for_change(cur, *timeout_ms)).await;
                }
                Action::WaitStable { quiet_ms, .. } => {
                    tokio::time::sleep(Duration::from_millis((*quiet_ms).min(20))).await;
                }
                _ => {
                    let mut tick = state.mock_tick.lock().await;
                    *tick += 1;
                    let t = *tick;
                    drop(tick);
                    push_mock_frame(&state.shared_frame, t).await;
                }
            }
            done += 1;
        }
        let inject_ms = (t_inject_start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
        return Ok((done, inject_ms, 0.0, false));
    }

    let portal = state
        .portal
        .read()
        .await
        .clone()
        .context("portal session not ready")?;

    let mut held_buttons: Vec<i32> = Vec::new();
    let mut held_keys: Vec<i32> = Vec::new();
    let mut last_was_wait = false;

    for (idx, act) in actions.iter().enumerate() {
        if is_aborted() {
            release_held(&portal, &mut held_buttons, &mut held_keys).await;
            let inject_ms = (t_inject_start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            return Ok((done, inject_ms, 0.0, true));
        }
        last_was_wait = false;
        let next_is_wait = matches!(
            actions.get(idx + 1),
            Some(Action::WaitChange { .. } | Action::WaitStable { .. })
        );
        let res: Result<()> = async {
            match act {
                Action::Move { x, y, space } => {
                    let (sx, sy) = resolve_coords(*x, *y, space, &state.shared_frame, max_w).await;
                    portal.move_abs(sx, sy).await?;
                }
                Action::Click {
                    x,
                    y,
                    button,
                    n,
                    space,
                } => {
                    let pre_id = state.shared_frame.current_id().await;
                    let (sx, sy) = resolve_coords(*x, *y, space, &state.shared_frame, max_w).await;
                    portal.move_abs(sx, sy).await?;
                    let code = button_code(button);
                    for _ in 0..(*n).max(1) {
                        if is_aborted() {
                            return Ok(());
                        }
                        portal.button(code, true).await?;
                        held_buttons.push(code);
                        portal.button(code, false).await?;
                        held_buttons.pop();
                    }
                    if !next_is_wait {
                        wait_focus_settle(&state.shared_frame, pre_id).await;
                        last_was_wait = true;
                    }
                }
                Action::Type { text } => {
                    type_text(
                        &portal,
                        &state.shared_frame,
                        &mut held_keys,
                        &is_aborted,
                        text,
                    )
                    .await?;
                    if !text.is_empty() && !next_is_wait && !is_aborted() {
                        wait_type_settle(&state.shared_frame).await;
                        last_was_wait = true;
                    }
                }
                Action::Key { keys } => {
                    let pre_id = state.shared_frame.current_id().await;
                    send_key_combo(&portal, &mut held_keys, keys).await?;
                    if !next_is_wait && is_focus_changing_key(keys) {
                        wait_focus_settle(&state.shared_frame, pre_id).await;
                        last_was_wait = true;
                    }
                }
                Action::Scroll {
                    x,
                    y,
                    dy,
                    dx,
                    space,
                } => {
                    let (sx, sy) = resolve_coords(*x, *y, space, &state.shared_frame, max_w).await;
                    portal.move_abs(sx, sy).await?;
                    portal.scroll_discrete(*dy, *dx).await?;
                }
                Action::Drag {
                    x1,
                    y1,
                    x2,
                    y2,
                    button,
                    space,
                } => {
                    let (sx1, sy1) = resolve_coords(*x1, *y1, space, &state.shared_frame, max_w).await;
                    let (sx2, sy2) = resolve_coords(*x2, *y2, space, &state.shared_frame, max_w).await;
                    let code = button_code(button);
                    portal.move_abs(sx1, sy1).await?;
                    portal.button(code, true).await?;
                    held_buttons.push(code);
                    let steps = 6;
                    for i in 1..=steps {
                        if is_aborted() {
                            return Ok(());
                        }
                        let t = i as f64 / steps as f64;
                        portal
                            .move_abs(sx1 + (sx2 - sx1) * t, sy1 + (sy2 - sy1) * t)
                            .await?;
                    }
                    portal.button(code, false).await?;
                    held_buttons.pop();
                }
                Action::WaitChange { timeout_ms } => {
                    last_was_wait = true;
                    let cur = state.shared_frame.current_id().await;
                    unless_aborted(state, my_seq, state.shared_frame.wait_for_change(cur, *timeout_ms)).await;
                }
                Action::WaitStable {
                    quiet_ms,
                    timeout_ms,
                } => {
                    last_was_wait = true;
                    unless_aborted(state, my_seq, state.shared_frame.wait_stable(*quiet_ms, *timeout_ms, DEFAULT_STABLE_THRESHOLD)).await;
                }
                Action::OpenUrl {
                    url,
                    quiet_ms,
                    timeout_ms,
                } => {
                    last_was_wait = true;
                    let pre_id = state.shared_frame.current_id().await;
                    send_key_combo(&portal, &mut held_keys, "ctrl+l").await?;
                    wait_focus_settle(&state.shared_frame, pre_id).await;
                    if is_aborted() {
                        return Ok(());
                    }
                    type_text(
                        &portal,
                        &state.shared_frame,
                        &mut held_keys,
                        &is_aborted,
                        url,
                    )
                    .await?;
                    if is_aborted() {
                        return Ok(());
                    }
                    send_key_combo(&portal, &mut held_keys, "Return").await?;
                    unless_aborted(state, my_seq, state.shared_frame.wait_stable(*quiet_ms, *timeout_ms, DEFAULT_STABLE_THRESHOLD)).await;
                }
            }
            Ok(())
        }
        .await;

        if let Err(e) = res {
            release_held(&portal, &mut held_buttons, &mut held_keys).await;
            return Err(e);
        }
        if is_aborted() {
            release_held(&portal, &mut held_buttons, &mut held_keys).await;
            let inject_ms = (t_inject_start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            return Ok((done, inject_ms, 0.0, true));
        }
        done += 1;
    }

    let inject_ms = (t_inject_start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    let t_settle_start = Instant::now();
    if return_frame && !last_was_wait && !actions.is_empty() {
        let _ = state.shared_frame.wait_for_change(pre_frame_id, 120).await;
    }
    let settle_ms = (t_settle_start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;

    Ok((done, inject_ms, settle_ms, false))
}

async fn handle_line(state: &AppState, line: &str) -> serde_json::Value {
    let req: Request = match serde_json::from_str(line) {
        Ok(r) => r,
        Err(e) => return json!({ "ok": false, "error": format!("invalid request: {e}") }),
    };

    match req {
        Request::Ping => {
            let status = state.status.read().await;
            let fps = if state.mock {
                30.0
            } else {
                state.shared_frame.fps()
            };
            let mut resp = json!({
                "ok": true,
                "fps": fps,
                "session": status.as_str(),
            });
            if let SessionStatus::Error(err) = &*status {
                resp["error"] = json!(err);
            }
            resp
        }
        Request::Abort => {
            state.abort_seq.fetch_add(1, Ordering::Release);
            state.abort_notify.notify_waiters();
            json!({ "ok": true, "aborted": true })
        }
        Request::Frame {
            max_w,
            quality,
            since,
        } => match state.shared_frame.get_encoded(max_w, quality, since).await {
            Ok(f) => serde_json::to_value(f).unwrap(),
            Err(e) => json!({ "ok": false, "error": format!("{e:#}") }),
        },
        Request::Act {
            actions,
            return_frame,
            max_w,
            quality,
        } => match execute_actions(state, &actions, max_w, return_frame).await {
            Ok((done, inject, settle, aborted)) => {
                if aborted {
                    return json!({
                        "ok": false,
                        "aborted": true,
                        "done": done,
                        "timings_ms": TimingsMs { inject, settle },
                        "error": "aborted"
                    });
                }
                let frame = if return_frame {
                    match state.shared_frame.get_encoded(max_w, quality, None).await {
                        Ok(f) => Some(f),
                        Err(e) => {
                            return json!({ "ok": false, "error": format!("frame after act: {e:#}") });
                        }
                    }
                } else {
                    None
                };
                serde_json::to_value(ActResponse {
                    ok: true,
                    done,
                    timings_ms: TimingsMs { inject, settle },
                    frame,
                })
                .unwrap()
            }
            Err(e) => json!({ "ok": false, "error": format!("{e:#}") }),
        },
    }
}

async fn handle_client(stream: UnixStream, state: Arc<AppState>) {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    loop {
        let line = match lines.next_line().await {
            Ok(Some(l)) => l,
            _ => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = {
            let fut = handle_line(&state, trimmed);
            tokio::pin!(fut);
            loop {
                tokio::select! {
                    r = &mut fut => break r,
                    next = lines.next_line() => {
                        match next {
                            Ok(Some(extra)) => {
                                if let Ok(Request::Abort) = serde_json::from_str::<Request>(extra.trim()) {
                                    state.abort_seq.fetch_add(1, Ordering::Release);
                                    state.abort_notify.notify_waiters();
                                    let _ = writer.write_all(b"{\"ok\":true,\"aborted\":true}\n").await;
                                    let _ = writer.flush().await;
                                }
                            }
                            _ => {
                                state.abort_seq.fetch_add(1, Ordering::Release);
                                state.abort_notify.notify_waiters();
                                return;
                            }
                        }
                    }
                }
            }
        };
        let mut out = serde_json::to_string(&resp).unwrap_or_else(|_| r#"{"ok":false,"error":"serialize"}"#.to_string());
        out.push('\n');
        if writer.write_all(out.as_bytes()).await.is_err() {
            break;
        }
        let _ = writer.flush().await;
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let mock = std::env::args().any(|a| a == "--mock");
    let sock = socket_path();
    if sock.exists() {
        if UnixStream::connect(&sock).await.is_ok() {
            eprintln!("[hands] skyd is already running on {} (exiting)", sock.display());
            return Ok(());
        }
        let _ = std::fs::remove_file(&sock);
    }
    if let Some(parent) = sock.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let listener = UnixListener::bind(&sock)
        .with_context(|| format!("failed to bind {}", sock.display()))?;
    println!("[hands] skyd listening on {} (mock={})", sock.display(), mock);

    let status = Arc::new(RwLock::new(if mock {
        SessionStatus::Ready
    } else {
        SessionStatus::Starting
    }));
    let shared_frame = Arc::new(SharedFrame::new());

    if mock {
        push_mock_frame(&shared_frame, 1).await;
    }

    let state = Arc::new(AppState {
        mock,
        status: Arc::clone(&status),
        shared_frame: Arc::clone(&shared_frame),
        portal: RwLock::new(None),
        input_lock: Mutex::new(()),
        mock_tick: Mutex::new(1),
        abort_seq: AtomicU64::new(0),
        abort_notify: Notify::new(),
    });

    if !mock {
        let state_init = Arc::clone(&state);
        tokio::spawn(async move {
            match PortalSession::connect(Arc::clone(&state_init.status)).await {
                Ok((ps, pw_fd)) => {
                    let node_id = ps.node_id;
                    let sw = ps.screen_w;
                    let sh = ps.screen_h;
                    let cap_w = 1280u32.min(sw);
                    let cap_h = ((sh as u64 * cap_w as u64) / sw as u64).max(2) as u32;
                    let cap_h = cap_h & !1;
                    *state_init.portal.write().await = Some(Arc::new(ps));
                    if let Err(e) = spawn_gst_capture(
                        pw_fd,
                        node_id,
                        cap_w,
                        cap_h,
                        sw,
                        sh,
                        Arc::clone(&state_init.shared_frame),
                    ) {
                        eprintln!("[hands] gst capture failed: {e:#}");
                        *state_init.status.write().await =
                            SessionStatus::Error(format!("{e:#}"));
                    }
                }
                Err(e) => {
                    eprintln!("[hands] portal init failed: {e:#}");
                    *state_init.status.write().await = SessionStatus::Error(format!("{e:#}"));
                }
            }
        });
    }

    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    loop {
        tokio::select! {
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _)) => {
                        let st = Arc::clone(&state);
                        tokio::spawn(handle_client(stream, st));
                    }
                    Err(e) => {
                        eprintln!("[hands] accept error: {e}");
                    }
                }
            }
            _ = tokio::signal::ctrl_c() => {
                println!("[hands] shutting down (SIGINT)");
                let _ = std::fs::remove_file(&sock);
                break;
            }
            _ = sigterm.recv() => {
                println!("[hands] shutting down (SIGTERM)");
                let _ = std::fs::remove_file(&sock);
                break;
            }
        }
    }

    Ok(())
}
