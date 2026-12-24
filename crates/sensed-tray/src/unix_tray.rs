//! `sensed-tray` — minimal KDE Plasma `StatusNotifierItem` tray indicator for `sensed`.
//!
//! Shows only what gamers care about: controller connection & battery, active
//! profile selector, quick vibration test, and Start / Restart / Stop actions.

use crate::icon::render_icon_pixmap_set;
use crate::ipc::{
    PolledState, format_about_label, format_header, format_subtitle, format_tooltip,
    menu_status_icons, poll_state, run_systemctl, send_ipc, short_model_name, start_sensed_guarded,
};
use std::collections::{HashMap, HashSet};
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
const ID_SEP_2: i32 = 3;
const ID_TEST_VIBRATE: i32 = 20;
const ID_SEP_3: i32 = 4;
const ID_START: i32 = 30;
const ID_RESTART: i32 = 31;
const ID_STOP: i32 = 32;
const ID_SEP_4: i32 = 5;
const ID_ABOUT: i32 = 41;
const ID_QUIT: i32 = 40;

type MenuItem = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);
type ToolTipPayload = (String, Vec<(i32, i32, Vec<u8>)>, String, String);

/// Collision-safe dynamic ID registry using FNV-1a 32-bit in `[10_000..=i32::MAX]`.
#[derive(Debug, Default)]
struct StableIdRegistry {
    key_to_id: HashMap<String, i32>,
    id_to_key: HashMap<i32, String>,
}

impl StableIdRegistry {
    const BASE: u32 = 10_000;
    const SPAN: u32 = (i32::MAX as u32) - Self::BASE + 1;

    fn fnv1a(key: &str) -> u32 {
        let mut h: u32 = 0x811C_9DC5;
        for b in key.bytes() {
            h ^= u32::from(b);
            h = h.wrapping_mul(0x0100_0193);
        }
        h
    }

    fn id_for(&mut self, key: &str) -> i32 {
        if let Some(&existing) = self.key_to_id.get(key) {
            return existing;
        }
        let mut offset = Self::fnv1a(key) % Self::SPAN;
        loop {
            let candidate = i32::try_from(Self::BASE + offset).unwrap_or(10_000);
            if !self.id_to_key.contains_key(&candidate) {
                self.key_to_id.insert(key.to_owned(), candidate);
                self.id_to_key.insert(candidate, key.to_owned());
                return candidate;
            }
            offset = (offset + 1) % Self::SPAN;
        }
    }

    fn key_for(&self, id: i32) -> Option<&str> {
        self.id_to_key.get(&id).map(String::as_str)
    }
}

fn ov_str(s: impl Into<String>) -> OwnedValue {
    Value::from(s.into()).try_into().expect("str")
}

fn ov_bool(b: bool) -> OwnedValue {
    Value::from(b).try_into().expect("bool")
}

fn ov_i32(n: i32) -> OwnedValue {
    Value::from(n).try_into().expect("i32")
}

