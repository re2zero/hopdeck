//! Console window: device list, device detail and the status bar.
//!
//! The window shell and every control come from **dtk-gpui** (the DTK
//! widget library consumed as a git dependency): `WindowFrame` +
//! `Titlebar` are the DMainWindow chrome, `PushButton`/`IconButton`/
//! `SwitchButton`/`ButtonBox`/`Dialog`/`MessageManager` cover the
//! controls. The daemon-facing state machine below is unchanged — only
//! the presentation layer moved from gpui-kit's shadcn look to DTK.
//!
//! Layout: the frame is the fixed-height shell (design D16) fed by live
//! daemon state. Device rows drag onto the eight layout slots
//! (`layout.rs`); the debug log bar (`logbar.rs`) sits above the status
//! bar; settings is a full page (`settings.rs`).

mod demo;
mod detail;
mod layout;
/// `pub(crate)`: `main.rs` creates the shared sink and installs the
/// facade logger before the window exists.
pub(crate) mod logbar;
mod settings;
#[cfg(all(test, feature = "ui-test-support"))]
mod ui_tests;
mod video;
pub(crate) mod window_deco;

use crate::ipc::{FeedEvent, RequestWriter};
use dtk_gpui::icons::DtkIcon;
use dtk_gpui::theme::{ActiveDtkTheme, DtkThemeFontExt};
use dtk_gpui::widgets::{
    Dialog, DialogButton, IconButton, MENU_FONT_SIZE, MessageManager, MessageManagerState,
    MessageSpec, Titlebar, TitlebarMenu, TitlebarMenuItem, WindowFrame, default_window_buttons,
    item_background_hover, line_edit, measure_text_width, menu_width_for_items_for, search_edit,
    titlebar_height_for, titlebar_icon_size_for, titlebar_right_width, window_button_size_for,
    window_is_screen_filled,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyWindowHandle, AppContext, ClickEvent, Context, Div, Entity, FontWeight, Hsla,
    InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, TestSupportExt, Window,
    component::input::{InputEvent, InputState},
    component::{h_flex, v_flex},
    div, point, px, rgba,
};

use self::detail::latency_label;
use self::layout::DeviceDrag;
use self::logbar::{LogLevel, LogSink};
use hopdeck_ipc::{
    ClientConfig, ClientHandle, ClientState, ConnectMode, CrossingModifier, DEFAULT_PORT,
    FrontendEvent, FrontendRequest, IncomingPeerConfig, Position, RemoteHostState, Status,
    TransportKind, TransportMode,
};
use std::collections::HashMap;
use std::net::IpAddr;

/// The window title shared by the titlebar and the WM.
pub(crate) const WINDOW_TITLE: &str = "HopDeck 桌联";
/// Monospace font for fingerprints, addresses and logs.
pub(super) const MONO_FONT: &str = "Noto Sans Mono CJK SC";

/// The whole console window state. Device data is the daemon's mirror:
/// every field here comes from a `FrontendEvent`.
pub struct Console {
    feed: FeedState,
    writer: Option<RequestWriter>,
    clients: Vec<DeviceEntry>,
    selected: Option<ClientHandle>,
    /// Direct-connect in flight: the IP whose `Created`/`State` event
    /// should be auto-selected (and stop filtering the list).
    pending_connect: Option<IpAddr>,
    /// Direct-connect retry in flight. `Created` for a new client
    /// arrives before the dial succeeds, so auto-select (see
    /// `pending_connect`) cannot drive this: a denied or unreachable
    /// peer never emits an event at all, and after the daemon's dial
    /// backoff goes quiet nothing would re-kick the lazy dial — e.g.
    /// the peer authorizing us a few seconds later.
    retrying: Option<(IpAddr, u16)>,
    retry_attempts: u32,
    /// A background re-kick task is running for the retry target.
    retry_loop_running: bool,
    /// Last connection-attempt dialog per fingerprint, so handshake
    /// retries while the user is deciding (or just declined) don't
    /// re-open the dialog every couple of seconds.
    last_auth_prompt: Option<(String, std::time::Instant)>,
    /// Fingerprints parked at the daemon's authorization gate, with
    /// the most recent knock time (design D15's 待认证 state). The
    /// daemon re-fires `ConnectionAttempt` while the peer retries, so
    /// stale entries simply age out instead of needing a dedicated
    /// "knocker gave up" signal.
    awaiting_auth: HashMap<String, std::time::Instant>,
    /// Edit form for the selected device; `None` outside edit mode.
    edit: Option<EditDraft>,
    /// Mirror of the daemon's `authorized_fingerprints`.
    authorized: HashMap<String, IncomingPeerConfig>,
    /// Mirror of the daemon's lock-recovery map (`RemoteHostState`
    /// events, keyed by peer certificate fingerprint): whether a
    /// controlled peer's desktop currently accepts input. The daemon
    /// replays the whole map on `Sync`, so reconnects self-heal.
    remote_hosts: HashMap<String, RemoteHostState>,
    /// Whether the settings page (design D15) is open.
    settings_open: bool,
    /// The open settings page (design v2.2's five-entry nav).
    settings_tab: self::settings::SettingsTab,
    /// This device's public-key fingerprint (`PublicKeyFingerprint`,
    /// pushed by the daemon's `Sync`).
    self_fingerprint: Option<String>,
    /// Reusable description input for the authorization dialog (the
    /// dialog is rendered from window-less contexts, so the input lives
    /// on the console).
    auth_desc: Entity<InputState>,
    /// Reusable password input for the access-password dialog (same
    /// window-less-context rationale as `auth_desc`).
    auth_password: Entity<InputState>,
    /// The settings overlay's listen-port input (常规 pane); read on
    /// apply, left untouched elsewhere.
    port_input: Entity<InputState>,
    port: u16,
    port_error: Option<SharedString>,
    capture: Status,
    emulation: Status,
    /// Mirror of the daemon's input-emulation backend selection in its
    /// config spelling (`Some("x11")`, …); `None` = automatic probing.
    /// Pushed on sync and after every accepted backend switch.
    emulation_backend: Option<String>,
    self_hostname: SharedString,
    search: Entity<InputState>,
    /// Titlebar ☰ menu open state and its 主题 submenu.
    menu_open: bool,
    menu_submenu: Option<usize>,
    /// DTK modal: authorization / password / destructive confirm.
    modal: Option<ModalState>,
    /// DTK floating messages (DFloatingMessage stack).
    messages: Entity<MessageManagerState>,
    /// Debug log bar (design D14⑦): open/closed, the facade capture
    /// level, the shared ring buffer and its poll bookkeeping.
    debug_open: bool,
    log_level: LogLevel,
    log_sink: LogSink,
    log_gen_seen: std::cell::Cell<u64>,
    log_scroll: gpui_kit::ScrollHandle,
    /// Device-detail scroll state plus the identity it belongs to
    /// `(handle, editing)`. Rendering with a different identity resets
    /// the offset, so switching devices or opening the editor starts
    /// at the top.
    detail_scroll: gpui_kit::ScrollHandle,
    detail_scroll_key: Option<(ClientHandle, bool)>,
    /// Settings pane scroll state plus the tab it belongs to; a tab
    /// change resets the offset.
    settings_scroll: gpui_kit::ScrollHandle,
    settings_scroll_tab: Option<self::settings::SettingsTab>,
    /// Screen view (M3a increment ④): the daemon's video-channel mirror
    /// plus the local frame buffer fed by the video feed socket.
    video: video::VideoView,
    /// Sharing-side master switch mirror (`VideoShare`, pushed on
    /// change and on `Sync`): whether this machine shares its screen
    /// at all. The settings switch renders from this echo, so a
    /// dropped send just leaves the switch unmoved.
    video_share_enabled: bool,
    /// Window access for input edits outside event handlers.
    window: AnyWindowHandle,
}

