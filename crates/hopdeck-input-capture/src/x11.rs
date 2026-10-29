//! X11 input capture backend.
//!
//! Edge crossings are detected by polling the root pointer every few
//! milliseconds; once a registered hot-zone segment is reached the backend
//! takes an active pointer + keyboard grab so local clients stop seeing input.
//! Motion is forwarded as relative deltas measured between successive
//! `MotionNotify` events while the pointer is parked at an interior anchor:
//! core X11 has no relative-pointer stream that keeps the server's
//! acceleration model intact, and parking inside the screen keeps motion in
//! the crossing direction observable (a pointer clamped at the boundary emits
//! nothing when the user keeps pushing outward).
//!
//! Display topology comes from RandR monitors (falling back to the root
//! geometry), and the MIT-SCREEN-SAVER extension is used to drop the grab as
//! soon as the local session locks so the locker can take the keyboard.

use std::{
    collections::HashMap,
    ffi::CString,
    io,
    os::{
        fd::{AsRawFd, RawFd},
        raw::{c_char, c_int, c_uint},
        unix::net::UnixStream,
    },
    pin::Pin,
    ptr,
    sync::{Arc, Mutex, mpsc, mpsc::TryRecvError},
    task::{Context, Poll},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use futures_core::Stream;
use input_event::{
    BTN_BACK, BTN_FORWARD, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, CrossingModifier, Event, KeyboardEvent,
    PointerEvent,
    display::{DisplayEdge, DisplayLayout, EdgeSegment},
    scancode,
};
use tokio::sync::{mpsc as tokio_mpsc, oneshot};
use x11::xlib;

use super::{
    Capture, CaptureError, CaptureEvent, HostInputState, Position, client_segments,
    error::X11InputCaptureCreationError, normalize_cursor_in_layout,
};

/// Pointer query cadence while no edge is captured. Crossing an outer screen
/// edge is self-clamping (the cursor stops there), so this only needs to be
/// fast enough that the stop is observed promptly; interior stepped edges can
/// be crossed at any speed, which is why the detector also interpolates the
/// segment between two samples instead of requiring the exact edge pixel.
const EDGE_POLL_INTERVAL: Duration = Duration::from_millis(4);

/// Screen-saver state poll while a grab is held (or a lock notification is
/// still pending). Cheap X11 round trip.
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Monitor topology re-read cadence. Hotplug also changes the root geometry,
/// and every poll re-validates the hot segments against the current snapshot.
const LAYOUT_REFRESH_INTERVAL: Duration = Duration::from_secs(2);

/// Minimum gap between grab attempts while the pointer rests on an edge. A
/// refused attempt (another client owns the grab, or the session is locked)
/// must not turn the 4 ms edge poll into an X round-trip storm.
const BEGIN_RETRY_INTERVAL: Duration = Duration::from_millis(100);

/// Timeout used by the worker while a grab is active; input arrives via the X
/// socket, so this only bounds the lock/topology polling and shutdown latency.
const CAPTURED_WAIT_TIMEOUT: Duration = Duration::from_secs(1);

const SCROLL_UP: u32 = 4;
const SCROLL_DOWN: u32 = 5;
const SCROLL_LEFT: u32 = 6;
const SCROLL_RIGHT: u32 = 7;

/// X11 keycodes are evdev scancodes shifted by 8 (matches the emulation side).
const KEYCODE_OFFSET: c_uint = 8;

const SCREENSAVER_ON: u8 = 1;
const SCREENSAVER_CYCLE: u8 = 2;

#[derive(Clone, Debug)]
struct LayoutSnapshot {
    layout: DisplayLayout,
}

/// How far inside the screen the pointer is parked while captured. An edge
/// crossing leaves the real pointer clamped against the screen boundary, and
/// the server reports no further motion until the pointer moves back inward;
/// parking it inside keeps the user's continued push away from the edge (the
/// direction they crossed in) observable.
const ANCHOR_MARGIN: i32 = 128;

impl LayoutSnapshot {
    fn empty() -> Self {
        Self {
            layout: DisplayLayout::default(),
        }
    }

    fn bounds(&self) -> Option<(u32, u32)> {
        self.layout.size()
    }

    fn origin(&self) -> (i32, i32) {
        self.layout.origin().unwrap_or((0, 0))
    }
}

/// The currently grabbed pointer/keyboard, if any.
struct Session {
    pos: Position,
    /// Interior screen point the pointer is pinned to while we compute
    /// deltas. Never on a screen boundary, so motion in every direction stays
    /// observable.
    anchor: (i32, i32),
    /// Last absolute pointer position that deltas are measured against. Reset
    /// to `anchor` as soon as a warp is requested: under X11 motion-event
    /// compression the warp echo and the next real move often collapse into
    /// one event, so treating the following position as anchor-relative is
    /// the only reading that does not double count the previous step.
    last_motion: (i32, i32),
    /// The next `MotionNotify` may be the echo of our own warp.
    warp_pending: bool,
}

enum Command {
    Create(Position),
    Destroy(Position),
    SetCrossingModifier(Position, Option<CrossingModifier>),
    Release(Option<(i32, i32)>, oneshot::Sender<()>),
    Terminate(mpsc::SyncSender<()>),
}

enum PollResult {
    Ready,
    Timeout,
    Closed,
}

pub struct X11InputCapture {
    events: tokio_mpsc::UnboundedReceiver<Result<(Position, CaptureEvent), CaptureError>>,
    commands: mpsc::Sender<Command>,
    wake: UnixStream,
    worker: Option<JoinHandle<()>>,
    snapshot: Arc<Mutex<LayoutSnapshot>>,
}

impl X11InputCapture {
    pub fn new() -> std::result::Result<Self, X11InputCaptureCreationError> {
        Self::with_display(None)
    }

    fn with_display(
        display_name: Option<&str>,
    ) -> std::result::Result<Self, X11InputCaptureCreationError> {
        let (events_tx, events) = tokio_mpsc::unbounded_channel();
        let (commands, commands_rx) = mpsc::channel();
        let (wake, wake_rx) =
            UnixStream::pair().map_err(|_| X11InputCaptureCreationError::OpenDisplay)?;
        wake_rx
            .set_nonblocking(true)
            .map_err(|_| X11InputCaptureCreationError::OpenDisplay)?;

        let snapshot = Arc::new(Mutex::new(LayoutSnapshot::empty()));
        let worker_snapshot = snapshot.clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let display_name = display_name.map(str::to_owned);

        let worker = thread::Builder::new()
            .name("x11-input-capture".into())
            .spawn(move || {
                match Worker::new(
                    display_name,
                    events_tx,
                    commands_rx,
                    wake_rx,
                    ready_tx,
                    worker_snapshot,
                ) {
                    Ok(worker) => worker.run(),
                    Err(e) => log::warn!("X11 capture worker failed to start: {e}"),
                }
            })
            .map_err(|e| {
                log::warn!("failed to spawn X11 capture worker: {e}");
                X11InputCaptureCreationError::OpenDisplay
            })?;

        match ready_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(initial)) => {
                *snapshot_lock(&snapshot) = initial;
            }
            Ok(Err(e)) => {
                let _ = worker.join();
                return Err(e);
            }
            Err(e) => {
                log::warn!("X11 capture worker did not become ready: {e}");
                drop(commands);
                drop(wake);
                let _ = worker.join();
                return Err(X11InputCaptureCreationError::OpenDisplay);
            }
        }

        Ok(Self {
            events,
            commands,
            wake,
            worker: Some(worker),
            snapshot,
        })
    }

    fn send(&self, command: Command) -> Result<(), CaptureError> {
        if self.commands.send(command).is_err() {
            return Err(CaptureError::EndOfStream);
        }
        // Nudge the worker out of poll(2). A full wake buffer is harmless:
        // the worker drains it before handling commands.
        use std::io::Write;
        let _ = (&self.wake).write(&[1u8]);
        Ok(())
    }

    fn signal_worker(&self) {
        use std::io::Write;
        let _ = (&self.wake).write(&[1u8]);
    }
}

