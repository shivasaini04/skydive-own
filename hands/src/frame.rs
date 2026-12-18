use anyhow::{Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use jpeg_encoder::{ColorType, Encoder};
use std::collections::VecDeque;
use std::io::Read;
use std::os::unix::io::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, RwLock};

pub const GRAY_W: usize = 160;
pub const GRAY_H: usize = 90;
pub const GRAY_LEN: usize = GRAY_W * GRAY_H;

#[derive(Clone)]
pub struct FrameData {
    pub frame_id: u64,
    pub w: u32,
    pub h: u32,
    pub screen_w: u32,
    pub screen_h: u32,
    pub rgb: Arc<Vec<u8>>,
    pub gray64: [u8; GRAY_LEN],
    pub updated_at: Instant,
}

struct CachedJpeg {
    frame_id: u64,
    max_w: u32,
    quality: u8,
    w: u32,
    h: u32,
    scale: f64,
    b64: String,
}

pub struct SharedFrame {
    pub latest: RwLock<Option<FrameData>>,
    pub notify: Notify,
    fps_times: Mutex<VecDeque<Instant>>,
    jpeg_cache: Mutex<Option<CachedJpeg>>,
}

impl SharedFrame {
    pub fn new() -> Self {
        Self {
            latest: RwLock::new(None),
            notify: Notify::new(),
            fps_times: Mutex::new(VecDeque::with_capacity(64)),
            jpeg_cache: Mutex::new(None),
        }
    }

    pub fn fps(&self) -> f64 {
        let mut q = self.fps_times.lock().unwrap();
        let now = Instant::now();
        while let Some(&front) = q.front() {
            if now.duration_since(front) > Duration::from_secs(2) {
                q.pop_front();
            } else {
                break;
            }
        }
        if q.len() < 2 {
            return 0.0;
        }
        let span = now.duration_since(*q.front().unwrap()).as_secs_f64();
        if span <= 0.0 {
            0.0
        } else {
            ((q.len() as f64) / span * 10.0).round() / 10.0
        }
    }

    pub async fn push_frame(&self, rgb: Vec<u8>, w: u32, h: u32, screen_w: u32, screen_h: u32) {
        let gray64 = compute_gray64(&rgb, w, h);
        let now = Instant::now();
        {
            let mut q = self.fps_times.lock().unwrap();
            q.push_back(now);
            if q.len() > 120 {
                q.pop_front();
            }
        }

        let mut guard = self.latest.write().await;
        let changed = match &*guard {
            Some(prev) => frames_differ(&prev.gray64, &gray64),
            None => true,
        };
        if changed {
            let next_id = guard.as_ref().map_or(1, |f| f.frame_id + 1);
            *guard = Some(FrameData {
                frame_id: next_id,
                w,
                h,
                screen_w,
                screen_h,
                rgb: Arc::new(rgb),
                gray64,
                updated_at: now,
            });
            drop(guard);
            self.notify.notify_waiters();
        }
    }

    pub async fn current_id(&self) -> u64 {
        self.latest.read().await.as_ref().map_or(0, |f| f.frame_id)
    }