/// In-window DTK dialog. Dialogs are part of the view tree (the
/// library has no separate OS dialog window), so the active one is
/// plain console state.
#[derive(Clone)]
pub(super) enum ModalState {
    /// An unauthorized peer knocked: ask the user once per cooldown.
    AuthRequest { fingerprint: String },
    /// The peer we dialed challenged us for its access password.
    AccessPassword { addr: IpAddr },
    /// Destructive confirmation (remove / revoke).
    Confirm {
        title: SharedString,
        message: SharedString,
        ok_text: SharedString,
        danger: bool,
        action: ConfirmAction,
    },
}

/// What a confirmation dialog does when accepted.
#[derive(Clone)]
pub(super) enum ConfirmAction {
    RemoveDevice(ClientHandle),
    RevokeKey(String),
    RevokeAll(Vec<String>),
}

/// Message severity for the DTK floating-message stack.
#[derive(Clone, Copy)]
pub(super) enum ToastKind {
    Error,
    Warning,
    Success,
    Info,
}

enum FeedState {
    Connecting,
    Connected,
    Disconnected(Option<SharedString>),
}

/// Knocks older than this are stale: the peer stopped retrying (gave
/// up, or the dialog was declined), so the badge falls back to
/// offline. The daemon re-fires every ~2s while a peer is retrying,
/// giving live knocks ample headroom.
const AUTH_KNOCK_TTL: std::time::Duration = std::time::Duration::from_secs(12);

#[derive(Clone)]
struct DeviceEntry {
    handle: ClientHandle,
    config: ClientConfig,
    state: ClientState,
}

impl DeviceEntry {
    fn new(handle: ClientHandle, config: ClientConfig, state: ClientState) -> Self {
        Self {
            handle,
            config,
            state,
        }
    }

    fn name(&self) -> SharedString {
        self.config
            .hostname
            .clone()
            .unwrap_or_else(|| format!("设备 {}", self.handle))
            .into()
    }

    /// Best-known reach address for the row subtitle.
    fn addr_label(&self) -> SharedString {
        if let Some(active) = self.state.active_addr {
            return active.to_string().into();
        }
        if let Some(ip) = self.state.ips.iter().next().or(self.config.fix_ips.first()) {
            return format!("{ip}:{}", self.config.port).into();
        }
        "地址未知".into()
    }

    fn position_label(&self) -> &'static str {
        position_label(self.config.pos)
    }

    fn connect_mode_label(&self) -> &'static str {
        connect_mode_label(self.config.connect_mode)
    }

    fn online(&self) -> bool {
        // `alive` is the outbound transport only; an inbound session
        // means the peer is connected to us and can send input.
        self.state.alive || self.state.incoming
    }

    /// Whether the direct-connect query matches this device (hostname
    /// or address substring), shared by list filtering and the
    /// select-on-enter behavior.
    fn matches(&self, filter: &str) -> bool {
        self.config
            .hostname
            .as_deref()
            .is_some_and(|h| h.to_lowercase().contains(filter))
            || self.addr_label().to_lowercase().contains(filter)
    }

    /// The IP a "connect" action should dial: the first pinned address,
    /// else any known candidate.
    fn dial_ip(&self) -> Option<IpAddr> {
        self.config
            .fix_ips
            .first()
            .copied()
            .or_else(|| self.state.ips.iter().next().copied())
    }
}

fn position_label(pos: Position) -> &'static str {
    match pos {
        Position::Left => "左侧",
        Position::Right => "右侧",
        Position::Top => "上方",
        Position::Bottom => "下方",
        Position::TopLeft => "左上角",
        Position::TopRight => "右上角",
        Position::BottomLeft => "左下角",
        Position::BottomRight => "右下角",
        Position::Unplaced => "未布置",
    }
}

fn connect_mode_label(mode: ConnectMode) -> &'static str {
    match mode {
        ConnectMode::Direct => "直连",
        ConnectMode::Reverse => "反向外呼",
    }
}

fn transport_live_label(kind: TransportKind) -> &'static str {
    match kind {
        TransportKind::Udp => "UDP",
        TransportKind::Tcp => "TCP",
    }
}

fn transport_preference_label(mode: TransportMode) -> &'static str {
    match mode {
        TransportMode::Auto => "自动",
        TransportMode::Udp => "仅 UDP",
        TransportMode::Tcp => "仅 TCP",
    }
}

/// The device's transport as the frontend should show it: the transport
/// the live session actually rides, or the configured preference while
/// no session exists.
fn transport_label(config: &ClientConfig, state: &ClientState) -> SharedString {
    match state.transport {
        Some(kind) => transport_live_label(kind).into(),
        None => transport_preference_label(config.transport).into(),
    }
}

/// The edit-form draft: input entities plus the two enum choices that
/// render as chip buttons instead of text fields.
struct EditDraft {
    handle: ClientHandle,
    device_name: SharedString,
    hostname: Entity<InputState>,
    ips: Entity<InputState>,
    port: Entity<InputState>,
    pos: Position,
    connect_mode: ConnectMode,
    transport: TransportMode,
    command_as_ctrl: bool,
    require_crossing_modifier: bool,
    crossing_modifier: CrossingModifier,
}

impl Console {
    pub fn new(window: &mut Window, cx: &mut Context<Self>, log_sink: LogSink) -> Self {
        let search =
            cx.new(|cx| InputState::new(window, cx).placeholder("搜索设备，或输入 IP 回车直连"));
        cx.subscribe(&search, |this, search, event, cx| match event {
            InputEvent::Change => cx.notify(),
            InputEvent::PressEnter {
                secondary: false,
                shift: false,
            } => this.connect_from_search(&search, cx),
            _ => {}
        })
        .detach();

        let auth_desc =
            cx.new(|cx| InputState::new(window, cx).placeholder("备注名，如 书房笔记本"));
        let auth_password = cx.new(|cx| InputState::new(window, cx).placeholder("访问密码"));
        let port_input = cx.new(|cx| InputState::new(window, cx).placeholder("如 4242，留空不动"));
        let messages = cx.new(|_| MessageManagerState::new());

        let self_hostname = hostname::get()
            .map(|h| h.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "本机".to_string());

        let log_level = logbar::initial_level();
        let video_tx = video::spawn_tick_pump(cx);
        let mut console = Self {
            feed: FeedState::Connecting,
            writer: None,
            clients: Vec::new(),
            selected: None,
            pending_connect: None,
            retrying: None,
            retry_attempts: 0,
            retry_loop_running: false,
            last_auth_prompt: None,
            awaiting_auth: HashMap::new(),
            edit: None,
            authorized: HashMap::new(),
            remote_hosts: HashMap::new(),
            settings_open: false,
            settings_tab: self::settings::SettingsTab::General,
            self_fingerprint: None,
            auth_desc,
            auth_password,
            port_input,
            port: 0,
            port_error: None,
            capture: Status::default(),
            emulation: Status::default(),
            emulation_backend: None,
            self_hostname: self_hostname.into(),
            search,
            menu_open: false,
            menu_submenu: None,
            modal: None,
            messages,
            debug_open: false,
            log_level,
            log_sink,
            log_gen_seen: std::cell::Cell::new(0),
            log_scroll: gpui_kit::ScrollHandle::new(),
            detail_scroll: gpui_kit::ScrollHandle::new(),
            detail_scroll_key: None,
            settings_scroll: gpui_kit::ScrollHandle::new(),
            settings_scroll_tab: None,
            video: video::VideoView::new(video_tx),
            video_share_enabled: false,
            window: window.window_handle(),
        };
        console.spawn_log_poll(cx);
        console.journal(LogLevel::Info, "控制台启动");
        if demo::enabled() {
            console.apply_demo_data(cx);
        }
        console
    }

