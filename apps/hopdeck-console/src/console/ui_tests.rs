//! Headless UI integration tests, run with:
//!
//! ```text
//! cargo test -p hopdeck-console --features ui-test-support
//! ```
//!
//! They drive the real `Console` view in a test window and assert on
//! observed elements (the `.test_support()` markers on the exercised
//! elements are inert without the feature). The DTK stack pins
//! gpui-kit's `test-support`; the small harness below re-creates the
//! needed pieces from the public gpui window APIs and gpui-base
//! observation.

use dtk_gpui::icons::DtkIconState;
use dtk_gpui::theme::{ColorType, DtkTheme, SizeMode};
use gpui::TestAppContext;
use gpui_kit::base::test_support::{self, ElementSnapshot};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, ElementId, Entity, InputEvent as _, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Point, Size, Window, WindowBackgroundAppearance,
    WindowBounds, WindowDecorations, WindowOptions, px,
};

use super::logbar::LogSink;
use super::{Console, ModalState};
use crate::ipc::FeedEvent;
use hopdeck_ipc::{ClientConfig, ClientState, FrontendEvent, IncomingPeerConfig, RemoteHostState};

/// Invalidate and complete a frame so fresh state and observations
/// land in the last-frame registry the queries read.
fn frame(window: &mut Window, cx: &mut App) {
    window.refresh();
    window.draw(cx).clear(cx);
}

fn snapshot(window: &Window, id: ElementId) -> Option<ElementSnapshot> {
    test_support::find(window, &[], &id)
}

fn require(window: &Window, id: ElementId) -> ElementSnapshot {
    let moved = id.clone();
    snapshot(window, id).unwrap_or_else(|| {
        panic!(
            "missing ElementId {moved:?}; registered paths: {}",
            test_support::registered_paths(window)
        )
    })
}

/// Move, press and release at the element's center, one frame per
/// step — the same event sequence gpui-kit's `click` dispatches.
fn click(window: &mut Window, id: ElementId, cx: &mut App) {
    let shown = id.clone();
    let target = require(window, id);
    assert!(target.visible(), "ElementId {shown:?} is not visible");
    let position = target.bounds().center();
    let modifiers = Default::default();
    window.dispatch_event(
        MouseMoveEvent {
            position,
            pressed_button: None,
            modifiers,
        }
        .to_platform_input(),
        cx,
    );
    frame(window, cx);
    window.dispatch_event(
        MouseDownEvent {
            button: MouseButton::Left,
            position,
            modifiers,
            click_count: 1,
            first_mouse: true,
        }
        .to_platform_input(),
        cx,
    );
    frame(window, cx);
    window.dispatch_event(
        MouseUpEvent {
            button: MouseButton::Left,
            position,
            modifiers,
            click_count: 1,
        }
        .to_platform_input(),
        cx,
    );
    frame(window, cx);
}

/// Open the console at the production window size with no daemon
/// attached (`writer: None`, feed still connecting) — everything the
/// tests exercise renders from local state alone.
fn open_console(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<Console>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        DtkTheme::init_with_size_mode(cx, ColorType::Light, SizeMode::Normal);
        DtkIconState::init(cx);
        // Mirror production: standard DTK icon names resolve through the
        // system theme (0.1.1 defaults to the embedded set only).
        dtk_gpui::icons::set_system_icons(true);
        let bounds = Bounds {
            origin: Point::default(),
            size: Size {
                width: px(1180.),
                height: px(780.),
            },
        };
        let mut entity = None;
        let handle = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_decorations: Some(WindowDecorations::Client),
                    window_background: WindowBackgroundAppearance::Transparent,
                    ..Default::default()
                },
                |window, cx| {
                    let console = cx.new(|cx| Console::new(window, cx, LogSink::new()));
                    entity = Some(console.clone());
                    console
                },
            )
            .expect("open console test window");
        (handle.into(), entity.expect("console entity"))
    })
}

#[gpui::test]
fn settings_show_backend_section_with_usbip_guidance(cx: &mut TestAppContext) {
    let (window, content) = open_console(cx);
    cx.update_window(window, |_, window, cx| {
        content.update(cx, |console, _| console.settings_open = true);
        frame(window, cx);
        // The backends section lives on the 高级 tab (design v2.2 nav).
        click(window, "settings-tab-advanced".into(), cx);
        frame(window, cx);
        require(window, "settings-backend".into());
        let card = require(window, "backend-usbip-card".into());
        assert!(card.visible());
    })
    .unwrap();
}

