//! `sensed-tray` — Apple/SF-Symbols-inspired KDE Plasma `StatusNotifierItem` tray indicator.
//!
//! Features:
//! - Borderless monochrome 2×-supersampled SDF glyph with integrated battery bar
//! - Auto panel-luminance ink detection (Breeze Dark / Light / Twilight)
//! - Flat, calm, zero-icon `dbusmenu` with native radio bullets and 1-line version footer
//! - Automatic `StatusNotifierWatcher` recovery across `plasmashell` restarts.

use crate::icon::render_icon_pixmap_set;
use crate::ipc::{
    INLINE_PROFILE_LIMIT, PolledState, format_auto_profile_label, format_footer_label,
    format_header, format_profile_submenu_label, format_subtitle, format_tooltip,
    humanize_profile_name, poll_state, run_systemctl, send_ipc, short_model_name,
    start_sensed_guarded,
};
use crate::update::{
    CHECK_INTERVAL, INITIAL_CHECK_DELAY, UpdateInfo, check_latest_release, open_release_page,
};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use zbus::connection::Builder;
use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const MENU_PATH: &str = "/MenuBar";
const ITEM_PATH: &str = "/StatusNotifierItem";

const ID_HEADER: i32 = 1;
const ID_SUBTITLE: i32 = 6;
const ID_SEP_1: i32 = 2;
const ID_PROFILE_AUTO: i32 = 10;
const ID_PROFILE_SUBMENU: i32 = 11;
const ID_SEP_2: i32 = 3;
const ID_TEST_VIBRATE: i32 = 20;
const ID_RESTART: i32 = 31;
const ID_STOP: i32 = 32;
const ID_START: i32 = 30;
const ID_SEP_3: i32 = 4;
const ID_ABOUT: i32 = 41;
const ID_QUIT: i32 = 40;
const ID_PROFILE_BASE: i32 = 1000;

type MenuItem = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);
type ToolTipPayload = (String, Vec<(i32, i32, Vec<u8>)>, String, String);

struct StableIdRegistry {
    key_to_id: HashMap<String, i32>,
    id_to_key: HashMap<i32, String>,
    next_id: i32,
}

impl Default for StableIdRegistry {
    fn default() -> Self {
        Self {
            key_to_id: HashMap::new(),
            id_to_key: HashMap::new(),
            next_id: ID_PROFILE_BASE,
        }
    }
}

impl StableIdRegistry {
    fn id_for(&mut self, key: &str) -> i32 {
        if let Some(&id) = self.key_to_id.get(key) {
            return id;
        }
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.key_to_id.insert(key.to_owned(), id);
        self.id_to_key.insert(id, key.to_owned());
        id
    }

    fn key_for(&self, id: i32) -> Option<&str> {
        self.id_to_key.get(&id).map(String::as_str)
    }
}

fn ov_str(s: impl Into<String>) -> OwnedValue {
    Value::from(s.into()).try_into().expect("string OwnedValue")
}

fn ov_bool(b: bool) -> OwnedValue {
    Value::from(b).try_into().expect("bool OwnedValue")
}

fn ov_i32(n: i32) -> OwnedValue {
    Value::from(n).try_into().expect("i32 OwnedValue")
}

fn item_label(id: i32, label: impl Into<String>, enabled: bool) -> MenuItem {
    let mut props = HashMap::new();
    props.insert("label".to_owned(), ov_str(label));
    props.insert("enabled".to_owned(), ov_bool(enabled));
    (id, props, Vec::new())
}

fn item_radio(id: i32, label: impl Into<String>, checked: bool, enabled: bool) -> MenuItem {
    let mut props = HashMap::new();
    props.insert("label".to_owned(), ov_str(label));
    props.insert("toggle-type".to_owned(), ov_str("radio"));
    props.insert("toggle-state".to_owned(), ov_i32(i32::from(checked)));
    props.insert("enabled".to_owned(), ov_bool(enabled));
    (id, props, Vec::new())
}

fn item_sep(id: i32) -> MenuItem {
    let mut props = HashMap::new();
    props.insert("type".to_owned(), ov_str("separator"));
    (id, props, Vec::new())
}