    /// Entry point for everything the IPC layer observes.
    pub fn on_feed(&mut self, event: FeedEvent, cx: &mut Context<Self>) {
        // Demo mode is a closed dataset injected in `new`: live events
        // (a leftover daemon's `Sync` overwrite, or a disconnect wipe)
        // would clobber it, so the feed is ignored entirely.
        if demo::enabled() {
            return;
        }
        match event {
            FeedEvent::Connected(writer) => {
                self.feed = FeedState::Connected;
                self.writer = Some(writer);
                // `Sync` is a superset of `Enumerate`: it also pushes
                // the statuses, the port and this device's key
                // fingerprint the settings overlay shows.
                self.request(FrontendRequest::Sync);
                self.journal(LogLevel::Ok, "服务通道已建立");
            }
            FeedEvent::Disconnected(reason) => {
                self.journal(
                    LogLevel::Error,
                    match &reason {
                        Some(reason) => format!("服务通道断开：{reason}"),
                        None => "服务通道断开".to_string(),
                    },
                );
                self.feed = FeedState::Disconnected(reason.map(SharedString::from));
                self.writer = None;
                self.clients.clear();
                self.selected = None;
                self.edit = None;
                self.pending_connect = None;
                self.retrying = None;
                self.authorized.clear();
                self.remote_hosts.clear();
                self.awaiting_auth.clear();
                self.settings_open = false;
                self.self_fingerprint = None;
                self.modal = None;
                self.menu_open = false;
                self.video.reset();
            }
            FeedEvent::Daemon(event) => self.apply_daemon_event(*event, cx),
        }
        cx.notify();
    }

    fn apply_daemon_event(&mut self, event: FrontendEvent, cx: &mut Context<Self>) {
        match event {
            FrontendEvent::Enumerate(list) => {
                self.journal(LogLevel::Debug, format!("同步设备列表：{} 台", list.len()));
                self.clients = list
                    .into_iter()
                    .map(|(handle, config, state)| DeviceEntry::new(handle, config, state))
                    .collect();
                self.sort_clients();
            }
            FrontendEvent::Created(handle, config, state) => {
                let entry = DeviceEntry::new(handle, config, state);
                self.journal(
                    LogLevel::Info,
                    format!("设备新增：{}（{}）", entry.name(), entry.addr_label()),
                );
                self.clients.push(entry);
                self.sort_clients();
                self.settle_pending_connect(handle, cx);
            }
            FrontendEvent::State(handle, config, state) => {
                // Alive transitions are journaled from the pre-update
                // snapshot; the borrow of `entry_mut` can't span it.
                // `online()` includes inbound sessions, so a peer whose
                // own dial drops but remains connected to us stays
                // online without a spurious 离线 entry.
                let transition = self.entry(handle).and_then(|entry| {
                    let was_online = entry.online();
                    let now_online = state.alive || state.incoming;
                    (was_online != now_online).then(|| (entry.name(), now_online))
                });
                if let Some(entry) = self.entry_mut(handle) {
                    entry.config = config;
                    entry.state = state;
                } else {
                    self.clients
                        .push(DeviceEntry::new(handle, config, state.clone()));
                    self.sort_clients();
                }
                if let Some((name, alive)) = transition {
                    self.journal(
                        if alive { LogLevel::Ok } else { LogLevel::Warn },
                        format!("{}{}", name, if alive { " 上线" } else { " 离线" }),
                    );
                }
                self.settle_pending_connect(handle, cx);
                self.auto_close_authorized_dialog(cx);
            }
            FrontendEvent::Deleted(handle) => {
                if let Some(entry) = self.entry(handle) {
                    self.journal(LogLevel::Info, format!("设备移除：{}", entry.name()));
                }
                self.clients.retain(|entry| entry.handle != handle);
                if self.selected == Some(handle) {
                    self.selected = None;
                }
                if self.edit.as_ref().is_some_and(|edit| edit.handle == handle) {
                    self.edit = None;
                }
            }
            FrontendEvent::PortChanged(port, error) => {
                match &error {
                    Some(error) => {
                        self.journal(LogLevel::Error, format!("UDP 端口 {port} 异常：{error}"))
                    }
                    None if port != 0 => {
                        self.journal(LogLevel::Info, format!("UDP 端口监听 {port}"))
                    }
                    None => {}
                }
                self.port = port;
                self.port_error = error.map(SharedString::from);
            }
            FrontendEvent::CaptureStatus(status) => self.capture = status,
            FrontendEvent::EmulationStatus(status) => self.emulation = status,
            FrontendEvent::EmulationBackend(name) => {
                self.journal(
                    LogLevel::Info,
                    format!("仿真后端 → {}", name.as_deref().unwrap_or("自动")),
                );
                self.emulation_backend = name;
            }
            FrontendEvent::PublicKeyFingerprint(fp) => self.self_fingerprint = Some(fp),
            FrontendEvent::AuthorizedUpdated(keys) => {
                // Once authorized the peer is past the gate; the badge
                // reverts to connecting/offline until it dials through.
                for (fp, peer) in &keys {
                    if !self.authorized.contains_key(fp) {
                        let name = if peer.description.is_empty() {
                            short_fingerprint(fp).to_string()
                        } else {
                            peer.description.clone()
                        };
                        self.journal(LogLevel::Ok, format!("已授权：{name}"));
                    }
                }
                self.awaiting_auth.retain(|fp, _| !keys.contains_key(fp));
                self.authorized = keys;
                self.auto_close_authorized_dialog(cx);
            }
            FrontendEvent::ConnectionAttempt { fingerprint } => {
                self.awaiting_auth
                    .insert(fingerprint.clone(), std::time::Instant::now());
                self.prompt_authorization(fingerprint, cx)
            }
            FrontendEvent::PasswordRequired { addr } => self.prompt_access_password(addr, cx),
            FrontendEvent::DeviceConnected { fingerprint, .. } => {
                self.awaiting_auth.remove(&fingerprint);
                self.auto_close_authorized_dialog(cx);
            }
            FrontendEvent::VideoState {
                handle,
                viewing,
                available,
                width,
                height,
                max_fps,
            } => {
                let was_viewing = self.video.state.viewing;
                self.video.daemon_state(video::VideoStateMirror {
                    handle,
                    viewing,
                    available,
                    width,
                    height,
                    max_fps,
                });
                if !was_viewing && viewing {
                    self.journal(LogLevel::Ok, "画面通道已连接");
                } else if was_viewing && !viewing {
                    self.journal(LogLevel::Info, "画面通道已断开");
                }
            }
            FrontendEvent::VideoShare { enabled } => {
                if self.video_share_enabled != enabled {
                    self.journal(
                        LogLevel::Info,
                        if enabled {
                            "画面共享已开启：已信任设备可查看本机屏幕"
                        } else {
                            "画面共享已关闭"
                        },
                    );
                }
                self.video_share_enabled = enabled;
            }
            FrontendEvent::Error(message) => {
                self.journal(LogLevel::Error, format!("服务错误：{message}"));
                self.toast(ToastKind::Error, message, cx);
            }
            FrontendEvent::RemoteHostState {
                fingerprint, state, ..
            } => {
                // The daemon only pushes transitions, but replays the
                // whole map on `Sync` — dedupe so reconnects don't
                // re-journal stale states.
                if self.remote_hosts.get(&fingerprint) != Some(&state) {
                    let name = self.peer_label(&fingerprint);
                    match state {
                        RemoteHostState::Locked => {
                            self.journal(
                                LogLevel::Warn,
                                format!("{name} 屏幕已锁定：输入不会到达对方桌面"),
                            );
                            self.toast(
                                ToastKind::Warning,
                                format!("「{name}」屏幕已锁定：解锁前请勿输入密码"),
                                cx,
                            );
                        }
                        RemoteHostState::Unlocked => {
                            self.journal(LogLevel::Ok, format!("{name} 已解锁，可安全输入"));
                        }
                        RemoteHostState::Unavailable => {
                            self.journal(
                                LogLevel::Warn,
                                format!("{name} 连接已断开：此前锁定状态未知"),
                            );
                        }
                    }
                }
                self.remote_hosts.insert(fingerprint, state);
            }
            FrontendEvent::IncomingDisconnected(addr) => {
                // Covers user-requested kills and the peer hanging up
                // alike; the State refresh arrives separately and drives
                // the online badge.
                self.journal(LogLevel::Info, format!("入站连接已断开：{addr}"));
            }
            _ => {}
        }
        cx.notify();
    }