impl Drop for X11InputCapture {
    fn drop(&mut self) {
        let (ack_tx, ack_rx) = mpsc::sync_channel(0);
        if self.commands.send(Command::Terminate(ack_tx)).is_ok() {
            self.signal_worker();
            let _ = ack_rx.recv_timeout(Duration::from_secs(1));
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn snapshot_lock(
    snapshot: &Arc<Mutex<LayoutSnapshot>>,
) -> std::sync::MutexGuard<'_, LayoutSnapshot> {
    snapshot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[async_trait]
impl Capture for X11InputCapture {
    async fn create(&mut self, pos: Position) -> Result<(), CaptureError> {
        self.send(Command::Create(pos))
    }

    async fn destroy(&mut self, pos: Position) -> Result<(), CaptureError> {
        self.send(Command::Destroy(pos))
    }

    async fn release(&mut self, warp_target: Option<(i32, i32)>) -> Result<(), CaptureError> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.send(Command::Release(warp_target, ack_tx))?;
        let _ = ack_rx.await;
        Ok(())
    }

    async fn set_crossing_modifier(
        &mut self,
        pos: Position,
        modifier: Option<CrossingModifier>,
    ) -> Result<(), CaptureError> {
        self.send(Command::SetCrossingModifier(pos, modifier))
    }

    async fn terminate(&mut self) -> Result<(), CaptureError> {
        let (ack_tx, ack_rx) = mpsc::sync_channel(0);
        if self.commands.send(Command::Terminate(ack_tx)).is_ok() {
            self.signal_worker();
            let _ = ack_rx.recv_timeout(Duration::from_secs(1));
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        Ok(())
    }

    fn display_bounds(&self) -> Option<(u32, u32)> {
        snapshot_lock(&self.snapshot).bounds()
    }

    fn display_origin(&self) -> (i32, i32) {
        snapshot_lock(&self.snapshot).origin()
    }

    fn display_layout(&self) -> Option<DisplayLayout> {
        let layout = snapshot_lock(&self.snapshot).layout.clone();
        (!layout.is_empty()).then_some(layout)
    }
}

impl Stream for X11InputCapture {
    type Item = Result<(Position, CaptureEvent), CaptureError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.events.poll_recv(cx)
    }
}

struct Worker {
    display: *mut xlib::Display,
    root: xlib::Window,
    screen: c_int,
    /// Root screen extent; the pointer can never leave this box, so it also
    /// bounds the interior anchor.
    screen_size: (i32, i32),
    xrb: Option<x11rb::rust_connection::RustConnection>,
    snapshot: LayoutSnapshot,
    /// Snapshot published to `Capture::display_*`; refreshed with `snapshot`
    /// so a monitor hotplug reaches the daemon's release-warp math too.
    shared: Arc<Mutex<LayoutSnapshot>>,
    events: tokio_mpsc::UnboundedSender<Result<(Position, CaptureEvent), CaptureError>>,
    commands: mpsc::Receiver<Command>,
    wake: UnixStream,
    positions: Vec<Position>,
    modifiers: HashMap<Position, CrossingModifier>,
    session: Option<Session>,
    /// Crossing detection stays disarmed until the pointer is seen away from
    /// every hot segment; otherwise a release that leaves the pointer on the
    /// edge would immediately re-enter.
    armed: bool,
    last_pointer: Option<(i32, i32)>,
    /// A crossing that reached the edge but was refused (modifier not held,
    /// or the grab was unavailable). Retried without further motion while
    /// the pointer stays on that edge.
    blocked_crossing: Option<Position>,
    blocked_at: Option<Position>,
    last_blocked_log: Instant,
    invisible_cursor: xlib::Cursor,
    locked: bool,
    /// A lock notification could not be delivered because no client was
    /// registered at the time; the unlock must be sent on the next create.
    unlock_unreported: bool,
    last_lock_poll: Instant,
    last_layout_refresh: Instant,
    last_begin_attempt: Instant,
    closed: bool,
}

impl Worker {
    fn new(
        display_name: Option<String>,
        events: tokio_mpsc::UnboundedSender<Result<(Position, CaptureEvent), CaptureError>>,
        commands: mpsc::Receiver<Command>,
        wake: UnixStream,
        ready: mpsc::SyncSender<Result<LayoutSnapshot, X11InputCaptureCreationError>>,
        shared: Arc<Mutex<LayoutSnapshot>>,
    ) -> Result<Self, X11InputCaptureCreationError> {
        let c_name = display_name
            .as_deref()
            .and_then(|name| CString::new(name).ok());
        let display = unsafe {
            xlib::XOpenDisplay(
                c_name
                    .as_ref()
                    .map_or(ptr::null(), |name| name.as_ptr() as *const c_char),
            )
        };
        if display.is_null() {
            let _ = ready.send(Err(X11InputCaptureCreationError::OpenDisplay));
            return Err(X11InputCaptureCreationError::OpenDisplay);
        }

        let root = unsafe { xlib::XDefaultRootWindow(display) };
        let screen = unsafe { xlib::XDefaultScreen(display) };

        let xrb = match x11rb::rust_connection::RustConnection::connect(display_name.as_deref()) {
            Ok((connection, _)) => Some(connection),
            Err(e) => {
                log::warn!("X11 capture: RandR/screensaver connection unavailable: {e}");
                None
            }
        };

        let snapshot = LayoutSnapshot {
            layout: query_layout(xrb.as_ref(), root, display, screen),
        };

        let mut data = [0u8; 8];
        let invisible_cursor = unsafe {
            let pixmap = xlib::XCreateBitmapFromData(
                display,
                root,
                data.as_mut_ptr() as *const c_char,
                1,
                1,
            );
            if pixmap == 0 {
                xlib::XCloseDisplay(display);
                let _ = ready.send(Err(X11InputCaptureCreationError::OpenDisplay));
                return Err(X11InputCaptureCreationError::OpenDisplay);
            }
            let mut black = xlib::XColor {
                pixel: 0,
                red: 0,
                green: 0,
                blue: 0,
                flags: 0,
                pad: 0,
            };
            let cursor =
                xlib::XCreatePixmapCursor(display, pixmap, pixmap, &mut black, &mut black, 0, 0);
            xlib::XFreePixmap(display, pixmap);
            if cursor == 0 {
                xlib::XCloseDisplay(display);
                let _ = ready.send(Err(X11InputCaptureCreationError::OpenDisplay));
                return Err(X11InputCaptureCreationError::OpenDisplay);
            }
            cursor
        };

        *snapshot_lock(&shared) = snapshot.clone();
        let _ = ready.send(Ok(snapshot.clone()));

        let screen_size = (
            unsafe { xlib::XDisplayWidth(display, screen) }.max(1),
            unsafe { xlib::XDisplayHeight(display, screen) }.max(1),
        );

        Ok(Self {
            display,
            root,
            screen,
            screen_size,
            xrb,
            snapshot,
            shared,
            events,
            commands,
            wake,
            positions: Vec::new(),
            modifiers: HashMap::new(),
            session: None,
            armed: false,
            last_pointer: None,
            blocked_crossing: None,
            blocked_at: None,
            last_blocked_log: Instant::now(),
            invisible_cursor,
            locked: false,
            unlock_unreported: false,
            last_lock_poll: Instant::now(),
            last_layout_refresh: Instant::now(),
            last_begin_attempt: Instant::now() - BEGIN_RETRY_INTERVAL,
            closed: false,
        })
    }

    fn run(mut self) {
        loop {
            if !self.drain_commands() {
                break;
            }
            self.drain_wake();
            if self.closed {
                break;
            }

            self.maybe_refresh_layout();
            self.maybe_poll_lock();
            if self.session.is_none() {
                self.poll_crossing();
            }
            if self.closed {
                break;
            }

            let timeout = if self.session.is_some() {
                CAPTURED_WAIT_TIMEOUT.min(LOCK_POLL_INTERVAL)
            } else {
                EDGE_POLL_INTERVAL
            };
            let xfd = unsafe { xlib::XConnectionNumber(self.display) };
            match poll_fds(xfd, self.wake.as_raw_fd(), millis(timeout)) {
                Ok(PollResult::Closed) => {
                    // The owning frontend dropped the command channel.
                    self.end_capture(None);
                    break;
                }
                Ok(PollResult::Ready | PollResult::Timeout) => {}
                Err(e) => {
                    log::warn!("X11 capture poll failed: {e}");
                    self.fail(CaptureError::Io(e));
                    break;
                }
            }

            while unsafe { xlib::XPending(self.display) } > 0 {
                let mut event: xlib::XEvent = unsafe { std::mem::zeroed() };
                unsafe { xlib::XNextEvent(self.display, &mut event) };
                self.handle_x11_event(&event);
                if self.closed {
                    break;
                }
            }
            if self.closed {
                break;
            }
        }

        self.end_capture(None);
        unsafe {
            xlib::XFreeCursor(self.display, self.invisible_cursor);
            xlib::XCloseDisplay(self.display);
        }
    }

    fn fail(&mut self, error: CaptureError) {
        self.closed = true;
        let _ = self.events.send(Err(error));
    }

    fn emit(&mut self, pos: Position, event: CaptureEvent) {
        if self.events.send(Ok((pos, event))).is_err() {
            self.closed = true;
        }
    }

    fn drain_commands(&mut self) -> bool {
        loop {
            match self.commands.try_recv() {
                Ok(Command::Create(pos)) => {
                    if !self.positions.contains(&pos) {
                        self.positions.push(pos);
                        log::debug!("X11 capture: registered hot zone {pos}");
                    }
                    if pos.is_placed() {
                        if self.locked {
                            self.emit(pos, CaptureEvent::HostInputState(HostInputState::Locked));
                        } else if self.unlock_unreported {
                            self.unlock_unreported = false;
                            self.emit(pos, CaptureEvent::HostInputState(HostInputState::Unlocked));
                        }
                    }
                }
                Ok(Command::Destroy(pos)) => {
                    self.positions.retain(|registered| *registered != pos);
                    if self
                        .session
                        .as_ref()
                        .is_some_and(|session| session.pos == pos)
                    {
                        log::debug!("X11 capture: {pos} went away while captured");
                        self.end_capture(None);
                        self.emit(pos, CaptureEvent::AutoRelease);
                    }
                }
                Ok(Command::SetCrossingModifier(pos, modifier)) => match modifier {
                    Some(modifier) => {
                        self.modifiers.insert(pos, modifier);
                    }
                    None => {
                        self.modifiers.remove(&pos);
                    }
                },
                Ok(Command::Release(warp_target, ack)) => {
                    self.end_capture(warp_target);
                    let _ = ack.send(());
                }
                Ok(Command::Terminate(ack)) => {
                    self.end_capture(None);
                    let _ = ack.send(());
                    return false;
                }
                Err(TryRecvError::Empty) => return true,
                Err(TryRecvError::Disconnected) => return false,
            }
        }
    }

    fn drain_wake(&self) {
        use std::io::Read;
        let mut buffer = [0u8; 64];
        let mut stream = &self.wake;
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
    }

    fn maybe_refresh_layout(&mut self) {
        if self.last_layout_refresh.elapsed() < LAYOUT_REFRESH_INTERVAL {
            return;
        }
        self.last_layout_refresh = Instant::now();
        let layout = query_layout(self.xrb.as_ref(), self.root, self.display, self.screen);
        if layout != self.snapshot.layout {
            log::info!("X11 capture: display topology changed");
            self.snapshot = LayoutSnapshot { layout };
            self.screen_size = (
                unsafe { xlib::XDisplayWidth(self.display, self.screen) }.max(1),
                unsafe { xlib::XDisplayHeight(self.display, self.screen) }.max(1),
            );
            *snapshot_lock(&self.shared) = self.snapshot.clone();
        }
    }

    fn maybe_poll_lock(&mut self) {
        if self.session.is_none() && !self.locked {
            return;
        }
        if self.last_lock_poll.elapsed() < LOCK_POLL_INTERVAL {
            return;
        }
        self.last_lock_poll = Instant::now();

        let Some(state) = self.screensaver_state() else {
            return;
        };
        let locked = matches!(state, SCREENSAVER_ON | SCREENSAVER_CYCLE);
        if locked && !self.locked {
            self.locked = true;
            self.unlock_unreported = false;
            log::info!("X11 capture: local session is locked — releasing the grab");
            let session_pos = self.session.as_ref().map(|session| session.pos);
            self.end_capture(None);
            if let Some(pos) = session_pos.or_else(|| self.positions.first().copied()) {
                self.emit(pos, CaptureEvent::AutoRelease);
                self.emit(pos, CaptureEvent::HostInputState(HostInputState::Locked));
            } else {
                // Without a client the notification has nowhere to go; the
                // next Create replays the current state.
                self.unlock_unreported = true;
            }
        } else if !locked && self.locked {
            self.locked = false;
            if let Some(pos) = self.positions.first().copied() {
                self.emit(pos, CaptureEvent::HostInputState(HostInputState::Unlocked));
            } else {
                self.unlock_unreported = true;
            }
        }
    }

    fn screensaver_state(&self) -> Option<u8> {
        let connection = self.xrb.as_ref()?;
        let reply = x11rb::protocol::screensaver::query_info(connection, self.root as u32)
            .ok()?
            .reply()
            .ok()?;
        Some(reply.state)
    }

    fn screensaver_active(&self) -> bool {
        self.screensaver_state()
            .is_some_and(|state| matches!(state, SCREENSAVER_ON | SCREENSAVER_CYCLE))
    }

    fn query_pointer(&self) -> Option<(i32, i32)> {
        let mut root_return: xlib::Window = 0;
        let mut child_return: xlib::Window = 0;
        let mut root_x: c_int = 0;
        let mut root_y: c_int = 0;
        let mut win_x: c_int = 0;
        let mut win_y: c_int = 0;
        let mut mask: c_uint = 0;
        let ok = unsafe {
            xlib::XQueryPointer(
                self.display,
                self.root,
                &mut root_return,
                &mut child_return,
                &mut root_x,
                &mut root_y,
                &mut win_x,
                &mut win_y,
                &mut mask,
            )
        };
        (ok != 0).then_some((root_x, root_y))
    }

    fn hot_segments(&self) -> Vec<(Position, EdgeSegment)> {
        let mut segments = Vec::new();
        for &pos in &self.positions {
            for segment in client_segments(&self.snapshot.layout, pos, &self.positions) {
                segments.push((pos, segment));
            }
        }
        segments
    }

    fn cursor_in_any_zone(&self, cursor: (i32, i32)) -> bool {
        self.hot_segments()
            .iter()
            .any(|(_, segment)| point_on_segment(*segment, cursor))
    }

    fn pressed_modifier_scancodes(&self) -> Vec<scancode::Linux> {
        let mut keys = [0u8; 32];
        unsafe { xlib::XQueryKeymap(self.display, keys.as_mut_ptr() as *mut c_char) };
        let mut held = Vec::new();
        for (index, byte) in keys.iter().enumerate() {
            for bit in 0..8 {
                if byte & (1 << bit) == 0 {
                    continue;
                }
                let keycode = (index * 8 + bit) as c_uint;
                if keycode < KEYCODE_OFFSET {
                    continue;
                }
                let Ok(key) = scancode::Linux::try_from(keycode - KEYCODE_OFFSET) else {
                    continue;
                };
                if is_modifier(key) {
                    held.push(key);
                }
            }
        }
        held
    }

    fn modifier_held(&self, modifier: CrossingModifier) -> bool {
        let held = self.pressed_modifier_scancodes();
        held.iter().any(|key| modifier_matches(modifier, *key))
    }

    fn poll_crossing(&mut self) {
        let Some(cursor) = self.query_pointer() else {
            return;
        };
        let previous = self.last_pointer.replace(cursor).unwrap_or(cursor);

        if !self.armed {
            // A pointer that happens to rest on an edge when capture is
            // registered must leave it before the next crossing counts;
            // otherwise every client add would steal input instantly.
            if !self.cursor_in_any_zone(cursor) {
                self.armed = true;
                self.blocked_crossing = None;
            }
            return;
        }

        let segments = self.hot_segments();
        for (pos, segment) in &segments {
            if let Some(point) = crossed_segment(*segment, previous, cursor) {
                if self.try_begin(*pos, point, segment.edge) {
                    self.blocked_crossing = None;
                    return;
                }
                self.blocked_crossing = Some(*pos);
            }
        }

        // A refused crossing is retried in place: the user may press the
        // required modifier without moving another pixel, or release a grab
        // another client was holding.
        let Some(pos) = self.blocked_crossing else {
            return;
        };
        let Some(segment) = segments
            .iter()
            .find(|(candidate, _)| *candidate == pos)
            .map(|(_, segment)| *segment)
        else {
            self.blocked_crossing = None;
            return;
        };
        if !point_on_segment(segment, cursor) {
            self.blocked_crossing = None;
            return;
        }
        if self.try_begin(pos, cursor, segment.edge) {
            self.blocked_crossing = None;
        }
    }

    fn try_begin(&mut self, pos: Position, point: (i32, i32), edge: DisplayEdge) -> bool {
        if let Some(required) = self.modifiers.get(&pos).copied() {
            if !self.modifier_held(required) {
                if self.blocked_at != Some(pos)
                    || self.last_blocked_log.elapsed() >= Duration::from_secs(2)
                {
                    log::debug!("X11 capture: crossing {pos} blocked, {required:?} not held");
                    self.blocked_at = Some(pos);
                    self.last_blocked_log = Instant::now();
                }
                return false;
            }
        }
        self.blocked_at = None;

        // Never take the grab over a locked session: the locker needs the
        // keyboard for the password prompt, and this backend would otherwise
        // swallow it. Retrying is throttled below along with grab attempts.
        if self.last_begin_attempt.elapsed() < BEGIN_RETRY_INTERVAL {
            return false;
        }
        self.last_begin_attempt = Instant::now();
        if self.screensaver_active() {
            self.locked = true;
            self.blocked_at = Some(pos);
            if self.last_blocked_log.elapsed() >= Duration::from_secs(2) {
                log::debug!("X11 capture: crossing {pos} refused while the session is locked");
                self.last_blocked_log = Instant::now();
            }
            return false;
        }

        let anchor = safe_anchor(point, edge, self.screen_size);
        match self.grab(anchor) {
            Ok(()) => {}
            Err(reason) => {
                if self.last_blocked_log.elapsed() >= Duration::from_secs(2) {
                    log::debug!("X11 capture: cannot grab input at {pos}: {reason}");
                    self.last_blocked_log = Instant::now();
                }
                return false;
            }
        }

        let normalized_cursor = normalize_cursor_in_layout(&self.snapshot.layout, point);
        log::info!(
            "X11 capture: begin {pos} at ({}, {}) anchor ({}, {})",
            point.0,
            point.1,
            anchor.0,
            anchor.1
        );
        self.emit(
            pos,
            CaptureEvent::Begin {
                cursor: Some(point),
                normalized_cursor,
            },
        );

        // Replay only momentary modifiers, matching the layer-shell backend:
        // a chord started before the crossing must land on the peer, but
        // characters or toggle locks must not be retyped.
        for key in self.pressed_modifier_scancodes() {
            self.emit(
                pos,
                CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key: key as u32,
                    state: 1,
                })),
            );
        }

