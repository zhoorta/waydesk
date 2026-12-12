//! waydesk-server: an RDP server on IronRDP for a sway desktop.
//! Each connection gets its own headless output (client size and scale), captured with wlr-screencopy,
//! sent as H.264 over the graphics pipeline (bitmap updates as a fallback), with keyboard and pointer injected.

mod adminaction;
mod admininfo;
mod allow;
mod audio;
mod audit;
mod auth;
mod capture;
mod capture_ext;
mod base64;
mod clipboard;
mod clipimage;
mod compositor;
mod configcheck;
mod cursors;
#[cfg(feature = "vaapi")]
mod dmabuf;
mod egfx;
mod encode;
#[cfg(feature = "vaapi")]
mod encode_va;
#[cfg(feature = "nvenc")]
mod encode_nv;
mod encoder;
mod fdpass;
mod gateway;
mod gpu;
mod gpuplace;
mod gpuroles;
mod greeter;
mod helper;
mod helperclient;
mod input;
mod link;
mod memory;
mod preauth;
mod proto;
#[cfg(any(feature = "vaapi", feature = "nvenc"))]
mod qp;
mod session;
mod compact;
mod sessionshot;
mod sessionstatus;
mod sessionaudio;
mod sessionclip;
mod sessionfiles;
mod spawn;
mod tcpinfo;
mod tickets;
#[cfg(feature = "vaapi")]
mod vpp;
mod webstream;
mod worker;