    /// Wake-ups from the local video feed reader thread (`video.rs`).
    fn on_video_tick(&mut self, tick: video::VideoTick, cx: &mut Context<Self>) {
        match tick {
            video::VideoTick::Frame => self.video.frames += 1,
            video::VideoTick::Ended => {
                if self.video.state.viewing {
                    self.journal(LogLevel::Warn, "画面通道异常断开");
                }
                self.video.on_feed_ended();
            }
        }
        cx.notify();
    }

    /// An unauthorized device knocked (DTLS handshake reached the
    /// daemon): ask the user once per dialog lifetime. Retried
    /// handshake attempts while the dialog is up are dropped.
    fn prompt_authorization(&mut self, fingerprint: String, cx: &mut Context<Self>) {
        const AUTH_PROMPT_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(10);
        if self.authorized.contains_key(&fingerprint) || self.writer.is_none() {
            return;
        }
        if matches!(&self.last_auth_prompt, Some((fp, at)) if *fp == fingerprint && at.elapsed() < AUTH_PROMPT_COOLDOWN)
        {
            return;
        }
        // Another dialog is already up (the access-password prompt, a
        // remove confirmation): the knock stays in `awaiting_auth` and
        // the peer's next retry re-asks once the dialog is gone.
        if self.modal.is_some() {
            return;
        }
        self.last_auth_prompt = Some((fingerprint.clone(), std::time::Instant::now()));
        self.journal(
            LogLevel::Info,
            format!(
                "认证请求：{}（等待本机确认）",
                short_fingerprint(&fingerprint)
            ),
        );
        let input = self.auth_desc.clone();
        let window = self.window;
        let _ = window.update(cx, move |_, window, cx| {
            input.update(cx, |state, cx| state.set_value("", window, cx));
        });
        self.modal = Some(ModalState::AuthRequest { fingerprint });
    }

    /// An authorization made outside this frontend (CLI request, another
    /// console) already answers the on-screen dialog's question. The
    /// daemon echoes the updated authorized map, so close the stale
    /// dialog instead of making the user dismiss it by hand.
    fn auto_close_authorized_dialog(&mut self, cx: &mut Context<Self>) {
        let Some(ModalState::AuthRequest { fingerprint }) = &self.modal else {
            return;
        };
        if !self.authorized.contains_key(fingerprint) {
            return;
        }
        let fingerprint = fingerprint.clone();
        self.modal = None;
        self.journal(
            LogLevel::Info,
            format!(
                "{} 已在别处授权，关闭连接请求对话框",
                short_fingerprint(&fingerprint)
            ),
        );
        cx.notify();
    }

    /// The peer we dialed wants the access password (session admission
    /// for unauthorized devices on the receiving side). One dialog per
    /// challenge — the daemon re-fires `PasswordRequired` only when a
    /// fresh challenge is actually open, so no cooldown is needed here.
    fn prompt_access_password(&mut self, addr: IpAddr, cx: &mut Context<Self>) {
        if self.writer.is_none() || self.modal.is_some() {
            return;
        }
        self.journal(
            LogLevel::Info,
            format!("访问密码：{addr} 需要密码（等待输入）"),
        );
        let input = self.auth_password.clone();
        let window = self.window;
        let _ = window.update(cx, move |_, window, cx| {
            input.update(cx, |state, cx| state.set_value("", window, cx));
        });
        self.modal = Some(ModalState::AccessPassword { addr });
    }

    /// Auto-select the device a direct-connect was sent to, so the new
    /// entry is visible without hunting for it, and release the filter.
    fn settle_pending_connect(&mut self, handle: ClientHandle, cx: &mut Context<Self>) {
        let Some(ip) = self.pending_connect else {
            return;
        };
        let hit = self.entry(handle).is_some_and(|entry| {
            entry.config.fix_ips.contains(&ip) || entry.state.ips.contains(&ip)
        });
        if hit {
            // Selection settles immediately; dial retries keep going
            // (`retrying`) until the device reports alive.
            self.pending_connect = None;
            self.selected = Some(handle);
            self.clear_search(cx);
        }
    }

    fn entry(&self, handle: ClientHandle) -> Option<&DeviceEntry> {
        self.clients.iter().find(|entry| entry.handle == handle)
    }

    fn entry_mut(&mut self, handle: ClientHandle) -> Option<&mut DeviceEntry> {
        self.clients.iter_mut().find(|entry| entry.handle == handle)
    }

    fn selected_entry(&self) -> Option<&DeviceEntry> {
        self.selected.and_then(|handle| self.entry(handle))
    }

    /// Human label for a peer fingerprint: the device hostname when a
    /// client entry carries it, else the short fingerprint (the peer
    /// may have connected without ever being configured here).
    fn peer_label(&self, fingerprint: &str) -> String {
        self.clients
            .iter()
            .find(|entry| entry.state.peer_fingerprint.as_deref() == Some(fingerprint))
            .map(|entry| entry.name().to_string())
            .unwrap_or_else(|| short_fingerprint(fingerprint).to_string())
    }

    fn sort_clients(&mut self) {
        self.clients
            .sort_by_key(|entry| entry.config.hostname.clone().unwrap_or_default());
    }

    fn request(&self, request: FrontendRequest) {
        if let Some(writer) = &self.writer {
            writer.send(request);
        }
    }

    /// Push a DTK floating message (DFloatingMessage) onto the stack.
    /// Feed callbacks carry no `&mut Window`, but the message manager is
    /// an entity, so this needs only the console context.
    pub(super) fn toast(
        &self,
        kind: ToastKind,
        message: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let icon = match kind {
            ToastKind::Error => "dialog-error",
            ToastKind::Warning => "dialog-warning",
            ToastKind::Success => "dialog-ok",
            ToastKind::Info => "dialog-information",
        };
        dtk_gpui::widgets::send_message(
            &self.messages,
            MessageSpec::transient(message).icon(icon),
            cx,
        );
    }

    fn clear_search(&self, cx: &mut Context<Self>) {
        let search = self.search.clone();
        let _ = self.window.update(cx, |_, window, cx| {
            search.update(cx, |state, cx| state.set_value("", window, cx));
        });
    }

    /// Enter in the search box: a query that matches an existing device
    /// just selects it; anything else must parse as `ip` or `ip:port`
    /// and becomes a direct-connect request to the daemon.
    fn connect_from_search(&mut self, search: &Entity<InputState>, cx: &mut Context<Self>) {
        let query = search.read(cx).value().trim().to_string();
        if query.is_empty() {
            return;
        }
        let filter = query.to_lowercase();
        if let Some(entry) = self.clients.iter().find(|entry| entry.matches(&filter)) {
            self.selected = Some(entry.handle);
            self.clear_search(cx);
            cx.notify();
            return;
        }

        let Some((ip, port)) = parse_direct_address(&query) else {
            self.toast(
                ToastKind::Warning,
                format!(
                    "未找到匹配「{query}」的设备，它也不是有效地址（如 192.168.1.10 或 192.168.1.10:{DEFAULT_PORT}）"
                ),
                cx,
            );
            return;
        };
        if self.writer.is_none() {
            self.toast(ToastKind::Error, "服务未连接，无法发起连接请求", cx);
            return;
        }
        self.request(FrontendRequest::ConnectTo(ip, port));
        self.journal(LogLevel::Info, format!("直连请求：{ip}:{port}"));
        self.pending_connect = Some(ip);
        self.retrying = Some((ip, port));
        self.retry_attempts = 1;
        self.spawn_connect_retries(cx);
        self.toast(
            ToastKind::Info,
            format!("正在向 {ip}:{port} 发起连接请求，等待对方确认…"),
            cx,
        );
        self.clear_search(cx);
        cx.notify();
    }

