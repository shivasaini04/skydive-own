use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use zbus::zvariant::OwnedObjectPath;
use zbus::{Connection, Proxy};

const ATSPI_REGISTRY_DEST: &str = "org.a11y.atspi.Registry";
const ATSPI_ROOT_PATH: &str = "/org/a11y/atspi/accessible/root";
const ATSPI_CACHE_PATH: &str = "/org/a11y/atspi/cache";
const IFACE_ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const IFACE_COMPONENT: &str = "org.a11y.atspi.Component";
const IFACE_TEXT: &str = "org.a11y.atspi.Text";
const IFACE_CACHE: &str = "org.a11y.atspi.Cache";

// Atspi.StateType bit positions in word 0 (u32)
const STATE_ACTIVE: u32 = 1 << 1;
const STATE_CHECKED: u32 = 1 << 4;
const STATE_EDITABLE: u32 = 1 << 7;
const STATE_ENABLED: u32 = 1 << 8;
const STATE_FOCUSABLE: u32 = 1 << 11;
const STATE_FOCUSED: u32 = 1 << 12;
const STATE_SELECTED: u32 = 1 << 23;
const STATE_SHOWING: u32 = 1 << 25;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiElement {
    pub ref_id: usize,
    pub role: String,
    pub raw_role: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    pub rect: Rect,
    pub cx: i32,
    pub cy: i32,
    pub interactive: bool,
    pub focused: bool,
    pub checked: bool,
    pub disabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowSummary {
    pub app: String,
    pub title: String,
    pub rect: Rect,
    pub active: bool,
    pub child_count: i32,
    pub no_a11y_tree: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeSnapshot {
    pub windows: Vec<WindowSummary>,
    pub elements: Vec<UiElement>,
    pub elapsed_ms: f64,
    pub truncated: bool,
    /// Set when the window was picked by default: titles of the other app windows.
    #[serde(default)]
    pub other_windows: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ReadOptions {
    pub app: Option<String>,
    pub window: Option<String>,
    pub all_windows: bool,
    pub max_elements: usize,
    pub max_depth: usize,
    pub interactive_only: bool,
}

impl Default for ReadOptions {
    fn default() -> Self {
        Self {
            app: None,
            window: None,
            all_windows: false,
            max_elements: 120,
            max_depth: 22,
            interactive_only: false,
        }
    }
}

pub struct AtspiClient {
    conn: Option<Connection>,
    workarea_cache: Option<(Instant, Option<Rect>)>,
}

impl AtspiClient {
    pub fn new() -> Self {
        Self {
            conn: None,
            workarea_cache: None,
        }
    }

    async fn get_workarea(&mut self) -> Option<Rect> {
        if let Some((ts, ref cached)) = self.workarea_cache {
            if ts.elapsed() < Duration::from_secs(5) {
                return cached.clone();
            }
        }
        let wa = query_wayland_workarea().await;
        self.workarea_cache = Some((Instant::now(), wa.clone()));
        wa
    }

    async fn ensure_conn(&mut self) -> Result<&Connection> {
        if self.conn.is_none() {
            let addr = if let Ok(a) = std::env::var("AT_SPI_BUS_ADDRESS") {
                if !a.is_empty() {
                    a
                } else {
                    get_atspi_bus_address().await?
                }
            } else {
                get_atspi_bus_address().await?
            };
            let conn = zbus::connection::Builder::address(addr.as_str())
                .context("parse AT-SPI bus address")?
                .build()
                .await
                .context("connect to AT-SPI bus")?;
            self.conn = Some(conn);
        }
        Ok(self.conn.as_ref().unwrap())
    }

    pub async fn snapshot(&mut self, opts: &ReadOptions) -> Result<TreeSnapshot> {
        let t0 = Instant::now();
        let workarea = self.get_workarea().await;
        let conn = self.ensure_conn().await?.clone();
        match collect_snapshot(&conn, opts, workarea.as_ref(), t0).await {
            Ok(snap) => Ok(snap),
            Err(e) => {
                // Reconnect once if bus dropped
                self.conn = None;
                let conn = self.ensure_conn().await?.clone();
                collect_snapshot(&conn, opts, workarea.as_ref(), t0)
                    .await
                    .with_context(|| format!("AT-SPI snapshot failed (initial err: {e:#})"))
            }
        }
    }
}

async fn get_atspi_bus_address() -> Result<String> {
    let session = Connection::session()
        .await
        .context("connect to D-Bus session")?;
    let proxy = Proxy::new(
        &session,
        "org.a11y.Bus",
        "/org/a11y/bus",
        "org.a11y.Bus",
    )
    .await?;
    let addr: String = proxy.call("GetAddress", &()).await?;
    Ok(addr)
}

async fn get_children(
    conn: &Connection,
    dest: &str,
    path: &str,
) -> Result<Vec<(String, OwnedObjectPath)>> {
    let proxy = Proxy::new(conn, dest, path, IFACE_ACCESSIBLE).await?;
    let children: Vec<(String, OwnedObjectPath)> = proxy.call("GetChildren", &()).await?;
    Ok(children)
}

async fn get_name(conn: &Connection, dest: &str, path: &str) -> String {
    let Ok(proxy) = Proxy::new(conn, dest, path, IFACE_ACCESSIBLE).await else {
        return String::new();
    };
    proxy
        .get_property::<String>("Name")
        .await
        .unwrap_or_default()
}

async fn get_child_count(conn: &Connection, dest: &str, path: &str) -> i32 {
    let Ok(proxy) = Proxy::new(conn, dest, path, IFACE_ACCESSIBLE).await else {
        return 0;
    };
    proxy.get_property::<i32>("ChildCount").await.unwrap_or(0)
}

async fn get_role_name(conn: &Connection, dest: &str, path: &str) -> String {
    let Ok(proxy) = Proxy::new(conn, dest, path, IFACE_ACCESSIBLE).await else {
        return String::new();
    };
    proxy
        .call::<_, _, String>("GetRoleName", &())
        .await
        .unwrap_or_default()
}

async fn get_state_word0(conn: &Connection, dest: &str, path: &str) -> u32 {
    let Ok(proxy) = Proxy::new(conn, dest, path, IFACE_ACCESSIBLE).await else {
        return 0;
    };
    let states: Vec<u32> = proxy.call("GetState", &()).await.unwrap_or_default();
    states.first().copied().unwrap_or(0)
}

async fn get_extents(conn: &Connection, dest: &str, path: &str) -> Option<Rect> {
    let proxy = Proxy::new(conn, dest, path, IFACE_COMPONENT).await.ok()?;
    let (x, y, w, h): (i32, i32, i32, i32) = proxy.call("GetExtents", &(0u32,)).await.ok()?;
    Some(Rect { x, y, w, h })
}

async fn get_text(conn: &Connection, dest: &str, path: &str) -> Option<String> {
    let proxy = Proxy::new(conn, dest, path, IFACE_TEXT).await.ok()?;
    let txt: String = proxy.call("GetText", &(0i32, -1i32)).await.ok()?;
    let trimmed = txt.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(truncate_str(&trimmed, 120))
    }
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let clean: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = clean.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}...", taken)
    } else {
        taken
    }
}

