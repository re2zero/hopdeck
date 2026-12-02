//! Device detail panel: summary view, edit form and the actions that
//! talk to the daemon (connect / remove / config updates).
//!
//! Presentation is DTK: `Frame` cards, `PushButton`/`SuggestButton`,
//! `IconButton`, `SwitchButton`, `ButtonBox` segments and `line_edit`
//! inputs. The daemon-facing behavior is unchanged.

use dtk_gpui::icons::DtkIcon;
use dtk_gpui::theme::{ActiveDtkTheme, Palette};
use dtk_gpui::widgets::{ButtonBox, ButtonBoxButton, Frame, PushButton, SwitchButton, line_edit};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AppContext, ClickEvent, Context, Div, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, TestSupportExt, Window,
    component::{h_flex, input::InputState, v_flex},
    div, img, px,
};
use hopdeck_ipc::{
    ClientHandle, ConnectMode, CrossingModifier, FrontendRequest, IncomingPeerConfig, Position,
    RemoteHostState, TransportMode,
};
use std::net::IpAddr;

use super::{
    ConfirmAction, Console, DeviceEntry, EditDraft, MONO_FONT, ModalState, ToastKind,
    position_label,
};

impl Console {
    pub(super) fn render_detail(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // `detail_scroll` is reset by `Console::render` whenever the
        // selection or the view mode changes, so a fresh device (or the
        // editor) starts at the top instead of inheriting the previous
        // content's scroll position.
        div()
            .id("device-detail")
            .test_support()
            .flex_1()
            .min_h_0()
            .flex_col()
            .items_stretch()
            // Hide horizontal overflow, then opt into vertical
            // scrolling: `overflow_y_scroll` leaves x untouched.
            .overflow_hidden()
            .overflow_y_scroll()
            .track_scroll(&self.detail_scroll)
            .child(match self.selected_entry() {
                Some(entry) if self.editing(entry.handle) => {
                    self.render_edit_form(entry, cx).into_any_element()
                }
                Some(entry) => self.render_device_detail(entry, cx).into_any_element(),
                None => self.render_detail_placeholder(cx).into_any_element(),
            })
    }

    pub(super) fn editing(&self, handle: ClientHandle) -> bool {
        self.edit.as_ref().is_some_and(|edit| edit.handle == handle)
    }

    fn render_detail_placeholder(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.dtk_palette();
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap(px(12.))
            .text_color(p.text_tips().to_hsla())
            .child(
                DtkIcon::from_theme("computer")
                    .size(px(48.))
                    .color(p.text_tips().to_hsla()),
            )
            .child(div().text_size(px(15.)).child("选择左侧设备查看详情"))
            .child(
                div()
                    .max_w(px(320.))
                    .text_size(px(12.))
                    .text_center()
                    .child("对方不在这个网络？在搜索框输入对方 IP 回车即可直接发起连接。"),
            )
    }