    /// Re-send `ConnectTo` every few seconds until the target device
    /// reports alive (or the attempt budget runs out). A denied or
    /// unreachable peer never emits an event, so after the daemon's
    /// dial backoff goes quiet nothing would otherwise retry —
    /// including the case where the peer authorizes us seconds later.
    fn spawn_connect_retries(&mut self, cx: &mut Context<Self>) {
        if self.retry_loop_running {
            return;
        }
        self.retry_loop_running = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(3))
                    .await;
                let Ok(retry) = this.update(cx, |this, _| {
                    let Some((ip, port)) = this.retrying else {
                        this.retry_loop_running = false;
                        return false;
                    };
                    let alive = ip_alive(this.clients.iter(), ip);
                    if alive || this.retry_attempts >= 10 {
                        this.retrying = None;
                        this.retry_attempts = 0;
                        this.retry_loop_running = false;
                        return false;
                    }
                    this.retry_attempts += 1;
                    this.journal(
                        LogLevel::Debug,
                        format!("直连重试 {}/10 → {ip}:{port}", this.retry_attempts),
                    );
                    this.request(FrontendRequest::ConnectTo(ip, port));
                    true
                }) else {
                    return;
                };
                if !retry {
                    return;
                }
            }
        })
        .detach();
    }

    fn is_connected(&self) -> bool {
        matches!(self.feed, FeedState::Connected)
    }

    /// Feed state wording for the status bar's disconnected segment.
    fn feed_label(&self) -> SharedString {
        match &self.feed {
            FeedState::Connecting => "正在连接服务…".into(),
            FeedState::Connected => "服务已连接".into(),
            FeedState::Disconnected(Some(reason)) => format!("服务连接失败：{reason}").into(),
            FeedState::Disconnected(None) => "服务已断开".into(),
        }
    }

    fn render_shell(
        &self,
        visible: &[DeviceEntry],
        resize_zones: Option<gpui_kit::AnyElement>,
        maximized: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = cx.dtk_palette().clone();
        let size_mode = cx.dtk_theme().size_mode();
        let titlebar = Titlebar::new("console-titlebar")
            .icon(
                DtkIcon::from_theme("preferences-system")
                    .size(px(titlebar_icon_size_for(size_mode) as f32)),
            )
            .title(WINDOW_TITLE)
            .buttons(default_window_buttons(true))
            .maximized(maximized)
            .separator_visible(true)
            .on_menu({
                let entity = cx.entity();
                move |_, cx| {
                    entity.update(cx, |this, cx| {
                        if !this.menu_open {
                            let id: gpui_kit::ElementId = "console-titlebar-menu".into();
                            TitlebarMenu::reset_hover_flags(&id, &menu_items(cx), cx);
                        }
                        this.menu_open = !this.menu_open;
                        this.menu_submenu = None;
                        cx.notify();
                    });
                }
            })
            .on_min(|window, _| window.minimize_window())
            .on_max(|window, _| window.zoom_window())
            .on_close(|window, _| window.remove_window())
            .on_double_click(|window, _| window.zoom_window());

        let body = if self.settings_open {
            self.render_settings_page(cx).into_any_element()
        } else {
            h_flex()
                .flex_1()
                .min_h_0()
                .items_stretch()
                .child(self.render_device_panel(visible, cx))
                .child(self.render_detail_panel(cx))
                .into_any_element()
        };

        let mut root = div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(p.window().to_hsla())
            .text_color(p.window_text().to_hsla())
            .font_family(cx.dtk_font().effective_family())
            .font_weight(FontWeight::MEDIUM)
            .child(titlebar)
            .child(body)
            .when(self.debug_open, |shell| {
                shell.child(self.render_log_bar(cx))
            })
            .child(self.render_status_bar(cx));

        if self.menu_open {
            root = root.child(self.render_titlebar_menu(window, cx));
        }
        if let Some(modal) = self.render_modal(window, cx) {
            root = root.child(modal);
        }
        // Painted last: DTK floating messages sit above every layer.
        root = root.child(MessageManager::new("console-messages", &self.messages));
        // Painted after the messages so the bands stay hittable when the
        // WM frame was stripped (win_resize edges).
        root = root.when_some(resize_zones, |shell, zones| shell.child(zones));
        root
    }

    /// The titlebar ☰ menu: 设置 / 主题 ›（浅色·深色）/ 退出.
    fn render_titlebar_menu(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let size_mode = cx.dtk_theme().size_mode();
        let items = menu_items(cx);
        // Measure with the theme's effective family (v0.1.1 moved the
        // font out of the widget constants into FontConfig).
        let font_family = cx.dtk_font().effective_family();
        let menu_width = menu_width_for_items_for(
            size_mode,
            items
                .iter()
                .map(|item| (item.label().as_ref(), item.is_submenu())),
            |text| measure_text_width(window, text, &font_family, MENU_FONT_SIZE),
        );
        let right_width = titlebar_right_width(
            default_window_buttons(true).len(),
            window_button_size_for(size_mode),
            0.0,
        );
        let titlebar_height = titlebar_height_for(size_mode);
        let entity = cx.entity();

        div()
            .id("console-menu-dismiss")
            .absolute()
            .inset_0()
            .on_click({
                let entity = entity.clone();
                move |_, _, cx| {
                    entity.update(cx, |this, cx| {
                        this.menu_open = false;
                        this.menu_submenu = None;
                        cx.notify();
                    });
                }
            })
            .child(
                div()
                    .absolute()
                    .top(px((titlebar_height - 1.0) as f32))
                    .right(px((right_width - menu_width) as f32))
                    .child(
                        TitlebarMenu::new("console-titlebar-menu")
                            .items(items)
                            .open_submenu(self.menu_submenu)
                            // 菜单钮在窗口右端：子菜单向左展开，避免出界。
                            .submenu_left(true)
                            .on_hover_item({
                                let entity = entity.clone();
                                move |index, _, cx| {
                                    let next = (index == SUBMENU_THEME).then_some(SUBMENU_THEME);
                                    entity.update(cx, |this, cx| {
                                        if this.menu_submenu != next {
                                            this.menu_submenu = next;
                                            cx.notify();
                                        }
                                    });
                                }
                            })
                            .on_close_submenu({
                                let entity = entity.clone();
                                move |_, cx| {
                                    entity.update(cx, |this, cx| {
                                        if this.menu_submenu.take().is_some() {
                                            cx.notify();
                                        }
                                    });
                                }
                            })
                            .on_item({
                                let entity = entity.clone();
                                move |action, _, cx| {
                                    if action == ACTION_QUIT {
                                        cx.quit();
                                        return;
                                    }
                                    entity.update(cx, |this, cx| {
                                        this.menu_open = false;
                                        this.menu_submenu = None;
                                        match action {
                                            ACTION_SETTINGS => this.settings_open = true,
                                            ACTION_LIGHT => {
                                                dtk_gpui::theme::DtkTheme::set_color_type(
                                                    cx,
                                                    dtk_gpui::theme::ColorType::Light,
                                                );
                                            }
                                            ACTION_DARK => {
                                                dtk_gpui::theme::DtkTheme::set_color_type(
                                                    cx,
                                                    dtk_gpui::theme::ColorType::Dark,
                                                );
                                            }
                                            _ => {}
                                        }
                                        cx.notify();
                                    });
                                }
                            }),
                    ),
            )
    }

    /// The overlay for the active DTK dialog, if any.
    fn render_modal(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let modal = self.modal.clone()?;
        let entity = cx.entity();
        let writer = self.writer.clone();
        let close = {
            let entity = entity.clone();
            move |_: &ClickEvent, _: &mut Window, cx: &mut gpui_kit::App| {
                entity.update(cx, |this, cx| {
                    this.modal = None;
                    cx.notify();
                });
            }
        };

        let dialog = match modal {
            ModalState::AuthRequest { fingerprint } => {
                let allow_entity = entity.clone();
                let allow_fingerprint = fingerprint.clone();
                let allow_writer = writer.clone();
                let desc = self.auth_desc.clone();
                Dialog::new("console-auth-dialog")
                    .icon(DtkIcon::from_theme("dialog-warning").size(px(24.)))
                    .title("远程设备请求连接")
                    .message(format!(
                        "指纹 {}。确认后该设备可向本机发送键鼠事件；指纹仅在此次核对。",
                        short_fingerprint(&fingerprint)
                    ))
                    .content(line_edit(&desc, cx).w_full())
                    .button(DialogButton::new("auth-ignore", "忽略").on_click(close.clone()))
                    .button(
                        DialogButton::recommend("auth-allow", "允许连接")
                            .default_button()
                            .on_click(move |_, _, cx| {
                                let desc = desc.read(cx).value().trim().to_string();
                                let desc = if desc.is_empty() {
                                    "已授权设备".to_string()
                                } else {
                                    desc
                                };
                                if let Some(writer) = &allow_writer {
                                    writer.send(FrontendRequest::AuthorizeKey(
                                        desc,
                                        allow_fingerprint.clone(),
                                    ));
                                }
                                allow_entity.update(cx, |this, cx| {
                                    this.modal = None;
                                    cx.notify();
                                });
                            }),
                    )
                    .on_close(close)
            }
            ModalState::AccessPassword { addr } => {
                let submit_entity = entity.clone();
                let submit_writer = writer.clone();
                let password = self.auth_password.clone();
                Dialog::new("console-password-dialog")
                    .icon(DtkIcon::from_theme("dialog-information").size(px(24.)))
                    .title("对方需要访问密码")
                    .message(format!(
                        "设备 {addr} 开启了访问密码。输入后本次会话放行；不落入对方的持久授权。"
                    ))
                    .content(line_edit(&password, cx).w_full())
                    .button(DialogButton::new("password-cancel", "取消").on_click(close.clone()))
                    .button(
                        DialogButton::recommend("password-ok", "发送密码")
                            .default_button()
                            .on_click(move |_, _, cx| {
                                let password = password.read(cx).value().to_string();
                                if !password.is_empty() {
                                    if let Some(writer) = &submit_writer {
                                        writer.send(FrontendRequest::SubmitAccessPassword {
                                            addr,
                                            password,
                                        });
                                    }
                                }
                                submit_entity.update(cx, |this, cx| {
                                    this.modal = None;
                                    cx.notify();
                                });
                            }),
                    )
                    .on_close(close)
            }
            ModalState::Confirm {
                title,
                message,
                ok_text,
                danger,
                action,
            } => {
                let ok_entity = entity.clone();
                let ok_writer = writer.clone();
                let cancel = DialogButton::new("confirm-cancel", "取消").on_click(close.clone());
                let ok = if danger {
                    DialogButton::warning("confirm-ok", ok_text)
                } else {
                    DialogButton::recommend("confirm-ok", ok_text)
                }
                .default_button()
                .on_click(move |_, _, cx| {
                    if let Some(writer) = &ok_writer {
                        match &action {
                            ConfirmAction::RemoveDevice(handle) => {
                                writer.send(FrontendRequest::Delete(*handle));
                            }
                            ConfirmAction::RevokeKey(fingerprint) => writer
                                .send(FrontendRequest::RemoveAuthorizedKey(fingerprint.clone())),
                            ConfirmAction::RevokeAll(fingerprints) => {
                                for fingerprint in fingerprints {
                                    writer.send(FrontendRequest::RemoveAuthorizedKey(
                                        fingerprint.clone(),
                                    ));
                                }
                            }
                        }
                    }
                    ok_entity.update(cx, |this, cx| {
                        this.modal = None;
                        cx.notify();
                    });
                });
                Dialog::new("console-confirm-dialog")
                    .icon(
                        DtkIcon::from_theme(if danger {
                            "dialog-warning"
                        } else {
                            "dialog-information"
                        })
                        .size(px(24.)),
                    )
                    .title(title)
                    .message(message)
                    .button(cancel)
                    .button(ok)
                    .on_close(close)
            }
        };

        Some(
            div()
                .id("console-modal")
                .test_support()
                .absolute()
                .inset_0()
                .bg(rgba(0x0000_0055))
                .flex()
                .items_center()
                .justify_center()
                .child(dialog)
                .into_any_element(),
        )
    }

    fn render_device_panel(
        &self,
        visible: &[DeviceEntry],
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = cx.dtk_palette().clone();
        let line = fg_overlay(&p, 0.1).to_hsla();
        v_flex()
            .w(px(288.))
            .flex_shrink_0()
            .min_h_0()
            .border_r_1()
            .border_color(line)
            .child(
                div()
                    .px(px(12.))
                    .pt(px(12.))
                    .pb(px(6.))
                    .child(search_edit(&self.search, cx).w_full()),
            )
            .child(self.render_device_list(visible, cx))
            .child(self.render_self_bar(cx))
    }

    fn render_device_list(
        &self,
        visible: &[DeviceEntry],
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = cx.dtk_palette().clone();
        let mut body = v_flex().py(px(4.));
        if self.clients.is_empty() {
            body = body.child(self.render_empty_list(cx).into_any_element());
        } else if visible.is_empty() {
            // design v2.2's filtered empty state: a label plus the
            // direct-connect hint.
            body = body
                .child(
                    div()
                        .px(px(16.))
                        .py(px(4.))
                        .text_size(px(12.))
                        .text_color(p.text_tips().to_hsla())
                        .child("无匹配设备"),
                )
                .child(
                    div()
                        .px(px(16.))
                        .text_size(px(12.))
                        .text_color(p.text_tips().to_hsla())
                        .child("输入对方 IP 回车，可直接发起连接。"),
                );
        } else {
            body = body
                .child(
                    div()
                        .px(px(16.))
                        .py(px(4.))
                        .text_size(px(12.))
                        .text_color(p.text_tips().to_hsla())
                        .child(format!("局域网 · {}", visible.len())),
                )
                .children(
                    visible
                        .iter()
                        .map(|entry| self.render_device_row(entry, cx).into_any_element()),
                );
        }

        div()
            .id("device-list")
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .overflow_y_scroll()
            .child(body)
    }

    fn render_empty_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(16.))
            .py(px(24.))
            .text_size(px(14.))
            .text_color(cx.dtk_palette().text_tips().to_hsla())
            .child("未发现设备。可在上方输入 IP 回车发起直连。")
    }

    fn render_device_row(&self, entry: &DeviceEntry, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.dtk_palette().clone();
        let dark = cx.dtk_is_dark();
        let handle = entry.handle;
        let selected = self.selected == Some(handle);
        let online = entry.online();
        let name = entry.name();
        let addr = entry.addr_label();
        let fg = if selected {
            p.highlighted_text().to_hsla()
        } else {
            p.window_text().to_hsla()
        };
        let sub = if selected {
            p.highlighted_text().to_hsla()
        } else {
            p.text_tips().to_hsla()
        };
        let hover = item_background_hover(p.item_background(), dark).to_hsla();

        h_flex()
            .id(("device-row", handle))
            .test_support()
            .mx(px(8.))
            .h(px(56.))
            .px(px(10.))
            .gap(px(10.))
            .items_center()
            .rounded(px(8.))
            .cursor_pointer()
            .when(selected, |row| row.bg(p.highlight().to_hsla()))
            .when(!selected, |row| row.hover(move |s| s.bg(hover)))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.selected = Some(handle);
                cx.notify();
            }))
            // Drag source for the layout canvas (`layout.rs`); the ghost
            // floats under the cursor until the drop resolves.
            .on_drag(
                DeviceDrag {
                    handle,
                    name: name.clone(),
                    online,
                },
                |drag, _, _, cx| cx.new(|_| drag.clone()),
            )
            .child(
                h_flex()
                    .size(px(34.))
                    .flex_shrink_0()
                    .rounded(px(8.))
                    .bg(if selected {
                        p.base().to_hsla()
                    } else {
                        p.obvious_background().to_hsla()
                    })
                    .items_center()
                    .justify_center()
                    .child(
                        DtkIcon::from_theme("computer")
                            .size(px(20.))
                            .color(if selected {
                                p.highlight().to_hsla()
                            } else {
                                p.text().to_hsla()
                            }),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(0.))
                    .gap(px(2.))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(6.))
                            .child(self.render_presence_dot(online, entry, cx))
                            .child(
                                div()
                                    .text_size(px(16.))
                                    .text_color(fg)
                                    .truncate()
                                    .child(name),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(sub)
                            .truncate()
                            .child(addr),
                    ),
            )
            .child(self.render_row_tail(entry, selected, online, cx))
    }

    /// Row status dot: green online, amber parked at the authorization
    /// gate, accent while dialing, muted offline — design v2.2's
    /// `.mh-dot` color code (the row carries no status pill).
    fn render_presence_dot(
        &self,
        online: bool,
        entry: &DeviceEntry,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = cx.dtk_palette().clone();
        let color = if online {
            success_color(cx)
        } else if self.awaiting_authorization(entry) {
            p.text_warning().to_hsla()
        } else if entry.state.resolving || self.dial_in_flight(entry) {
            p.highlight().to_hsla()
        } else {
            p.placeholder_text().to_hsla()
        };
        presence_dot(color)
    }

    /// Right-aligned row tail: the live latency for an online device,
    /// the interim state word otherwise (design keeps the pill out of
    /// the list; the dot carries the state).
    fn render_row_tail(
        &self,
        entry: &DeviceEntry,
        selected: bool,
        online: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = cx.dtk_palette().clone();
        let muted = if selected {
            p.highlighted_text().to_hsla()
        } else {
            p.text_tips().to_hsla()
        };
        let mut tail = div()
            .flex_shrink_0()
            .text_size(px(12.))
            .font_family(MONO_FONT);
        if online {
            // Transport first (UDP/TCP is the post-fallback question a
            // user asks), latency second when the session measured one.
            let latency = latency_label(&entry.state);
            let label = match entry.state.transport {
                Some(kind) if latency.as_str() != "—" => {
                    format!("{} · {latency}", transport_live_label(kind))
                }
                Some(kind) => transport_live_label(kind).to_string(),
                None => latency.to_string(),
            };
            tail = tail.text_color(muted).child(label);
        } else if self.awaiting_authorization(entry) {
            tail = tail
                .text_color(if selected {
                    p.highlighted_text().to_hsla()
                } else {
                    p.text_warning().to_hsla()
                })
                .child("待认证");
        } else if entry.state.resolving || self.dial_in_flight(entry) {
            tail = tail.text_color(muted).child("连接中");
        }
        tail
    }

    /// Row/header status chip: online, then parked at the local
    /// authorization gate, then dialing (DNS or the direct-connect
    /// retry loop), then offline.
    fn status_chip(&self, entry: &DeviceEntry, cx: &mut Context<Self>) -> (&'static str, Hsla) {
        let p = cx.dtk_palette();
        if entry.online() {
            ("在线", success_color(cx))
        } else if self.awaiting_authorization(entry) {
            ("待认证", p.text_warning().to_hsla())
        } else if entry.state.resolving || self.dial_in_flight(entry) {
            ("连接中", p.highlight().to_hsla())
        } else {
            ("离线", p.text_tips().to_hsla())
        }
    }

    /// The device's fingerprint is waiting at the daemon's
    /// authorization gate: it knocked (`ConnectionAttempt`) but the
    /// user has not allowed it yet. The initiator side has no protocol
    /// signal for this — its own row only ever shows 连接中.
    fn awaiting_authorization(&self, entry: &DeviceEntry) -> bool {
        entry
            .state
            .peer_fingerprint
            .as_deref()
            .is_some_and(|fp| self.awaiting_auth.contains_key(fp))
    }

    /// The device is the target of the in-flight direct-connect retry
    /// loop — the initiator's only "connecting" knowledge is its own
    /// dials (a pending peer never emits an event).
    fn dial_in_flight(&self, entry: &DeviceEntry) -> bool {
        self.retrying.is_some_and(|(ip, _)| {
            entry.config.fix_ips.contains(&ip) || entry.state.ips.contains(&ip)
        })
    }

    /// Left-bottom self bar (design v2.2's `.mh-self`): the local
    /// device's name plus a `本机 · fp …` subtitle and the settings
    /// gear.
    fn render_self_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.dtk_palette().clone();
        let subtitle = match &self.self_fingerprint {
            Some(fp) => format!("本机 · fp {}", short_self_fingerprint(fp)),
            None => "本机".to_string(),
        };
        let line = fg_overlay(&p, 0.1).to_hsla();
        let settings_icon = DtkIcon::from_theme("preferences-system").size(px(18.));

        h_flex()
            .items_center()
            .gap(px(10.))
            .px(px(12.))
            .py(px(10.))
            .border_t_1()
            .border_color(line)
            .flex_shrink_0()
            .child(
                h_flex()
                    .size(px(38.))
                    .flex_shrink_0()
                    .rounded(px(8.))
                    .bg(p.highlight().to_hsla().opacity(0.12))
                    .items_center()
                    .justify_center()
                    .child(
                        DtkIcon::from_theme("computer")
                            .size(px(22.))
                            .color(p.highlight().to_hsla()),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(0.))
                    .gap(px(1.))
                    .child(
                        div()
                            .text_size(px(15.))
                            .truncate()
                            .child(self.self_hostname.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(p.text_tips().to_hsla())
                            .font_family(MONO_FONT)
                            .truncate()
                            .child(subtitle),
                    ),
            )
            .child(
                IconButton::new("open-settings", settings_icon).on_click(cx.listener(
                    |this, _: &ClickEvent, _, cx| {
                        this.settings_open = true;
                        cx.notify();
                    },
                )),
            )
    }

    fn render_detail_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .flex_1()
            .min_w(px(0.))
            .min_h_0()
            .child(self.render_detail(cx))
            .child(self.render_layout_canvas(cx))
    }

    /// Status bar (design v2.2's `.mh-statusbar`): identity + backends
    /// on the left, device count, the cloud placeholder and the log
    /// button on the right.
    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.dtk_palette().clone();
        let line = fg_overlay(&p, 0.1).to_hsla();
        let muted = p.text_tips().to_hsla();
        let status_text =
            move |text: SharedString| div().text_size(px(12.)).text_color(muted).child(text);
        let capture_on = bool::from(self.capture);
        let emulation_on = bool::from(self.emulation);
        let backend = self
            .emulation_backend
            .as_deref()
            .unwrap_or("自动")
            .to_string();

        h_flex()
            .h(px(36.))
            .flex_shrink_0()
            .items_center()
            .gap(px(10.))
            .px(px(14.))
            .border_t_1()
            .border_color(line)
            .bg(p.window().to_hsla())
            .child(presence_dot(if self.is_connected() {
                success_color(cx)
            } else {
                p.placeholder_text().to_hsla()
            }))
            .child(status_text(self.self_hostname.clone()))
            // The design's status bar is a connected-state mock; the
            // disconnected reason still needs a home (D27③), so it
            // replaces the port segment while the feed is down.
            .child(if self.is_connected() {
                status_text(match (self.port, &self.port_error) {
                    (0, None) => "端口未就绪".into(),
                    (port, None) => format!(":{port}").into(),
                    (port, Some(error)) => format!(":{port} {error}").into(),
                })
                .into_any_element()
            } else {
                div()
                    .text_size(px(12.))
                    .text_color(p.text_warning().to_hsla())
                    .child(self.feed_label())
                    .into_any_element()
            })
            .child(status_text(
                format!(
                    "仿真 {}{} · 捕获 {}",
                    backend,
                    if emulation_on { "" } else { "（关）" },
                    if capture_on { "开" } else { "关" }
                )
                .into(),
            ))
            .child(div().flex_1())
            .child(status_text(
                format!("设备 {} 台", self.clients.len()).into(),
            ))
            .child(
                h_flex()
                    .items_center()
                    .gap(px(6.))
                    .child(presence_dot(p.placeholder_text().to_hsla()))
                    .child(status_text("云服务未配置".into())),
            )
            .child(
                IconButton::new(
                    "toggle-debug-log",
                    DtkIcon::from_theme("debug-run").size(px(16.)),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.set_debug_open(!this.debug_open, cx);
                })),
            )
    }
}