fn compact_role(raw: &str) -> (&'static str, bool) {
    match raw {
        "push button" | "button" => ("btn", true),
        "toggle button" => ("toggle", true),
        "entry" | "text" | "password text" => ("input", true),
        "combo box" => ("select", true),
        "link" => ("link", true),
        "check box" => ("chk", true),
        "radio button" => ("radio", true),
        "switch" => ("switch", true),
        "page tab" => ("tab", true),
        "menu item" | "check menu item" | "radio menu item" => ("menu", true),
        "slider" => ("slider", true),
        "spin button" => ("spin", true),
        "list item" => ("item", true),
        "heading" => ("h", false),
        "static" | "label" | "caption" => ("text", false),
        "image" => ("img", false),
        _ => ("other", false),
    }
}

fn is_container_role(raw: &str) -> bool {
    matches!(
        raw,
        "frame"
            | "dialog"
            | "panel"
            | "filler"
            | "section"
            | "scroll pane"
            | "document web"
            | "document frame"
            | "tool bar"
            | "page tab list"
            | "list"
            | "table"
            | "grouping"
            | "paragraph"
            | "menu bar"
            | "status bar"
            | "internal frame"
            | "root pane"
            | "layered pane"
            | "viewport"
    )
}

#[derive(Clone)]
struct WinCandidate {
    app: String,
    title: String,
    dest: String,
    path: String,
    rect: Rect,
    active: bool,
    showing: bool,
    child_count: i32,
}

