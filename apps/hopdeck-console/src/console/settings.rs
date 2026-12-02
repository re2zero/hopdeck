//! Settings page (design v2.2's `.mh-settings`): a five-entry nav —
//! 常规 / 连接 / 安全 / 云端 / 高级. The daemon-backed controls live
//! where the design puts them: identity, the listen port and the
//! screen-sharing master switch (P1.2) under 常规, the per-trusted-peer
//! receive-side options (D22 semantics) plus trust management under 安全,
//! logging and the emulation backend under 高级. 连接 and 云端 are
//! guidance/placeholder pages: their mock controls have no IPC behind
//! them yet, and rendering a dead control would lie.
//!
//! DTK presentation: nav rows use the DListView selection language
//! (Highlight fill + HighlightedText), content cards are `Frame`s.

use dtk_gpui::icons::DtkIcon;
use dtk_gpui::theme::ActiveDtkTheme;
use dtk_gpui::widgets::{
    Frame, IconButton, PushButton, SwitchButton, item_background_hover, line_edit,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    ClickEvent, Context, Entity, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, TestSupportExt,
    component::{h_flex, v_flex},
    div, px,
};
use hopdeck_ipc::{FrontendRequest, IncomingPeerConfig};

use super::logbar::LogLevel;
use super::{ConfirmAction, Console, MONO_FONT, ModalState, ToastKind};

/// The settings nav selection (design v2.2's five tabs).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SettingsTab {
    General,
    Connect,
    Security,
    Cloud,
    Advanced,
}

impl SettingsTab {
    fn entry(self) -> (&'static str, &'static str, &'static str) {
        match self {
            SettingsTab::General => ("general", "preferences-system", "常规"),
            SettingsTab::Connect => ("connect", "link", "连接"),
            SettingsTab::Security => ("security", "dialog-warning", "安全"),
            SettingsTab::Cloud => ("cloud", "cloud-upload", "云端"),
            SettingsTab::Advanced => ("advanced", "debug-run", "高级"),
        }
    }

    const ALL: [SettingsTab; 5] = [
        SettingsTab::General,
        SettingsTab::Connect,
        SettingsTab::Security,
        SettingsTab::Cloud,
        SettingsTab::Advanced,
    ];
}

