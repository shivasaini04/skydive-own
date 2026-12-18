use anyhow::{Context, Result};
use ashpd::desktop::remote_desktop::{Axis, DeviceType, KeyState, RemoteDesktop};
use ashpd::desktop::screencast::{CursorMode, Screencast, SourceType};
use ashpd::desktop::{PersistMode, Session};
use serde::{Deserialize, Serialize};
use std::os::unix::io::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::RwLock;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionStatus {
    Starting,
    WaitingConsent,
    Ready,
    Error(String),
}

impl SessionStatus {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Starting => "starting",
            Self::WaitingConsent => "waiting_consent",
            Self::Ready => "ready",
            Self::Error(_) => "error",
        }
    }
}

#[derive(Serialize, Deserialize)]
struct TokenFile {
    restore_token: String,
}

pub fn token_path() -> PathBuf {
    let cwd_path = Path::new("hands/token.json");
    if cwd_path.exists() || Path::new("hands").is_dir() {
        return cwd_path.to_path_buf();
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("token.json")
}

pub fn consent_md_path() -> PathBuf {
    let cwd_path = Path::new("hands");
    if cwd_path.is_dir() {
        return cwd_path.join("NEED_USER_CONSENT.md");
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("NEED_USER_CONSENT.md")
}

fn load_token() -> Option<String> {
    let path = token_path();
    let data = std::fs::read_to_string(path).ok()?;
    let parsed: TokenFile = serde_json::from_str(&data).ok()?;
    if parsed.restore_token.is_empty() {
        None
    } else {
        Some(parsed.restore_token)
    }
}

fn save_token(token: &str) {
    let path = token_path();
    if let Ok(json) = serde_json::to_string_pretty(&TokenFile {
        restore_token: token.to_string(),
    }) {
        let _ = std::fs::write(path, json);
    }
}

pub struct PortalSession {
    rd: RemoteDesktop<'static>,
    session: Session<'static, RemoteDesktop<'static>>,
    pub node_id: u32,
    pub screen_w: u32,
    pub screen_h: u32,
}

impl PortalSession {
    pub async fn connect(
        status: Arc<RwLock<SessionStatus>>,
    ) -> Result<(Self, OwnedFd)> {
        let rd = RemoteDesktop::new()
            .await
            .context("RemoteDesktop::new failed")?;
        let sc = Screencast::new()
            .await
            .context("Screencast::new failed")?;

        let session = rd
            .create_session()
            .await
            .context("RemoteDesktop::create_session failed")?;

        let restore_token = load_token();
        rd.select_devices(
            &session,
            DeviceType::Keyboard | DeviceType::Pointer,
            restore_token.as_deref(),
            PersistMode::ExplicitlyRevoked,
        )
        .await
        .context("select_devices call failed")?
        .response()
        .context("select_devices response failed")?;

        sc.select_sources(
            &session,
            CursorMode::Embedded,
            SourceType::Monitor.into(),
            false,
            None,
            PersistMode::DoNot,
        )
        .await
        .context("select_sources call failed")?
        .response()
        .context("select_sources response failed")?;

        if restore_token.is_none() {
            *status.write().await = SessionStatus::WaitingConsent;
            println!("WAITING_CONSENT");
            let _ = std::fs::write(
                consent_md_path(),
                "# User Consent Required (One-Time)\n\n\
                 The GNOME RemoteDesktop / ScreenCast portal dialog is waiting for your one-time approval.\n\n\
                 1. In the system popup (**Remote Desktop** / **Share Screen**), select your monitor.\n\
                 2. Ensure keyboard/pointer control is allowed and click **Share**.\n\
                 3. `skyd` will save the `restore_token` to `hands/token.json` so future runs do not ask again.\n",
            );
        }

        let selected = rd
            .start(&session, None)
            .await
            .context("RemoteDesktop::start call failed")?
            .response()
            .context("RemoteDesktop::start response failed")?;

        if let Some(tok) = selected.restore_token() {
            save_token(tok);
        }
        let _ = std::fs::remove_file(consent_md_path());

        let stream = selected
            .streams()
            .and_then(|s| s.first())
            .context("no ScreenCast stream returned by portal")?;
        let node_id = stream.pipe_wire_node_id();
        let (screen_w, screen_h) = stream
            .size()
            .map(|(w, h)| (w.max(1) as u32, h.max(1) as u32))
            .unwrap_or((1920, 1080));

        let pw_fd = sc
            .open_pipe_wire_remote(&session)
            .await
            .context("open_pipe_wire_remote failed")?;

        *status.write().await = SessionStatus::Ready;
        println!(
            "[hands] portal ready: node_id={}, screen={}x{}",
            node_id, screen_w, screen_h
        );

        Ok((
            Self {
                rd,
                session,
                node_id,
                screen_w,
                screen_h,
            },
            pw_fd,
        ))
    }

    pub async fn move_abs(&self, x: f64, y: f64) -> Result<()> {
        self.rd
            .notify_pointer_motion_absolute(&self.session, self.node_id, x, y)
            .await
            .context("notify_pointer_motion_absolute failed")
    }

    pub async fn button(&self, button: i32, pressed: bool) -> Result<()> {
        let state = if pressed {
            KeyState::Pressed
        } else {
            KeyState::Released
        };
        self.rd
            .notify_pointer_button(&self.session, button, state)
            .await
            .context("notify_pointer_button failed")
    }

    pub async fn keysym(&self, keysym: i32, pressed: bool) -> Result<()> {
        let state = if pressed {
            KeyState::Pressed
        } else {
            KeyState::Released
        };
        self.rd
            .notify_keyboard_keysym(&self.session, keysym, state)
            .await
            .context("notify_keyboard_keysym failed")
    }

    pub async fn scroll_discrete(&self, dy: i32, dx: i32) -> Result<()> {
        if dy != 0 {
            self.rd
                .notify_pointer_axis_discrete(&self.session, Axis::Vertical, dy)
                .await
                .context("notify_pointer_axis_discrete vertical failed")?;
        }
        if dx != 0 {
            self.rd
                .notify_pointer_axis_discrete(&self.session, Axis::Horizontal, dx)
                .await
                .context("notify_pointer_axis_discrete horizontal failed")?;
        }
        Ok(())
    }
}