/// Small rounded label, design v2.2's `.mh-badge`: soft tinted
/// background with a matching foreground.
pub(super) fn chip(label: impl Into<SharedString>, bg: Hsla, fg: Hsla) -> Div {
    h_flex()
        .h(px(20.))
        .px(px(8.))
        .items_center()
        .rounded(px(10.))
        .text_size(px(12.))
        .bg(bg)
        .text_color(fg)
        .flex_shrink_0()
        .child(label.into())
}

/// DTK has no semantic green role; the online dot keeps the design's
/// green but stays legible in both color types.
pub(super) fn success_color(cx: &gpui_kit::App) -> Hsla {
    if cx.dtk_is_dark() {
        rgba(0x2F_D1_5A_FF).into()
    } else {
        rgba(0x00_A3_2E_FF).into()
    }
}

/// A 10% foreground overlay over the window, DTK's standard separator
/// (`fg_overlay` from `widgets::window`).
pub(super) fn fg_overlay(p: &dtk_gpui::theme::Palette, alpha: f64) -> dtk_gpui::theme::DtkColor {
    dtk_gpui::widgets::fg_overlay(p, alpha)
}

/// Whether any configured client listing `ip` is currently alive.
fn ip_alive<'a>(clients: impl Iterator<Item = &'a DeviceEntry>, ip: IpAddr) -> bool {
    clients
        .filter(|entry| entry.config.fix_ips.contains(&ip) || entry.state.ips.contains(&ip))
        .any(|entry| entry.online())
}