impl Console {
    /// Settings as a main-window page (公子: 不用浮层——hover 穿透背后
    /// 的设备行). The split mirrors the main view: a left column as wide
    /// as the device list holds the nav, the content area starts at the
    /// left edge just like the device detail (公子: 设置项靠左，划分
    /// 布局与设备列表/设备信息一致). Header keeps a back arrow on the
    /// left and a close icon on the right.
    pub(super) fn render_settings_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.dtk_palette().clone();
        let line = super::fg_overlay(&p, 0.1).to_hsla();
        v_flex()
            .size_full()
            .bg(p.window().to_hsla())
            .child(
                h_flex()
                    .h(px(44.))
                    .flex_shrink_0()
                    .items_center()
                    .px(px(12.))
                    .gap(px(8.))
                    .border_b_1()
                    .border_color(line)
                    .child(
                        IconButton::new(
                            "settings-back",
                            DtkIcon::from_theme("go-previous").size(px(16.)),
                        )
                        .on_click(cx.listener(
                            |this, _: &ClickEvent, _, cx| {
                                this.settings_open = false;
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        h_flex()
                            .flex_1()
                            .justify_center()
                            .child(div().text_size(px(15.)).child("设置")),
                    )
                    .child(
                        IconButton::new(
                            "settings-close",
                            DtkIcon::from_theme("window-close").size(px(16.)),
                        )
                        .on_click(cx.listener(
                            |this, _: &ClickEvent, _, cx| {
                                this.settings_open = false;
                                cx.notify();
                            },
                        )),
                    ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .child(self.render_settings_nav(cx))
                    .child(self.render_settings_pane(cx)),
            )
    }

    /// The left nav column, as wide as the device list (design's
    /// `.mh-nav` on the main view's grid).
    fn render_settings_nav(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.dtk_palette().clone();
        let line = super::fg_overlay(&p, 0.1).to_hsla();
        let dark = cx.dtk_is_dark();
        let hover = item_background_hover(p.item_background(), dark).to_hsla();

        v_flex()
            .w(px(288.))
            .flex_shrink_0()
            .min_h_0()
            .p(px(8.))
            .gap(px(2.))
            .border_r_1()
            .border_color(line)
            .children(SettingsTab::ALL.map(|tab| {
                let (id, icon, label) = tab.entry();
                let selected = self.settings_tab == tab;
                let fg = if selected {
                    p.highlighted_text().to_hsla()
                } else {
                    p.window_text().to_hsla()
                };
                div()
                    .id(SharedString::from(format!("settings-tab-{id}")))
                    .test_support()
                    .h(px(40.))
                    .flex_shrink_0()
                    .px(px(12.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .rounded(px(8.))
                    .cursor_pointer()
                    .text_size(px(15.))
                    .text_color(fg)
                    .when(selected, |row| row.bg(p.highlight().to_hsla()))
                    .when(!selected, |row| row.hover(move |s| s.bg(hover)))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.settings_tab = tab;
                        cx.notify();
                    }))
                    .child(DtkIcon::from_theme(icon).size(px(16.)).color(fg))
                    .child(label)
            }))
    }

    fn render_settings_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // The settings column keeps a fixed width centered in the pane
        // (公子: 内容固定宽度居中，全屏不过宽). Two flex_1 spacers
        // flank the column. NOTE: the container must be an explicit
        // flex (h_flex) — a bare div() lays out as block and ignores
        // every flex property, which is why centering silently broke.
        h_flex()
            .id("settings-body")
            .flex_1()
            .min_w(px(0.))
            .min_h_0()
            .items_stretch()
            .overflow_hidden()
            .child(div().flex_1().min_w(px(0.)))
            .child(
                v_flex()
                    // `settings_scroll` is reset by `Console::render`
                    // when the tab changes, so each pane starts at the
                    // top instead of inheriting the previous offset.
                    .id("settings-scroll")
                    .h_full()
                    .w(px(640.))
                    .flex_shrink_0()
                    .min_h_0()
                    .overflow_hidden()
                    .overflow_y_scroll()
                    .track_scroll(&self.settings_scroll)
                    .child(match self.settings_tab {
                        SettingsTab::General => self.render_general_pane(cx).into_any_element(),
                        SettingsTab::Connect => self.render_connect_pane(cx).into_any_element(),
                        SettingsTab::Security => self.render_security_pane(cx).into_any_element(),
                        SettingsTab::Cloud => self.render_cloud_pane(cx).into_any_element(),
                        SettingsTab::Advanced => self.render_advanced_pane(cx).into_any_element(),
                    }),
            )
            .child(div().flex_1().min_w(px(0.)))
    }

    /// 常规: this device's identity plus the daemon's listen port,
    /// both as cards matching the device-detail rows (公子: 设置项与
    /// 设备项相同布局，依然是卡片式).
    fn render_general_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.dtk_palette().clone();
        let muted = p.text_tips().to_hsla();
        let fingerprint = self
            .self_fingerprint
            .as_deref()
            .map(super::short_self_fingerprint)
            .unwrap_or_else(|| "…".to_string());

        v_flex()
            .p(px(20.))
            .gap(px(8.))
            .child(self.render_kv_section("本机", cx))
            .child(
                Frame::new("settings-identity").padding(0.0).child(
                    v_flex()
                        .gap(px(8.))
                        .p(px(12.))
                        .child(self.render_kv("设备名", self.self_hostname.clone(), muted))
                        .child(self.render_kv("本机指纹", fingerprint.into(), muted))
                        .child(self.render_kv(
                            "UDP 端口",
                            SharedString::from(self.port.to_string()),
                            muted,
                        )),
                ),
            )
            .child(self.render_kv_section("服务", cx))
            .child(self.render_port_row(cx))
            .child(
                div().text_size(px(12.)).text_color(muted).child(
                    "局域网发现（mDNS）由 config.toml 的 mdns_discovery 控制，改动重启生效。",
                ),
            )
            .child(self.render_kv_section("画面共享", cx))
            .child(self.render_video_share_card(cx))
    }