    pub async fn get_encoded(
        &self,
        max_w: u32,
        quality: u8,
        since: Option<u64>,
    ) -> Result<FrameResponse> {
        let frame = {
            let guard = self.latest.read().await;
            guard
                .as_ref()
                .cloned()
                .context("no frame captured yet")?
        };

        let age_ms = frame.updated_at.elapsed().as_millis() as u64;
        if let Some(s) = since {
            if s == frame.frame_id {
                let (out_w, out_h) = scaled_dims(frame.w, frame.h, max_w);
                let scale = frame.screen_w as f64 / out_w as f64;
                return Ok(FrameResponse {
                    ok: true,
                    frame_id: frame.frame_id,
                    w: out_w,
                    h: out_h,
                    scale,
                    changed: false,
                    age_ms,
                    jpeg_b64: None,
                });
            }
        }

        {
            let cache = self.jpeg_cache.lock().unwrap();
            if let Some(c) = &*cache {
                if c.frame_id == frame.frame_id && c.max_w == max_w && c.quality == quality {
                    return Ok(FrameResponse {
                        ok: true,
                        frame_id: frame.frame_id,
                        w: c.w,
                        h: c.h,
                        scale: c.scale,
                        changed: true,
                        age_ms,
                        jpeg_b64: Some(c.b64.clone()),
                    });
                }
            }
        }

        let (out_w, out_h, b64) = tokio::task::spawn_blocking(move || {
            encode_jpeg(&frame.rgb, frame.w, frame.h, max_w, quality)
        })
        .await??;

        let scale = (frame.screen_w as f64 / out_w as f64 * 10000.0).round() / 10000.0;
        {
            let mut cache = self.jpeg_cache.lock().unwrap();
            *cache = Some(CachedJpeg {
                frame_id: frame.frame_id,
                max_w,
                quality,
                w: out_w,
                h: out_h,
                scale,
                b64: b64.clone(),
            });
        }

        Ok(FrameResponse {
            ok: true,
            frame_id: frame.frame_id,
            w: out_w,
            h: out_h,
            scale,
            changed: true,
            age_ms,
            jpeg_b64: Some(b64),
        })
    }

    pub async fn wait_for_change(&self, baseline_id: u64, timeout_ms: u64) -> bool {
        if self.current_id().await > baseline_id {
            return true;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let notified = self.notify.notified();
            if self.current_id().await > baseline_id {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.current_id().await > baseline_id;
            }
        }
    }

    pub async fn wait_stable(&self, quiet_ms: u64, timeout_ms: u64, sig_threshold: u32) -> bool {
        let quiet_dur = Duration::from_millis(quiet_ms);
        let timeout_dur = Duration::from_millis(timeout_ms);
        let start = Instant::now();
        let mut last_sig_change = Instant::now();

        let (mut baseline_gray, mut last_seen_id) = {
            let guard = self.latest.read().await;
            match &*guard {
                Some(f) => (f.gray64, f.frame_id),
                None => ([0u8; GRAY_LEN], 0),
            }
        };

        loop {
            if last_sig_change.elapsed() >= quiet_dur {
                return true;
            }
            if start.elapsed() >= timeout_dur {
                return false;
            }

            let notified = self.notify.notified();
            {
                let guard = self.latest.read().await;
                if let Some(cur) = &*guard {
                    if cur.frame_id > last_seen_id {
                        last_seen_id = cur.frame_id;
                        if frame_diff_count(&baseline_gray, &cur.gray64) >= sig_threshold {
                            baseline_gray = cur.gray64;
                            last_sig_change = Instant::now();
                            continue;
                        }
                    }
                }
            }

            let quiet_deadline = tokio::time::Instant::from_std(last_sig_change + quiet_dur);
            let total_deadline = tokio::time::Instant::from_std(start + timeout_dur);
            let wakeup = quiet_deadline.min(total_deadline);
            let _ = tokio::time::timeout_at(wakeup, notified).await;
        }
    }
}

#[derive(serde::Serialize)]
pub struct FrameResponse {
    pub ok: bool,
    pub frame_id: u64,
    pub w: u32,
    pub h: u32,
    pub scale: f64,
    pub changed: bool,
    pub age_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jpeg_b64: Option<String>,
}

pub fn scaled_dims(w: u32, h: u32, max_w: u32) -> (u32, u32) {
    if max_w == 0 || w <= max_w {
        (w, h)
    } else {
        let out_h = ((h as u64 * max_w as u64) / w as u64).max(1) as u32;
        (max_w, out_h)
    }
}

fn compute_gray64(rgb: &[u8], w: u32, h: u32) -> [u8; GRAY_LEN] {
    let mut out = [0u8; GRAY_LEN];
    let w_usize = w as usize;
    let h_usize = h as usize;
    for gy in 0..GRAY_H {
        let sy = (gy * h_usize) / GRAY_H;
        let row_off = sy * w_usize;
        for gx in 0..GRAY_W {
            let sx = (gx * w_usize) / GRAY_W;
            let idx = (row_off + sx) * 3;
            if idx + 2 < rgb.len() {
                let r = rgb[idx] as u32;
                let g = rgb[idx + 1] as u32;
                let b = rgb[idx + 2] as u32;
                out[gy * GRAY_W + gx] = ((77 * r + 150 * g + 29 * b) >> 8) as u8;
            }
        }
    }
    out
}