        self.session = Some(Session {
            pos,
            anchor,
            last_motion: anchor,
            // `grab` already warped the pointer to the anchor; its echo must
            // not be mistaken for user motion.
            warp_pending: true,
        });
        self.armed = false;
        true
    }

    fn grab(&mut self, point: (i32, i32)) -> Result<(), &'static str> {
        let event_mask =
            (xlib::ButtonPressMask | xlib::ButtonReleaseMask | xlib::PointerMotionMask) as c_uint;
        let pointer = unsafe {
            xlib::XGrabPointer(
                self.display,
                self.root,
                0,
                event_mask,
                xlib::GrabModeAsync,
                xlib::GrabModeAsync,
                0,
                self.invisible_cursor,
                xlib::CurrentTime,
            )
        };
        if pointer != xlib::GrabSuccess {
            return Err(match pointer {
                xlib::AlreadyGrabbed => "pointer already grabbed by another client",
                xlib::GrabNotViewable => "pointer grab window not viewable",
                xlib::GrabFrozen => "pointer frozen by an active grab",
                _ => "pointer grab failed",
            });
        }

        let keyboard = unsafe {
            xlib::XGrabKeyboard(
                self.display,
                self.root,
                0,
                xlib::GrabModeAsync,
                xlib::GrabModeAsync,
                xlib::CurrentTime,
            )
        };
        if keyboard != xlib::GrabSuccess {
            unsafe { xlib::XUngrabPointer(self.display, xlib::CurrentTime) };
            return Err(match keyboard {
                xlib::AlreadyGrabbed => "keyboard already grabbed by another client",
                xlib::GrabNotViewable => "keyboard grab window not viewable",
                xlib::GrabFrozen => "keyboard frozen by an active grab",
                _ => "keyboard grab failed",
            });
        }

        self.warp_pointer(point);
        unsafe { xlib::XSync(self.display, 0) };
        Ok(())
    }

    fn end_capture(&mut self, warp_target: Option<(i32, i32)>) {
        if self.session.is_none() {
            return;
        }
        unsafe {
            xlib::XUngrabKeyboard(self.display, xlib::CurrentTime);
            xlib::XUngrabPointer(self.display, xlib::CurrentTime);
        }
        if let Some(target) = warp_target {
            log::info!("[release-warp] X11 screen target {target:?}");
            self.warp_pointer(target);
        }
        unsafe { xlib::XSync(self.display, 0) };
        self.session = None;
        self.last_pointer = self.query_pointer();
        self.armed = false;
        self.blocked_crossing = None;
    }

    fn warp_pointer(&self, point: (i32, i32)) {
        unsafe {
            xlib::XWarpPointer(self.display, 0, self.root, 0, 0, 0, 0, point.0, point.1);
        }
    }

    fn handle_x11_event(&mut self, event: &xlib::XEvent) {
        match unsafe { event.type_ } {
            xlib::MotionNotify => {
                let motion = unsafe { event.motion };
                self.handle_motion(motion.x_root, motion.y_root, motion.time as u32);
            }
            xlib::ButtonPress | xlib::ButtonRelease => {
                let button = unsafe { event.button };
                let pressed = unsafe { event.type_ } == xlib::ButtonPress;
                self.handle_button(button.button, pressed, button.time as u32);
            }
            xlib::KeyPress | xlib::KeyRelease => {
                let key = unsafe { event.key };
                let state = if unsafe { event.type_ } == xlib::KeyPress {
                    1
                } else {
                    0
                };
                self.handle_key(key.keycode, state, key.time as u32);
            }
            _ => {}
        }
    }

    fn handle_motion(&mut self, x: i32, y: i32, time: u32) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        let point = (x, y);
        if session.warp_pending && point == session.anchor {
            // Our own warp landed back on the anchor: the pointer is
            // physically here now, so the next motion must be measured from
            // the anchor rather than from the pre-warp event position.
            session.warp_pending = false;
            session.last_motion = session.anchor;
            return;
        }

        let dx = x - session.last_motion.0;
        let dy = y - session.last_motion.1;
        let pos = session.pos;
        let anchor = session.anchor;
        // Park the pointer back inside the screen before the next event; see
        // the `Session::last_motion` note on why this resets immediately.
        session.last_motion = anchor;
        session.warp_pending = true;
        self.warp_pointer(anchor);
        if dx == 0 && dy == 0 {
            return;
        }

        self.emit(
            pos,
            CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
                time,
                dx: f64::from(dx),
                dy: f64::from(dy),
            })),
        );
    }

    fn handle_button(&mut self, button: u32, pressed: bool, time: u32) {
        let Some(pos) = self.session.as_ref().map(|session| session.pos) else {
            return;
        };

        let scroll = match button {
            SCROLL_UP => Some((0u8, -120)),
            SCROLL_DOWN => Some((0u8, 120)),
            SCROLL_LEFT => Some((1u8, -120)),
            SCROLL_RIGHT => Some((1u8, 120)),
            _ => None,
        };
        if let Some((axis, value)) = scroll {
            // A wheel click is one press/release pair; the release carries
            // no data the receiver can use.
            if pressed {
                self.emit(
                    pos,
                    CaptureEvent::Input(Event::Pointer(PointerEvent::AxisDiscrete120 {
                        axis,
                        value,
                    })),
                );
            }
            return;
        }

        let mapped = match button {
            1 => BTN_LEFT,
            2 => BTN_MIDDLE,
            3 => BTN_RIGHT,
            8 => BTN_BACK,
            9 => BTN_FORWARD,
            _ => {
                log::debug!("X11 capture: ignoring unsupported mouse button {button}");
                return;
            }
        };
        self.emit(
            pos,
            CaptureEvent::Input(Event::Pointer(PointerEvent::Button {
                time,
                button: mapped,
                state: u32::from(pressed),
            })),
        );
    }

    fn handle_key(&mut self, keycode: c_uint, state: u8, time: u32) {
        let Some(pos) = self.session.as_ref().map(|session| session.pos) else {
            return;
        };
        let Some(key) = keycode.checked_sub(KEYCODE_OFFSET) else {
            return;
        };
        self.emit(
            pos,
            CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key { time, key, state })),
        );
    }
}