async fn query_wayland_workarea() -> Option<Rect> {
    if std::env::var("XDG_SESSION_TYPE").ok().as_deref() != Some("wayland") {
        return None;
    }
    let out = tokio::time::timeout(
        Duration::from_millis(150),
        tokio::process::Command::new("xprop")
            .args(["-root", "_NET_WORKAREA"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    let rhs = s.split_once('=')?.1;
    let nums: Vec<i32> = rhs
        .split(',')
        .filter_map(|p| p.trim().parse::<i32>().ok())
        .collect();
    if nums.len() >= 4 && nums[2] > 0 && nums[3] > 0 {
        Some(Rect {
            x: nums[0],
            y: nums[1],
            w: nums[2],
            h: nums[3],
        })
    } else {
        None
    }
}

fn window_screen_offset(win: &WinCandidate, workarea: Option<&Rect>) -> (i32, i32) {
    let Some(wa) = workarea else {
        return (0, 0);
    };
    if wa.x == 0 && wa.y == 0 {
        return (0, 0);
    }
    // gnome-shell stage is already in global screen coordinates
    if win.app == "gnome-shell" {
        return (0, 0);
    }
    // Only adjust Wayland windows whose AT-SPI GetExtents reports (0, 0) origin
    if win.rect.x != 0 || win.rect.y != 0 {
        return (0, 0);
    }
    // Fullscreen windows (e.g. 1920x1080 or Desktop Icons) genuinely start at (0, 0)
    let full_w = wa.x + wa.w;
    let full_h = wa.y + wa.h;
    if win.rect.w >= full_w && win.rect.h >= full_h {
        return (0, 0);
    }
    (wa.x, wa.y)
}

fn is_desktop_shell_window(w: &WinCandidate) -> bool {
    w.app == "gnome-shell"
        || (w.app == "gjs" && w.title.starts_with("Desktop Icons"))
        || w.title.trim().is_empty()
}

fn select_fallback_active(pool: &[WinCandidate]) -> Vec<WinCandidate> {
    if let Some(w) = pool.iter().rev().find(|w| w.active) {
        return vec![w.clone()];
    }
    pool.last().cloned().into_iter().collect()
}

type CacheItem = (
    (String, OwnedObjectPath),
    (String, OwnedObjectPath),
    (String, OwnedObjectPath),
    i32,
    i32,
    Vec<String>,
    String,
    u32,
    String,
    Vec<u32>,
);

async fn window_has_focused_bfs(conn: &Connection, dest: &str, win_path: &str) -> bool {
    let mut level: Vec<(String, String)> = vec![(dest.to_string(), win_path.to_string())];
    let mut visited = 0usize;
    let max_visit = 400usize;
    let max_depth = 16usize;
    for depth in 0..=max_depth {
        if level.is_empty() || visited >= max_visit {
            break;
        }
        let mut next_level = Vec::new();
        for chunk in level.chunks(32) {
            if visited >= max_visit {
                break;
            }
            let mut set = tokio::task::JoinSet::new();
            for (d, p) in chunk {
                let conn = conn.clone();
                let d = d.clone();
                let p = p.clone();
                set.spawn(async move {
                    let (state0, children) = if depth == 0 {
                        (
                            get_state_word0(&conn, &d, &p).await,
                            get_children(&conn, &d, &p).await.unwrap_or_default(),
                        )
                    } else {
                        let s = get_state_word0(&conn, &d, &p).await;
                        if (s & STATE_FOCUSED) != 0 {
                            return (true, Vec::new());
                        }
                        if (s & STATE_SHOWING) == 0 {
                            return (false, Vec::new());
                        }
                        let c = if depth < max_depth {
                            get_children(&conn, &d, &p).await.unwrap_or_default()
                        } else {
                            Vec::new()
                        };
                        (s, c)
                    };
                    ((state0 & STATE_FOCUSED) != 0, children)
                });
            }
            while let Some(res) = set.join_next().await {
                visited += 1;
                if let Ok((is_focused, children)) = res {
                    if is_focused {
                        set.abort_all();
                        return true;
                    }
                    for (cd, cp) in children {
                        next_level.push((cd, cp.to_string()));
                    }
                }
            }
        }
        level = next_level;
    }
    false
}

async fn find_focused_window(
    conn: &Connection,
    candidates: &[WinCandidate],
) -> Option<(String, String)> {
    let mut win_paths_by_dest: HashMap<String, Vec<String>> = HashMap::new();
    for c in candidates {
        win_paths_by_dest
            .entry(c.dest.clone())
            .or_default()
            .push(c.path.clone());
    }

    let mut set = tokio::task::JoinSet::new();
    for (dest, win_paths_vec) in win_paths_by_dest {
        let conn = conn.clone();
        set.spawn(async move {
            let win_paths: HashSet<String> = win_paths_vec.iter().cloned().collect();
            // Fast path: org.a11y.atspi.Cache.GetItems (supported by GTK/Qt)
            let cache_res: Option<Vec<CacheItem>> = async {
                let proxy = Proxy::new(&conn, dest.as_str(), ATSPI_CACHE_PATH, IFACE_CACHE)
                    .await
                    .ok()?;
                tokio::time::timeout(
                    Duration::from_millis(120),
                    proxy.call("GetItems", &()),
                )
                .await
                .ok()?
                .ok()
            }
            .await;

            if let Some(items) = cache_res {
                let mut parent_map: HashMap<String, String> = HashMap::with_capacity(items.len());
                let mut focused_paths: Vec<String> = Vec::new();
                for item in &items {
                    let obj_path = item.0 .1.as_str().to_string();
                    let par_path = item.2 .1.as_str().to_string();
                    let state0 = item.9.first().copied().unwrap_or(0);
                    if (state0 & STATE_FOCUSED) != 0 {
                        focused_paths.push(obj_path.clone());
                    }
                    parent_map.insert(obj_path, par_path);
                }
                for fp in focused_paths {
                    let mut cur = fp.as_str();
                    for _ in 0..64 {
                        if win_paths.contains(cur) {
                            return Some((dest.clone(), cur.to_string()));
                        }
                        match parent_map.get(cur) {
                            Some(p) if !p.is_empty() && p != cur => cur = p.as_str(),
                            _ => break,
                        }
                    }
                }
                return None;
            }

            // Fallback (Chrome/Electron): bounded parallel BFS for STATE_FOCUSED
            for wp in win_paths_vec {
                let found = tokio::time::timeout(
                    Duration::from_millis(300),
                    window_has_focused_bfs(&conn, &dest, &wp),
                )
                .await
                .unwrap_or(false);
                if found {
                    return Some((dest.clone(), wp));
                }
            }
            None
        });
    }

    let mut focused_set: HashSet<(String, String)> = HashSet::new();
    while let Some(res) = set.join_next().await {
        if let Ok(Some(found)) = res {
            focused_set.insert(found);
        }
    }
    if focused_set.is_empty() {
        return None;
    }
    // Prefer a window that is both STATE_ACTIVE and has a STATE_FOCUSED descendant;
    // otherwise prefer the most recently registered focused window.
    if let Some(w) = candidates
        .iter()
        .rev()
        .find(|w| w.active && focused_set.contains(&(w.dest.clone(), w.path.clone())))
    {
        return Some((w.dest.clone(), w.path.clone()));
    }
    candidates
        .iter()
        .rev()
        .find(|w| focused_set.contains(&(w.dest.clone(), w.path.clone())))
        .map(|w| (w.dest.clone(), w.path.clone()))
}

async fn collect_snapshot(
    conn: &Connection,
    opts: &ReadOptions,
    workarea: Option<&Rect>,
    t0: Instant,
) -> Result<TreeSnapshot> {
    let explicit_all = opts.all_windows
        || matches!(
            opts.window.as_deref().map(|s| s.trim()),
            Some("*" | "all" | "ALL")
        );
    let win_filter = if explicit_all {
        None
    } else {
        opts.window.as_deref()
    };

    let apps = get_children(conn, ATSPI_REGISTRY_DEST, ATSPI_ROOT_PATH)
        .await
        .context("list AT-SPI desktop apps")?;

    let mut candidates: Vec<WinCandidate> = Vec::new();
    for (app_dest, app_path) in apps {
        let app_name = get_name(conn, &app_dest, app_path.as_str()).await;
        if let Some(ref f) = opts.app {
            if !app_name.to_lowercase().contains(&f.to_lowercase()) {
                continue;
            }
        }
        let Ok(wins) = get_children(conn, &app_dest, app_path.as_str()).await else {
            continue;
        };
        for (w_dest, w_path) in wins {
            let wp = w_path.as_str().to_string();
            let (title, state0, rect, child_count) = tokio::join!(
                get_name(conn, &w_dest, &wp),
                get_state_word0(conn, &w_dest, &wp),
                get_extents(conn, &w_dest, &wp),
                get_child_count(conn, &w_dest, &wp),
            );
            let showing = (state0 & STATE_SHOWING) != 0;
            let active = (state0 & STATE_ACTIVE) != 0;
            let rect = rect.unwrap_or(Rect {
                x: 0,
                y: 0,
                w: 0,
                h: 0,
            });
            if !showing || rect.w <= 0 || rect.h <= 0 {
                continue;
            }
            if let Some(wf) = win_filter {
                if !title.to_lowercase().contains(&wf.to_lowercase()) {
                    continue;
                }
            }
            candidates.push(WinCandidate {
                app: app_name.clone(),
                title,
                dest: w_dest,
                path: wp,
                rect,
                active,
                showing,
                child_count,
            });
        }
    }

    // Default to the single focused/active window unless explicit all/window/app filter is given.
    // AT-SPI focus states can be stale on Wayland, so report what else could have been meant.
    let mut other_windows: Vec<String> = Vec::new();
    let selected: Vec<WinCandidate> = if explicit_all || win_filter.is_some() || opts.app.is_some() {
        candidates
    } else {
        let app_wins: Vec<WinCandidate> = candidates
            .iter()
            .filter(|w| !is_desktop_shell_window(w))
            .cloned()
            .collect();
        let pool = if app_wins.is_empty() {
            &candidates
        } else {
            &app_wins
        };

        let focused = find_focused_window(conn, pool).await;
        let chosen = match focused
            .and_then(|(d, p)| pool.iter().find(|w| w.dest == d && w.path == p))
        {
            Some(w) => vec![w.clone()],
            None => select_fallback_active(pool),
        };
        other_windows = pool
            .iter()
            .filter(|w| !chosen.iter().any(|c| c.dest == w.dest && c.path == w.path))
            .map(|w| truncate_str(&w.title, 60))
            .collect();
        chosen
    };

    let mut windows = Vec::with_capacity(selected.len());
    let mut elements = Vec::new();
    let mut truncated = false;
    let mut seen_dedup: HashSet<(String, i32, i32)> = HashSet::new();

    for win in &selected {
        let (off_x, off_y) = window_screen_offset(win, workarea);
        let adj_win_rect = Rect {
            x: win.rect.x + off_x,
            y: win.rect.y + off_y,
            w: win.rect.w,
            h: win.rect.h,
        };
        let no_a11y_tree = win.child_count == 0
            || (win.app.contains("Chrome") && win.child_count <= 1 && !has_deep_children(conn, &win.dest, &win.path).await);

        windows.push(WindowSummary {
            app: win.app.clone(),
            title: truncate_str(&win.title, 80),
            rect: adj_win_rect,
            active: win.active,
            child_count: win.child_count,
            no_a11y_tree,
        });

        if !win.showing || elements.len() >= opts.max_elements {
            if elements.len() >= opts.max_elements {
                truncated = true;
            }
            continue;
        }

        // Level-by-level parallel BFS walk
        let mut level: Vec<(String, String)> = vec![(win.dest.clone(), win.path.clone())];
        let mut visited_nodes = 0usize;
        let max_visit = 1500usize;

        for depth in 0..=opts.max_depth {
            if level.is_empty() || elements.len() >= opts.max_elements || visited_nodes >= max_visit {
                if !level.is_empty() {
                    truncated = true;
                }
                break;
            }

            let mut next_level: Vec<(String, String)> = Vec::new();
            let want_children_depth = depth < opts.max_depth;

            for chunk in level.chunks(32) {
                if elements.len() >= opts.max_elements || visited_nodes >= max_visit {
                    truncated = true;
                    break;
                }
                let mut set = tokio::task::JoinSet::new();
                for (idx, (dest, path)) in chunk.iter().enumerate() {
                    let conn = conn.clone();
                    let dest = dest.clone();
                    let path = path.clone();
                    set.spawn(async move {
                        if depth == 0 {
                            let children = get_children(&conn, &dest, &path).await.unwrap_or_default();
                            return (idx, None, children);
                        }
                        let (raw_role, name, state0, rect) = tokio::join!(
                            get_role_name(&conn, &dest, &path),
                            get_name(&conn, &dest, &path),
                            get_state_word0(&conn, &dest, &path),
                            get_extents(&conn, &dest, &path),
                        );
                        let showing = (state0 & STATE_SHOWING) != 0;
                        if !showing {
                            return (idx, None, Vec::new());
                        }
                        let is_leaf = matches!(raw_role.as_str(), "static" | "label" | "image");
                        let children = if want_children_depth && !is_leaf {
                            get_children(&conn, &dest, &path).await.unwrap_or_default()
                        } else {
                            Vec::new()
                        };
                        let value = if matches!(raw_role.as_str(), "entry" | "text" | "password text" | "combo box") {
                            get_text(&conn, &dest, &path).await
                        } else {
                            None
                        };
                        (idx, Some((raw_role, name, state0, rect, value)), children)
                    });
                }

                let mut results: Vec<(usize, Option<(String, String, u32, Option<Rect>, Option<String>)>, Vec<(String, OwnedObjectPath)>)> =
                    Vec::with_capacity(chunk.len());
                while let Some(res) = set.join_next().await {
                    if let Ok(item) = res {
                        results.push(item);
                    }
                }
                results.sort_by_key(|r| r.0);

                for (_idx, node_opt, children) in results {
                    visited_nodes += 1;
                    if let Some((raw_role, name, state0, rect_opt, value)) = node_opt {
                        if let Some(raw_r) = rect_opt {
                            let r = Rect {
                                x: raw_r.x + off_x,
                                y: raw_r.y + off_y,
                                w: raw_r.w,
                                h: raw_r.h,
                            };
                            if r.w > 0 && r.h > 0 && r.x + r.w > 0 && r.y + r.h > 0 && r.x < 3840 && r.y < 2160 {
                                let cx = r.x + r.w / 2;
                                let cy = r.y + r.h / 2;
                                let (role_short, base_interactive) = compact_role(&raw_role);
                                let focusable = (state0 & STATE_FOCUSABLE) != 0;
                                let editable = (state0 & STATE_EDITABLE) != 0;
                                let interactive = base_interactive
                                    || (editable && !is_container_role(&raw_role))
                                    || (focusable && !is_container_role(&raw_role) && raw_role != "document web");

                                let clean_name = truncate_str(&name, 80);
                                let want_node = if opts.interactive_only {
                                    interactive
                                } else if interactive {
                                    true
                                } else {
                                    !is_container_role(&raw_role)
                                        && !clean_name.is_empty()
                                        && matches!(role_short, "h" | "text" | "img")
                                };

                                if want_node && (!clean_name.is_empty() || interactive) {
                                    let dedup_key = (clean_name.clone(), cx / 4, cy / 4);
                                    if clean_name.is_empty() || !seen_dedup.contains(&dedup_key) {
                                        if !clean_name.is_empty() {
                                            seen_dedup.insert(dedup_key);
                                        }
                                        let focused = (state0 & STATE_FOCUSED) != 0;
                                        let checked = (state0 & STATE_CHECKED) != 0 || (state0 & STATE_SELECTED) != 0;
                                        let disabled = (state0 & STATE_ENABLED) == 0 && interactive;

                                        elements.push(UiElement {
                                            ref_id: elements.len() + 1,
                                            role: role_short.to_string(),
                                            raw_role,
                                            name: clean_name,
                                            value,
                                            rect: r,
                                            cx,
                                            cy,
                                            interactive,
                                            focused,
                                            checked,
                                            disabled,
                                        });
                                        if elements.len() >= opts.max_elements {
                                            truncated = true;
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    for (cd, cp) in children {
                        next_level.push((cd, cp.to_string()));
                    }
                }
            }
            level = next_level;
        }
    }

    Ok(TreeSnapshot {
        windows,
        elements,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
        truncated,
        other_windows,
    })
}

async fn has_deep_children(conn: &Connection, dest: &str, path: &str) -> bool {
    let Ok(children) = get_children(conn, dest, path).await else {
        return false;
    };
    if children.is_empty() {
        return false;
    }
    for (cd, cp) in children.into_iter().take(2) {
        if get_child_count(conn, &cd, cp.as_str()).await > 0 {
            return true;
        }
    }
    false
}

pub fn format_compact(snap: &TreeSnapshot) -> String {
    let mut lines = Vec::new();
    for w in &snap.windows {
        let act = if w.active { " [active]" } else { "" };
        let warn = if w.no_a11y_tree {
            " [no-a11y-tree: launch Chrome with --force-renderer-accessibility or use screen]"
        } else {
            ""
        };
        lines.push(format!(
            "win: {} ({}) ({},{},{},{}){}{}",
            w.title, w.app, w.rect.x, w.rect.y, w.rect.w, w.rect.h, act, warn
        ));
    }
    if !snap.other_windows.is_empty() {
        lines.push(format!(
            "note: the focused window is a guess. Check it is the one on screen; if not, pass `window`. Others: {}",
            snap.other_windows.join(" | ")
        ));
    }
    for el in &snap.elements {
        lines.push(format_element_line(el, ""));
    }
    if snap.truncated {
        lines.push(format!("... (truncated at {} elements)", snap.elements.len()));
    }
    lines.push(format!(
        "elements={} read_ms={:.1} coords=screen",
        snap.elements.len(),
        snap.elapsed_ms
    ));
    lines.join("\n")
}

fn format_element_line(el: &UiElement, prefix: &str) -> String {
    let mut flags = String::new();
    if el.focused {
        flags.push_str(" *focused");
    }
    if el.checked {
        flags.push_str(" *checked");
    }
    if el.disabled {
        flags.push_str(" *disabled");
    }
    let val = match &el.value {
        Some(v) if v != &el.name => format!(" val={:?}", v),
        _ => String::new(),
    };
    format!(
        "{}[{}] {} {:?}{} @({},{}){}",
        prefix, el.ref_id, el.role, el.name, val, el.cx, el.cy, flags
    )
}

pub fn diff_snapshots(prev: Option<&TreeSnapshot>, curr: &TreeSnapshot) -> String {
    let Some(prev) = prev else {
        return format_compact(curr);
    };

    let prev_win = prev.windows.first().map(|w| (&w.app, &w.title));
    let curr_win = curr.windows.first().map(|w| (&w.app, &w.title));
    if prev_win != curr_win {
        return format_compact(curr);
    }

    let mut prev_map: HashMap<(&str, &str, i32, i32), &UiElement> = HashMap::new();
    for el in &prev.elements {
        prev_map.insert((el.role.as_str(), el.name.as_str(), el.cx / 8, el.cy / 8), el);
    }

    let mut curr_keys: HashSet<(&str, &str, i32, i32)> = HashSet::new();
    let mut diff_lines = Vec::new();

    for el in &curr.elements {
        let k = (el.role.as_str(), el.name.as_str(), el.cx / 8, el.cy / 8);
        curr_keys.insert(k);
        match prev_map.get(&k) {
            None => diff_lines.push(format_element_line(el, "+ ")),
            Some(old) => {
                if old.value != el.value || old.checked != el.checked || old.focused != el.focused {
                    diff_lines.push(format_element_line(el, "~ "));
                }
            }
        }
    }

    for el in &prev.elements {
        let k = (el.role.as_str(), el.name.as_str(), el.cx / 8, el.cy / 8);
        if !curr_keys.contains(&k) {
            diff_lines.push(format!("- {} {:?} @({},{})", el.role, el.name, el.cx, el.cy));
        }
    }

    if diff_lines.len() > 25 {
        return format_compact(curr);
    }

    let header = if let Some(w) = curr.windows.first() {
        format!("win: {} ({}) elements={} read_ms={:.1}", w.title, w.app, curr.elements.len(), curr.elapsed_ms)
    } else {
        format!("elements={} read_ms={:.1}", curr.elements.len(), curr.elapsed_ms)
    };

    if diff_lines.is_empty() {
        format!("{}\nno UI changes", header)
    } else {
        format!("{}\n{}", header, diff_lines.join("\n"))
    }
}

pub fn resolve_ref(snap: &TreeSnapshot, ref_id: usize) -> Option<&UiElement> {
    snap.elements.iter().find(|e| e.ref_id == ref_id)
}

pub fn resolve_text<'a>(snap: &'a TreeSnapshot, query: &str) -> Option<&'a UiElement> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return None;
    }
    // 1. Exact interactive match on name or value
    if let Some(el) = snap.elements.iter().find(|e| {
        e.interactive
            && (e.name.to_lowercase() == q
                || e.value.as_ref().map_or(false, |v| v.to_lowercase() == q))
    }) {
        return Some(el);
    }
    // 2. Exact any match
    if let Some(el) = snap.elements.iter().find(|e| {
        e.name.to_lowercase() == q || e.value.as_ref().map_or(false, |v| v.to_lowercase() == q)
    }) {
        return Some(el);
    }
    // 3. Substring interactive match (shortest name first)
    let mut matches: Vec<&UiElement> = snap
        .elements
        .iter()
        .filter(|e| {
            e.interactive
                && (e.name.to_lowercase().contains(&q)
                    || e.value
                        .as_ref()
                        .map_or(false, |v| v.to_lowercase().contains(&q)))
        })
        .collect();
    if !matches.is_empty() {
        matches.sort_by_key(|e| e.name.len());
        return Some(matches[0]);
    }
    // 4. Substring any match
    let mut any_matches: Vec<&UiElement> = snap
        .elements
        .iter()
        .filter(|e| {
            e.name.to_lowercase().contains(&q)
                || e.value
                    .as_ref()
                    .map_or(false, |v| v.to_lowercase().contains(&q))
        })
        .collect();
    any_matches.sort_by_key(|e| e.name.len());
    any_matches.into_iter().next()
}