    /// 画面共享 master switch (P1.2): flips the daemon's `[video]`
    /// enabled live via `SetVideoEnabled`. The switch renders from the
    /// `VideoShare` echo rather than a local optimistic flip, so a
    /// dropped request simply leaves it unmoved — same contract as the
    /// per-peer switches on the 安全 tab.
    fn render_video_share_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.dtk_palette().clone();
        let muted = p.text_tips().to_hsla();
        let writer = self.writer.clone();
        let video_switch = div().id("settings-video-share").test_support().child(
            SwitchButton::new("settings-video-share-switch")
                .checked(self.video_share_enabled)
                .on_change(move |checked: &bool, _, _| {
                    if let Some(writer) = &writer {
                        writer.send(FrontendRequest::SetVideoEnabled(*checked));
                    }
                }),
        );
        Frame::new("settings-video-share-card")
            .padding(0.0)
            .child(
                v_flex()
                    .gap(px(8.))
                    .p(px(12.))
                    .child(option_row(
                        "允许其他设备查看本机屏幕",
                        "开启后，已信任的设备即可连接本机的画面通道；首次被查看时系统会弹出屏幕选择框（选择结果当前不跨重启保留）。",
                        video_switch,
                        muted,
                    ))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(muted)
                            .child("画面经端到端 DTLS 加密传输；未在本机授权（信任）的设备无法连接画面通道。"),
                    ),
            )
    }

    /// 监听端口 card: an input plus an apply button; empty submits are
    /// a no-op so the row doubles as a display of the current port.
    fn render_port_row(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let writer = self.writer.clone();
        let port = self.port;
        let controls = h_flex()
            .items_center()
            .gap(px(8.))
            .child(line_edit(&self.port_input, cx).w(px(140.)))
            .child(
                PushButton::suggest("apply-port", "应用").on_click(cx.listener(
                    move |this, _: &ClickEvent, window, cx| {
                        let text = this.port_input.read(cx).value().trim().to_string();
                        let Ok(new_port) = text.parse::<u16>() else {
                            if text.is_empty() {
                                return;
                            }
                            this.toast(ToastKind::Error, "端口无效：请输入 1–65535", cx);
                            return;
                        };
                        if new_port == 0 || new_port == port {
                            return;
                        }
                        if let Some(writer) = &writer {
                            writer.send(FrontendRequest::ChangePort(new_port));
                        }
                        this.port_input
                            .update(cx, |state, cx| state.set_value("", window, cx));
                        this.journal(LogLevel::Info, format!("监听端口申请 → {new_port}"));
                    },
                )),
            );
        self.render_edit_card("监听端口", "改动后 UDP 通道在端口上重建", controls, cx)
    }

    /// 连接: guidance only — the three D8 connection modes and where
    /// to configure them. The mock's controls here have no daemon side.
    fn render_connect_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.dtk_palette().clone();
        let muted = p.text_tips().to_hsla();
        v_flex()
            .p(px(20.))
            .gap(px(6.))
            .child(self.render_kv_section("连接方式", cx))
            .child(
                div()
                    .mt(px(4.))
                    .text_size(px(14.))
                    .text_color(muted)
                    .child("连接方式按设备配置：在设备详情的「修改配置」中选择，反向外呼的拨号方向与控制方向解耦。"),
            )
            .child(self.render_mode_note("直连", "双向可拨；同一局域网或路由可达即用。", cx))
            .child(self.render_mode_note(
                "反向外呼",
                "网络受限侧主动外呼建立会话，覆盖单向网络（被控端在 NAT 内）。",
                cx,
            ))
            .child(self.render_mode_note(
                "经转发端口",
                "目标填 DNAT / ssh -L 后的地址即可；UDP 需 UDP 隧道转发。",
                cx,
            ))
            .child(
                div()
                    .mt(px(8.))
                    .text_size(px(12.))
                    .text_color(muted)
                    .child("搜索框输入对方 IP 回车，可对不在列表中的设备直接发起连接（覆盖跨网段不可发现场景）。"),
            )
    }

    fn render_mode_note(
        &self,
        title: &str,
        hint: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = cx.dtk_palette().clone();
        let muted = p.text_tips().to_hsla();
        Frame::new(SharedString::from(format!("mode-note-{title}")))
            .padding(0.0)
            .child(
                v_flex()
                    .gap(px(2.))
                    .p(px(12.))
                    .child(div().text_size(px(14.)).child(title.to_string()))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(muted)
                            .child(hint.to_string()),
                    ),
            )
    }

    /// 安全: the connection-auth explainer, then the trusted-device
    /// cards (D22's per-fingerprint receive-side options moved into the
    /// design's 安全 tab) with per-card and bulk revoke.
    fn render_security_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.dtk_palette().text_tips().to_hsla();
        let mut section = v_flex()
            .p(px(20.))
            .gap(px(6.))
            .child(self.render_kv_section("连接认证", cx))
            .child(
                div()
                    .mt(px(4.))
                    .text_size(px(12.))
                    .text_color(muted)
                    .child("指纹仅在首次确认时核对一次，之后自动信任；随时可在设备详情里撤销信任。访问密码在 config.toml 的 access_password 配置，凭密码连接不落入持久授权。"),
            );

        if self.authorized.is_empty() {
            return section.child(
                div()
                    .mt(px(8.))
                    .text_size(px(14.))
                    .text_color(muted)
                    .child("暂无已信任设备。设备首次连接并授权后，可在此调整其共享选项。"),
            );
        }

        let mut peers: Vec<_> = self.authorized.iter().collect();
        peers.sort_by_key(|(_, peer)| peer.description.clone());
        section = section
            .child(
                h_flex()
                    .mt(px(12.))
                    .items_center()
                    .child(self.render_kv_section("已信任设备", cx))
                    .child(
                        h_flex().ml_auto().child(
                            PushButton::warning("revoke-all", "全部撤销").on_click(cx.listener(
                                |this, _: &ClickEvent, _, cx| {
                                    let fingerprints: Vec<String> =
                                        this.authorized.keys().cloned().collect();
                                    let count = fingerprints.len();
                                    this.modal = Some(ModalState::Confirm {
                                        title: "撤销全部信任？".into(),
                                        message: format!(
                                            "所有 {count} 台已信任设备将被移出信任列表，下次连接都需要重新确认。"
                                        )
                                        .into(),
                                        ok_text: "全部撤销".into(),
                                        danger: true,
                                        action: ConfirmAction::RevokeAll(fingerprints),
                                    });
                                    cx.notify();
                                },
                            )),
                        ),
                    ),
            )
            .children(
                peers
                    .into_iter()
                    .map(|(fp, peer)| self.render_peer_card(fp, peer, cx)),
            );
        section
    }

    /// 云端: the reserved cloud-remote-control page — every control is
    /// a disabled placeholder until that milestone lands.
    fn render_cloud_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.dtk_palette().clone();
        let muted = p.text_tips().to_hsla();
        v_flex()
            .p(px(20.))
            .gap(px(6.))
            .child(
                h_flex()
                    .items_center()
                    .gap(px(12.))
                    .p(px(12.))
                    .rounded(px(8.))
                    .bg(p.highlight().to_hsla().opacity(0.12))
                    .child(
                        DtkIcon::from_theme("cloud-upload")
                            .size(px(20.))
                            .color(p.highlight().to_hsla()),
                    )
                    .child(
                        v_flex()
                            .child(div().text_size(px(14.)).child("云端远程控制 · 即将推出"))
                            .child(
                                div().text_size(px(12.)).text_color(muted).child(
                                    "跨网段中发现与中继转发，出门也能连回家里与公司的机器。",
                                ),
                            ),
                    ),
            )
            .child(self.render_kv_section("账户", cx))
            .child(
                self.render_edit_card(
                    "登录后可管理云端设备",
                    "使用 HopDeck 云账户登录",
                    div()
                        .id("cloud-login")
                        .test_support()
                        .child(PushButton::new("cloud-login-button", "登录").disabled(true)),
                    cx,
                ),
            )
            .child(self.render_kv_section("我的设备码", cx))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(muted)
                    .child("他人可凭设备码向你发起远程协助。"),
            )
            .child(
                div()
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(super::fg_overlay(&p, 0.12).to_hsla())
                    .text_size(px(14.))
                    .font_family(MONO_FONT)
                    .text_color(muted)
                    .child("MH-XXXX-XXXX"),
            )
            .child(
                div().mt(px(8.)).text_size(px(12.)).text_color(muted).child(
                    "端到端加密沿用现有 DTLS 指纹互信：云中继只转发密文，无法解密输入与画面。",
                ),
            )
    }

    /// 高级: logging (design's 日志 section) and the backends section
    /// that used to own this overlay.
    fn render_advanced_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.dtk_palette().text_tips().to_hsla();
        v_flex()
            .p(px(20.))
            .gap(px(8.))
            .child(self.render_kv_section("日志", cx))
            .child(self.render_log_settings(cx))
            .child(self.render_kv_section("后端", cx))
            .child(self.render_backend_card(cx))
            .child(self.render_usbip_card(cx))
            .child(
                div().text_size(px(12.)).text_color(muted).child(
                    "输入捕获后端（portal / layer-shell / X11）由 config.toml 与运行环境探测决定，当前会话启动时生效。",
                ),
            )
    }

    /// Input emulation backend (design 常规页「后端」区): the live
    /// selector as a card matching the device-detail rows. Clicks send
    /// `SetEmulationBackend`; the daemon echoes the effective value
    /// through `EmulationBackend`, which updates the chips and journals
    /// the switch. USB/IP keeps its guidance card below.
    fn render_backend_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let current = self.emulation_backend.as_deref();
        let options = [
            ("backend-auto", None, "自动"),
            ("backend-x11", Some("x11"), "X11"),
            ("backend-usbip", Some("usbip"), "USB/IP"),
        ];

        let mut chips = h_flex().items_center().gap(px(6.));
        for (id, value, label) in options {
            let selected = current == value;
            let request = value.map(str::to_string);
            let button_id = SharedString::from(format!("{id}-button"));
            let button = if selected {
                PushButton::suggest(button_id, label)
            } else {
                PushButton::new(button_id, label)
            };
            chips = chips.child(
                div()
                    .id(id)
                    .test_support()
                    .child(
                        button.on_click(cx.listener(move |this, _: &ClickEvent, _, _| {
                            this.request(FrontendRequest::SetEmulationBackend(request.clone()));
                        })),
                    ),
            );
        }
        div()
            .id("settings-backend")
            .test_support()
            .child(self.render_edit_card(
                "输入仿真",
                "注入本机键鼠用的后端；本机全局，改动即时生效并写盘（config.toml 的 emulation_backend；自动 = 依次探测 libei → layer-shell → X11）",
                chips,
                cx,
            ))
    }

    /// USB/IP is the compositor-free fallback (M1): injection at the
    /// kernel's USB stack via a loopback USB/IP virtual HID device. It
    /// is deliberately never auto-selected, so the card carries the
    /// receiver-side preparation an operator must do first.
    fn render_usbip_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.dtk_palette().clone();
        let muted = p.text_tips().to_hsla();
        let foreground = p.text().to_hsla();
        let warning = p.text_warning().to_hsla();
        let command = move |text: &'static str| {
            div()
                .text_size(px(12.))
                .text_color(foreground)
                .font_family(MONO_FONT)
                .child(text.to_string())
        };

        div()
            .id("backend-usbip-card")
            .test_support()
            .mt(px(4.))
            .child(
                Frame::new("usbip-card").padding(0.0).child(
                    v_flex()
                        .gap(px(4.))
                        .p(px(12.))
                        .child(
                            h_flex()
                                .items_center()
                                .gap(px(8.))
                                .child(div().text_size(px(14.)).child("USB/IP 注入（Linux）"))
                                .child(super::chip(
                                    "需要接收端配置",
                                    warning.opacity(0.15),
                                    warning,
                                )),
                        )
                        .child(
                            div().text_size(px(12.)).text_color(muted).child(
                                "内核级注入，不依赖合成器支持（libei portal 不可用时的兜底）。启用步骤：",
                            ),
                        )
                        .child(
                            div().text_size(px(12.)).text_color(muted).child(
                                "① 在被控的 Linux 机器上准备一次接收端（root，加载 vhci_hcd 并挂载虚拟 HID 设备）：",
                            ),
                        )
                        .child(command("sudo scripts/usbip-receiver-setup.sh attach"))
                        .child(
                            div().text_size(px(12.)).text_color(muted).child(
                                "② 在上方「输入仿真」选 USB/IP（或写 config.toml 的 emulation_backend；该后端从不自动选中）：",
                            ),
                        )
                        .child(command("emulation_backend = \"usbip\""))
                        .child(
                            div().text_size(px(12.)).text_color(muted).child(
                                "③ Windows 接收端需 usbip-win 系第三方驱动，属实验性。",
                            ),
                        ),
                ),
            )
    }

    fn render_peer_card(
        &self,
        fingerprint: &str,
        peer: &IncomingPeerConfig,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = cx.dtk_palette().clone();
        let muted = p.text_tips().to_hsla();
        let name = if peer.description.is_empty() {
            format!("设备 {}", super::short_fingerprint(fingerprint))
        } else {
            peer.description.clone()
        };
        let fp = fingerprint.to_string();
        let entity = cx.entity();

        Frame::new(SharedString::from(format!("peer-card-{fingerprint}")))
            .padding(0.0)
            .child(
                v_flex()
                    .gap(px(8.))
                    .p(px(12.))
                    .child(
                        h_flex()
                            .items_center()
                            .child(div().text_size(px(14.)).child(name))
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "settings-revoke-{fingerprint}"
                                    )))
                                    .test_support()
                                    .ml_auto()
                                    .child(
                                    PushButton::warning(
                                        SharedString::from(format!(
                                            "settings-revoke-{fingerprint}-button"
                                        )),
                                        "撤销信任",
                                    )
                                    .on_click(move |_, _, cx| {
                                        let fp = fp.clone();
                                        entity.update(cx, |this, cx| {
                                            this.modal = Some(ModalState::Confirm {
                                                title: "撤销信任？".into(),
                                                message:
                                                    "该设备将无法再向本机发送键鼠事件，直至重新授权。"
                                                        .into(),
                                                ok_text: "撤销信任".into(),
                                                danger: true,
                                                action: ConfirmAction::RevokeKey(fp),
                                            });
                                            cx.notify();
                                        });
                                    }),
                                ),
                            ),
                    )
                    .child(option_row(
                        "剪贴板接收",
                        "应用该设备发来的剪贴板文本",
                        self.render_clipboard_switch(fingerprint, peer),
                        muted,
                    ))
                    .child(option_row(
                        "自然滚动",
                        "反转该设备发来的滚轮方向",
                        self.render_natural_scroll_switch(fingerprint, peer),
                        muted,
                    ))
                    .child(option_row(
                        "指针灵敏度",
                        "该设备指针移动速度的倍率",
                        self.render_sensitivity_stepper(fingerprint, peer, cx),
                        muted,
                    )),
            )
    }
}