fn frame_diff_count(a: &[u8; GRAY_LEN], b: &[u8; GRAY_LEN]) -> u32 {
    let mut diff_count = 0u32;
    for i in 0..GRAY_LEN {
        if a[i].abs_diff(b[i]) > 12 {
            diff_count += 1;
        }
    }
    diff_count
}

fn frames_differ(a: &[u8; GRAY_LEN], b: &[u8; GRAY_LEN]) -> bool {
    let mut diff_count = 0u32;
    let mut max_diff = 0u8;
    for i in 0..GRAY_LEN {
        let d = a[i].abs_diff(b[i]);
        if d > 10 {
            diff_count += 1;
        }
        if d > max_diff {
            max_diff = d;
        }
        if diff_count >= 2 || max_diff > 20 {
            return true;
        }
    }
    false
}

fn encode_jpeg(rgb: &[u8], w: u32, h: u32, max_w: u32, quality: u8) -> Result<(u32, u32, String)> {
    let (out_w, out_h) = scaled_dims(w, h, max_w);
    let mut jpeg_buf = Vec::with_capacity((out_w * out_h / 4) as usize);
    let encoder = Encoder::new(&mut jpeg_buf, quality);

    if out_w == w && out_h == h {
        encoder.encode(rgb, out_w as u16, out_h as u16, ColorType::Rgb)?;
    } else {
        let mut resized = vec![0u8; (out_w * out_h * 3) as usize];
        for dy in 0..out_h {
            let sy = (dy * h) / out_h;
            for dx in 0..out_w {
                let sx = (dx * w) / out_w;
                let s_idx = ((sy * w + sx) * 3) as usize;
                let d_idx = ((dy * out_w + dx) * 3) as usize;
                resized[d_idx..d_idx + 3].copy_from_slice(&rgb[s_idx..s_idx + 3]);
            }
        }
        encoder.encode(&resized, out_w as u16, out_h as u16, ColorType::Rgb)?;
    }

    Ok((out_w, out_h, B64.encode(&jpeg_buf)))
}

pub fn spawn_gst_capture(
    pw_fd: OwnedFd,
    node_id: u32,
    cap_w: u32,
    cap_h: u32,
    screen_w: u32,
    screen_h: u32,
    shared: Arc<SharedFrame>,
) -> Result<()> {
    let raw_fd = pw_fd.as_raw_fd();
    let caps = format!(
        "video/x-raw,format=RGB,width={},height={}",
        cap_w, cap_h
    );

    let mut cmd = Command::new("gst-launch-1.0");
    cmd.args([
        "-q",
        "pipewiresrc",
        &format!("fd={}", raw_fd),
        &format!("path={}", node_id),
        "!",
        "videoconvert",
        "!",
        "videoscale",
        "!",
        &caps,
        "!",
        "fdsink",
        "fd=1",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::inherit());

    unsafe {
        cmd.pre_exec(move || {
            let flags = libc::fcntl(raw_fd, libc::F_GETFD);
            if flags >= 0 {
                libc::fcntl(raw_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn().context("failed to spawn gst-launch-1.0")?;
    drop(pw_fd);

    let mut stdout = child.stdout.take().context("missing gst stdout")?;
    let frame_bytes = (cap_w * cap_h * 3) as usize;
    let rt = tokio::runtime::Handle::current();

    std::thread::spawn(move || {
        let mut buf = vec![0u8; frame_bytes];
        loop {
            match stdout.read_exact(&mut buf) {
                Ok(()) => {
                    let frame_vec = buf.clone();
                    let shared_ref = Arc::clone(&shared);
                    rt.block_on(async move {
                        shared_ref
                            .push_frame(frame_vec, cap_w, cap_h, screen_w, screen_h)
                            .await;
                    });
                }
                Err(e) => {
                    eprintln!("[hands] gst-launch stdout ended: {e}");
                    break;
                }
            }
        }
        let _ = child.wait();
    });

    Ok(())
}