fn millis(duration: Duration) -> c_int {
    duration.as_millis().min(c_int::MAX as u128) as c_int
}

fn poll_fds(xfd: c_int, wake_fd: RawFd, timeout_ms: c_int) -> io::Result<PollResult> {
    let mut fds = [
        libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake_fd,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        let result = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if result == 0 {
            return Ok(PollResult::Timeout);
        }
        if fds[1].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            return Ok(PollResult::Closed);
        }
        return Ok(PollResult::Ready);
    }
}

fn query_layout(
    connection: Option<&x11rb::rust_connection::RustConnection>,
    root: xlib::Window,
    display: *mut xlib::Display,
    screen: c_int,
) -> DisplayLayout {
    let monitors = connection.and_then(|connection| {
        x11rb::protocol::randr::get_monitors(connection, root as u32, true)
            .ok()?
            .reply()
            .ok()
    });
    if let Some(reply) = monitors {
        let rects: Vec<_> = reply
            .monitors
            .iter()
            .map(|monitor| {
                (
                    i32::from(monitor.x),
                    i32::from(monitor.y),
                    u32::from(monitor.width),
                    u32::from(monitor.height),
                )
            })
            .collect();
        let layout = DisplayLayout::new(rects);
        if !layout.is_empty() {
            return layout;
        }
    }

    let width = unsafe { xlib::XDisplayWidth(display, screen) };
    let height = unsafe { xlib::XDisplayHeight(display, screen) };
    if width <= 0 || height <= 0 {
        DisplayLayout::default()
    } else {
        DisplayLayout::new([(0, 0, width as u32, height as u32)])
    }
}