pub(super) fn presence_dot(color: Hsla) -> Div {
    div().size(px(8.)).rounded_full().bg(color).flex_shrink_0()
}

/// First byte groups of a colon-hex fingerprint, for dialog copy where
/// the full string would overwhelm the layout.
pub(super) fn short_fingerprint(fp: &str) -> &str {
    fp.get(..20).unwrap_or(fp)
}

/// The self-bar fingerprint hint, design v2.2's `fp 77:b1:77…9a:2e`:
/// first three hex groups, ellipsis, last group.
pub(super) fn short_self_fingerprint(fp: &str) -> String {
    let groups: Vec<&str> = fp.split(':').collect();
    match groups.as_slice() {
        [a, b, c, .., last] if groups.len() > 4 => format!("{a}:{b}:{c}…{last}"),
        _ => fp.to_string(),
    }
}

/// Parse a direct-connect query: a bare IP, or an `ip:port` pair
/// (brackets required around IPv6 with a port). Hostnames are not
/// dialed — the daemon's candidate list is IP-based.
fn parse_direct_address(query: &str) -> Option<(IpAddr, u16)> {
    let query = query.trim();
    if let Ok(ip) = query.parse::<IpAddr>() {
        return Some((ip, DEFAULT_PORT));
    }
    let (host, port) = query.rsplit_once(':')?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let port = port.parse::<u16>().ok()?;
    if port == 0 {
        return None;
    }
    host.parse::<IpAddr>().ok().map(|ip| (ip, port))
}