    fn render_device_detail(
        &self,
        entry: &DeviceEntry,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = cx.dtk_palette().clone();
        let muted = p.text_tips().to_hsla();
        let name = entry.name();
        let addr = entry.addr_label();

        v_flex()
            .p(px(20.))
            .gap(px(12.))
            .child(
                h_flex()
                    .items_center()
                    .gap(px(12.))
                    .child(self.render_device_icon(cx))
                    .child(
                        v_flex()
                            .min_w(px(0.))
                            .gap(px(2.))
                            .child(div().text_size(px(20.)).child(name))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(muted)
                                    .truncate()
                                    .child(format!("{addr} · {}", entry.connect_mode_label())),
                            ),
                    )
                    .child(
                        h_flex()
                            .ml_auto()
                            .gap(px(6.))
                            .child({
                                let (label, tone) = self.status_chip(entry, cx);
                                super::chip(label, tone.opacity(0.15), tone)
                            })
                            .child(super::chip(
                                entry.connect_mode_label(),
                                p.item_background().to_hsla(),
                                p.text().to_hsla(),
                            ))
                            .when_some(entry.state.transport, |row, kind| {
                                row.child(super::chip(
                                    super::transport_live_label(kind),
                                    p.highlight().to_hsla().opacity(0.15),
                                    p.highlight().to_hsla(),
                                ))
                            })
                            .child(self.render_cloud_badge(cx)),
                    ),
            )
            .children(self.render_remote_state_banner(entry, cx))
            .child(self.render_kv_section("概览", cx))
            .child(self.render_overview_grid(entry, cx))
            .child(self.render_kv_section("安全", cx))
            .child(self.render_trust_section(entry, cx))
            .child(self.render_share_section(entry, cx))
            .child(self.render_video_section(entry, cx))
            .child(self.render_device_actions(entry, cx))
    }

    /// The cloud remote-view reservation (design v2.2's dashed 云
    /// badge): purely a placeholder until the cloud milestone lands.
    fn render_cloud_badge(&self, cx: &mut Context<Self>) -> Div {
        let p = cx.dtk_palette();
        h_flex()
            .h(px(20.))
            .px(px(8.))
            .items_center()
            .gap(px(4.))
            .rounded(px(10.))
            .border_1()
            .border_dashed()
            .border_color(super::fg_overlay(p, 0.18).to_hsla())
            .text_size(px(12.))
            .text_color(p.text_tips().to_hsla())
            .child(
                DtkIcon::from_theme("cloud-upload")
                    .size(px(12.))
                    .color(p.text_tips().to_hsla()),
            )
            .child("云")
    }

    /// Lock-recovery guidance (P1.4): when the controlled peer's
    /// desktop is locked — or its session dropped while it was — show
    /// a warning banner instead of implying keystrokes reach the
    /// desktop. `Unlocked` renders nothing: it is the normal case.
    fn render_remote_state_banner(
        &self,
        entry: &DeviceEntry,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let fingerprint = entry.state.peer_fingerprint.as_deref()?;
        let state = *self.remote_hosts.get(fingerprint)?;
        let (title, body) = match state {
            RemoteHostState::Locked => (
                "远端屏幕已锁定",
                "键盘输入不会到达对方桌面，解锁前请勿输入密码或其他敏感内容。",
            ),
            // A drop mid-lock is a local connection fact, not peer
            // confirmation — present it as unknown, never as safe.
            RemoteHostState::Unavailable => (
                "远端连接已断开",
                "此前的锁定状态已过期；重连前请勿假定可以安全输入。",
            ),
            RemoteHostState::Unlocked => return None,
        };
        let p = cx.dtk_palette().clone();
        let warning = p.text_warning().to_hsla();
        Some(
            v_flex()
                .id("remote-state-banner")
                .test_support()
                .rounded(px(8.))
                .border_1()
                .border_color(warning.opacity(0.5))
                .overflow_hidden()
                .child(
                    h_flex()
                        .items_center()
                        .gap(px(8.))
                        .px(px(12.))
                        .py(px(8.))
                        .bg(warning.opacity(0.10))
                        .text_color(warning)
                        .child(
                            DtkIcon::from_theme("dialog-warning")
                                .size(px(16.))
                                .color(warning),
                        )
                        .child(div().text_size(px(14.)).child(title)),
                )
                .child(
                    div()
                        .px(px(12.))
                        .py(px(8.))
                        .text_size(px(12.))
                        .text_color(p.text_tips().to_hsla())
                        .child(body),
                ),
        )
    }

    /// Overview strip (design v2.2's `.mh-kv`): a bordered card cut
    /// into five labeled cells by 1px dividers.
    fn render_overview_grid(&self, entry: &DeviceEntry, cx: &mut Context<Self>) -> Div {
        let p = cx.dtk_palette().clone();
        let muted = p.text_tips().to_hsla();
        let line = super::fg_overlay(&p, 0.1).to_hsla();
        let cells = [
            ("共享位置", entry.position_label().into()),
            ("往返延迟", latency_label(&entry.state)),
            // Live transport when a session is up, else the preference.
            ("传输", super::transport_label(&entry.config, &entry.state)),
            ("对端版本", peer_version(&entry.state)),
            ("来源", SharedString::from("局域网")),
        ];
        div().mt(px(4.)).child(
            Frame::new("overview-grid").padding(0.0).child(
                h_flex().children(
                    cells
                        .into_iter()
                        .enumerate()
                        .map(|(index, (label, value))| {
                            v_flex()
                                .flex_1()
                                .min_w(px(0.))
                                .gap(px(2.))
                                .px(px(12.))
                                .py(px(10.))
                                .when(index > 0, |cell| cell.border_l_1().border_color(line))
                                .child(div().text_size(px(12.)).text_color(muted).child(label))
                                .child(div().text_size(px(14.)).truncate().child(value))
                        }),
                ),
            ),
        )
    }

    /// Design v2.2's 共享选项 card trio. The daemon's semantics (D22①)
    /// split the gates by direction: the send-side clipboard gate is
    /// per-client, while natural scroll and sensitivity apply to what
    /// this machine *receives* from the peer (keyed on its certificate
    /// fingerprint). Shown for a trusted online device, as in the mock.
    fn render_share_section(&self, entry: &DeviceEntry, cx: &mut Context<Self>) -> Div {
        let trusted = self
            .entry_trust(entry)
            .map(|(fp, peer)| (fp.to_string(), peer.clone()));
        let shareable = entry.online() && trusted.is_some();
        let handle = entry.handle;

        div().when(shareable, |this| {
            let Some((fingerprint, peer)) = trusted else {
                return this;
            };
            let p = cx.dtk_palette().clone();
            let entity = cx.entity();

            let clip_switch = {
                let writer = self.writer.clone();
                let name = entry.name();
                let entity = entity.clone();
                SwitchButton::new(SharedString::from(format!("clip-send-{handle}")))
                    .checked(entry.config.clipboard_send)
                    .on_change(move |checked: &bool, _, cx| {
                        if let Some(writer) = &writer {
                            writer.send(FrontendRequest::SetClientClipboardSend(handle, *checked));
                        }
                        let name = name.clone();
                        let checked = *checked;
                        entity.update(cx, |this, cx| {
                            this.journal(
                                super::logbar::LogLevel::Info,
                                format!(
                                    "剪贴板发送「{name}」→ {}",
                                    if checked { "开" } else { "关" }
                                ),
                            );
                            cx.notify();
                        });
                    })
            };

            let natural_switch = {
                let writer = self.writer.clone();
                let fp = fingerprint.clone();
                SwitchButton::new(SharedString::from(format!("detail-natural-{handle}")))
                    .checked(peer.natural_scroll)
                    .on_change(move |checked: &bool, _, _| {
                        if let Some(writer) = &writer {
                            writer.send(FrontendRequest::SetIncomingPeerNaturalScroll(
                                fp.clone(),
                                *checked,
                            ));
                        }
                    })
            };

            this.child(
                v_flex()
                    .mt(px(4.))
                    .child(self.render_kv_section("共享选项", cx))
                    .child(
                        h_flex()
                            .mt(px(4.))
                            .gap(px(8.))
                            .child(self.render_option_card(
                                "edit-paste",
                                "剪贴板共享",
                                "本机剪贴板同步给该设备（对方也需开启接收）",
                                clip_switch,
                                &p,
                            ))
                            .child(self.render_option_card(
                                "input-keyboard",
                                "自然滚动",
                                "该设备发来的滚轮方向反转",
                                natural_switch,
                                &p,
                            ))
                            .child(self.render_option_card(
                                "preferences-system",
                                "指针灵敏度",
                                "该设备指针移动速度倍率",
                                self.render_sensitivity_stepper(&fingerprint, &peer, cx),
                                &p,
                            )),
                    ),
            )
        })
    }

    /// One 共享选项 card (design's `.mh-optcard`): icon + title, a
    /// hint line, then the control row pinned to the bottom.
    fn render_option_card(
        &self,
        icon: &str,
        title: &str,
        hint: &str,
        control: impl IntoElement,
        p: &Palette,
    ) -> impl IntoElement {
        let muted = p.text_tips().to_hsla();
        let title = title.to_string();
        let hint = hint.to_string();
        Frame::new(SharedString::from(format!("option-card-{title}")))
            .padding(0.0)
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(150.))
                    .gap(px(6.))
                    .p(px(12.))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(8.))
                            .text_size(px(14.))
                            .child(DtkIcon::from_theme(icon).size(px(16.)).color(muted))
                            .child(title),
                    )
                    .child(div().text_size(px(12.)).text_color(muted).child(hint))
                    .child(
                        h_flex()
                            .mt(px(4.))
                            .items_center()
                            .justify_end()
                            .child(control),
                    ),
            )
    }

    /// Screen-view section (M3a increment ④): the picture toggle for the
    /// device whose video offer is on file plus, while viewing, the live
    /// frame surface fed by the daemon's local video feed socket. The
    /// daemon owns the state — this switch mirrors `VideoState.viewing`
    /// exactly like the clipboard row mirrors its config.
    fn render_video_section(&self, entry: &DeviceEntry, cx: &mut Context<Self>) -> Div {
        let p = cx.dtk_palette().clone();
        let muted = p.text_tips().to_hsla();
        let handle = entry.handle;
        let name = entry.name();
        let is_offer = self.video.state.handle == Some(handle);
        let viewing = self.video.state.viewing && is_offer;

        let (hint, control) = if is_offer {
            let writer = self.writer.clone();
            let entity = cx.entity();
            (
                if viewing {
                    "正在查看该设备的共享画面"
                } else {
                    "拉起该设备共享的画面（对方停止共享或离线即断开）"
                },
                SwitchButton::new(SharedString::from(format!("video-view-{handle}")))
                    .checked(viewing)
                    .on_change(move |checked: &bool, _, cx| {
                        if let Some(writer) = &writer {
                            writer.send(FrontendRequest::SetVideoView(handle, *checked));
                        }
                        let name = name.clone();
                        let checked = *checked;
                        entity.update(cx, |this, cx| {
                            this.journal(
                                super::logbar::LogLevel::Info,
                                format!(
                                    "远程查看「{name}」→ {}",
                                    if checked { "开" } else { "关" }
                                ),
                            );
                            cx.notify();
                        });
                    })
                    .into_any_element(),
            )
        } else {
            (
                "该设备未提供画面共享（需对方开启 [video]）",
                SwitchButton::new(SharedString::from(format!("video-view-{handle}")))
                    .checked(false)
                    .disabled(true)
                    .into_any_element(),
            )
        };

        let mut section = v_flex()
            .mt(px(4.))
            .child(self.render_kv_section("画面", cx))
            .child(
                Frame::new("video-offer-card").padding(0.0).child(
                    div()
                        .px(px(12.))
                        .py(px(8.))
                        .child(super::settings::option_row(
                            "远程查看",
                            hint,
                            control,
                            muted,
                        )),
                ),
            );
        if viewing {
            section = section.child(self.render_video_surface(cx));
        }
        div().child(section)
    }

    /// The live picture surface: newest decoded frame from the local
    /// feed, letterboxed into a fixed-height panel (gpui's `img` with
    /// Contain fit scales it; the render-period naturally drops frames
    /// when the UI is slower than the stream).
    fn render_video_surface(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.dtk_palette().clone();
        let muted = p.text_tips().to_hsla();
        let state = &self.video.state;
        let stats = format!(
            "{}×{} · {} 帧",
            state.width, state.height, self.video.frames
        );
        let surface = h_flex()
            .h(px(256.))
            .w_full()
            .rounded(px(8.))
            .border_1()
            .border_color(super::fg_overlay(&p, 0.12).to_hsla())
            .overflow_hidden()
            .justify_center()
            .bg(gpui_kit::black())
            .child(match self.video.latest_image() {
                // `Img` injects the frame's aspect ratio into its layout
                // style, and that ratio overrides a width+height pair
                // (observed in the increment ④ smoke: a `w_full` + `h_64`
                // image rendered at natural height and got clipped). Fix
                // the height alone — the width derives from the ratio —
                // and let this row center it over the black backdrop.
                Some(image) => img(image).h(px(256.)).flex_shrink_0().into_any_element(),
                None => h_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .text_size(px(14.))
                    .text_color(muted)
                    .child("等待画面…")
                    .into_any_element(),
            });
        v_flex()
            .gap(px(4.))
            .child(surface)
            .child(div().text_size(px(12.)).text_color(muted).child(stats))
    }

    /// The peer's authorized record, when its fingerprint is known and
    /// trusted. Backs the share cards and the trust row.
    fn entry_trust<'a>(
        &'a self,
        entry: &'a DeviceEntry,
    ) -> Option<(&'a str, &'a IncomingPeerConfig)> {
        entry
            .state
            .peer_fingerprint
            .as_deref()
            .and_then(|fp| self.authorized.get(fp).map(|peer| (fp, peer)))
    }

    /// Design v2.2's 安全 section: while the device waits at the local
    /// authorization gate it gets the inline auth card (accept/decline
    /// with the fingerprint to compare); otherwise the trust row card
    /// (trusted + guarded revoke, or the not-yet-trusted hint).
    fn render_trust_section(&self, entry: &DeviceEntry, cx: &mut Context<Self>) -> Div {
        div().child(match self.pending_entry_fingerprint(entry) {
            Some(fingerprint) => self
                .render_pending_auth_card(entry, fingerprint, cx)
                .into_any_element(),
            None => self.render_trust_row(entry, cx).into_any_element(),
        })
    }

    /// The fingerprint waiting at the gate for THIS device, if any.
    fn pending_entry_fingerprint(&self, entry: &DeviceEntry) -> Option<String> {
        entry
            .state
            .peer_fingerprint
            .as_deref()
            .filter(|fp| self.awaiting_auth.contains_key(*fp))
            .map(str::to_string)
    }

    fn render_pending_auth_card(
        &self,
        entry: &DeviceEntry,
        fingerprint: String,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = cx.dtk_palette().clone();
        let muted = p.text_tips().to_hsla();
        let warning = p.text_warning().to_hsla();
        let name = entry.name();
        let handle = entry.handle;
        let writer = self.writer.clone();
        let decline_fp = fingerprint.clone();
        let decline_name = name.clone();
        let accept_name = name.clone();

        v_flex()
            .mt(px(4.))
            .gap(px(0.))
            .rounded(px(8.))
            .border_1()
            .border_color(warning.opacity(0.5))
            .overflow_hidden()
            .child(
                h_flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(12.))
                    .py(px(8.))
                    .bg(warning.opacity(0.10))
                    .text_color(warning)
                    .child(
                        DtkIcon::from_theme("dialog-warning")
                            .size(px(16.))
                            .color(warning),
                    )
                    .child(div().text_size(px(14.)).child(format!("{name} 请求连接到本机"))),
            )
            .child(
                v_flex()
                    .gap(px(8.))
                    .p(px(12.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(muted)
                            .child("首次连接需要确认一次，确认后自动信任，不再重复询问。请核对对方屏幕上显示的指纹与本机一致："),
                    )
                    .child(
                        div()
                            .px(px(12.))
                            .py(px(8.))
                            .rounded(px(6.))
                            .bg(p.item_background().to_hsla())
                            .text_size(px(12.))
                            .font_family(MONO_FONT)
                            .child(fingerprint.clone()),
                    )
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .child(
                                PushButton::suggest(
                                    SharedString::from(format!("auth-accept-{handle}")),
                                    "接受并信任",
                                )
                                .on_click(move |_, _, _| {
                                    if let Some(writer) = &writer {
                                        writer.send(FrontendRequest::AuthorizeKey(
                                            accept_name.to_string(),
                                            fingerprint.clone(),
                                        ));
                                    }
                                }),
                            )
                            .child(
                                PushButton::new(
                                    SharedString::from(format!("auth-decline-{handle}")),
                                    "拒绝",
                                )
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.awaiting_auth.remove(&decline_fp);
                                    this.journal(
                                        super::logbar::LogLevel::Warn,
                                        format!("已拒绝「{decline_name}」的连接请求，并断开其现有连接"),
                                    );
                                    this.request(FrontendRequest::RejectConnection(
                                        decline_fp.clone(),
                                    ));
                                    cx.notify();
                                })),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(muted)
                            .child("若你启用了访问密码（config.toml 的 access_password），对方在自己那端输入密码即可直接通过，无需逐台确认。"),
                    ),
            )
    }

    fn render_trust_row(&self, entry: &DeviceEntry, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.dtk_palette().clone();
        let muted = p.text_tips().to_hsla();
        let trusted = self.entry_trust(entry);
        let handle = entry.handle;
        let tone = if trusted.is_some() {
            super::success_color(cx)
        } else {
            p.text_warning().to_hsla()
        };

        Frame::new("trust-row").padding(0.0).child(
            h_flex()
                .items_center()
                .gap(px(10.))
                .px(px(12.))
                .py(px(8.))
                .child(
                    DtkIcon::from_theme(if trusted.is_some() {
                        "dialog-ok"
                    } else {
                        "dialog-warning"
                    })
                    .size(px(18.))
                    .color(tone),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w(px(0.))
                        .child(div().text_size(px(14.)).child(if trusted.is_some() {
                            "已信任"
                        } else {
                            "未信任"
                        }))
                        .child(div().text_size(px(12.)).text_color(muted).truncate().child(
                            match trusted {
                                Some((fp, peer)) => match &peer.description {
                                    desc if desc.is_empty() => SharedString::from(format!(
                                        "首次连接时已核对指纹 · {}",
                                        super::short_fingerprint(fp)
                                    )),
                                    desc => SharedString::from(format!(
                                        "首次连接时已核对指纹 · {} · 备注 {desc}",
                                        super::short_fingerprint(fp)
                                    )),
                                },
                                None => "下次连接时需要确认或输入访问密码".into(),
                            },
                        )),
                )
                .when(trusted.is_some(), |row| {
                    row.child(
                        PushButton::warning(
                            SharedString::from(format!("revoke-trust-{handle}")),
                            "撤销信任",
                        )
                        .on_click(cx.listener(
                            move |this, _: &ClickEvent, _, cx| {
                                let Some(fp) = this.entry_trust_by_handle(handle) else {
                                    return;
                                };
                                this.confirm_revoke(fp, cx);
                            },
                        )),
                    )
                }),
        )
    }

    fn entry_trust_by_handle(&self, handle: ClientHandle) -> Option<String> {
        self.entry(handle)
            .and_then(|entry| self.entry_trust(entry).map(|(fp, _)| fp.to_string()))
    }

    fn render_device_icon(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.dtk_palette().clone();
        h_flex()
            .size(px(48.))
            .flex_shrink_0()
            .rounded(px(10.))
            .bg(p.obvious_background().to_hsla())
            .items_center()
            .justify_center()
            .child(
                DtkIcon::from_theme("computer")
                    .size(px(28.))
                    .color(p.text().to_hsla()),
            )
    }

    pub(super) fn render_kv_section(
        &self,
        title: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .mt(px(6.))
            .text_size(px(12.))
            .text_color(cx.dtk_palette().text_tips().to_hsla())
            .child(title.to_string())
    }

    pub(super) fn render_kv(
        &self,
        label: &str,
        value: SharedString,
        label_color: gpui_kit::Hsla,
    ) -> impl IntoElement {
        h_flex()
            .gap(px(12.))
            .text_size(px(14.))
            .child(
                div()
                    .w(px(72.))
                    .flex_shrink_0()
                    .text_color(label_color)
                    .child(label.to_string()),
            )
            .child(value)
    }

    fn render_device_actions(
        &self,
        entry: &DeviceEntry,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let online = entry.online();

        let mut row = h_flex().flex_wrap().gap(px(8.)).mt(px(8.));
        if online {
            row = row.child(PushButton::new("disconnect-device", "断开连接").on_click(
                cx.listener(|this, _: &ClickEvent, _, _cx| {
                    let Some(entry) = this.selected_entry() else {
                        return;
                    };
                    this.journal(
                        super::logbar::LogLevel::Info,
                        format!(
                            "断开「{}」的所有会话；重新激活或连接前不再自动重拨",
                            entry.name()
                        ),
                    );
                    this.request(FrontendRequest::Disconnect(entry.handle));
                }),
            ));
            row = row.child(self.render_edit_button(cx, true));
        } else {
            row = row.child(
                PushButton::suggest("connect-device", "连接").on_click(cx.listener(
                    |this, _: &ClickEvent, _, cx| {
                        this.connect_selected(cx);
                    },
                )),
            );
            row = row.child(self.render_edit_button(cx, false));
        }
        row = row.child(
            PushButton::warning("remove-device", "移除设备").on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    let Some(entry) = this.selected_entry() else {
                        return;
                    };
                    this.confirm_remove(entry.handle, cx);
                },
            )),
        );
        row.child(PushButton::new("remote-view", "远程查看（云）").disabled(true))
    }

    /// Online the edit action is the primary step (design v2.2); while
    /// a device is offline, connect takes the spotlight instead.
    fn render_edit_button(&self, cx: &mut Context<Self>, primary: bool) -> impl IntoElement {
        let button = if primary {
            PushButton::suggest("edit-device", "修改配置")
        } else {
            PushButton::new("edit-device", "修改配置")
        };
        button.on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
            this.start_edit(window, cx);
        }))
    }

    // ── edit form ────────────────────────────────────────────────────

    fn render_edit_form(&self, entry: &DeviceEntry, cx: &mut Context<Self>) -> impl IntoElement {
        let edit = self
            .edit
            .as_ref()
            .expect("render_edit_form without an edit draft");
        let muted = cx.dtk_palette().text_tips().to_hsla();

        v_flex()
            .p(px(20.))
            .gap(px(8.))
            .child(
                h_flex()
                    .items_center()
                    .gap(px(12.))
                    .child(self.render_device_icon(cx))
                    .child(
                        v_flex()
                            .min_w(px(0.))
                            .child(
                                div()
                                    .text_size(px(20.))
                                    .child(format!("修改配置 · {}", edit.device_name)),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(muted)
                                    .child("更改会立即重连该设备"),
                            ),
                    ),
            )
            .child(self.render_kv_section("基本", cx))
            .child(self.render_edit_card(
                "设备名称",
                "留空则自动命名",
                line_edit(&edit.hostname, cx).w(px(320.)),
                cx,
            ))
            .child(self.render_edit_card(
                "地址",
                "IP 地址，多个用逗号分隔",
                line_edit(&edit.ips, cx).w(px(320.)),
                cx,
            ))
            .child(self.render_edit_card(
                "端口",
                "UDP 端口",
                line_edit(&edit.port, cx).w(px(120.)),
                cx,
            ))
            .child(self.render_edit_card(
                "屏幕位置",
                "共享屏在本机的方位",
                self.render_position_chips(edit, cx),
                cx,
            ))
            .child(self.render_edit_card(
                "连接方式",
                "对端在 NAT 内不可直连时选反向外呼",
                self.render_connect_mode_chips(edit, cx),
                cx,
            ))
            .child(self.render_edit_card(
                "传输",
                "自动先走 UDP，连不上再回退 TCP；仅 UDP 可关闭回退",
                self.render_transport_chips(edit, cx),
                cx,
            ))
            .child(self.render_kv_section("输入映射", cx))
            .child(self.render_send_option_rows(edit, cx))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap(px(8.))
                    .mt(px(8.))
                    .items_center()
                    .child(
                        PushButton::suggest("save-edit", "保存").on_click(cx.listener(
                            |this, _: &ClickEvent, window, cx| {
                                this.save_edit(window, cx);
                            },
                        )),
                    )
                    .child(PushButton::new("cancel-edit", "取消").on_click(cx.listener(
                        |this, _: &ClickEvent, _, cx| {
                            this.edit = None;
                            cx.notify();
                        },
                    )))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(cx.dtk_palette().text_tips().to_hsla())
                            .child(format!("当前地址 {}", entry.addr_label())),
                    ),
            )
    }

    /// 编辑表单的行卡（与共享选项三卡同语言）：左侧标签+说明、右侧
    /// 控件，让每行右缘对齐同一张边框，避免裸 label 行的参差感。
    /// The settings panes reuse the same card for their own rows.
    pub(super) fn render_edit_card(
        &self,
        label: &str,
        hint: &str,
        control: impl IntoElement,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let muted = cx.dtk_palette().text_tips().to_hsla();
        Frame::new(SharedString::from(format!("form-card-{label}")))
            .padding(0.0)
            .child(
                h_flex()
                    .items_center()
                    .gap(px(12.))
                    .px(px(12.))
                    .py(px(8.))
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
                    .child(control),
            )
    }

    fn render_position_chips(&self, edit: &EditDraft, cx: &mut Context<Self>) -> impl IntoElement {
        let positions = [
            ("edit-pos-left", Position::Left),
            ("edit-pos-right", Position::Right),
            ("edit-pos-top", Position::Top),
            ("edit-pos-bottom", Position::Bottom),
            ("edit-pos-topleft", Position::TopLeft),
            ("edit-pos-topright", Position::TopRight),
            ("edit-pos-bottomleft", Position::BottomLeft),
            ("edit-pos-bottomright", Position::BottomRight),
        ];
        let mut row = h_flex().flex_wrap().items_center().gap(px(6.));
        for (id, pos) in positions {
            let selected = edit.pos == pos;
            let button = if selected {
                PushButton::suggest(id, position_label(pos))
            } else {
                PushButton::new(id, position_label(pos))
            };
            row = row.child(
                button.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    if let Some(edit) = this.edit.as_mut() {
                        edit.pos = pos;
                    }
                    cx.notify();
                })),
            );
        }
        row
    }

    fn render_connect_mode_chips(
        &self,
        edit: &EditDraft,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let modes = [ConnectMode::Direct, ConnectMode::Reverse];
        let selected = modes
            .iter()
            .position(|mode| *mode == edit.connect_mode)
            .unwrap_or(0);
        let entity = cx.entity();
        ButtonBox::new(
            "edit-connect-mode",
            vec![
                ButtonBoxButton::with_label("direct", "直连"),
                ButtonBoxButton::with_label("reverse", "反向外呼"),
            ],
        )
        .selected(selected)
        .on_change(move |index, _, cx| {
            let mode = modes[(*index).min(modes.len() - 1)];
            entity.update(cx, |this, cx| {
                if let Some(edit) = this.edit.as_mut() {
                    edit.connect_mode = mode;
                }
                cx.notify();
            });
        })
    }

    fn render_transport_chips(&self, edit: &EditDraft, cx: &mut Context<Self>) -> impl IntoElement {
        let modes = [TransportMode::Auto, TransportMode::Udp, TransportMode::Tcp];
        let selected = modes
            .iter()
            .position(|mode| *mode == edit.transport)
            .unwrap_or(0);
        let entity = cx.entity();
        ButtonBox::new(
            "edit-transport",
            vec![
                ButtonBoxButton::with_label("auto", "自动"),
                ButtonBoxButton::with_label("udp", "仅 UDP"),
                ButtonBoxButton::with_label("tcp", "仅 TCP"),
            ],
        )
        .selected(selected)
        .on_change(move |index, _, cx| {
            let mode = modes[(*index).min(modes.len() - 1)];
            entity.update(cx, |this, cx| {
                if let Some(edit) = this.edit.as_mut() {
                    edit.transport = mode;
                }
                cx.notify();
            });
        })
    }

    /// 输入映射 rows: send-side key-mapping options (the remaining D8-era
    /// fields). Draft state like the chips above — applying on 保存 goes
    /// through the daemon's live `SetClient*` handlers, so no reconnect
    /// is needed for these.
    fn render_send_option_rows(
        &self,
        edit: &EditDraft,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let entity = cx.entity();

        let cmd_switch = {
            let entity = entity.clone();
            SwitchButton::new("edit-command-as-ctrl")
                .checked(edit.command_as_ctrl)
                .on_change(move |checked: &bool, _, cx| {
                    let checked = *checked;
                    entity.update(cx, |this, cx| {
                        if let Some(edit) = this.edit.as_mut() {
                            edit.command_as_ctrl = checked;
                        }
                        cx.notify();
                    });
                })
        };
        let require_switch = {
            let entity = entity.clone();
            SwitchButton::new("edit-require-crossing")
                .checked(edit.require_crossing_modifier)
                .on_change(move |checked: &bool, _, cx| {
                    let checked = *checked;
                    entity.update(cx, |this, cx| {
                        if let Some(edit) = this.edit.as_mut() {
                            edit.require_crossing_modifier = checked;
                        }
                        cx.notify();
                    });
                })
        };

        // The crossing-modifier chips belong to the same option, so they
        // live inside that card instead of a separate bare row.
        let mut crossing_card = self
            .render_edit_card(
                "跨越需按修饰键",
                "开启后指针须按住所选修饰键才能进入该设备（默认靠边即切）",
                require_switch,
                cx,
            )
            .into_any_element();
        if edit.require_crossing_modifier {
            let modifiers = [
                ("edit-crossing-ctrl", CrossingModifier::Control, "Ctrl"),
                ("edit-crossing-alt", CrossingModifier::Alt, "Alt"),
                ("edit-crossing-shift", CrossingModifier::Shift, "Shift"),
                ("edit-crossing-super", CrossingModifier::Super, "Super"),
            ];
            let mut row = h_flex().flex_wrap().items_center().gap(px(6.));
            for (id, modifier, label) in modifiers {
                let selected = edit.crossing_modifier == modifier;
                let button = if selected {
                    PushButton::suggest(id, label)
                } else {
                    PushButton::new(id, label)
                };
                row = row.child(button.on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        if let Some(edit) = this.edit.as_mut() {
                            edit.crossing_modifier = modifier;
                        }
                        cx.notify();
                    },
                )));
            }
            crossing_card = div()
                .child(crossing_card)
                .child(div().mt(px(6.)).child(row))
                .into_any_element();
        }

        v_flex()
            .gap(px(8.))
            .child(self.render_edit_card(
                "Command→Ctrl",
                "仅 macOS 发送端：对端收到的 Command 键改按 Control 注入",
                cmd_switch,
                cx,
            ))
            .child(crossing_card)
    }

    // ── actions ──────────────────────────────────────────────────────

    fn start_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.selected_entry() else {
            return;
        };
        let config = entry.config.clone();
        let device_name = entry.name();

        let hostname = cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder("留空则自动命名");
            state.set_value(config.hostname.clone().unwrap_or_default(), window, cx);
            state
        });
        let ips = cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder("IP 地址，多个用逗号分隔");
            state.set_value(
                config
                    .fix_ips
                    .iter()
                    .map(|ip| ip.to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
                window,
                cx,
            );
            state
        });
        let port = cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder("端口");
            state.set_value(config.port.to_string(), window, cx);
            state
        });

        self.edit = Some(EditDraft {
            handle: entry.handle,
            device_name,
            hostname,
            ips,
            port,
            pos: config.pos,
            connect_mode: config.connect_mode,
            transport: config.transport,
            command_as_ctrl: config.command_as_ctrl,
            require_crossing_modifier: config.require_crossing_modifier,
            crossing_modifier: config.crossing_modifier,
        });
        cx.notify();
    }

    /// Validate the draft and push the changed fields to the daemon as
    /// individual update requests (the daemon resets the DTLS session
    /// for the fields that need it).
    fn save_edit(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let Some(edit) = self.edit.as_ref() else {
            return;
        };
        let handle = edit.handle;
        let hostname_text = edit.hostname.read(cx).value().trim().to_string();
        let ips_text = edit.ips.read(cx).value().trim().to_string();
        let port_text = edit.port.read(cx).value().trim().to_string();

        let port = match port_text.parse::<u16>() {
            Ok(port) if port > 0 => port,
            _ => {
                self.toast(ToastKind::Error, "端口无效：请输入 1–65535", cx);
                return;
            }
        };
        let parsed: Result<Vec<IpAddr>, _> = if ips_text.is_empty() {
            Ok(Vec::new())
        } else {
            ips_text
                .split([',', ';', ' '])
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(|part| part.parse::<IpAddr>())
                .collect()
        };
        let Ok(ips) = parsed else {
            self.toast(
                ToastKind::Error,
                "地址无效：请输入合法 IP，多个用逗号分隔",
                cx,
            );
            return;
        };

        let Some(entry) = self.entry(handle) else {
            self.edit = None;
            return;
        };
        let old = &entry.config;
        let hostname = (!hostname_text.is_empty()).then_some(hostname_text);
        let ips_changed = {
            let mut current = old.fix_ips.clone();
            current.sort();
            let mut next = ips.clone();
            next.sort();
            current != next
        };

        let mut changed = false;
        if old.hostname != hostname {
            self.request(FrontendRequest::UpdateHostname(handle, hostname));
            changed = true;
        }
        if old.port != port {
            self.request(FrontendRequest::UpdatePort(handle, port));
            changed = true;
        }
        if ips_changed {
            self.request(FrontendRequest::UpdateFixIps(handle, ips));
            changed = true;
        }
        if old.pos != edit.pos {
            self.request(FrontendRequest::UpdatePosition(handle, edit.pos));
            changed = true;
        }
        if old.connect_mode != edit.connect_mode {
            self.request(FrontendRequest::UpdateConnectMode(
                handle,
                edit.connect_mode,
            ));
            changed = true;
        }
        if old.transport != edit.transport {
            // The daemon drops the live session so the new policy applies
            // on the next dial, then echoes the updated config.
            self.request(FrontendRequest::SetTransport(handle, edit.transport));
            changed = true;
        }
        if old.command_as_ctrl != edit.command_as_ctrl {
            self.request(FrontendRequest::SetClientCommandAsCtrl(
                handle,
                edit.command_as_ctrl,
            ));
            changed = true;
        }
        if old.require_crossing_modifier != edit.require_crossing_modifier {
            self.request(FrontendRequest::SetClientRequireCrossingModifier(
                handle,
                edit.require_crossing_modifier,
            ));
            changed = true;
        }
        if old.crossing_modifier != edit.crossing_modifier {
            self.request(FrontendRequest::SetClientCrossingModifier(
                handle,
                edit.crossing_modifier,
            ));
            changed = true;
        }
        self.edit = None;
        if changed {
            self.toast(ToastKind::Success, "配置已更新", cx);
        }
        cx.notify();
    }

    /// Remove uses a DTK confirm dialog (design D15: destructive actions
    /// get a second step).
    fn confirm_remove(&mut self, handle: ClientHandle, cx: &mut Context<Self>) {
        let name = self
            .entry(handle)
            .map(|entry| entry.name())
            .unwrap_or_default();
        self.modal = Some(ModalState::Confirm {
            title: format!("移除设备「{name}」？").into(),
            message: "将删除该设备的全部配置，且无法撤销。".into(),
            ok_text: "移除".into(),
            danger: true,
            action: ConfirmAction::RemoveDevice(handle),
        });
        cx.notify();
    }

    /// Revoking trust removes the daemon's authorized-fingerprint
    /// entry (design D15: guarded by a second confirmation).
    fn confirm_revoke(&mut self, fingerprint: String, cx: &mut Context<Self>) {
        self.modal = Some(ModalState::Confirm {
            title: "撤销信任？".into(),
            message: "该设备将无法再向本机发送键鼠事件，直至重新授权。".into(),
            ok_text: "撤销信任".into(),
            danger: true,
            action: ConfirmAction::RevokeKey(fingerprint),
        });
        cx.notify();
    }

    /// Re-dial an offline device from the detail panel — the same
    /// direct-connect the search box issues.
    fn connect_selected(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.selected_entry() else {
            return;
        };
        let Some(ip) = entry.dial_ip() else {
            self.toast(
                ToastKind::Warning,
                "该设备没有可拨号的地址，请先在配置中填写 IP",
                cx,
            );
            return;
        };
        let port = entry.config.port;
        let handle = entry.handle;
        self.request(FrontendRequest::ConnectTo(ip, port));
        self.pending_connect = Some(ip);
        self.retrying = Some((ip, port));
        self.retry_attempts = 1;
        self.spawn_connect_retries(cx);
        self.selected = Some(handle);
        self.toast(ToastKind::Info, format!("正在连接 {ip}:{port}…"), cx);
        cx.notify();
    }
}

fn peer_version(state: &hopdeck_ipc::ClientState) -> SharedString {
    state
        .peer_commit
        .map(|commit| {
            commit
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
                .into()
        })
        .unwrap_or_else(|| "未知".into())
}

pub(super) fn latency_label(state: &hopdeck_ipc::ClientState) -> SharedString {
    state
        .latencies
        .values()
        .flatten()
        .min()
        .map(|us| format!("{:.1} ms", f64::from(*us) / 1000.0).into())
        .unwrap_or_else(|| "—".into())
}