fn is_modifier(key: scancode::Linux) -> bool {
    matches!(
        key,
        scancode::Linux::KeyLeftShift
            | scancode::Linux::KeyRightShift
            | scancode::Linux::KeyLeftCtrl
            | scancode::Linux::KeyRightCtrl
            | scancode::Linux::KeyLeftAlt
            | scancode::Linux::KeyRightalt
            | scancode::Linux::KeyLeftMeta
            | scancode::Linux::KeyRightmeta
    )
}

fn modifier_matches(modifier: CrossingModifier, key: scancode::Linux) -> bool {
    match modifier {
        CrossingModifier::Control => {
            matches!(
                key,
                scancode::Linux::KeyLeftCtrl | scancode::Linux::KeyRightCtrl
            )
        }
        CrossingModifier::Alt => matches!(
            key,
            scancode::Linux::KeyLeftAlt | scancode::Linux::KeyRightalt
        ),
        CrossingModifier::Shift => matches!(
            key,
            scancode::Linux::KeyLeftShift | scancode::Linux::KeyRightShift
        ),
        CrossingModifier::Super => matches!(
            key,
            scancode::Linux::KeyLeftMeta | scancode::Linux::KeyRightmeta
        ),
    }
}

/// Where the pointer is parked after a crossing: `ANCHOR_MARGIN` inside the
/// screen on the crossed axis, and clamped away from the other boundaries so
/// the user can keep pushing in the direction they crossed.
fn safe_anchor(point: (i32, i32), edge: DisplayEdge, screen: (i32, i32)) -> (i32, i32) {
    let (width, height) = screen;
    let margin_x = ANCHOR_MARGIN.min((width - 1).max(0) / 2);
    let margin_y = ANCHOR_MARGIN.min((height - 1).max(0) / 2);
    let inward_x = match edge {
        DisplayEdge::Left => point.0 + margin_x,
        DisplayEdge::Right => point.0 - margin_x,
        _ => point.0,
    };
    let inward_y = match edge {
        DisplayEdge::Top => point.1 + margin_y,
        DisplayEdge::Bottom => point.1 - margin_y,
        _ => point.1,
    };
    (
        inward_x.clamp(margin_x, width - 1 - margin_x),
        inward_y.clamp(margin_y, height - 1 - margin_y),
    )
}