/// Detects whether the KDE Plasma panel uses a dark background (defaults to `true`).
fn detect_dark_panel() -> bool {
    let config_dir = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".config"))
        });
    let Some(cfg) = config_dir else {
        return true;
    };

    // Prefer explicit Plasma panel theme (`plasmarc`), then `kdeglobals` ColorScheme.
    if let Ok(plasmarc) = fs::read_to_string(cfg.join("plasmarc"))
        && let Some(theme) = ini_value(&plasmarc, "Theme", "name")
    {
        let lower = theme.to_ascii_lowercase();
        if lower.contains("dark") || lower.contains("twilight") || lower.contains("black") {
            return true;
        }
        if lower.contains("light") || lower.contains("white") {
            return false;
        }
    }
    if let Ok(globals) = fs::read_to_string(cfg.join("kdeglobals"))
        && let Some(scheme) = ini_value(&globals, "General", "ColorScheme")
    {
        let lower = scheme.to_ascii_lowercase();
        if lower.contains("light") {
            return false;
        }
        if lower.contains("dark") {
            return true;
        }
    }
    true
}

fn ini_value<'a>(text: &'a str, target_section: &str, target_key: &str) -> Option<&'a str> {
    let mut section = "";
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = rest.trim();
            continue;
        }
        if section == target_section
            && let Some((k, v)) = line.split_once('=')
            && k.trim() == target_key
        {
            return Some(v.trim());
        }
    }
    None
}

struct SharedTray {
    polled: PolledState,
    dark_panel: bool,
    available_update: Option<UpdateInfo>,
    revision: u32,
    ids: StableIdRegistry,
}

impl Default for SharedTray {
    fn default() -> Self {
        Self {
            polled: PolledState::default(),
            dark_panel: detect_dark_panel(),
            available_update: None,
            revision: 1,
            ids: StableIdRegistry::default(),
        }
    }
}

fn filter_props(
    props: HashMap<String, OwnedValue>,
    filter: &[String],
) -> HashMap<String, OwnedValue> {
    if filter.is_empty() {
        props
    } else {
        props
            .into_iter()
            .filter(|(k, _)| filter.contains(k))
            .collect()
    }
}

fn encode_menu_item((id, props, ch): MenuItem, filter: &[String]) -> OwnedValue {
    Value::from((id, filter_props(props, filter), ch))
        .try_into()
        .expect("menu child")
}

fn build_profile_items(shared: &mut SharedTray) -> Vec<MenuItem> {
    let st_opt = shared.polled.status.as_ref();
    let ipc_up = st_opt.is_some();
    let is_manual = st_opt.is_some_and(|s| s.profile_source == "manual");
    let auto_label = format_auto_profile_label(st_opt);
    let mut list = vec![item_radio(
        ID_PROFILE_AUTO,
        auto_label,
        ipc_up && !is_manual,
        ipc_up,
    )];
    for slug in &shared.polled.profiles {
        let id = shared.ids.id_for(&format!("profile:{slug}"));
        let checked = is_manual && st_opt.is_some_and(|s| s.active_profile == *slug);
        list.push(item_radio(id, humanize_profile_name(slug), checked, ipc_up));
    }
    list
}

fn build_items(shared: &mut SharedTray, filter: &[String]) -> Vec<MenuItem> {
    let st_opt = shared.polled.status.as_ref();
    let ipc_up = st_opt.is_some();
    let connected = st_opt.is_some_and(|s| s.phase == "running");
    let collapse = shared.polled.profiles.len() > INLINE_PROFILE_LIMIT;

    let mut items = vec![
        item_label(ID_HEADER, format_header(st_opt), false),
        item_label(ID_SUBTITLE, format_subtitle(st_opt), false),
        item_sep(ID_SEP_1),
    ];

    if collapse {
        let sub_label = format_profile_submenu_label(st_opt);
        let sub_children: Vec<OwnedValue> = build_profile_items(shared)
            .into_iter()
            .map(|child| encode_menu_item(child, filter))
            .collect();
        let mut sub_props = HashMap::new();
        sub_props.insert("label".to_owned(), ov_str(sub_label));
        sub_props.insert("enabled".to_owned(), ov_bool(ipc_up));
        sub_props.insert("children-display".to_owned(), ov_str("submenu"));
        items.push((ID_PROFILE_SUBMENU, sub_props, sub_children));
    } else {
        items.extend(build_profile_items(shared));
    }

    items.push(item_sep(ID_SEP_2));
    items.push(item_label(ID_TEST_VIBRATE, "Test Vibration", connected));

    if ipc_up {
        items.push(item_label(ID_RESTART, "Restart Service", true));
        items.push(item_label(ID_STOP, "Stop Service", true));
    } else {
        items.push(item_label(ID_START, "Start Service", true));
    }

    items.push(item_sep(ID_SEP_3));
    let upd_ver = shared.available_update.as_ref().map(|u| u.version.as_str());
    let upd_clickable = upd_ver.is_some();
    items.push(item_label(
        ID_ABOUT,
        format_footer_label(upd_ver),
        upd_clickable,
    ));
    items.push(item_label(ID_QUIT, "Quit Tray", true));
    items
}