fn item_label_icon(
    id: i32,
    label: impl Into<String>,
    icon_name: Option<&str>,
    enabled: bool,
) -> MenuItem {
    let mut props = HashMap::new();
    props.insert("label".to_owned(), ov_str(label));
    if let Some(icon) = icon_name {
        props.insert("icon-name".to_owned(), ov_str(icon));
    }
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

struct SharedTray {
    polled: PolledState,
    revision: u32,
    ids: StableIdRegistry,
}

impl Default for SharedTray {
    fn default() -> Self {
        Self {
            polled: PolledState::default(),
            revision: 1,
            ids: StableIdRegistry::default(),
        }
    }
}

fn build_items(shared: &mut SharedTray) -> Vec<MenuItem> {
    let polled = &shared.polled;
    let st_opt = polled.status.as_ref();
    let ipc_up = st_opt.is_some();
    let connected = st_opt.is_some_and(|s| s.phase == "running");
    let is_manual = st_opt.is_some_and(|s| s.profile_source == "manual");

    let (hdr_icon, sub_icon) = menu_status_icons(st_opt);
    let mut items = vec![item_label_icon(
        ID_HEADER,
        format_header(st_opt),
        Some(hdr_icon),
        false,
    )];
    if let Some(sub) = format_subtitle(st_opt) {
        items.push(item_label_icon(ID_SUBTITLE, sub, sub_icon, false));
    }
    items.push(item_sep(ID_SEP_1));
    items.push(item_radio(
        ID_PROFILE_AUTO,
        "Auto",
        ipc_up && !is_manual,
        ipc_up,
    ));

    for slug in &polled.profiles {
        let id = shared.ids.id_for(&format!("profile:{slug}"));
        let checked = is_manual && st_opt.is_some_and(|s| s.active_profile == *slug);
        items.push(item_radio(id, slug.clone(), checked, ipc_up));
    }

    items.push(item_sep(ID_SEP_2));
    items.push(item_label_icon(
        ID_TEST_VIBRATE,
        "Test Vibration",
        Some("audio-volume-high"),
        connected,
    ));
    items.push(item_sep(ID_SEP_3));

    if ipc_up {
        items.push(item_label_icon(
            ID_RESTART,
            "Restart",
            Some("view-refresh"),
            true,
        ));
        items.push(item_label_icon(
            ID_STOP,
            "Stop",
            Some("media-playback-stop"),
            true,
        ));
    } else {
        items.push(item_label_icon(
            ID_START,
            "Start",
            Some("media-playback-start"),
            true,
        ));
    }

    items.push(item_sep(ID_SEP_4));
    items.push(item_label_icon(
        ID_ABOUT,
        format_about_label(),
        Some("help-about"),
        false,
    ));
    items.push(item_label_icon(
        ID_QUIT,
        "Quit",
        Some("application-exit"),
        true,
    ));
    items
}

fn build_root_menu(shared: &mut SharedTray, filter: &[String]) -> MenuItem {
    let children = build_items(shared)
        .into_iter()
        .map(|(id, props, ch)| {
            let p = if filter.is_empty() {
                props
            } else {
                props
                    .into_iter()
                    .filter(|(k, _)| filter.contains(k))
                    .collect()
            };
            Value::from((id, p, ch)).try_into().expect("menu child")
        })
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
}

struct NotificationManager {
    conn: zbus::Connection,
    slot_ids: HashMap<NotifySlot, u32>,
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
                    "input-gaming",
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
                    self.send(NotifySlot::Conn, "sensed", "Controller disconnected")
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
                            "sensed — Audio Issue",
                            "Virtual haptics sink is offline; try Restart.",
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
                            // Suppress redundant higher-threshold alerts if battery jumped straight below 10%.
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
        let v = self
            .shared
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .polled
            .visual;
        render_icon_pixmap_set(v)
    }
    #[zbus(property)]
    fn attention_icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        let v = self
            .shared
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .polled
            .visual;
        render_icon_pixmap_set(v)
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
        _parent_id: i32,
        _recursion_depth: i32,
        property_names: Vec<String>,
    ) -> (u32, MenuItem) {
        let mut g = self
            .shared
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let rev = g.revision;
        (rev, build_root_menu(&mut g, &property_names))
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
        build_items(&mut g)
            .into_iter()
            .filter(|(id, _, _)| ids.is_empty() || ids.contains(id))
            .map(|(id, props, _)| {
                let p = if property_names.is_empty() {
                    props
                } else {
                    props
                        .into_iter()
                        .filter(|(k, _)| property_names.contains(k))
                        .collect()
                };
                (id, p)
            })
            .collect()
    }

    fn get_property(&self, id: i32, name: &str) -> OwnedValue {
        let mut g = self
            .shared
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        build_items(&mut g)
            .into_iter()
            .find(|(cid, _, _)| *cid == id)
            .and_then(|(_, props, _)| props.get(name).cloned())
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
            }
            ID_TEST_VIBRATE => {
                let _ = send_ipc("haptics.test all").await;
            }
            ID_START => {
                let _ = start_sensed_guarded();
            }
            ID_RESTART => run_systemctl("restart"),
            ID_STOP => run_systemctl("stop"),
            ID_QUIT => {
                let _ = self.quit_tx.send(()).await;
            }
            _ => {
                if let Some(slug) = dyn_key.as_deref().and_then(|k| k.strip_prefix("profile:")) {
                    let _ = send_ipc(&format!("profile.set {slug}")).await;
                }
            }
        }
    }

    fn event_group(&self, _events: Vec<(i32, String, OwnedValue, u32)>) -> Vec<i32> {
        Vec::new()
    }

    async fn about_to_show(&self, _id: i32) -> bool {
        let next = poll_state(150).await;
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

async fn poll_and_emit(
    conn: &zbus::Connection,
    shared: &Arc<RwLock<SharedTray>>,
    notifier: &mut NotificationManager,
) {
    let next = poll_state(500).await;
    let (prev, changed_all, changed_icon, changed_attn, rev) = {
        let mut g = shared
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev = g.polled.clone();
        let changed_all = g.polled != next;
        let changed_icon = g.polled.visual != next.visual;
        let changed_attn = g.polled.visual.needs_attention() != next.visual.needs_attention();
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
                let _ = TrayItem::new_attention_icon(&em).await;
            }
            if changed_attn {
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

pub async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let initial = poll_state(500).await;
    let shared = Arc::new(RwLock::new(SharedTray {
        polled: initial,
        revision: 1,
        ids: StableIdRegistry::default(),
    }));
    let (quit_tx, mut quit_rx) = tokio::sync::mpsc::channel::<()>(1);

    let conn = Builder::session()?.build().await?;
    let mut notifier = NotificationManager::new(conn.clone());
    conn.object_server()
        .at(
            ITEM_PATH,
            TrayItem {
                shared: Arc::clone(&shared),
            },
        )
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

    for attempt in 0..10 {
        match register_with_watcher(&conn).await {
            Ok(()) => break,
            Err(_) if attempt < 9 => {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "StatusNotifierWatcher unavailable; continuing");
            }
        }
    }

    let mut ticker = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! {
            _ = quit_rx.recv() => {
                tracing::info!("sensed-tray exiting");
                break;
            }
            _ = ticker.tick() => {
                poll_and_emit(&conn, &shared, &mut notifier).await;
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
    fn menu_stays_minimal_and_flat() {
        let mut shared = SharedTray {
            polled: PolledState {
                profiles: vec!["default".to_owned(), "action-shooter".to_owned()],
                ..PolledState::default()
            },
            ..SharedTray::default()
        };
        let items = build_items(&mut shared);
        assert!(
            items
                .iter()
                .all(|(_, props, ch)| { ch.is_empty() && !props.contains_key("children-display") })
        );
        assert!(items.len() <= 14);
    }
}