/// Titlebar menu actions.
const ACTION_SETTINGS: usize = 10;
const ACTION_LIGHT: usize = 11;
const ACTION_DARK: usize = 12;
const ACTION_QUIT: usize = 20;
/// 「主题」在顶级菜单中的下标（唯一带子菜单的项）。
const SUBMENU_THEME: usize = 1;

/// DTK 应用惯例的标题栏菜单：设置、主题 ›（浅色 / 深色）、退出。
fn menu_items(cx: &gpui_kit::App) -> Vec<TitlebarMenuItem> {
    let dark = cx.dtk_is_dark();
    vec![
        TitlebarMenuItem::new("设置").action(ACTION_SETTINGS),
        TitlebarMenuItem::new("主题").children(vec![
            TitlebarMenuItem::new("浅色")
                .action(ACTION_LIGHT)
                .checked(!dark),
            TitlebarMenuItem::new("深色")
                .action(ACTION_DARK)
                .checked(dark),
        ]),
        TitlebarMenuItem::new("退出")
            .separator_before()
            .action(ACTION_QUIT),
    ]
}

impl Render for Console {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Keep each scroll position tied to what the user is looking
        // at: a device switch (or entering/leaving the editor) and a
        // settings tab switch both start the new content at the top.
        let detail_key = self.selected.map(|handle| (handle, self.editing(handle)));
        if self.detail_scroll_key != detail_key {
            self.detail_scroll_key = detail_key;
            self.detail_scroll.set_offset(point(px(0.), px(0.)));
        }
        if self.settings_scroll_tab != Some(self.settings_tab) {
            self.settings_scroll_tab = Some(self.settings_tab);
            self.settings_scroll.set_offset(point(px(0.), px(0.)));
        }

        // Expire authorization knocks the daemon stopped refreshing:
        // the peer gave up or the dialog was declined. Demo mode has no
        // daemon to re-fire its scripted knock, so it stays fresh.
        if demo::enabled() {
            if let Some(at) = self.awaiting_auth.get_mut(demo::FP_OPS) {
                *at = std::time::Instant::now();
            }
        } else {
            self.awaiting_auth
                .retain(|_, at| at.elapsed() < AUTH_KNOCK_TTL);
        }
        let filter = self.search.read(cx).value().to_lowercase();
        let visible: Vec<DeviceEntry> = if filter.is_empty() {
            self.clients.clone()
        } else {
            self.clients
                .iter()
                .filter(|entry| entry.matches(&filter))
                .cloned()
                .collect()
        };
        let resize_zones = window_deco::resize_zone_overlay(window).map(|e| e.into_any_element());
        let maximized = window_is_screen_filled(window, cx);
        WindowFrame::new(
            "console-window",
            self.render_shell(&visible, resize_zones, maximized, window, cx),
        )
        .top_level()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn transport_label_prefers_the_live_transport_over_the_preference() {
        let mut config = ClientConfig::default();
        let mut state = ClientState::default();
        assert_eq!(transport_label(&config, &state).as_str(), "自动");
        config.transport = TransportMode::Tcp;
        assert_eq!(transport_label(&config, &state).as_str(), "仅 TCP");
        // Once a session exists its actual transport wins: a preference
        // is not a fact about the live path.
        state.transport = Some(TransportKind::Udp);
        assert_eq!(transport_label(&config, &state).as_str(), "UDP");
    }

    #[test]
    fn incoming_session_renders_as_online() {
        let state = ClientState {
            incoming: true,
            ..Default::default()
        };
        let entry = DeviceEntry::new(0, ClientConfig::default(), state);
        assert!(entry.online());

        let idle = DeviceEntry::new(0, ClientConfig::default(), ClientState::default());
        assert!(!idle.online());
    }

    #[test]
    fn parse_direct_address_accepts_bare_ip() {
        assert_eq!(
            parse_direct_address("192.168.1.10"),
            Some((IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)), DEFAULT_PORT))
        );
        assert_eq!(
            parse_direct_address(" ::1 "),
            Some((IpAddr::V6("::1".parse().unwrap()), DEFAULT_PORT))
        );
    }

    #[test]
    fn parse_direct_address_accepts_ip_port() {
        assert_eq!(
            parse_direct_address("10.8.15.60:4356"),
            Some((IpAddr::V4(Ipv4Addr::new(10, 8, 15, 60)), 4356))
        );
        assert_eq!(
            parse_direct_address("[::1]:5000"),
            Some((IpAddr::V6("::1".parse().unwrap()), 5000))
        );
    }

    #[test]
    fn parse_direct_address_rejects_hostnames_and_garbage() {
        assert_eq!(parse_direct_address("my-laptop"), None);
        assert_eq!(parse_direct_address("300.1.2.3"), None);
        assert_eq!(parse_direct_address("10.0.0.1:"), None);
        assert_eq!(parse_direct_address("10.0.0.1:0"), None);
        assert_eq!(parse_direct_address("10.0.0.1:99999"), None);
        assert_eq!(parse_direct_address(""), None);
    }
}