fn build_flat_props(shared: &mut SharedTray) -> Vec<(i32, HashMap<String, OwnedValue>)> {
    let mut out: Vec<(i32, HashMap<String, OwnedValue>)> = build_items(shared, &[])
        .into_iter()
        .map(|(id, props, _)| (id, props))
        .collect();
    if shared.polled.profiles.len() > INLINE_PROFILE_LIMIT {
        for (id, props, _) in build_profile_items(shared) {
            out.push((id, props));
        }
    }
    out
}

fn build_layout_for(shared: &mut SharedTray, parent_id: i32, filter: &[String]) -> MenuItem {
    if parent_id == ID_PROFILE_SUBMENU && shared.polled.profiles.len() > INLINE_PROFILE_LIMIT {
        let st_opt = shared.polled.status.as_ref();
        let ipc_up = st_opt.is_some();
        let sub_label = format_profile_submenu_label(st_opt);
        let children: Vec<OwnedValue> = build_profile_items(shared)
            .into_iter()
            .map(|c| encode_menu_item(c, filter))
            .collect();
        let mut sub_props = HashMap::new();
        sub_props.insert("label".to_owned(), ov_str(sub_label));
        sub_props.insert("enabled".to_owned(), ov_bool(ipc_up));
        sub_props.insert("children-display".to_owned(), ov_str("submenu"));
        return (
            ID_PROFILE_SUBMENU,
            filter_props(sub_props, filter),
            children,
        );
    }

    let children = build_items(shared, filter)
        .into_iter()
        .map(|c| encode_menu_item(c, filter))
        .collect();
    let mut root_props = HashMap::new();
    root_props.insert("children-display".to_owned(), ov_str("submenu"));
    (0, root_props, children)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum NotifySlot {
    Conn,
    Battery,
    Health,
    Update,
}

struct NotificationManager {
    conn: zbus::Connection,
    slot_ids: HashMap<NotifySlot, u32>,
    has_polled_once: bool,
    disconnect_since: Option<Instant>,
    degraded_since: Option<Instant>,
    degraded_notified: bool,
    warned_bat_levels: HashSet<u8>,
}

impl NotificationManager {
    fn new(conn: zbus::Connection) -> Self {
        Self {
            conn,
            slot_ids: HashMap::new(),
            has_polled_once: false,
            disconnect_since: None,
            degraded_since: None,
            degraded_notified: false,
            warned_bat_levels: HashSet::new(),
        }
    }

    async fn send(&mut self, slot: NotifySlot, summary: &str, body: &str) {
        let replaces_id = *self.slot_ids.get(&slot).unwrap_or(&0);
        let Ok(proxy) = zbus::Proxy::new(
            &self.conn,
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
        )
        .await
        else {
            return;
        };
        let empty_actions: &[&str] = &[];
        let hints: HashMap<&str, Value<'_>> = HashMap::new();
        let res: zbus::Result<u32> = proxy
            .call(
                "Notify",
                &(
                    "sensed",
                    replaces_id,
                    "input-gamepad-symbolic",
                    summary,
                    body,
                    empty_actions,
                    hints,
                    3500_i32,
                ),
            )
            .await;
        if let Ok(id) = res {
            self.slot_ids.insert(slot, id);
        }
    }

    async fn on_update(&mut self, prev: &PolledState, next: &PolledState) {
        // Skip initial startup snapshot so launching tray doesn't spam a toast.
        if !self.has_polled_once {
            self.has_polled_once = true;
            return;
        }
        let old_p = prev.status.as_ref().map(|s| s.phase.as_str());
        let new_p = next.status.as_ref().map(|s| s.phase.as_str());
        let now = Instant::now();

        match (old_p, new_p) {
            (Some("waiting") | None, Some("running")) => {
                self.disconnect_since = None;
                let (title, body) = format_tooltip(next);
                self.send(NotifySlot::Conn, &title, &body).await;
            }
            (Some("running"), Some("waiting")) => self.disconnect_since = Some(now),
            (_, Some("waiting")) => {
                if let Some(since) = self.disconnect_since
                    && now.duration_since(since) >= Duration::from_secs(3)
                {
                    self.disconnect_since = None;
                    self.send(NotifySlot::Conn, "No Controller", "Controller disconnected")
                        .await;
                }
            }
            _ => self.disconnect_since = None,
        }

        if let Some(st) = next.status.as_ref() {
            if st.phase == "running" && (!st.audio_sink_ready || !st.audio_capture_alive) {
                if let Some(since) = self.degraded_since {
                    if !self.degraded_notified
                        && now.duration_since(since) >= Duration::from_secs(4)
                    {
                        self.degraded_notified = true;
                        self.send(
                            NotifySlot::Health,
                            "Audio unavailable",
                            "Virtual haptics sink is offline; try Restart Service.",
                        )
                        .await;
                    }
                } else {
                    self.degraded_since = Some(now);
                }
            } else {
                self.degraded_since = None;
                self.degraded_notified = false;
            }

            if st.phase == "running"
                && let Some(pct) = st.battery_percent
            {
                if matches!(st.charging_state.as_deref(), Some("charging" | "full")) {
                    self.warned_bat_levels.clear();
                } else {
                    self.warned_bat_levels.retain(|&th| pct <= th + 5);
                    for th in [10_u8, 20] {
                        if pct <= th && self.warned_bat_levels.insert(th) {
                            for higher in [10_u8, 20] {
                                if higher >= th {
                                    self.warned_bat_levels.insert(higher);
                                }
                            }
                            self.send(
                                NotifySlot::Battery,
                                &format!("Low Battery ({pct}%)"),
                                short_model_name(&st.model),
                            )
                            .await;
                            break;
                        }
                    }
                }
            }
        }
    }
}

struct TrayItem {
    shared: Arc<RwLock<SharedTray>>,
}

#[interface(name = "org.kde.StatusNotifierItem")]
#[allow(clippy::unused_self, clippy::needless_pass_by_value)]
impl TrayItem {
    #[zbus(property)]
    fn category(&self) -> &'static str {
        "ApplicationStatus"
    }
    #[zbus(property)]
    fn id(&self) -> &'static str {
        "sensed-tray"
    }
    #[zbus(property)]
    fn title(&self) -> &'static str {
        "sensed"
    }
    #[zbus(property)]
    fn status(&self) -> &'static str {
        let v = self
            .shared
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .polled
            .visual;
        if v.needs_attention() {
            "NeedsAttention"
        } else {
            "Active"
        }
    }
    #[zbus(property)]
    fn window_id(&self) -> i32 {
        0
    }
    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn menu(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from(MENU_PATH).expect("menu path")
    }
    #[zbus(property)]
    fn icon_name(&self) -> &'static str {
        ""
    }
    #[zbus(property)]
    fn attention_icon_name(&self) -> &'static str {
        ""
    }
    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        let g = self
            .shared
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        render_icon_pixmap_set(g.polled.visual, g.dark_panel)
    }
    #[zbus(property)]
    fn attention_icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        let g = self
            .shared
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        render_icon_pixmap_set(g.polled.visual, g.dark_panel)
    }
    #[zbus(property)]
    fn tool_tip(&self) -> ToolTipPayload {
        let guard = self
            .shared
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (title, body) = format_tooltip(&guard.polled);
        (String::new(), Vec::new(), title, body)
    }
    fn activate(&self, _x: i32, _y: i32) {}
    fn context_menu(&self, _x: i32, _y: i32) {}
    fn secondary_activate(&self, _x: i32, _y: i32) {}
    fn scroll(&self, _delta: i32, _orientation: &str) {}
    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_attention_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_status(emitter: &SignalEmitter<'_>, status: &str) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_tool_tip(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

struct TrayMenu {
    shared: Arc<RwLock<SharedTray>>,
    conn: zbus::Connection,
    quit_tx: tokio::sync::mpsc::Sender<()>,
}

impl TrayMenu {
    async fn refresh_menu(&self, timeout_ms: u64) -> bool {
        let next = poll_state(timeout_ms).await;
        let (changed, rev) = {
            let mut g = self
                .shared
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let ch = g.polled != next;
            if ch {
                g.polled = next;
                g.revision = g.revision.wrapping_add(1);
            }
            (ch, g.revision)
        };
        if changed && let Ok(em) = SignalEmitter::new(&self.conn, MENU_PATH) {
            let _ = Self::layout_updated(&em, rev, 0).await;
        }
        changed
    }
}

#[interface(name = "com.canonical.dbusmenu")]
#[allow(clippy::unused_self, clippy::needless_pass_by_value)]
impl TrayMenu {
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }
    #[zbus(property)]
    fn text_direction(&self) -> &'static str {
        "ltr"
    }
    #[zbus(property)]
    fn status(&self) -> &'static str {
        "normal"
    }
    #[zbus(property)]
    fn icon_theme_path(&self) -> Vec<String> {
        Vec::new()
    }

    fn get_layout(
        &self,
        parent_id: i32,
        _recursion_depth: i32,
        property_names: Vec<String>,
    ) -> (u32, MenuItem) {
        let mut g = self
            .shared
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let rev = g.revision;
        (rev, build_layout_for(&mut g, parent_id, &property_names))
    }

    fn get_group_properties(
        &self,
        ids: Vec<i32>,
        property_names: Vec<String>,
    ) -> Vec<(i32, HashMap<String, OwnedValue>)> {
        let mut g = self
            .shared
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        build_flat_props(&mut g)
            .into_iter()
            .filter(|(id, _)| ids.is_empty() || ids.contains(id))
            .map(|(id, props)| (id, filter_props(props, &property_names)))
            .collect()
    }

    fn get_property(&self, id: i32, name: &str) -> OwnedValue {
        let mut g = self
            .shared
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        build_flat_props(&mut g)
            .into_iter()
            .find(|(cid, _)| *cid == id)
            .and_then(|(_, props)| props.get(name).cloned())
            .unwrap_or_else(|| ov_str(""))
    }

    async fn event(&self, id: i32, event_id: &str, _data: OwnedValue, _timestamp: u32) {
        if event_id != "clicked" {
            return;
        }
        let dyn_key = self
            .shared
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ids
            .key_for(id)
            .map(str::to_owned);
        match id {
            ID_PROFILE_AUTO => {
                let _ = send_ipc("profile.clear").await;
                let _ = self.refresh_menu(250).await;
            }
            ID_TEST_VIBRATE => {
                let _ = send_ipc("haptics.test all").await;
            }
            ID_START => {
                let _ = start_sensed_guarded();
            }
            ID_RESTART => run_systemctl("restart"),
            ID_STOP => run_systemctl("stop"),
            ID_ABOUT => {
                let url = self
                    .shared
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .available_update
                    .as_ref()
                    .map(|u| u.url.clone());
                if let Some(url) = url {
                    open_release_page(&url);
                }
            }
            ID_QUIT => {
                let _ = self.quit_tx.send(()).await;
            }
            _ => {
                if let Some(slug) = dyn_key.as_deref().and_then(|k| k.strip_prefix("profile:")) {
                    let _ = send_ipc(&format!("profile.set {slug}")).await;
                    let _ = self.refresh_menu(250).await;
                }
            }
        }
    }

    fn event_group(&self, _events: Vec<(i32, String, OwnedValue, u32)>) -> Vec<i32> {
        Vec::new()
    }

    async fn about_to_show(&self, _id: i32) -> bool {
        self.refresh_menu(150).await
    }

    fn about_to_show_group(&self, _ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        (Vec::new(), Vec::new())
    }

    #[zbus(signal)]
    async fn layout_updated(
        emitter: &SignalEmitter<'_>,
        revision: u32,
        parent: i32,
    ) -> zbus::Result<()>;
}