use std::num::{NonZeroU16, NonZeroUsize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use ironrdp_server::{
    BitmapUpdate, Credentials, DesktopSize, DisplayUpdate, KeyboardEvent, MouseEvent, PixelFormat, RGBAPointer, RdpServer, Refusal,
    RdpServerDisplay, RdpServerDisplayUpdates, RdpServerInputHandler, TlsIdentityCtx,
};
use tracing::{error, info, warn};

use link::{Event, Link};
use proto::{Down, FrameKind};

/// Frames the session may send before the client acknowledges anything, in bitmap mode (the pipeline hands out its
/// own credits in H.264 mode).
const BITMAP_CREDITS: u16 = 3;

struct Updates {
    link: Arc<Link>,
    egfx: Option<EgfxLink>,
    start: std::time::Instant,
    /// Picture size this object was made for.
    size: (u16, u16),
    mode: Mode,
    max_qp: u8,
    /// The client was told to hide its own pointer.
    pointer_hidden: bool,
    /// What the client's pointer looks like: the shape an application asked for (a cursor name, see `cursors`), or the picture it drew.
    pointer: PointerShape,
}

enum PointerShape {
    Named(String),
    Image { hot_x: u16, hot_y: u16, width: u16, height: u16, data: Vec<u8> },
}

impl PointerShape {
    fn pointer(&self) -> RGBAPointer {
        match self {
            PointerShape::Named(name) => cursors::pointer(name),
            PointerShape::Image { hot_x, hot_y, width, height, data } => cursors::pointer_from_image(*hot_x, *hot_y, *width, *height, data),
        }
    }
}

struct EgfxLink {
    st: Arc<egfx::EgfxState>,
    out: egfx::Out,
}

#[derive(PartialEq)]
enum Mode {
    /// Waiting to see whether the client opens the graphics pipeline.
    Undecided,
    H264,
    Bitmaps,
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for Updates {
    async fn next_update(&mut self) -> anyhow::Result<Option<DisplayUpdate>> {
        loop {
            // By default the client draws the pointer (the picture has none): say which one, the default arrow. With
            // WAYDESK_CURSOR=server the cursor is in the picture, so the client's own is made invisible: with both there are
            // two, and the one in the picture is a network round trip behind.
            if !self.pointer_hidden {
                self.pointer_hidden = true;
                return Ok(Some(if capture::cursor_in_picture() {
                    // A pointer shape with nothing in it: the Windows App did not take the "hidden pointer" update.
                    DisplayUpdate::RGBAPointer(RGBAPointer { cache_index: 0, width: 32, height: 32, hot_x: 0, hot_y: 0, data: vec![0; 32 * 32 * 4] })
                } else {
                    // The default pointer is left to the client, and FreeRDP draws nothing for it: give a pointer to draw, in the shape asked for.
                    DisplayUpdate::RGBAPointer(self.pointer.pointer())
                }));
            }
            // Graphics pipeline first: it is what the Windows App is built around. Give the client a
            // few seconds to open it before falling back to the old bitmap updates.
            if self.mode == Mode::Undecided {
                match &self.egfx {
                    Some(l) if l.st.is_ready() => self.mode = Mode::H264, // credits come with the pipeline
                    Some(_) if self.start.elapsed() < std::time::Duration::from_secs(4) => {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        continue;
                    }
                    _ => {
                        self.mode = Mode::Bitmaps;
                        self.link.send(Down::UseBitmaps);
                        self.link.send(Down::Credit { frames: BITMAP_CREDITS });
                    }
                }
            }

            // The client forgets its pointer shape when it activates the display again (after a resize, for one): say it again
            // from time to time, it is a few KB.
            let received = tokio::time::timeout(std::time::Duration::from_secs(2), async { self.link.events.lock().await.recv().await }).await;
            let event = match received {
                Ok(event) => event.unwrap_or(Event::Closed),
                Err(_) => {
                    // The client forgets the shape too: repeat the one in use (the empty pointer, or the shape).
                    self.pointer_hidden = false;
                    continue;
                }
            };
            match event {
                // An error here would be logged and retried at once, for ever; ending the updates ends the connection.
                Event::Closed => {
                    info!("the session process ended; closing this connection");
                    return Ok(None);
                }
                Event::Cursor(name) => {
                    if !matches!(&self.pointer, PointerShape::Named(n) if *n == name) {
                        info!(cursor = %name, "pointer shape changed");
                        self.pointer = PointerShape::Named(name);
                        self.pointer_hidden = false; // the pointer is sent again, in the new shape
                    }
                }
                Event::CursorImage { hot_x, hot_y, width, height, data } => {
                    info!(width, height, "pointer picture changed");
                    self.pointer = PointerShape::Image { hot_x, hot_y, width, height, data };
                    self.pointer_hidden = false;
                }
                Event::Resized(width, height) => {
                    if (width, height) != self.size {
                        info!(width, height, "telling the client to resize");
                        self.pointer_hidden = false; // sent again after the resize
                        return Ok(Some(DisplayUpdate::Resize(DesktopSize { width, height })));
                    }
                }
                Event::Frame { x, y, w, h, kind: FrameKind::H264, data } => {
                    let Some(link) = self.egfx.as_mut().filter(|_| self.mode == Mode::H264) else {
                        // A frame that was already on its way when we switched to bitmaps.
                        self.link.send(Down::Credit { frames: 1 });
                        continue;
                    };
                    match link.out.prepare()? {
                        egfx::Prepare::Ready => link.out.send_encoded(&data, capture::Rect { x: x.into(), y: y.into(), w: w.into(), h: h.into() }, self.max_qp)?,
                        egfx::Prepare::Unsupported => {
                            warn!("client has no AVC420; using bitmap updates");
                            self.mode = Mode::Bitmaps;
                            self.link.send(Down::UseBitmaps);
                            self.link.send(Down::Credit { frames: BITMAP_CREDITS + 1 });
                        }
                    }
                }
                Event::Frame { x, y, w, h, kind: FrameKind::Bgra, data } => {
                    self.link.send(Down::Credit { frames: 1 });
                    if self.mode != Mode::Bitmaps {
                        continue;
                    }
                    return Ok(Some(DisplayUpdate::Bitmap(BitmapUpdate {
                        x,
                        y,
                        width: NonZeroU16::new(w).context("empty damage")?,
                        height: NonZeroU16::new(h).context("empty damage")?,
                        format: PixelFormat::BgrA32,
                        data: data.into(),
                        stride: NonZeroUsize::new(usize::from(w) * 4).context("empty damage")?,
                    })));
                }
            }
        }
    }
}

/// The state of one connection. Every connection has its own `Slot`.
struct Slot {
    link: Mutex<Option<Arc<Link>>>,
    klid: AtomicU32,
    /// Scale the client asked for last, in percent.
    scale: AtomicU32,
    /// Size and scale the client asked for in its latest display layout, not applied yet.
    wanted: Mutex<Option<(u16, u16, u32)>>,
    /// A worker is applying resizes.
    applying: AtomicBool,
    /// The account that logged in (PAM logins only).
    user: Arc<Mutex<Option<auth::UserInfo>>>,
    /// The connection to the root helper, when logins and sessions go through it.
    helper: Option<Arc<helperclient::HelperConn>>,
    /// Why the helper refused a new session (`proto::REFUSED_*`), 0 when it did not.
    refused: AtomicU8,
    /// The login screen, while a client that sent no password has not signed in yet (see greeter.rs).
    greeter: Mutex<Option<greeter::Greeter>>,
    greeter_changed: tokio::sync::Notify,
    /// The latest display layout of a client still at the login screen.
    early_layout: Mutex<Option<ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout>>,
    /// The connection is over.
    closed: AtomicBool,
}

impl Slot {
    fn new(user: Arc<Mutex<Option<auth::UserInfo>>>, helper: Option<Arc<helperclient::HelperConn>>) -> Self {
        Self {
            user,
            helper,
            link: Mutex::new(None),
            klid: AtomicU32::new(0),
            scale: AtomicU32::new(100),
            wanted: Mutex::new(None),
            applying: AtomicBool::new(false),
            refused: AtomicU8::new(0),
            greeter: Mutex::new(None),
            greeter_changed: tokio::sync::Notify::new(),
            early_layout: Mutex::new(None),
            closed: AtomicBool::new(false),
        }
    }

    fn link(&self) -> Option<Arc<Link>> {
        self.link.lock().unwrap().clone()
    }

    /// Whether the client is still at the login screen.
    fn signing_in(&self) -> bool {
        self.greeter.lock().unwrap().is_some()
    }

    /// The session, once someone who is at the login screen has signed in; `None` when the connection ends first.
    async fn when_linked(&self) -> Option<Arc<Link>> {
        while !self.closed.load(Ordering::Acquire) {
            if let Some(link) = self.link() {
                return Some(link);
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        None
    }
}

/// Applies the client's wanted sizes one at a time, waiting a moment so that dragging a window edge,
/// which sends a layout for every step, ends in one resize.
async fn resize_worker(slot: Arc<Slot>) {
    loop {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            let Some((w, h, scale)) = slot.wanted.lock().unwrap().take() else { break };
            let Some(link) = slot.link() else { continue };
            if link.size() == session::clamp_size(w, h) {
                continue;
            }
            let finished = link.resized.notified();
            link.send(Down::Resize { width: w, height: h, scale_percent: scale as u16 });
            // The session answers when the output has its new size; the running `Updates` then tells the client.
            if tokio::time::timeout(std::time::Duration::from_secs(5), finished).await.is_err() {
                error!("the session did not finish resizing in 5 s");
            }
            // Let the client finish reactivating before the next resize.
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        slot.applying.store(false, Ordering::Release);
        // A layout may have arrived between the last check and clearing the flag.
        if slot.wanted.lock().unwrap().is_some() && !slot.applying.swap(true, Ordering::AcqRel) {
            continue;
        }
        break;
    }
}

/// How to start a session process.
struct Config {
    exe: PathBuf,
    args: Vec<String>,
    /// Base name of the session workspaces.
    workspace: String,
    /// Sessions run as the account that logged in, each in a sway of its own.
    per_user: bool,
}

#[derive(Clone)]
struct Handler {
    slot: Arc<Slot>,
    cfg: Arc<Config>,
    egfx: Option<(Arc<egfx::EgfxState>, encode::Tuning)>,
}

impl Handler {
    fn send(&self, cmd: input::Cmd) {
        let Some(link) = self.slot.link() else { return };
        link.send(match cmd {
            input::Cmd::Key { code, pressed } => Down::Key { code, pressed },
            input::Cmd::Move { x, y } => Down::PointerMove { x, y },
            input::Cmd::Button { code, pressed } => Down::Button { code, pressed },
            input::Cmd::Wheel { vertical, horizontal } => Down::Wheel { vertical, horizontal },
            input::Cmd::SetExtent { .. } | input::Cmd::SetLayout(_) => return,
        });
    }
}

impl Handler {
    /// The picture of the connection's session, for the client.
    fn session_updates(&self) -> anyhow::Result<Updates> {
        let link = self.slot.link().context("no session for this connection")?;
        // New connection: the client has nothing yet, and drops what it is sent before it is ready.
        // Ask for the whole picture a few times while it comes up (the DisplayControl layout below is the real signal).
        link.send(Down::RequestFull);
        let timers = link.clone();
        tokio::spawn(async move {
            for secs in [1u64, 2, 4, 8] {
                tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
                timers.send(Down::RequestFull);
            }
        });
        let size = link.size();
        // After a resize the session starts again from zero credits (frames in flight died with the reactivation) and
        // the channel stays up, so nothing grants new ones: without this a still picture never gets going again.
        // A new connection gets its first credits when the channel reports ready.
        if let Some((st, _)) = &self.egfx {
            if st.is_ready() {
                st.reset_credits();
            }
        }
        let egfx = self.egfx.as_ref().map(|(st, _)| EgfxLink { st: st.clone(), out: egfx::Out::new(st.clone(), size.0, size.1) });
        let max_qp = self.egfx.as_ref().map_or(0, |(_, t)| t.max_qp.clamp(1, 51));
        Ok(Updates { link, egfx, start: std::time::Instant::now(), size, mode: Mode::Undecided, max_qp, pointer_hidden: false, pointer: PointerShape::Named("default".into()) })
    }

    /// Starts the session of the account that signed in, at this size.
    async fn start_session(&self, client_size: DesktopSize) -> DesktopSize {
        let klid = self.slot.klid.load(Ordering::Relaxed);
        info!(?client_size, klid = format!("{klid:#06x}"), "starting a session process");
        if let Some(helper) = self.slot.helper.clone() {
            // The root helper starts the session as the account that logged in and hands us its socket.
            let started = tokio::task::spawn_blocking(move || helper.start_session()).await;
            let result = match started {
                Ok(Ok(stream)) => Link::from_helper(stream, (client_size.width, client_size.height), klid).await,
                Ok(Err(e)) => Err(e),
                Err(e) => Err(e.into()),
            };
            return match result {
                Ok(link) => {
                    if let Some((st, tuning)) = &self.egfx {
                        let to = link.clone();
                        st.set_credit_sink(Box::new(move |frames| to.send(Down::Credit { frames })));
                        let to = link.clone();
                        st.set_bitrate_sink(tuning.bitrate, Box::new(move |bps| to.send(Down::Bitrate { bps })));
                    }
                    let (width, height) = link.size();
                    *self.slot.link.lock().unwrap() = Some(link);
                    DesktopSize { width, height }
                }
                Err(e) => {
                    error!("cannot create session: {e:#}");
                    if let Some(r) = e.downcast_ref::<helperclient::SessionRefused>() {
                        self.slot.refused.store(r.reason, Ordering::Relaxed);
                    }
                    client_size
                }
            };
        }
        let user = if self.cfg.per_user { self.slot.user.lock().unwrap().clone() } else { None };
        if self.cfg.per_user && user.is_none() {
            error!("no account for this connection");
            return client_size;
        }
        match Link::spawn(&self.cfg.exe, &self.cfg.args, &self.cfg.workspace, (client_size.width, client_size.height), klid, user.as_ref(), self.cfg.per_user).await {
            Ok(link) => {
                if let Some((st, tuning)) = &self.egfx {
                    let to = link.clone();
                    st.set_credit_sink(Box::new(move |frames| to.send(Down::Credit { frames })));
                    let to = link.clone();
                    st.set_bitrate_sink(tuning.bitrate, Box::new(move |bps| to.send(Down::Bitrate { bps })));
                }
                let (width, height) = link.size();
                *self.slot.link.lock().unwrap() = Some(link);
                DesktopSize { width, height }
            }
            Err(e) => {
                error!("cannot create session: {e:#}");
                client_size
            }
        }
    }
}

/// The login screen, then the session's picture.
struct SigningIn {
    handler: Handler,
    drawn: u64,
    since: std::time::Instant,
    /// The graphics pipeline's surface and encoder, when the client opened one. The session takes over the surface.
    out: Option<egfx::Out>,
    encoder: Option<encode::H264>,
    /// The whole screen has gone out as bitmaps (a client without the pipeline then gets only the form).
    bitmaps_started: bool,
    session: Option<Updates>,
    /// No picture of the screen before this: whoever is typing has not signed in, and every picture costs the server time.
    next_picture: tokio::time::Instant,
}

impl SigningIn {
    /// One picture of the whole screen as a keyframe on the pipeline; false when the client takes no H.264.
    fn send_h264(&mut self, st: Arc<egfx::EgfxState>, tuning: encode::Tuning, p: &greeter::Picture) -> anyhow::Result<bool> {
        let out = self.out.get_or_insert_with(|| egfx::Out::new(st, p.w, p.h));
        if matches!(out.prepare()?, egfx::Prepare::Unsupported) {
            return Ok(false);
        }
        if self.encoder.is_none() {
            self.encoder = Some(encode::H264::new(p.w, p.h, tuning)?);
        }
        let encoder = self.encoder.as_mut().context("no encoder")?;
        encoder.force_keyframe();
        let (w, h) = (usize::from(p.w), usize::from(p.h));
        if let Some(data) = encoder.encode(&p.data, w, h)? {
            out.send_encoded(&data, capture::Rect { x: 0, y: 0, w: p.w.into(), h: p.h.into() }, tuning.max_qp.clamp(1, 51))?;
        }
        Ok(true)
    }
}

/// The shortest time between two pictures of the login screen.
const PICTURE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for SigningIn {
    async fn next_update(&mut self) -> anyhow::Result<Option<DisplayUpdate>> {
        loop {
            // Nothing below may lose its place when this future is dropped, which happens whenever something else is ready first.
            if let Some(session) = self.session.as_mut() {
                return session.next_update().await;
            }
            // The pause between pictures comes before the look at who has signed in: a running session is taken up in no time.
            tokio::time::sleep_until(self.next_picture).await;
            if self.handler.slot.link().is_some() && !self.handler.slot.signing_in() {
                let mut handler = self.handler.clone();
                let mut session = handler.session_updates()?;
                if let (Some(link), Some(out)) = (session.egfx.as_mut(), self.out.take()) {
                    link.out = out;
                }
                self.encoder = None;
                self.session = Some(session);
                if let Some(layout) = self.handler.slot.early_layout.lock().unwrap().take() {
                    handler.request_layout(layout);
                }
                continue;
            }
            // A client that uses the graphics pipeline (mstsc does) shows nothing sent as plain bitmaps once it is open: wait for it,
            // as the session's picture does.
            let pipeline = self.handler.egfx.as_ref().filter(|(st, _)| st.is_ready()).map(|(st, t)| (st.clone(), *t));
            if pipeline.is_none() && self.handler.egfx.is_some() && self.since.elapsed() < std::time::Duration::from_secs(4) {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                continue;
            }
            let picture = {
                let greeter = self.handler.slot.greeter.lock().unwrap();
                let Some(g) = greeter.as_ref() else { return Ok(None) };
                if g.tries >= greeter::MAX_TRIES {
                    info!("login screen: too many wrong attempts; closing this connection");
                    return Ok(None);
                }
                (g.revision != self.drawn).then(|| (g.revision, g.draw(pipeline.is_some() || !self.bitmaps_started)))
            };
            if let Some((revision, p)) = picture {
                self.drawn = revision;
                let began = tokio::time::Instant::now();
                self.next_picture = began + PICTURE_INTERVAL;
                if let Some((st, tuning)) = pipeline {
                    if self.send_h264(st, tuning, &p)? {
                        // A big screen takes long to encode: leave the thread to the other connections in proportion.
                        self.next_picture = began + PICTURE_INTERVAL.max(began.elapsed() * 8);
                        continue;
                    }
                }
                self.bitmaps_started = true;
                return Ok(Some(DisplayUpdate::Bitmap(BitmapUpdate {
                    x: p.x,
                    y: p.y,
                    width: NonZeroU16::new(p.w).context("empty screen")?,
                    height: NonZeroU16::new(p.h).context("empty screen")?,
                    format: PixelFormat::BgrA32,
                    stride: NonZeroUsize::new(usize::from(p.w) * 4).context("empty screen")?,
                    data: p.data.into(),
                })));
            }
            self.handler.slot.greeter_changed.notified().await;
        }
    }
}

impl Handler {
    /// A key while the login screen is up.
    fn sign_in_key(&self, event: KeyboardEvent) {
        let mut greeter = self.slot.greeter.lock().unwrap();
        let Some(g) = greeter.as_mut() else { return };
        let klid = self.slot.klid.load(Ordering::Relaxed);
        let layout = if klid == 0 { "us" } else { session::xkb_layout_for_klid(klid) };
        let submitted = match event {
            KeyboardEvent::Pressed { code, extended } | KeyboardEvent::Released { code, extended } => {
                input::evdev_code(code, extended).and_then(|code| g.key(code, matches!(event, KeyboardEvent::Pressed { .. }), layout))
            }
            KeyboardEvent::UnicodePressed(unit) => {
                g.unicode(unit);
                None
            }
            KeyboardEvent::Synchronize(flags) => {
                g.set_caps(flags.bits() & 0x4 != 0);
                None
            }
            KeyboardEvent::UnicodeReleased(_) => None,
        };
        let size = g.size;
        let validator = g.validator.clone();
        drop(greeter);
        self.slot.greeter_changed.notify_one();
        let Some((username, password)) = submitted else { return };
        let handler = self.clone();
        tokio::spawn(async move {
            let credentials = Credentials { username, password, domain: None };
            let accepted = matches!(validator.validate(&credentials).await, Ok(ironrdp_server::CredentialDecision::Accept));
            // The client left while the password was being checked: start nothing for it.
            if handler.slot.closed.load(Ordering::Acquire) {
                return;
            }
            let why = if !accepted {
                Some("Wrong account or password")
            } else {
                handler.start_session(DesktopSize { width: size.0, height: size.1 }).await;
                if handler.slot.closed.load(Ordering::Acquire) {
                    let link = handler.slot.link.lock().unwrap().take();
                    if let Some(link) = link {
                        link.shutdown().await;
                    }
                    return;
                }
                match (handler.slot.link().is_some(), handler.slot.refused.load(Ordering::Relaxed)) {
                    (true, _) => None,
                    (false, proto::REFUSED_MEMORY) => Some("The server is short of memory"),
                    (false, _) => Some("The session did not start"),
                }
            };
            let mut greeter = handler.slot.greeter.lock().unwrap();
            match why {
                Some(why) => {
                    if let Some(g) = greeter.as_mut() {
                        g.failed(why);
                    }
                }
                None => *greeter = None,
            }
            drop(greeter);
            handler.slot.greeter_changed.notify_one();
        });
    }
}

#[async_trait::async_trait]
impl RdpServerDisplay for Handler {
    async fn size(&mut self) -> DesktopSize {
        match self.slot.link() {
            Some(l) => {
                let (width, height) = l.size();
                DesktopSize { width, height }
            }
            None => DesktopSize { width: 1680, height: 1050 },
        }
    }

    /// A client is connecting with this desktop size: give it a session of exactly that size.
    async fn request_initial_size(&mut self, client_size: DesktopSize) -> DesktopSize {
        // Also called again when the client is reactivated after a resize: the session already exists then.
        if let Some(link) = self.slot.link() {
            let (width, height) = link.size();
            return DesktopSize { width, height };
        }
        // Nobody has signed in yet: no session, only the login screen at the client's size.
        if let Some(g) = self.slot.greeter.lock().unwrap().as_mut() {
            let (width, height) = session::clamp_size(client_size.width, client_size.height);
            g.size = (width, height);
            return DesktopSize { width, height };
        }
        self.start_session(client_size).await
    }

    /// Why there is no session, when the helper refused one on purpose: the client is told with an error code.
    fn refusal(&mut self) -> Option<Refusal> {
        match self.slot.refused.load(Ordering::Relaxed) {
            proto::REFUSED_MEMORY => Some(Refusal::OutOfMemory),
            proto::REFUSED_USERS => Some(Refusal::Denied),
            _ => None,
        }
    }

    async fn updates(&mut self) -> anyhow::Result<Box<dyn RdpServerDisplayUpdates>> {
        if self.slot.signing_in() {
            return Ok(Box::new(SigningIn { handler: self.clone(), drawn: 0, since: std::time::Instant::now(), out: None, encoder: None, bitmaps_started: false, session: None, next_picture: tokio::time::Instant::now() }));
        }
        Ok(Box::new(self.session_updates()?))
    }

    fn request_layout(&mut self, layout: ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout) {
        tracing::debug!(?layout, "client layout");
        if self.slot.signing_in() {
            *self.slot.early_layout.lock().unwrap() = Some(layout);
            return;
        }
        let Some(m) = layout.monitors().iter().find(|m| m.is_primary()).or(layout.monitors().first()) else { return };
        let (w, h) = m.dimensions();
        let scale = m.desktop_scale_factor().unwrap_or(100);
        let Some(link) = self.slot.link() else { return };
        info!(w, h, scale, "client display layout");
        let current = link.size();
        // A new scale applies at once; a new size waits a moment (see `resize_worker`).
        if self.slot.scale.swap(scale, Ordering::AcqRel) != scale {
            link.send(Down::Resize { width: current.0, height: current.1, scale_percent: scale as u16 });
        }
        let (w, h) = session::clamp_size(w.min(u32::from(u16::MAX)) as u16, h.min(u32::from(u16::MAX)) as u16);
        if (w, h) != current {
            *self.slot.wanted.lock().unwrap() = Some((w, h, scale));
            if !self.slot.applying.swap(true, Ordering::AcqRel) {
                tokio::spawn(resize_worker(self.slot.clone()));
            }
        }
    }
}

impl RdpServerInputHandler for Handler {
    fn keyboard(&mut self, event: KeyboardEvent) {
        if self.slot.signing_in() {
            self.sign_in_key(event);
            return;
        }
        match event {
            KeyboardEvent::Pressed { code, extended } | KeyboardEvent::Released { code, extended } => {
                let pressed = matches!(event, KeyboardEvent::Pressed { .. });
                match input::evdev_code(code, extended) {
                    Some(code) => self.send(input::Cmd::Key { code, pressed }),
                    None => tracing::debug!(code, extended, "unmapped scancode"),
                }
            }
            // The Windows App drops updates sent before it is ready; its first synchronise means it is.
            KeyboardEvent::Synchronize(_) => {
                if let Some(link) = self.slot.link() {
                    link.send(Down::RequestFull);
                }
            }
            other => tracing::debug!(?other, "keyboard event not handled"),
        }
    }

    fn keyboard_layout(&mut self, klid: u32) {
        self.slot.klid.store(klid, Ordering::Relaxed);
    }

    fn mouse(&mut self, event: MouseEvent) {
        use input::{Cmd, BTN_EXTRA, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE};
        let button = |code, pressed| Cmd::Button { code, pressed };
        match event {
            MouseEvent::Move { x, y } => self.send(Cmd::Move { x: x.into(), y: y.into() }),
            MouseEvent::LeftPressed => self.send(button(BTN_LEFT, true)),
            MouseEvent::LeftReleased => self.send(button(BTN_LEFT, false)),
            MouseEvent::RightPressed => self.send(button(BTN_RIGHT, true)),
            MouseEvent::RightReleased => self.send(button(BTN_RIGHT, false)),
            MouseEvent::MiddlePressed => self.send(button(BTN_MIDDLE, true)),
            MouseEvent::MiddleReleased => self.send(button(BTN_MIDDLE, false)),
            MouseEvent::Button4Pressed => self.send(button(BTN_SIDE, true)),
            MouseEvent::Button4Released => self.send(button(BTN_SIDE, false)),
            MouseEvent::Button5Pressed => self.send(button(BTN_EXTRA, true)),
            MouseEvent::Button5Released => self.send(button(BTN_EXTRA, false)),
            // 120 units per wheel notch.
            MouseEvent::VerticalScroll { value } => self.send(Cmd::Wheel { vertical: f64::from(value) / 120.0, horizontal: 0.0 }),
            MouseEvent::Scroll { x, y } => {
                // Some clients (FreeRDP SDL) send 16.16 fixed-point amounts here; plain wheel units are 120 per notch.
                let unit = |v: i32| if v.unsigned_abs() > 32768 { f64::from(v) / 65536.0 / 40.0 } else { f64::from(v) / 120.0 };
                self.send(Cmd::Wheel { vertical: unit(y), horizontal: unit(x) })
            }
            MouseEvent::RelMove { .. } => tracing::debug!("relative mouse move not handled"),
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_env("WAYDESK_LOG").unwrap_or_else(|_| "info".into()))
        .init();

    let mut args = std::env::args().skip(1);
    let (mut bind, mut cert, mut key) = ("127.0.0.1:3389".to_string(), None::<PathBuf>, None::<PathBuf>);
    let (mut layout, mut spawn_terminal) = ("us".to_string(), true);
    let (mut workspace, mut hook) = ("Remote".to_string(), None::<PathBuf>);
    let (mut no_egfx, mut bitrate, mut max_qp) = (false, 40_000_000u32, 20u8);
    // Kept for old command lines: every connection has its own session now, so nothing is replaced.
    let mut replace: Option<bool> = None;
    // Experiment: plain TLS login (the password travels inside TLS, no CredSSP/NLA). Off by default.
    let mut tls_only = false;
    // On by default; `--no-login-screen` or WAYDESK_LOGIN_SCREEN=off turns it off.
    let mut login_screen = !std::env::var("WAYDESK_LOGIN_SCREEN").is_ok_and(|v| v == "off" || v == "0");
    // "file": NLA with the user:password of --credentials. "pam": the account's own password, checked through PAM,
    // over plain TLS login (see auth.rs for what that trades away).
    let mut auth_mode = "file".to_string();
    let mut creds_file: Option<PathBuf> = None;
    // On by default (text only); `--no-clipboard` turns it off. It needs wl-clipboard in the session.
    let mut clipboard = true;
    // Files in the clipboard: `off` (default), `in` (client to session), `out` (session to client) or `both`. WAYDESK_CLIPBOARD_FILES in /etc/default/waydesk, or --clipboard-files.
    let mut files_mode = std::env::var("WAYDESK_CLIPBOARD_FILES").unwrap_or_default();
    let mut audio = true;
    let mut max_sessions = 64usize;
    // A second port, on this machine only, for the web gateway (`waydesk-web`): its connections start with a line that names the account the
    // gateway checked a code for and the client's real address (see gateway.rs). The key is the secret that line has to carry.
    let mut gateway_bind: Option<String> = None;
    let mut gateway_key: Option<String> = None;
    // Internal: run as the session process of one connection (started by the daemon, with a socket as fd 3).
    let mut worker = false;
    let mut own_sway = false;
    // The compositor of the sessions: sway, or hyprland (needs a GPU). WAYDESK_COMPOSITOR in /etc/default/waydesk, or --compositor.
    let mut compositor_name = std::env::var("WAYDESK_COMPOSITOR").unwrap_or_default();
    // One sway per logged-in account, started as that account (needs --auth pam, and root for other accounts).
    let mut per_user = false;
    let mut allow_users: Option<Vec<String>> = None;
    let mut require_group: Option<String> = None;
    // Source addresses that may connect (see `allow`): none given = loopback allows all, any other address only local networks.
    let mut allow_from: Option<String> = std::env::var("WAYDESK_ALLOW_FROM").ok();
    // The root helper (`--helper`), or the daemon using one (`--auth helper`).
    let mut run_helper = false;
    // The audit log (docs/AUDIT-DESIGN.md): where the helper writes it, and whether a login that cannot be written down is refused.
    let mut audit_log = PathBuf::from(audit::DEFAULT_PATH);
    let mut audit_required = false;
    let mut helper_socket = PathBuf::from("/run/waydesk/helper.sock");
    let mut daemon_user = "waydesk".to_string();
    let mut systemd_sessions = false;
    // A new session needs this much available memory (MB; automatic when not given, 0 = no check), and at most this many accounts
    // may have a session (0 = no limit). Accounts that already have one just reconnect.
    let mut min_available_mb: Option<u64> = None;
    let mut max_active_users = 0usize;
    // How long a session without a client lives (seconds, 0 = for ever), and whether it ends when the client leaves.
    let mut idle_timeout = 8 * 3600u64;
    let mut end_on_disconnect = false;
    // A session without a client this long (seconds, 0 = never) has its memory pushed out to swap (compact.rs).
    let mut compact_after = compact::DEFAULT_AFTER.as_secs();
    // Internal: where a persistent session registers (set by the helper).
    let mut register: Option<PathBuf> = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--bind" => bind = args.next().context("--bind needs a value")?,
            "--cert" => cert = args.next().map(PathBuf::from),
            "--key" => key = args.next().map(PathBuf::from),
            "--kb-layout" => layout = args.next().context("--kb-layout needs a value (used when the client announces none)")?,
            "--no-terminal" => spawn_terminal = false,
            "--workspace" => workspace = args.next().context("--workspace needs a name")?,
            // Started per session with WAYDESK_OUTPUT, WAYDESK_WORKSPACE and WAYDESK_INDEX set; stopped when it ends.
            "--session-hook" => hook = args.next().map(PathBuf::from),
            "--no-egfx" => no_egfx = true,
            "--session-worker" => worker = true,
            "--own-sway" => own_sway = true,
            "--compositor" => compositor_name = args.next().context("--compositor needs sway or hyprland")?,
            "--version" | "-V" => {
                println!("waydesk-server {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--helper" => run_helper = true,
            "--audit-log" => audit_log = PathBuf::from(args.next().context("--audit-log needs a path")?),
            "--audit-required" => audit_required = true,
            "--systemd-sessions" => systemd_sessions = true,
            "--min-available-mb" => min_available_mb = Some(args.next().context("--min-available-mb needs a number (0 = no check)")?.parse()?),
            "--max-active-users" => max_active_users = args.next().context("--max-active-users needs a number (0 = no limit)")?.parse()?,
            "--idle-timeout" => idle_timeout = args.next().context("--idle-timeout needs seconds")?.parse()?,
            "--end-on-disconnect" => end_on_disconnect = true,
            "--compact-after" => compact_after = args.next().context("--compact-after needs seconds (0: never)")?.parse()?,
            "--register" => register = args.next().map(PathBuf::from),
            "--helper-socket" => helper_socket = PathBuf::from(args.next().context("--helper-socket needs a path")?),
            "--daemon-user" => daemon_user = args.next().context("--daemon-user needs an account name")?,
            "--per-user" => per_user = true,
            "--allow-from" => allow_from = Some(args.next().context("--allow-from needs a list of addresses, ranges, private, loopback or any")?),
            "--require-group" => require_group = Some(args.next().context("--require-group needs a group name")?),
            "--allow-users" => allow_users = Some(args.next().context("--allow-users needs a comma separated list")?.split(',').map(str::to_owned).collect()),
            // A new connection ends the open one. It does so before the new client has logged in, so use
            // it only where reaching the port already means trust (loopback, SSH tunnel, VPN).
            "--tls-only" => tls_only = true,
            "--login-screen" => login_screen = true,
            "--no-login-screen" => login_screen = false,
            "--auth" => auth_mode = args.next().context("--auth needs file or pam")?,
            "--no-replace" => replace = Some(false),
            "--replace" => replace = Some(true),
            // First line "user:password" (split at the first colon). No built-in default credential.
            "--credentials" => creds_file = args.next().map(PathBuf::from),
            "--clipboard" => clipboard = true,
            "--no-clipboard" => clipboard = false,
            "--clipboard-files" => files_mode = args.next().context("--clipboard-files needs off, in, out or both")?,
            "--no-audio" => audio = false,
            "--gateway-bind" => gateway_bind = Some(args.next().context("--gateway-bind needs an address (loopback), for example 127.0.0.1:3390")?),
            "--gateway-key" => {
                let path = args.next().context("--gateway-key needs a file")?;
                let key = std::fs::read_to_string(&path).with_context(|| format!("cannot read the gateway key {path}"))?.trim().to_owned();
                anyhow::ensure!(key.len() >= 16 && !key.contains(char::is_whitespace), "{path}: the key must be one word of at least 16 characters");
                gateway_key = Some(key);
            }
            "--max-sessions" => max_sessions = args.next().context("--max-sessions needs a number")?.parse()?,
            "--bitrate" => bitrate = args.next().context("--bitrate needs a value")?.parse()?,
            "--quality" => max_qp = args.next().context("--quality needs a value (max QP, lower = better)")?.parse()?,
            other => anyhow::bail!("unknown argument {other}"),
        }
    }
    let compositor = compositor::select(&compositor_name)?;
    if worker {
        worker::prefer_private_bin();
        let tuning = (!no_egfx).then_some(encode::Tuning { bitrate, max_qp, fps: 30 });
        let opts = session::Options { default_layout: layout, spawn_terminal, workspace, hook };
        return worker::run(worker::Config { opts, tuning, own_sway, register, idle_timeout: std::time::Duration::from_secs(idle_timeout), end_on_disconnect, compact_after: std::time::Duration::from_secs(compact_after) }).await;
    }
    // What the session processes are started with.
    let mut worker_args = vec!["--kb-layout".to_string(), layout.clone(), "--workspace".into(), workspace.clone()];
    worker_args.extend(["--bitrate".to_string(), bitrate.to_string(), "--quality".into(), max_qp.to_string()]);
    if !spawn_terminal {
        worker_args.push("--no-terminal".into());
    }
    if no_egfx {
        worker_args.push("--no-egfx".into());
    }
    worker_args.extend(["--compositor".to_string(), compositor::name(compositor).to_string()]);
    worker_args.extend(["--idle-timeout".to_string(), idle_timeout.to_string()]);
    worker_args.extend(["--compact-after".to_string(), compact_after.to_string()]);
    if end_on_disconnect {
        worker_args.push("--end-on-disconnect".into());
    }
    if let Some(h) = &hook {
        worker_args.extend(["--session-hook".to_string(), h.display().to_string()]);
    }
    if run_helper {
        audit::init(&audit_log, "helper", true, audit_required);
        audit::event("audit.start", audit::Outcome::Ok).flag("required", audit_required).emit();
        let exe = std::env::current_exe().context("path of this program")?;
        // `waydesk-admin` next to this program (both are in /usr/bin when packaged), else where the packages put it.
        let admin_exe = Some(exe.with_file_name("waydesk-admin")).filter(|p| p.exists()).unwrap_or_else(|| PathBuf::from("/usr/bin/waydesk-admin"));
        return helper::run(helper::Config { socket: helper_socket, daemon_user, allow_users, require_group, exe, worker_args, workspace, systemd_sessions, min_available_mb, max_active_users, admin_exe, admin_socket: PathBuf::from("/run/waydesk-admin.sock") });
    }
    anyhow::ensure!(matches!(auth_mode.as_str(), "file" | "pam" | "helper"), "--auth must be file, pam or helper");
    anyhow::ensure!(!per_user || auth_mode == "pam", "--per-user needs --auth pam (the account comes from the login)");
    let via_helper = auth_mode == "helper";
    anyhow::ensure!(!via_helper || unsafe { libc::geteuid() } != 0, "--auth helper: the network daemon refuses to run as root (start waydesk-server --helper as root and this as an ordinary service account)");
    let pam = auth_mode == "pam";
    anyhow::ensure!(gateway_bind.is_some() == gateway_key.is_some(), "--gateway-bind and --gateway-key go together");
    anyhow::ensure!(gateway_bind.is_none() || pam || via_helper, "--gateway-bind needs --auth pam or helper: the account the gateway names has to be checked against a login");
    let tls_only = tls_only || pam || via_helper;
    let (username, password) = if pam || via_helper {
        (String::new(), String::new())
    } else {
        let f = creds_file.context("--credentials FILE is required with --auth file (first line user:password)")?;
        let text = std::fs::read_to_string(&f).with_context(|| format!("reading {}", f.display()))?;
        let line = text.lines().next().unwrap_or("");
        let (u, p) = line.split_once(':').context("credentials file must start with user:password")?;
        anyhow::ensure!(!u.is_empty() && p.len() >= 8, "credentials: empty user or password shorter than 8 characters");
        (u.to_string(), p.to_string())
    };
    let (cert, key) = cert.zip(key).context("--cert and --key are required (TLS is always on)")?;
    let identity = TlsIdentityCtx::init_from_paths(&cert, &key).context("TLS identity")?;
    let acceptor = identity.make_acceptor().context("TLS acceptor")?;

    if !matches!(files_mode.as_str(), "" | "off" | "in" | "out" | "both") {
        anyhow::bail!("--clipboard-files / WAYDESK_CLIPBOARD_FILES: {files_mode:?} is not off, in, out or both");
    }
    let common = Arc::new(Common {
        cfg: Arc::new(Config { exe: std::env::current_exe().context("path of this program")?, args: worker_args, workspace: workspace.clone(), per_user }),
        acceptor,
        pub_key: identity.pub_key,
        tls_only,
        login_screen,
        pam: if pam { Some(auth::PamPolicy::new("waydesk-server", allow_users, require_group)?) } else { None },
        credentials: (username, password),
        helper_socket: via_helper.then_some(helper_socket),
        egfx: (!no_egfx).then_some(encode::Tuning { bitrate, max_qp, fps: 30 }),
        clipboard,
        clipboard_files_in: clipboard && matches!(files_mode.as_str(), "in" | "both"),
        clipboard_files_out: clipboard && matches!(files_mode.as_str(), "out" | "both"),
        audio: audio && !per_user,
    });
    if let Some(p) = &common.pam {
        info!(user = p.running_user(), root = p.is_root(), per_user, "login: PAM service waydesk-server, plain TLS login (no NLA)");
        if p.is_root() {
            warn!("running as root: any ordinary account can log in and the whole daemon, including the network side, has root rights. Development only (see docs/MULTIUSER-DESIGN.md).");
        }
    }
    if per_user && audio {
        warn!("--per-user: sound is off (it needs the root helper: the sound is recorded in the account's own session)");
    }
    if replace == Some(true) {
        warn!("--replace is ignored: every connection now gets its own session");
    }

    let addr = bind.parse::<std::net::SocketAddr>().context("bad --bind address")?;
    let listener = tokio::net::TcpListener::bind(addr).await.with_context(|| format!("cannot listen on {addr}"))?;
    let allow = Arc::new(allow::Allow::from_config(allow_from.as_deref(), &addr).map_err(|e| anyhow::anyhow!("--allow-from / WAYDESK_ALLOW_FROM: {e}"))?);
    if !addr.ip().is_loopback() && allow.is_any() {
        warn!(%bind, "listening for any source address: the login is a password with no second factor, keep this port off the open internet (WAYDESK_ALLOW_FROM limits who may connect)");
    }
    let refusals = Arc::new(allow::RefusalLog::new());
    let permits = Arc::new(tokio::sync::Semaphore::new(max_sessions));
    let preauth = preauth::PreAuthLimiter::new();
    let refused_pre = Arc::new(allow::RefusalLog::new());
    info!(%bind, max_sessions, allowed = %allow_from.as_deref().unwrap_or(if addr.ip().is_loopback() { "any (loopback)" } else { "private" }), "waydesk-server listening");

    // One RDP server per connection, all on this thread: connections are independent and each owns a session.
    let local = tokio::task::LocalSet::new();
    if let (Some(bind), Some(key)) = (&gateway_bind, gateway_key) {
        let gaddr = bind.parse::<std::net::SocketAddr>().context("bad --gateway-bind address")?;
        anyhow::ensure!(gaddr.ip().is_loopback(), "--gateway-bind must be a loopback address: the key crosses it in the clear");
        let gl = tokio::net::TcpListener::bind(gaddr).await.with_context(|| format!("cannot listen on {gaddr}"))?;
        info!(bind = %gaddr, "waydesk-server listening for the web gateway");
        local.spawn_local(gateway_loop(gl, common.clone(), permits.clone(), Arc::new(key)));
    }
    local
        .run_until(async move {
            loop {
                let (stream, peer) = match listener.accept().await {
                    Ok(v) => v,
                    Err(e) => {
                        warn!("accept failed: {e}");
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        continue;
                    }
                };
                // Nothing is said to an address that is not allowed: no TLS, no login, no permit.
                if !allow.permits(peer.ip()) {
                    if let Some(more) = refusals.note() {
                        warn!(%peer, also_refused = more, "connection refused: the source address is not in the allowed list (WAYDESK_ALLOW_FROM)");
                    }
                    continue;
                }
                // Counts connections, not only logged-in ones: an unauthenticated flood can use up the permits.
                let Ok(permit) = permits.clone().try_acquire_owned() else {
                    warn!(%peer, "too many connections, refused");
                    continue;
                };
                // One address cannot hold every permit with connections that never log in.
                let Some(slot) = preauth.enter(peer.ip(), preauth::MAX_PRE_LOGIN_PER_SOURCE) else {
                    if let Some(more) = refused_pre.note() {
                        warn!(%peer, also_refused = more, "connection refused: {} connections from this address are waiting to log in", preauth::MAX_PRE_LOGIN_PER_SOURCE);
                    }
                    continue;
                };
                limit_stall(&stream, peer);
                let common = common.clone();
                tokio::task::spawn_local(async move {
                    serve(stream, peer, common, Some(slot), None).await;
                    drop(permit);
                });
            }
        })
        .await;
    Ok(())
}

/// A client that stops reading (frozen, or its network gone) leaves data in the send queue; the kernel's own limit for that is about
/// 15 minutes, and a client that still answers the zero-window probes keeps the connection for ever, with its task, buffers and slot.
/// This ends such a connection after STALL_LIMIT without progress, and probes idle ones so that a silent peer is noticed too.
const STALL_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

fn limit_stall(stream: &tokio::net::TcpStream, peer: std::net::SocketAddr) {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    let set = |level: libc::c_int, name: libc::c_int, value: libc::c_int| {
        let r = unsafe { libc::setsockopt(fd, level, name, (&value as *const libc::c_int).cast(), std::mem::size_of::<libc::c_int>() as libc::socklen_t) };
        if r != 0 {
            warn!(%peer, "cannot set socket option {name}: {}", std::io::Error::last_os_error());
        }
    };
    set(libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT, STALL_LIMIT.as_millis() as libc::c_int);
    set(libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 30);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 10);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 3);
    set_congestion_control(fd, peer);
}

/// The congestion control of the connection: BBR unless `WAYDESK_TCP_CONGESTION` names another one (empty: the system's default). On a link
/// that loses packets at random (wireless, mobile, a long way away) CUBIC takes every loss for congestion and ends up with a fraction of what
/// the link carries (measured: 0.3 Mbit/s against 2 to 4 with BBR, and stalls of a second after each loss that made typed letters arrive in
/// bursts); BBR does not. A process that is not root may only use what `net.ipv4.tcp_allowed_congestion_control` lists: the package adds bbr to it and
/// loads the module. Where it is not there the connection keeps the system's default.
fn set_congestion_control(fd: std::os::fd::RawFd, peer: std::net::SocketAddr) {
    static REPORTED: AtomicBool = AtomicBool::new(false);
    let name = std::env::var("WAYDESK_TCP_CONGESTION").unwrap_or_else(|_| "bbr".into());
    if name.is_empty() {
        return;
    }
    let r = unsafe { libc::setsockopt(fd, libc::IPPROTO_TCP, libc::TCP_CONGESTION, name.as_ptr().cast(), name.len() as libc::socklen_t) };
    if r != 0 && !REPORTED.swap(true, Ordering::Relaxed) {
        info!(%peer, "TCP congestion control {name} is not available ({}): connections keep the system's default", std::io::Error::last_os_error());
    }
}

/// How long a connection may take to log in.
const PRE_LOGIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// The same for a client at the login screen (`--login-screen`).
const LOGIN_SCREEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// What every connection shares (read only).
struct Common {
    cfg: Arc<Config>,
    acceptor: ironrdp_server::tokio_rustls::TlsAcceptor,
    pub_key: Vec<u8>,
    tls_only: bool,
    pam: Option<Arc<auth::PamPolicy>>,
    /// Logins and sessions come from the root helper at this socket.
    helper_socket: Option<PathBuf>,
    /// Show a login screen to a client that sends no password (`--login-screen`).
    login_screen: bool,
    credentials: (String, String),
    /// None = no graphics pipeline, bitmaps only.
    egfx: Option<encode::Tuning>,
    clipboard: bool,
    /// Accept files copied on the client (`--clipboard-files in`).
    clipboard_files_in: bool,
    /// Offer files the session copies to the client (`--clipboard-files out`).
    clipboard_files_out: bool,
    audio: bool,
}

/// Only one connection at a time can have sound: the virtual speaker is shared by the whole machine.
static AUDIO_BUSY: AtomicBool = AtomicBool::new(false);

struct AudioLease;

impl AudioLease {
    fn take() -> Option<Self> {
        (!AUDIO_BUSY.swap(true, Ordering::AcqRel)).then_some(Self)
    }
}

impl Drop for AudioLease {
    fn drop(&mut self) {
        AUDIO_BUSY.store(false, Ordering::Release);
    }
}

/// The web gateway's port: each connection starts with the line of gateway.rs, which names the account (the only one this connection may log in
/// as) and the client's address (which stands for the peer from then on, in the logs and in the login check's `source`).
async fn gateway_loop(listener: tokio::net::TcpListener, common: Arc<Common>, permits: Arc<tokio::sync::Semaphore>, key: Arc<String>) {
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                warn!("accept failed (gateway port): {e}");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            }
        };
        // The same permits as the main port: the gateway cannot use more of the machine than a direct client could.
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            warn!(%peer, "too many connections, refused (gateway port)");
            continue;
        };
        limit_stall(&stream, peer);
        let (common, key) = (common.clone(), key.clone());
        tokio::task::spawn_local(async move {
            let mut stream = stream;
            match read_gateway_line(&mut stream, &key).await {
                Ok(a) if a.stream => match common.helper_socket.clone() {
                    Some(helper) => webstream::serve(stream, a.ip, a.account, a.ticket.unwrap_or_default(), helper, common.egfx.map_or(40_000_000, |t| t.bitrate)).await,
                    None => warn!(%peer, "browser stream refused: it needs the root helper (--auth helper)"),
                },
                Ok(a) => serve(stream, std::net::SocketAddr::new(a.ip, 0), common, None, Some(a.account)).await,
                Err(why) => warn!(%peer, "connection on the gateway port refused: {why}"),
            }
            drop(permit);
        });
    }
}