/// Label + hint on the left, the control on the right. Free-standing so
/// the log bar's settings section (`logbar.rs`) shares the row style.
pub(super) fn option_row(
    label: &str,
    hint: &str,
    control: impl IntoElement,
    muted: Hsla,
) -> impl IntoElement {
    h_flex()
        .items_center()
        .gap(px(12.))
        .child(
            v_flex()
                .flex_1()
                .min_w(px(0.))
                .child(div().text_size(px(14.)).child(label.to_string()))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(muted)
                        .child(hint.to_string()),
                ),
        )
        .child(control)
}

/// The debug-bar toggle. `on_change` carries no console access, so the
/// owning entity is captured and the flip goes through
/// `Console::set_debug_open`.
pub(super) fn log_switch(entity: Entity<Console>, checked: bool) -> SwitchButton {
    SwitchButton::new("settings-debug-log")
        .checked(checked)
        .on_change(move |checked: &bool, _, cx| {
            let checked = *checked;
            entity.update(cx, |this, cx| this.set_debug_open(checked, cx));
        })
}

impl Console {
    fn render_clipboard_switch(
        &self,
        fingerprint: &str,
        peer: &IncomingPeerConfig,
    ) -> impl IntoElement {
        let writer = self.writer.clone();
        let fp = fingerprint.to_string();
        div()
            .id(SharedString::from(format!("clip-{fingerprint}")))
            .test_support()
            .child(
                SwitchButton::new(SharedString::from(format!("clip-{fingerprint}-switch")))
                    .checked(peer.clipboard_receive)
                    .on_change(move |checked: &bool, _, _| {
                        if let Some(writer) = &writer {
                            writer.send(FrontendRequest::SetIncomingPeerClipboardReceive(
                                fp.clone(),
                                *checked,
                            ));
                        }
                    }),
            )
    }