async fn register_with_watcher(conn: &zbus::Connection) -> zbus::Result<()> {
    let unique = conn.unique_name().map_or_else(
        || "org.kde.StatusNotifierItem".to_owned(),
        |n| n.as_str().to_owned(),
    );
    let proxy = zbus::Proxy::new(
        conn,
        "org.kde.StatusNotifierWatcher",
        "/StatusNotifierWatcher",
        "org.kde.StatusNotifierWatcher",
    )
    .await?;
    let _: () = proxy
        .call("RegisterStatusNotifierItem", &(unique.as_str(),))
        .await?;
    tracing::info!(service = %unique, "registered sensed-tray with StatusNotifierWatcher");
    Ok(())
}

async fn watcher_owner(conn: &zbus::Connection) -> Option<String> {
    let proxy = zbus::Proxy::new(
        conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )
    .await
    .ok()?;
    let owner: zbus::Result<String> = proxy
        .call("GetNameOwner", &("org.kde.StatusNotifierWatcher",))
        .await;
    owner.ok().filter(|s| !s.is_empty())
}

async fn poll_and_emit(
    conn: &zbus::Connection,
    shared: &Arc<RwLock<SharedTray>>,
    notifier: &mut NotificationManager,
    check_theme: bool,
) {
    let next = poll_state(500).await;
    let next_dark = if check_theme {
        Some(detect_dark_panel())
    } else {
        None
    };
    let (prev, changed_all, changed_icon, changed_attn, rev) = {
        let mut g = shared
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev = g.polled.clone();
        let theme_changed = next_dark.is_some_and(|d| d != g.dark_panel);
        if let Some(d) = next_dark {
            g.dark_panel = d;
        }
        let changed_all = g.polled != next || theme_changed;
        let changed_icon = g.polled.visual != next.visual || theme_changed;
        let changed_attn = g.polled.visual.attention_key() != next.visual.attention_key();
        if changed_all {
            g.polled = next.clone();
            g.revision = g.revision.wrapping_add(1);
        }
        (prev, changed_all, changed_icon, changed_attn, g.revision)
    };
    notifier.on_update(&prev, &next).await;

    if changed_all {
        if let Ok(em) = SignalEmitter::new(conn, ITEM_PATH) {
            if changed_icon {
                let _ = TrayItem::new_icon(&em).await;
            }
            if changed_attn {
                let _ = TrayItem::new_attention_icon(&em).await;
                let st = if next.visual.needs_attention() {
                    "NeedsAttention"
                } else {
                    "Active"
                };
                let _ = TrayItem::new_status(&em, st).await;
            }
            let _ = TrayItem::new_tool_tip(&em).await;
        }
        if let Ok(em) = SignalEmitter::new(conn, MENU_PATH) {
            let _ = TrayMenu::layout_updated(&em, rev, 0).await;
        }
    }
}