/// Reads the gateway's first line, one byte at a time so that nothing after it is taken from the connection.
async fn read_gateway_line(stream: &mut tokio::net::TcpStream, key: &str) -> Result<gateway::Assertion, String> {
    use tokio::io::AsyncReadExt as _;
    let mut line = Vec::new();
    let read = async {
        let mut b = [0u8; 1];
        while line.len() < gateway::MAX_LINE {
            stream.read_exact(&mut b).await?;
            line.push(b[0]);
            if b[0] == b'\n' {
                break;
            }
        }
        Ok::<(), std::io::Error>(())
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), read).await.map_err(|_| "no line within 5 s".to_string())?.map_err(|e| e.to_string())?;
    let text = String::from_utf8(line).map_err(|_| "not text".to_string())?;
    gateway::parse(&text, key).map_err(str::to_string)
}

/// Lets a connection from the gateway log in as the account the gateway named, and no other.
struct BoundValidator {
    inner: Arc<dyn ironrdp_server::CredentialValidator>,
    account: String,
}

#[async_trait::async_trait]
impl ironrdp_server::CredentialValidator for BoundValidator {
    async fn validate(&self, credentials: &Credentials) -> Result<ironrdp_server::CredentialDecision, ironrdp_server::CredentialValidationError> {
        if credentials.username != self.account {
            warn!(named = %self.account, "login refused: the gateway named another account than the one logging in");
            return Ok(ironrdp_server::CredentialDecision::Reject);
        }
        self.inner.validate(credentials).await
    }
}