    fn render_natural_scroll_switch(
        &self,
        fingerprint: &str,
        peer: &IncomingPeerConfig,
    ) -> impl IntoElement {
        let writer = self.writer.clone();
        let fp = fingerprint.to_string();
        div()
            .id(SharedString::from(format!("natural-{fingerprint}")))
            .test_support()
            .child(
                SwitchButton::new(SharedString::from(format!("natural-{fingerprint}-switch")))
                    .checked(peer.natural_scroll)
                    .on_change(move |checked: &bool, _, _| {
                        if let Some(writer) = &writer {
                            writer.send(FrontendRequest::SetIncomingPeerNaturalScroll(
                                fp.clone(),
                                *checked,
                            ));
                        }
                    }),
            )
    }

    /// − value + stepper, 0.1 per click, clamped to 0.1–3.0×. The next
    /// value is computed at render time so rapid clicks step past
    /// not-yet-arrived echoes instead of re-sending the same value.
    pub(super) fn render_sensitivity_stepper(
        &self,
        fingerprint: &str,
        peer: &IncomingPeerConfig,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = cx.dtk_palette().clone();
        let current = peer.mouse_sensitivity;
        let minus_next = step_sensitivity(current, -1);
        let plus_next = step_sensitivity(current, 1);
        let minus_fp = fingerprint.to_string();
        let plus_fp = fingerprint.to_string();
        let fg = p.text().to_hsla();

        h_flex()
            .items_center()
            .gap(px(4.))
            .child(
                div()
                    .id(SharedString::from(format!("sens-minus-{fingerprint}")))
                    .test_support()
                    .child(
                        IconButton::new(
                            SharedString::from(format!("sens-minus-{fingerprint}-button")),
                            DtkIcon::from_theme("list-remove").size(px(14.)).color(fg),
                        )
                        .on_click(cx.listener(
                            move |this, _: &ClickEvent, _, _| {
                                this.request(FrontendRequest::SetIncomingPeerSensitivity(
                                    minus_fp.clone(),
                                    minus_next,
                                ));
                            },
                        )),
                    ),
            )
            .child(
                div()
                    .w(px(52.))
                    .text_center()
                    .text_size(px(14.))
                    .child(format!("{current:.1}×")),
            )
            .child(
                div()
                    .id(SharedString::from(format!("sens-plus-{fingerprint}")))
                    .test_support()
                    .child(
                        IconButton::new(
                            SharedString::from(format!("sens-plus-{fingerprint}-button")),
                            DtkIcon::from_theme("list-add").size(px(14.)).color(fg),
                        )
                        .on_click(cx.listener(
                            move |this, _: &ClickEvent, _, _| {
                                this.request(FrontendRequest::SetIncomingPeerSensitivity(
                                    plus_fp.clone(),
                                    plus_next,
                                ));
                            },
                        )),
                    ),
            )
    }
}