fn spawn_update_checker() -> tokio::sync::mpsc::Receiver<UpdateInfo> {
    let (update_tx, update_rx) = tokio::sync::mpsc::channel::<UpdateInfo>(2);
    let _ = std::thread::Builder::new()
        .name("sensed-tray-update".to_owned())
        .spawn(move || {
            std::thread::sleep(INITIAL_CHECK_DELAY);
            loop {
                if let Some(info) = check_latest_release()
                    && update_tx.blocking_send(info).is_err()
                {
                    break;
                }
                std::thread::sleep(CHECK_INTERVAL);
            }
        });
    update_rx
}

pub async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let shared = Arc::new(RwLock::new(SharedTray::default()));
    let (quit_tx, mut quit_rx) = tokio::sync::mpsc::channel::<()>(1);
    let conn = Builder::session()?
        .serve_at(
            ITEM_PATH,
            TrayItem {
                shared: Arc::clone(&shared),
            },
        )?
        .build()
        .await?;
    conn.object_server()
        .at(
            MENU_PATH,
            TrayMenu {
                shared: Arc::clone(&shared),
                conn: conn.clone(),
                quit_tx,
            },
        )
        .await?;

    let mut last_watcher: Option<String> = None;
    for attempt in 0..10 {
        match register_with_watcher(&conn).await {
            Ok(()) => {
                last_watcher = watcher_owner(&conn).await;
                break;
            }
            Err(_) if attempt < 9 => {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "StatusNotifierWatcher unavailable; will retry");
            }
        }
    }

    let mut update_rx = spawn_update_checker();

    let mut notifier = NotificationManager::new(conn.clone());
    let mut notified_update: Option<String> = None;
    let ticker = tokio::sync::Mutex::new(tokio::time::interval(Duration::from_secs(2)));
    let mut tick_count: u64 = 0;
    loop {
        let mut t = ticker.lock().await;
        tokio::select! {
            _ = quit_rx.recv() => {
                tracing::info!("sensed-tray exiting");
                break;
            }
            Some(upd) = update_rx.recv() => {
                drop(t);
                let is_new = notified_update.as_deref() != Some(upd.version.as_str());
                let rev = {
                    let mut g = shared
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.available_update = Some(upd.clone());
                    g.revision = g.revision.wrapping_add(1);
                    g.revision
                };
                if let Ok(em) = SignalEmitter::new(&conn, MENU_PATH) {
                    let _ = TrayMenu::layout_updated(&em, rev, 0).await;
                }
                if is_new {
                    notified_update = Some(upd.version.clone());
                    notifier
                        .send(
                            NotifySlot::Update,
                            &format!("Update available ({})", upd.version),
                            &format!("sensed {} is available on GitHub.", upd.version),
                        )
                        .await;
                }
            }
            _ = t.tick() => {
                drop(t);
                tick_count = tick_count.wrapping_add(1);
                // Re-register automatically if plasmashell restarts and changes watcher owner.
                if tick_count.is_multiple_of(3) {
                    let cur = watcher_owner(&conn).await;
                    if cur.is_some() && cur != last_watcher {
                        if register_with_watcher(&conn).await.is_ok() {
                            last_watcher = cur;
                        }
                    } else if cur.is_none() {
                        last_watcher = None;
                    }
                }
                let check_theme = tick_count.is_multiple_of(10);
                poll_and_emit(&conn, &shared, &mut notifier, check_theme).await;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_id_registry_stays_stable() {
        let mut reg = StableIdRegistry::default();
        let a = reg.id_for("profile:action-shooter");
        let _ = reg.id_for("profile:aaa-new");
        assert_eq!(reg.id_for("profile:action-shooter"), a);
    }

    #[test]
    fn menu_stays_minimal_flat_and_icon_free() {
        let mut shared = SharedTray {
            polled: PolledState {
                profiles: vec!["default".to_owned(), "action-shooter".to_owned()],
                ..PolledState::default()
            },
            ..SharedTray::default()
        };
        let items = build_items(&mut shared, &[]);
        assert!(items.iter().all(|(_, props, ch)| {
            ch.is_empty()
                && !props.contains_key("children-display")
                && !props.contains_key("icon-name")
        }));
        assert!(items.len() <= 14);
    }

    #[test]
    fn menu_collapses_profiles_into_submenu_above_limit() {
        let many: Vec<String> = (0..12).map(|i| format!("game-{i:02}")).collect();
        let mut shared = SharedTray {
            polled: PolledState {
                profiles: many,
                ..PolledState::default()
            },
            ..SharedTray::default()
        };
        let items = build_items(&mut shared, &[]);
        // Root menu stays compact even with 12+ profiles.
        assert!(items.len() <= 11, "root menu too tall: {}", items.len());
        let sub = items
            .iter()
            .find(|(id, _, _)| *id == ID_PROFILE_SUBMENU)
            .expect("collapsed Profile submenu");
        // Auto + 12 profiles inside submenu.
        assert_eq!(sub.2.len(), 13);
        let (_, _, nested) = build_layout_for(&mut shared, ID_PROFILE_SUBMENU, &[]);
        assert_eq!(nested.len(), 13);
    }
}