#[gpui::test]
fn debug_toggle_reveals_log_bar(cx: &mut TestAppContext) {
    let (window, content) = open_console(cx);
    cx.update_window(window, |_, window, cx| {
        frame(window, cx);
        assert!(
            snapshot(window, "log-body".into()).is_none(),
            "log bar must start closed"
        );
        content.update(cx, |console, cx| console.set_debug_open(true, cx));
        frame(window, cx);
        let body = require(window, "log-body".into());
        assert!(body.visible());
    })
    .unwrap();
}

#[gpui::test]
fn clicking_device_row_selects_it(cx: &mut TestAppContext) {
    let (window, content) = open_console(cx);
    cx.update_window(window, |_, window, cx| {
        content.update(cx, |console, cx| {
            console.on_feed(
                FeedEvent::Daemon(Box::new(FrontendEvent::Created(
                    7,
                    ClientConfig {
                        hostname: Some("alpha-book".to_string()),
                        ..Default::default()
                    },
                    ClientState::default(),
                ))),
                cx,
            );
        });
        frame(window, cx);
        click(window, ("device-row", 7_u64).into(), cx);
        let selected = content.read_with(cx, |console, _| console.selected);
        assert_eq!(selected, Some(7), "row click must select the device");
        frame(window, cx);
        require(window, "device-detail".into());
    })
    .unwrap();
}

#[gpui::test]
fn settings_general_video_share_switch_follows_daemon_echo(cx: &mut TestAppContext) {
    // P1.2: the 常规 tab's screen-sharing switch renders from the
    // daemon's `VideoShare` echo (not a local optimistic flip), and a
    // click with no daemon attached must be a silent no-op.
    let (window, content) = open_console(cx);
    cx.update_window(window, |_, window, cx| {
        content.update(cx, |console, _| console.settings_open = true);
        frame(window, cx);
        require(window, "settings-video-share".into());
        content.update(cx, |console, cx| {
            console.on_feed(
                FeedEvent::Daemon(Box::new(FrontendEvent::VideoShare { enabled: true })),
                cx,
            );
        });
        frame(window, cx);
        click(window, "settings-video-share".into(), cx);
        let enabled = content.read_with(cx, |console, _| console.video_share_enabled);
        assert!(enabled, "echoed on-state must survive a writerless click");
    })
    .unwrap();
}

#[gpui::test]
fn settings_panes_render_peer_card_controls(cx: &mut TestAppContext) {
    // Regression: the settings scroll container used to lay its content
    // out at content width, so the security pane's explainer line pushed
    // the peer card wider than the pane and its right-aligned controls
    // (revoke button, switches, sensitivity stepper) past the sheet's
    // clip. The panes must keep every control inside the pane bounds.
    let (window, content) = open_console(cx);
    cx.update_window(window, |_, window, cx| {
        content.update(cx, |console, cx| {
            console.on_feed(
                FeedEvent::Daemon(Box::new(FrontendEvent::AuthorizedUpdated(
                    [("aa:bb".repeat(4), IncomingPeerConfig::default())]
                        .into_iter()
                        .collect(),
                ))),
                cx,
            );
            console.settings_open = true;
        });
        for (tab, ids) in [
            (
                super::settings::SettingsTab::Security,
                vec![
                    "settings-revoke-aa:bbaa:bbaa:bbaa:bb",
                    "clip-aa:bbaa:bbaa:bbaa:bb",
                    "sens-plus-aa:bbaa:bbaa:bbaa:bb",
                ],
            ),
            (
                super::settings::SettingsTab::Advanced,
                vec!["backend-x11", "backend-usbip-card"],
            ),
            (super::settings::SettingsTab::Cloud, vec!["cloud-login"]),
        ] {
            content.update(cx, |console, _| console.settings_tab = tab);
            frame(window, cx);
            for id in &ids {
                let snapshot = require(window, (*id).into());
                assert!(snapshot.visible(), "{id:?} must be visible");
            }
        }
    })
    .unwrap();
}