/// Step a sensitivity by `tenths` tenths, clamped to the daemon-meaning
/// range 0.1–3.0×. Computed in the integer tenths domain so repeated
/// ±0.1 steps don't accumulate binary-fraction drift.
fn step_sensitivity(value: f64, tenths: i32) -> f64 {
    let current_tenths = (value * 10.0).round() as i32;
    (current_tenths + tenths).clamp(1, 30) as f64 / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitivity_steps_in_tenths() {
        assert_eq!(step_sensitivity(1.0, 1), 1.1);
        assert_eq!(step_sensitivity(1.0, -1), 0.9);
        assert_eq!(step_sensitivity(1.0, 12), 2.2);
        assert_eq!(step_sensitivity(1.0, -5), 0.5);
    }

    #[test]
    fn sensitivity_clamps_to_daemon_range() {
        assert_eq!(step_sensitivity(3.0, 1), 3.0);
        assert_eq!(step_sensitivity(0.1, -1), 0.1);
        assert_eq!(step_sensitivity(0.0, 1), 0.1);
        assert_eq!(step_sensitivity(9.9, -1), 3.0);
    }

    #[test]
    fn sensitivity_rounds_odd_input_before_stepping() {
        // A value typed into config.toml as 1.15 snaps to the tenths
        // grid first: `round` is half-away-from-zero, so it rounds up
        // to 1.2's neighbor 1.3 after the step, not to 1.25 + 0.1.
        assert_eq!(step_sensitivity(1.15, 1), 1.3);
    }
}