/// Lets a client that sends no password through to the login screen. Nothing is started until the screen's own check, by `inner`, passes.
struct LoginScreen {
    inner: Arc<dyn ironrdp_server::CredentialValidator>,
    slot: Arc<Slot>,
}

#[async_trait::async_trait]
impl ironrdp_server::CredentialValidator for LoginScreen {
    async fn validate(&self, credentials: &Credentials) -> Result<ironrdp_server::CredentialDecision, ironrdp_server::CredentialValidationError> {
        if !credentials.password.is_empty() {
            return self.inner.validate(credentials).await;
        }
        info!("the client sent no password: showing the login screen");
        *self.slot.greeter.lock().unwrap() = Some(greeter::Greeter::new(&credentials.username, self.inner.clone()));
        Ok(ironrdp_server::CredentialDecision::Accept)
    }
}

/// Runs one client from accept to disconnect, then removes its session. `bound_account`: the connection comes from the web gateway, which named
/// this account (see gateway.rs); the login must be for it. `pre_slot`: the pre-login slot of a direct connection (the gateway is trusted
/// and limits its own clients, so its connections have none).
async fn serve(stream: tokio::net::TcpStream, peer: std::net::SocketAddr, common: Arc<Common>, mut pre_slot: Option<preauth::PreAuthSlot>, bound_account: Option<String>) {
    let started = std::time::Instant::now();
    let login = Arc::new(Mutex::new(None));
    let helper = match &common.helper_socket {
        Some(path) => {
            let path = path.clone();
            match tokio::task::spawn_blocking(move || helperclient::HelperConn::connect(&path)).await {
                Ok(Ok(conn)) => Some(Arc::new(conn)),
                other => {
                    error!(%peer, "cannot reach the helper: {:?}", other.map(|r| r.err()));
                    return;
                }
            }
        }
        None => None,
    };
    let slot = Arc::new(Slot::new(login.clone(), helper.clone()));
    // Set when a login was accepted, whichever way logins are checked.
    let authed = Arc::new(AtomicBool::new(false));
    let egfx_state = Arc::new(egfx::EgfxState::default());
    {
        use std::os::fd::AsRawFd;
        egfx_state.set_socket(stream.as_raw_fd()); // the kernel tells what the link delivers (see egfx::Flow)
    }
    let handler = Handler {
        slot: slot.clone(),
        cfg: common.cfg.clone(),
        egfx: common.egfx.map(|tuning| (egfx_state.clone(), tuning)),
    };
    // With the root helper every account records in its own session; without it the machine has one speaker.
    let audio_lease = if common.audio && helper.is_none() { AudioLease::take() } else { None };
    if common.audio && helper.is_none() && audio_lease.is_none() {
        info!(%peer, "another session has the sound; this one is silent");
    }

    let validator: Option<Arc<dyn ironrdp_server::CredentialValidator>> = match (&common.pam, &helper) {
        (Some(p), _) => Some(Arc::new(auth::PamValidator::new(p.clone(), login.clone(), peer.ip().to_string()))),
        (None, Some(h)) => Some(Arc::new(helperclient::HelperValidator::new(h.clone(), peer.ip().to_string(), authed.clone()))),
        (None, None) => None,
    };
    let validator = match (validator, bound_account) {
        (Some(inner), Some(account)) => Some(Arc::new(BoundValidator { inner, account }) as Arc<dyn ironrdp_server::CredentialValidator>),
        // Direct connections only: a connection from the gateway always carries the password.
        (Some(inner), None) if common.login_screen => Some(Arc::new(LoginScreen { inner, slot: slot.clone() }) as Arc<dyn ironrdp_server::CredentialValidator>),
        (v, _) => v,
    };
    let builder = RdpServer::builder().with_addr(peer);
    let builder = if common.tls_only {
        builder.with_tls(common.acceptor.clone())
    } else {
        builder.with_hybrid(common.acceptor.clone(), common.pub_key.clone())
    };
    let mut server = builder
        .with_input_handler(handler.clone())
        .with_display_handler(handler)
        .with_gfx_factory(common.egfx.map(|_| Box::new(egfx::Factory::new(egfx_state.clone())) as Box<dyn ironrdp_server::GfxServerFactory>))
        .with_cliprdr_factory(common.clipboard.then(|| Box::new(clipboard::Factory::new(slot.clone(), common.clipboard_files_in, common.clipboard_files_out)) as Box<dyn ironrdp_server::CliprdrServerFactory>))
        .with_sound_factory(if !common.audio {
            None
        } else if helper.is_some() {
            Some(Box::new(audio::Factory::remote(slot.clone())) as Box<dyn ironrdp_server::SoundServerFactory>)
        } else {
            audio_lease.is_some().then(|| Box::new(audio::Factory::new(slot.clone())) as Box<dyn ironrdp_server::SoundServerFactory>)
        })
        .with_honor_client_desktop_size(true)
        .with_replace_on_new_connection(false)
        .with_credential_validator(validator)
        .build();
    if common.pam.is_none() && helper.is_none() {
        let (username, password) = common.credentials.clone();
        server.set_credentials(Some(Credentials { username, password, domain: None }));
    }

    info!(%peer, "client connected");
    // A connection that does not log in soon is cut: otherwise a few idle connections would use up all the slots.
    let needs_login = common.pam.is_some() || helper.is_some();
    let login_deadline = {
        let (authed, login) = (authed.clone(), login.clone());
        let pre_slot = &mut pre_slot;
        let slot = slot.clone();
        async move {
            let logged_in = || authed.load(Ordering::Acquire) || login.lock().unwrap().is_some();
            let started = tokio::time::Instant::now();
            // Someone typing at the login screen gets longer. The address keeps its pre-login slot all that time.
            let limit = || if slot.signing_in() { LOGIN_SCREEN_TIMEOUT } else { PRE_LOGIN_TIMEOUT };
            // The address's pre-login slot is given back as soon as the login is accepted.
            while !logged_in() && started.elapsed() < limit() {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            if let Some(slot) = pre_slot.as_mut() {
                slot.release();
            }
            if needs_login && !logged_in() {
                return;
            }
            std::future::pending::<()>().await
        }
    };
    let result = tokio::select! {
        r = server.run_connection(stream) => r,
        _ = login_deadline => Err(anyhow::anyhow!("no login within {} s", if slot.signing_in() { LOGIN_SCREEN_TIMEOUT } else { PRE_LOGIN_TIMEOUT }.as_secs())),
    };
    egfx_state.clear_socket(); // the connection is closed
    egfx_state.close();
    match &result {
        Ok(()) => info!(%peer, duration = ?started.elapsed(), "client disconnected"),
        Err(e) => info!(%peer, duration = ?started.elapsed(), error = %format!("{e:#}"), "client disconnected"),
    }
    drop(server);

    // The session process removes its output and stops the hook; wait for it.
    slot.closed.store(true, Ordering::Release);
    slot.greeter.lock().unwrap().take();
    slot.wanted.lock().unwrap().take();
    let link = slot.link.lock().unwrap().take();
    if let Some(link) = link {
        link.shutdown().await;
    }
    drop(audio_lease);
}