#[gpui::test]
fn daemon_error_event_journals_message(cx: &mut TestAppContext) {
    // P1.4: `Error` used to vanish into the console's catch-all arm;
    // it must land in the journal (the toast needs a real window).
    let (window, content) = open_console(cx);
    cx.update_window(window, |_, window, cx| {
        content.update(cx, |console, cx| {
            console.on_feed(
                FeedEvent::Daemon(Box::new(FrontendEvent::Error("UDP 端口被占用".to_string()))),
                cx,
            );
            assert!(
                console
                    .log_sink
                    .any_message_contains("服务错误：UDP 端口被占用"),
                "daemon error must reach the journal"
            );
        });
        frame(window, cx);
    })
    .unwrap();
}

#[gpui::test]
fn remote_host_lock_banner_tracks_daemon_transitions(cx: &mut TestAppContext) {
    // P1.4: the peer-confirmed lock-recovery state renders as a detail
    // banner while Locked/Unavailable and clears once peer-confirmed
    // Unlocked — never presenting a drop as "safe to type".
    let (window, content) = open_console(cx);
    let fingerprint = "ab12".repeat(8);
    let locked = || FrontendEvent::RemoteHostState {
        fingerprint: fingerprint.clone(),
        addr: "192.0.2.5:4252".parse().expect("address"),
        state: RemoteHostState::Locked,
    };
    cx.update_window(window, |_, window, cx| {
        content.update(cx, |console, cx| {
            console.on_feed(
                FeedEvent::Daemon(Box::new(FrontendEvent::Created(
                    7,
                    ClientConfig {
                        hostname: Some("alpha-book".to_string()),
                        ..Default::default()
                    },
                    ClientState {
                        peer_fingerprint: Some(fingerprint.clone()),
                        ..Default::default()
                    },
                ))),
                cx,
            );
            console.on_feed(FeedEvent::Daemon(Box::new(locked())), cx);
        });
        frame(window, cx);
        click(window, ("device-row", 7_u64).into(), cx);
        require(window, "remote-state-banner".into());

        content.update(cx, |console, cx| {
            console.on_feed(
                FeedEvent::Daemon(Box::new(FrontendEvent::RemoteHostState {
                    fingerprint: fingerprint.clone(),
                    addr: "192.0.2.5:4252".parse().expect("address"),
                    state: RemoteHostState::Unlocked,
                })),
                cx,
            );
        });
        frame(window, cx);
        assert!(
            snapshot(window, "remote-state-banner".into()).is_none(),
            "unlocked peer must not show the banner"
        );

        content.update(cx, |console, cx| {
            console.on_feed(
                FeedEvent::Daemon(Box::new(FrontendEvent::RemoteHostState {
                    fingerprint: fingerprint.clone(),
                    addr: "192.0.2.5:4252".parse().expect("address"),
                    state: RemoteHostState::Unavailable,
                })),
                cx,
            );
        });
        frame(window, cx);
        require(window, "remote-state-banner".into());
    })
    .unwrap();
}

#[gpui::test]
fn authorizing_elsewhere_closes_the_open_request_dialog(cx: &mut TestAppContext) {
    // Field report: authorizing the fingerprint from the CLI/daemon side
    // left the console's "远程设备请求连接" dialog on screen until the
    // user clicked 忽略. The daemon's AuthorizedUpdated echo must
    // dismiss it.
    let (window, content) = open_console(cx);
    let fingerprint = "aa:bb".repeat(10);
    cx.update_window(window, |_, window, cx| {
        content.update(cx, |console, _| {
            console.modal = Some(ModalState::AuthRequest {
                fingerprint: fingerprint.clone(),
            });
        });
        frame(window, cx);
        require(window, "console-modal".into());

        content.update(cx, |console, cx| {
            console.on_feed(
                FeedEvent::Daemon(Box::new(FrontendEvent::AuthorizedUpdated(
                    [(fingerprint.clone(), IncomingPeerConfig::default())]
                        .into_iter()
                        .collect(),
                ))),
                cx,
            );
            assert!(
                console.modal.is_none(),
                "authorization made elsewhere must close the dialog"
            );
        });
        frame(window, cx);
        assert!(
            snapshot(window, "console-modal".into()).is_none(),
            "the dialog must be gone from the view tree"
        );
    })
    .unwrap();
}