/// Whether `point` sits on the 1px contour of `segment`.
fn point_on_segment(segment: EdgeSegment, point: (i32, i32)) -> bool {
    if segment.is_empty() {
        return false;
    }
    let (on_axis, cross) = match segment.edge {
        DisplayEdge::Left | DisplayEdge::Right => (point.0 == segment.coordinate, point.1),
        DisplayEdge::Top | DisplayEdge::Bottom => (point.1 == segment.coordinate, point.0),
    };
    on_axis && cross >= segment.start && cross < segment.end
}

/// Interpolates the pointer path against a hot-zone contour. Returns the
/// crossing point when the path enters the segment from the display side;
/// `None` when no crossing happened.
fn crossed_segment(
    segment: EdgeSegment,
    previous: (i32, i32),
    current: (i32, i32),
) -> Option<(i32, i32)> {
    if segment.is_empty() {
        return None;
    }
    let (previous_axis, current_axis) = match segment.edge {
        DisplayEdge::Left | DisplayEdge::Right => (previous.0, current.0),
        DisplayEdge::Top | DisplayEdge::Bottom => (previous.1, current.1),
    };
    let enters_from_interior = match segment.edge {
        DisplayEdge::Left | DisplayEdge::Top => previous_axis > segment.coordinate,
        DisplayEdge::Right | DisplayEdge::Bottom => previous_axis < segment.coordinate,
    };
    let reached = match segment.edge {
        DisplayEdge::Left | DisplayEdge::Top => current_axis <= segment.coordinate,
        DisplayEdge::Right | DisplayEdge::Bottom => current_axis >= segment.coordinate,
    };
    if !enters_from_interior || !reached {
        return None;
    }

    let (previous_cross, current_cross) = match segment.edge {
        DisplayEdge::Left | DisplayEdge::Right => (previous.1, current.1),
        DisplayEdge::Top | DisplayEdge::Bottom => (previous.0, current.0),
    };
    let axis_delta = f64::from(current_axis - previous_axis);
    let fraction = if axis_delta == 0.0 {
        1.0
    } else {
        (f64::from(segment.coordinate - previous_axis) / axis_delta).clamp(0.0, 1.0)
    };
    let cross = (f64::from(previous_cross) + f64::from(current_cross - previous_cross) * fraction)
        .round() as i32;
    if cross < segment.start || cross >= segment.end {
        return None;
    }
    Some(match segment.edge {
        DisplayEdge::Left | DisplayEdge::Right => (segment.coordinate, cross),
        DisplayEdge::Top | DisplayEdge::Bottom => (cross, segment.coordinate),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command as ProcessCommand, Stdio};
    use std::time::Instant as StdInstant;
    use x11::xtest;

    fn segment(edge: DisplayEdge, coordinate: i32, start: i32, end: i32) -> EdgeSegment {
        EdgeSegment {
            edge,
            rect_index: 0,
            start,
            end,
            coordinate,
        }
    }

    #[test]
    fn crossing_requires_entering_from_the_display_side() {
        let left = segment(DisplayEdge::Left, 0, 0, 100);
        assert_eq!(
            crossed_segment(left, (5, 40), (0, 40)),
            Some((0, 40)),
            "straight-in crossing"
        );
        assert_eq!(
            crossed_segment(left, (20, 10), (-20, 50)),
            Some((0, 30)),
            "fast diagonal path interpolates the cross axis"
        );
        assert_eq!(
            crossed_segment(left, (0, 40), (0, 41)),
            None,
            "already on the edge"
        );
        assert_eq!(
            crossed_segment(left, (0, 40), (5, 40)),
            None,
            "moving back inside is not a crossing"
        );
        assert_eq!(
            crossed_segment(left, (5, 150), (0, 150)),
            None,
            "outside the segment range"
        );
    }

    #[test]
    fn crossing_respects_edges_that_point_the_other_way() {
        let right = segment(DisplayEdge::Right, 1919, 0, 1080);
        assert_eq!(
            crossed_segment(right, (1900, 500), (1919, 500)),
            Some((1919, 500))
        );
        assert_eq!(crossed_segment(right, (1919, 500), (1900, 500)), None);

        let top = segment(DisplayEdge::Top, 0, 0, 800);
        assert_eq!(crossed_segment(top, (100, 5), (100, 0)), Some((100, 0)));
    }

    #[test]
    fn safe_anchor_keeps_room_on_every_side() {
        let screen = (800, 600);
        assert_eq!(safe_anchor((0, 300), DisplayEdge::Left, screen), (128, 300));
        assert_eq!(
            safe_anchor((799, 300), DisplayEdge::Right, screen),
            (671, 300)
        );
        assert_eq!(safe_anchor((400, 0), DisplayEdge::Top, screen), (400, 128));
        assert_eq!(
            safe_anchor((400, 599), DisplayEdge::Bottom, screen),
            (400, 471)
        );
        // Corner crossing: the cross axis is clamped away from the other
        // boundary too, so diagonal push keeps working.
        assert_eq!(safe_anchor((0, 0), DisplayEdge::Top, screen), (128, 128));
        // Tiny screens collapse the margin rather than panicking.
        assert_eq!(safe_anchor((0, 0), DisplayEdge::Left, (1, 1)), (0, 0));
    }

    #[test]
    fn point_on_segment_matches_the_contour_pixel() {
        let bottom = segment(DisplayEdge::Bottom, 599, 0, 800);
        assert!(point_on_segment(bottom, (799, 599)));
        assert!(!point_on_segment(bottom, (800, 599)), "exclusive end");
        assert!(!point_on_segment(bottom, (400, 598)), "one pixel inside");
    }

    #[test]
    fn modifier_families_map_to_both_sides() {
        assert!(modifier_matches(
            CrossingModifier::Control,
            scancode::Linux::KeyRightCtrl
        ));
        assert!(modifier_matches(
            CrossingModifier::Super,
            scancode::Linux::KeyLeftMeta
        ));
        assert!(!modifier_matches(
            CrossingModifier::Alt,
            scancode::Linux::KeyLeftCtrl
        ));
        assert!(is_modifier(scancode::Linux::KeyRightmeta));
        assert!(!is_modifier(scancode::Linux::KeyA));
    }

    struct Xvfb {
        child: Child,
        display: String,
    }

    impl Drop for Xvfb {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn start_xvfb() -> Option<Xvfb> {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT_DISPLAY: AtomicU32 = AtomicU32::new(90);
        for _ in 0..30 {
            let number = NEXT_DISPLAY.fetch_add(1, Ordering::Relaxed);
            if std::path::Path::new(&format!("/tmp/.X11-unix/X{number}")).exists() {
                continue;
            }
            let display = format!(":{number}");
            let child = ProcessCommand::new("Xvfb")
                .args([&display, "-screen", "0", "800x600x24", "-nolisten", "tcp"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let xvfb = Xvfb { child, display };
            if wait_for_display(&xvfb.display) {
                return Some(xvfb);
            }
        }
        None
    }

    fn wait_for_display(display: &str) -> bool {
        let name = CString::new(display).expect("display name");
        let deadline = StdInstant::now() + Duration::from_secs(5);
        while StdInstant::now() < deadline {
            let dpy = unsafe { xlib::XOpenDisplay(name.as_ptr()) };
            if !dpy.is_null() {
                unsafe { xlib::XCloseDisplay(dpy) };
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    struct TestDisplay(*mut xlib::Display);

    impl TestDisplay {
        fn open(name: &str) -> Self {
            let name = CString::new(name).expect("display name");
            let display = unsafe { xlib::XOpenDisplay(name.as_ptr()) };
            assert!(!display.is_null(), "open {name:?}");
            Self(display)
        }

        fn screen(&self) -> c_int {
            unsafe { xlib::XDefaultScreen(self.0) }
        }

        fn move_pointer(&self, x: i32, y: i32) {
            unsafe { xtest::XTestFakeMotionEvent(self.0, self.screen(), x, y, 0) };
            unsafe { xlib::XFlush(self.0) };
        }

        fn button(&self, button: u32, pressed: bool) {
            unsafe { xtest::XTestFakeButtonEvent(self.0, button, c_int::from(pressed), 0) };
            unsafe { xlib::XFlush(self.0) };
        }

        fn key(&self, keycode: u32, pressed: bool) {
            unsafe { xtest::XTestFakeKeyEvent(self.0, keycode, c_int::from(pressed), 0) };
            unsafe { xlib::XFlush(self.0) };
        }

        fn pointer(&self) -> (i32, i32) {
            let mut root_return: xlib::Window = 0;
            let mut child_return: xlib::Window = 0;
            let (mut rx, mut ry, mut wx, mut wy) = (0, 0, 0, 0);
            let mut mask: c_uint = 0;
            unsafe {
                xlib::XQueryPointer(
                    self.0,
                    xlib::XDefaultRootWindow(self.0),
                    &mut root_return,
                    &mut child_return,
                    &mut rx,
                    &mut ry,
                    &mut wx,
                    &mut wy,
                    &mut mask,
                );
            }
            (rx, ry)
        }
    }

    impl Drop for TestDisplay {
        fn drop(&mut self) {
            unsafe { xlib::XCloseDisplay(self.0) };
        }
    }

    async fn next_event(
        capture: &mut X11InputCapture,
    ) -> Option<Result<(Position, CaptureEvent), CaptureError>> {
        use futures::StreamExt;
        tokio::time::timeout(Duration::from_secs(2), capture.next())
            .await
            .ok()
            .flatten()
    }

    async fn expect_no_event(capture: &mut X11InputCapture) {
        use futures::StreamExt;
        if tokio::time::timeout(Duration::from_millis(150), capture.next())
            .await
            .is_ok()
        {
            panic!("unexpected capture event");
        }
    }

    async fn wait_for_begin(capture: &mut X11InputCapture) -> (Position, CaptureEvent) {
        match next_event(capture).await {
            Some(Ok((pos, event @ CaptureEvent::Begin { .. }))) => (pos, event),
            Some(Ok((_, event))) => panic!("expected Begin, got {event:?}"),
            Some(Err(e)) => panic!("capture error: {e}"),
            None => panic!("capture stream closed"),
        }
    }

    async fn wait_for_input(capture: &mut X11InputCapture) -> (Position, Event) {
        match next_event(capture).await {
            Some(Ok((pos, CaptureEvent::Input(event)))) => (pos, event),
            Some(Ok((_, event))) => panic!("expected input, got {event:?}"),
            Some(Err(e)) => panic!("capture error: {e}"),
            None => panic!("capture stream closed"),
        }
    }

    #[tokio::test]
    async fn xvfb_capture_edge_begin_input_and_release() {
        let Some(xvfb) = start_xvfb() else {
            eprintln!("skipping X11 capture integration test: Xvfb not available");
            return;
        };
        let injection = TestDisplay::open(&xvfb.display);
        let mut capture = X11InputCapture::with_display(Some(&xvfb.display)).expect("capture");

        assert_eq!(capture.display_bounds(), Some((800, 600)));
        assert_eq!(capture.display_origin(), (0, 0));

        capture.create(Position::Left).await.expect("create");
        injection.move_pointer(400, 300);
        tokio::time::sleep(Duration::from_millis(100)).await;
        expect_no_event(&mut capture).await;

        injection.move_pointer(0, 300);
        let (pos, event) = wait_for_begin(&mut capture).await;
        assert_eq!(pos, Position::Left);
        match event {
            CaptureEvent::Begin {
                cursor,
                normalized_cursor,
            } => {
                assert_eq!(cursor, Some((0, 300)));
                let normalized = normalized_cursor.expect("normalized cursor");
                assert!(normalized.0.abs() < f32::EPSILON);
                assert!((normalized.1 - 0.5).abs() < 0.01);
            }
            other => panic!("unexpected begin {other:?}"),
        }

        // The pointer is parked inside the screen, not on the clamped edge:
        // continuing to push outward still produces motion events.
        let anchor = injection.pointer();
        assert_eq!(anchor, (128, 300));

        injection.move_pointer(anchor.0 - 10, anchor.1);
        let (_, event) = wait_for_input(&mut capture).await;
        match event {
            Event::Pointer(PointerEvent::Motion { dx, dy, .. }) => {
                assert_eq!((dx, dy), (-10.0, 0.0), "outward push is forwarded");
            }
            other => panic!("expected motion, got {other:?}"),
        }
        assert_eq!(injection.pointer(), anchor, "pointer returns to the anchor");

        // A second move after the warp must be measured from the anchor, not
        // from the pre-warp event position (which would drop the first axis).
        tokio::time::sleep(Duration::from_millis(40)).await;
        injection.move_pointer(anchor.0 + 30, anchor.1 + 40);
        let (_, event) = wait_for_input(&mut capture).await;
        match event {
            Event::Pointer(PointerEvent::Motion { dx, dy, .. }) => {
                assert_eq!((dx, dy), (30.0, 40.0));
            }
            other => panic!("expected motion, got {other:?}"),
        }
        assert_eq!(injection.pointer(), anchor, "pointer returns to the anchor");

        injection.button(1, true);
        let (_, event) = wait_for_input(&mut capture).await;
        assert!(matches!(
            event,
            Event::Pointer(PointerEvent::Button {
                button: BTN_LEFT,
                state: 1,
                ..
            })
        ));
        injection.button(1, false);
        let (_, event) = wait_for_input(&mut capture).await;
        assert!(matches!(
            event,
            Event::Pointer(PointerEvent::Button {
                button: BTN_LEFT,
                state: 0,
                ..
            })
        ));

        injection.button(SCROLL_UP, true);
        let (_, event) = wait_for_input(&mut capture).await;
        assert_eq!(
            event,
            Event::Pointer(PointerEvent::AxisDiscrete120 {
                axis: 0,
                value: -120
            })
        );
        injection.button(SCROLL_UP, false);

        // X keycode 38 is evdev scancode 30 (KEY_A).
        injection.key(38, true);
        let (_, event) = wait_for_input(&mut capture).await;
        assert!(matches!(
            event,
            Event::Keyboard(KeyboardEvent::Key {
                key: 30,
                state: 1,
                ..
            })
        ));
        injection.key(38, false);
        let (_, event) = wait_for_input(&mut capture).await;
        assert!(matches!(
            event,
            Event::Keyboard(KeyboardEvent::Key {
                key: 30,
                state: 0,
                ..
            })
        ));

        capture.release(Some((600, 400))).await.expect("release");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(injection.pointer(), (600, 400));

        // The pointer is away from the edge now: no recapture.
        expect_no_event(&mut capture).await;
        injection.move_pointer(500, 400);
        tokio::time::sleep(Duration::from_millis(50)).await;
        expect_no_event(&mut capture).await;
    }

    #[tokio::test]
    async fn xvfb_crossing_modifier_gates_capture_and_seeds_held_keys() {
        let Some(xvfb) = start_xvfb() else {
            eprintln!("skipping X11 capture integration test: Xvfb not available");
            return;
        };
        let injection = TestDisplay::open(&xvfb.display);
        let mut capture = X11InputCapture::with_display(Some(&xvfb.display)).expect("capture");

        capture.create(Position::Left).await.expect("create");
        capture
            .set_crossing_modifier(Position::Left, Some(CrossingModifier::Control))
            .await
            .expect("modifier");

        injection.move_pointer(400, 300);
        tokio::time::sleep(Duration::from_millis(100)).await;
        injection.move_pointer(0, 200);
        expect_no_event(&mut capture).await;

        // Control_L is X keycode 37 (evdev 29).
        injection.key(37, true);
        let (pos, _) = wait_for_begin(&mut capture).await;
        assert_eq!(pos, Position::Left);

        // The held modifier is replayed so a chord started before the
        // crossing works on the peer.
        let (_, event) = wait_for_input(&mut capture).await;
        assert!(matches!(
            event,
            Event::Keyboard(KeyboardEvent::Key {
                key: 29,
                state: 1,
                ..
            })
        ));

        capture.release(None).await.expect("release");
        injection.key(37, false);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    #[tokio::test]
    async fn xvfb_corner_hot_zone_uses_the_adjacent_edge_half() {
        let Some(xvfb) = start_xvfb() else {
            eprintln!("skipping X11 capture integration test: Xvfb not available");
            return;
        };
        let injection = TestDisplay::open(&xvfb.display);
        let mut capture = X11InputCapture::with_display(Some(&xvfb.display)).expect("capture");

        capture.create(Position::TopLeft).await.expect("create");
        injection.move_pointer(400, 300);
        tokio::time::sleep(Duration::from_millis(100)).await;

        // The right half of the top edge belongs to a top-right client, not
        // this corner.
        injection.move_pointer(700, 0);
        expect_no_event(&mut capture).await;

        injection.move_pointer(700, 200);
        tokio::time::sleep(Duration::from_millis(50)).await;
        injection.move_pointer(300, 0);
        let (pos, _) = wait_for_begin(&mut capture).await;
        assert_eq!(pos, Position::TopLeft);

        capture.release(None).await.expect("release");
    }
}
