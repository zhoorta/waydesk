//! Clipboard (CLIPRDR), text only. The RDP channel lives here, in the network daemon; the Wayland clipboard belongs to
//! the account and is reached through the session process (`sessionclip.rs`), which this side talks to over the link.
//! Client copy: the client announces formats, we ask for the text and send it to the session.
//! Session copy: the session sends its text when the clipboard changes, we announce it and answer the client's request.
//! Images (CF_DIB on the RDP side, PNG on the Wayland side) go the same way and are converted here (`clipimage.rs`), with limits.
//! Files from the client (docs/decisions/016-clipboard-files.md) are fetched in ranges here and handed to the session, which
//! writes them (`sessionfiles.rs`); they are on only when the daemon is started with `--clipboard-files in`. Files the session
//! copies go the other way (`--clipboard-files out`): the session offers a list, and the client's range requests are answered from the session.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ironrdp_cliprdr::backend::{CliprdrBackend, CliprdrBackendFactory, ClipboardMessage};
use ironrdp_cliprdr::pdu::{
    ClipboardFileAttributes, ClipboardFormat, ClipboardFormatId, ClipboardFormatName, ClipboardGeneralCapabilityFlags, FileContentsFlags,
    FileContentsRequest, FileContentsResponse, FileDescriptor, FormatDataRequest, FormatDataResponse, LockDataId,
};
use ironrdp_server::tokio::sync::mpsc::UnboundedSender;
use ironrdp_server::{CliprdrServerFactory, ServerEvent, ServerEventSender};
use tracing::{debug, info};

use crate::link::{FilesEvent, FilesOutEvent};
use crate::proto::{Down, FILE_CHUNK, MAX_CLIPBOARD, MAX_CLIPBOARD_IMAGE, MAX_FILE_READ, MAX_FILES, MAX_FILES_TOTAL, MAX_FILE_BYTES};
use crate::Slot;

struct Shared {
    sender: Mutex<Option<UnboundedSender<ServerEvent>>>,
    /// The connection's session (its link appears once the session is up).
    slot: Arc<Slot>,
    /// The text the session's clipboard holds, as the session last reported it.
    session_text: Mutex<Option<String>>,
    /// The image (PNG) the session's clipboard holds, as the session last reported it. Only one of text and image is set.
    session_image: Mutex<Option<Vec<u8>>>,
    /// Files from the client are accepted (`--clipboard-files in`).
    files_in: bool,
    /// Files of the session are offered to the client (`--clipboard-files out`).
    files_out: bool,
    /// The session's files offered to the client now, and the ranges asked for.
    out_offer: Mutex<Option<OutOffer>>,
    /// The file transfer in progress, if any (one at a time).
    xfer: Mutex<Option<Xfer>>,
    next_id: AtomicU32,
}

/// The files of the session that the client was told about.
struct OutOffer {
    id: u32,
    sizes: Vec<u64>,
    pending: Vec<Pending>,
}

/// A range the client asked for and the session has not answered yet.
struct Pending {
    index: u32,
    offset: u64,
    len: u32,
    stream: u32,
}

/// Most ranges waiting for the session at once.
const MAX_PENDING_READS: usize = 16;

/// A transfer of the client's files to the session: the daemon asks the client for one range at a time.
struct Xfer {
    id: u32,
    clip_data_id: Option<u32>,
    sizes: Vec<u64>,
    /// The file and the offset of the next range.
    index: usize,
    offset: u64,
    /// The session has accepted the transfer.
    ready: bool,
    /// The range asked for and not yet answered: stream id and length.
    in_flight: Option<(u32, u32)>,
    stream: u32,
    started: Instant,
    last: Instant,
}

/// Longest the client may take over one range, and over the whole transfer.
const FILE_IDLE: Duration = Duration::from_secs(30);
const FILE_TOTAL: Duration = Duration::from_secs(600);

impl Shared {
    /// Ends the transfer (if it is `id`) and tells the session to drop what it has.
    fn fail_transfer(&self, id: u32, why: &str) {
        let mut x = self.xfer.lock().unwrap();
        if x.as_ref().is_some_and(|t| t.id == id) {
            info!(id, why, "clipboard file transfer ended");
            *x = None;
            drop(x);
            if let Some(link) = self.slot.link() {
                link.send(Down::FilesCancel { id });
            }
        }
    }

    /// The session offers files, sends bytes the client asked for, or could not.
    fn files_out_event(&self, event: FilesOutEvent) {
        match event {
            FilesOutEvent::Offered { id, files } => {
                let ok = !files.is_empty()
                    && files.len() <= MAX_FILES
                    && files.iter().all(|(n, s)| *s <= MAX_FILE_BYTES && crate::sessionfiles::clean_name(n).as_deref() == Some(n.as_str()))
                    && files.iter().map(|(_, s)| *s).fold(0, u64::saturating_add) <= MAX_FILES_TOTAL;
                if !ok {
                    info!(id, files = files.len(), "files offered by the session refused: over the limits or an unacceptable name");
                    return;
                }
                let descriptors: Vec<FileDescriptor> = files
                    .iter()
                    .map(|(n, s)| FileDescriptor::new(n.clone()).with_file_size(*s).with_attributes(ClipboardFileAttributes::NORMAL))
                    .collect();
                *self.out_offer.lock().unwrap() = Some(OutOffer { id, sizes: files.iter().map(|(_, s)| *s).collect(), pending: Vec::new() });
                // The clipboard now holds files, not what it held before.
                *self.session_text.lock().unwrap() = None;
                *self.session_image.lock().unwrap() = None;
                info!(id, files = files.len(), "session files offered to the client");
                self.send(ClipboardMessage::SendInitiateFileCopy(descriptors));
            }
            FilesOutEvent::Data { id, index, offset, data } => {
                let stream = {
                    let mut guard = self.out_offer.lock().unwrap();
                    let Some(o) = guard.as_mut().filter(|o| o.id == id) else { return };
                    let Some(at) = o.pending.iter().position(|p| p.index == index && p.offset == offset && p.len as usize >= data.len()) else { return };
                    o.pending.remove(at).stream
                };
                self.send(ClipboardMessage::SendFileContentsResponse(FileContentsResponse::new_data_response(stream, data)));
            }
            FilesOutEvent::ReadFailed { id, index, offset } => {
                let stream = {
                    let mut guard = self.out_offer.lock().unwrap();
                    let Some(o) = guard.as_mut().filter(|o| o.id == id) else { return };
                    let Some(at) = o.pending.iter().position(|p| p.index == index && p.offset == offset) else { return };
                    o.pending.remove(at).stream
                };
                self.send(ClipboardMessage::SendFileContentsResponse(FileContentsResponse::new_error(stream)));
            }
        }
    }

    /// Asks the client for the next range, or ends the transfer when everything is in.
    fn request_next(&self) {
        let mut guard = self.xfer.lock().unwrap();
        let Some(t) = guard.as_mut() else { return };
        if !t.ready || t.in_flight.is_some() {
            return;
        }
        while t.sizes.get(t.index).is_some_and(|&s| t.offset >= s) {
            t.index += 1;
            t.offset = 0;
        }
        if t.index >= t.sizes.len() {
            info!(id = t.id, "clipboard file transfer complete");
            *guard = None;
            return;
        }
        let len = u32::try_from((t.sizes[t.index] - t.offset).min(u64::from(FILE_CHUNK))).unwrap_or(FILE_CHUNK);
        t.stream = t.stream.wrapping_add(1);
        t.in_flight = Some((t.stream, len));
        let request = FileContentsRequest {
            stream_id: t.stream,
            index: t.index as i32,
            flags: FileContentsFlags::RANGE,
            position: t.offset,
            requested_size: len,
            data_id: t.clip_data_id,
        };
        t.last = Instant::now();
        drop(guard);
        self.send(ClipboardMessage::SendFileContentsRequest(request));
    }

    fn send(&self, msg: ClipboardMessage) {
        if let Some(tx) = self.sender.lock().unwrap().as_ref() {
            if tx.send(ServerEvent::Clipboard(msg)).is_err() {
                debug!("clipboard message dropped: server event channel closed");
            }
        }
    }
}

pub struct Factory {
    st: Arc<Shared>,
}

impl Factory {
    pub fn new(slot: Arc<Slot>, files_in: bool, files_out: bool) -> Self {
        Self {
            st: Arc::new(Shared {
                sender: Mutex::new(None),
                slot,
                session_text: Mutex::new(None),
                session_image: Mutex::new(None),
                files_in,
                files_out,
                out_offer: Mutex::new(None),
                xfer: Mutex::new(None),
                next_id: AtomicU32::new(1),
            }),
        }
    }
}

impl ServerEventSender for Factory {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        *self.st.sender.lock().unwrap() = Some(sender);
    }
}

/// Connects the session's clipboard to the client's.
fn attach(shared: &Arc<Shared>, link: &Arc<crate::link::Link>) {
    let st = shared.clone();
    link.set_clipboard_sink(Box::new(move |data| {
        let Ok(text) = String::from_utf8(data) else { return };
        info!(len = text.len(), "session clipboard changed; announcing to the client");
        *st.session_text.lock().unwrap() = Some(text);
        *st.session_image.lock().unwrap() = None;
        *st.out_offer.lock().unwrap() = None;
        st.send(ClipboardMessage::SendInitiateCopy(vec![text_format()]));
    }));
    let st = shared.clone();
    link.set_clipboard_image_sink(Box::new(move |png| {
        info!(len = png.len(), "session clipboard image changed; announcing to the client");
        *st.session_image.lock().unwrap() = Some(png);
        *st.session_text.lock().unwrap() = None;
        *st.out_offer.lock().unwrap() = None;
        st.send(ClipboardMessage::SendInitiateCopy(image_formats()));
    }));
    if shared.files_in {
        let st = shared.clone();
        link.set_files_sink(Box::new(move |event| match event {
            FilesEvent::Ready(id) => {
                if let Some(t) = st.xfer.lock().unwrap().as_mut().filter(|t| t.id == id) {
                    t.ready = true;
                }
                st.request_next();
            }
            FilesEvent::Failed(id) => {
                // The session already dropped it: no cancel to send back.
                let mut x = st.xfer.lock().unwrap();
                if x.as_ref().is_some_and(|t| t.id == id) {
                    info!(id, "the session refused or dropped the clipboard files");
                    *x = None;
                }
            }
        }));
    }
    if shared.files_out {
        let st = shared.clone();
        link.set_files_out_sink(Box::new(move |event| st.files_out_event(event)));
        link.send(Down::FilesOut);
    }
    // The session reports its clipboard changes from now on.
    link.send(Down::ClipboardOn);
}

impl CliprdrBackendFactory for Factory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(Backend { st: self.st.clone(), ready_at: None, asked: ClipboardFormatId::CF_UNICODETEXT, asked_png: false })
    }
}

impl CliprdrServerFactory for Factory {}

#[derive(Debug)]
struct Backend {
    st: Arc<Shared>,
    ready_at: Option<std::time::Instant>,
    /// The format the last request to the client was for (the answer does not say).
    asked: ClipboardFormatId,
    /// The last request was for the client's PNG format (named "PNG" or "image/png"), not CF_DIB.
    asked_png: bool,
}

/// How long after the channel is ready the client's clipboard is left alone. The Windows App announces
/// the Mac clipboard at connection time and then took up to a minute to answer the request for its text
/// (probably macOS gating a programmatic pasteboard read), which kept the connection at "Configuring
/// remote PC". Asking later keeps a slow answer from holding up the connection.
const SETTLE: std::time::Duration = std::time::Duration::from_secs(5);

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Shared")
    }
}

ironrdp_core::impl_as_any!(Backend);

fn image_format() -> ClipboardFormat {
    ClipboardFormat::new(ClipboardFormatId::CF_DIB)
}

/// The registered ids and names a PNG is offered under: Windows applications call it "PNG", FreeRDP and others "image/png".
const PNG_NAMES: [(u32, &str); 2] = [(0xC100, "PNG"), (0xC101, "image/png")];

/// What an image on the session clipboard is announced as: a DIB for anything, and the PNG itself under its two names.
fn image_formats() -> Vec<ClipboardFormat> {
    let mut v = vec![image_format()];
    v.extend(PNG_NAMES.iter().map(|(id, name)| ClipboardFormat::new(ClipboardFormatId(*id)).with_name(ClipboardFormatName::new(*name))));
    v
}

fn text_format() -> ClipboardFormat {
    ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)
}

/// CF_UNICODETEXT: UTF-16LE, CRLF line ends, NUL terminated.
fn to_unicode_text(text: &str) -> Vec<u8> {
    let crlf = text.replace("\r\n", "\n").replace('\n', "\r\n");
    crlf.encode_utf16().chain(std::iter::once(0)).flat_map(u16::to_le_bytes).collect()
}

fn from_unicode_text(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).take_while(|&u| u != 0).collect();
    String::from_utf16_lossy(&units).replace("\r\n", "\n")
}

impl CliprdrBackend for Backend {
    fn temporary_directory(&self) -> &str {
        "/tmp"
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        // The Windows App on macOS did not answer requests for the text without this one.
        let mut flags = ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES;
        if self.st.files_in || self.st.files_out {
            flags |= ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
                | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
                | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS;
        }
        flags
    }

    fn on_ready(&mut self) {
        info!("clipboard channel ready");
        self.ready_at = Some(std::time::Instant::now());
        match self.st.slot.link() {
            Some(link) => attach(&self.st, &link),
            // At the login screen: the clipboard starts when someone has signed in.
            None if self.st.slot.signing_in() => {
                let shared = self.st.clone();
                tokio::spawn(async move {
                    if let Some(link) = shared.slot.when_linked().await {
                        attach(&shared, &link);
                    }
                });
            }
            None => info!("clipboard: no session yet; the clipboard stays off for this connection"),
        }
    }

    fn on_request_format_list(&mut self) {
        // Start of the session: offer what is already on the clipboard.
        if self.st.session_text.lock().unwrap().is_some() {
            self.st.send(ClipboardMessage::SendInitiateCopy(vec![text_format()]));
        } else if self.st.session_image.lock().unwrap().is_some() {
            self.st.send(ClipboardMessage::SendInitiateCopy(image_formats()));
        }
    }

    fn on_process_negotiated_capabilities(&mut self, _capabilities: ClipboardGeneralCapabilityFlags) {}

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        info!(formats = ?available_formats.iter().map(|f| (f.id.0, f.name().map(|n| n.value().to_owned()))).collect::<Vec<_>>(), "client clipboard formats");
        // The client owns the clipboard now: the session's files are not on offer any more.
        *self.st.out_offer.lock().unwrap() = None;
        // A new copy on the client ends a transfer of the old one.
        let old = self.st.xfer.lock().unwrap().as_ref().map(|t| t.id);
        if let Some(id) = old {
            self.st.fail_transfer(id, "the client copied something else");
        }
        // Files first (a copy of files carries no text), then text, then an image.
        let file_format = available_formats
            .iter()
            .find(|f| f.name().is_some_and(|n| n.value().eq_ignore_ascii_case("FileGroupDescriptorW")))
            .map(|f| f.id);
        // Windows clients name a PNG format "PNG"; FreeRDP calls it "image/png". It keeps transparency and needs no conversion.
        let png_format = available_formats
            .iter()
            .find(|f| f.name().is_some_and(|n| n.value().eq_ignore_ascii_case("PNG") || n.value().eq_ignore_ascii_case("image/png")))
            .map(|f| f.id);
        let format = if let Some(id) = file_format.filter(|_| self.st.files_in) {
            id
        } else if available_formats.iter().any(|f| f.id == ClipboardFormatId::CF_UNICODETEXT) {
            ClipboardFormatId::CF_UNICODETEXT
        } else if let Some(id) = png_format {
            id
        } else if available_formats.iter().any(|f| f.id == ClipboardFormatId::CF_DIB) {
            ClipboardFormatId::CF_DIB
        } else {
            debug!(formats = ?available_formats.iter().map(|f| f.id.0).collect::<Vec<_>>(), "client copied something other than text or an image; ignored");
            return;
        };
        self.asked = format;
        self.asked_png = png_format == Some(format);
        let wait = self.ready_at.map_or(SETTLE, |t| SETTLE.saturating_sub(t.elapsed()));
        if wait.is_zero() {
            info!(format = format.0, "client copied; asking for it");
            self.st.send(ClipboardMessage::SendInitiatePaste(format));
        } else {
            info!(?wait, "client copied during connection setup; asking for it a little later");
            let st = self.st.clone();
            std::thread::spawn(move || {
                std::thread::sleep(wait);
                st.send(ClipboardMessage::SendInitiatePaste(format));
            });
        }
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        info!(format = request.format.0, "client asks for the session clipboard");
        if PNG_NAMES.iter().any(|(id, _)| *id == request.format.0) {
            let png = self.st.session_image.lock().unwrap().clone();
            let msg = match png {
                Some(png) => {
                    info!(bytes = png.len(), "sending the session clipboard image (PNG) to the client");
                    FormatDataResponse::new_data(png)
                }
                None => FormatDataResponse::new_error(),
            };
            self.st.send(ClipboardMessage::SendFormatData(msg));
            return;
        }
        if request.format == ClipboardFormatId::CF_DIB {
            let png = self.st.session_image.lock().unwrap().clone();
            let dib = png.and_then(|p| crate::clipimage::png_to_dib(&p));
            let msg = match dib {
                Some(dib) => {
                    info!(bytes = dib.len(), "sending the session clipboard image to the client");
                    FormatDataResponse::new_data(dib)
                }
                None => {
                    info!("cannot provide the image (none, or not acceptable)");
                    FormatDataResponse::new_error()
                }
            };
            self.st.send(ClipboardMessage::SendFormatData(msg));
            return;
        }
        let text = self.st.session_text.lock().unwrap().clone();
        let msg = match (request.format == ClipboardFormatId::CF_UNICODETEXT, text) {
            (true, Some(text)) => {
                info!(chars = text.chars().count(), "sending the session clipboard to the client");
                FormatDataResponse::new_data(to_unicode_text(&text))
            }
            (is_text, text) => {
                info!(is_text, has_text = text.is_some(), "cannot provide that format");
                FormatDataResponse::new_error()
            }
        };
        self.st.send(ClipboardMessage::SendFormatData(msg));
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        if self.st.slot.signing_in() {
            return;
        }
        if response.is_error() {
            info!(asked = self.asked.0, "the client could not provide the clipboard data it was asked for");
            return;
        }
        if self.asked_png {
            info!(bytes = response.data().len(), "client clipboard image (PNG) received");
            let png = response.data();
            if png.len() <= MAX_CLIPBOARD_IMAGE && crate::clipimage::png_within_limits(png) {
                match self.st.slot.link() {
                    Some(link) => link.send(Down::ClipboardImage { png: png.to_vec() }),
                    None => debug!("client clipboard image dropped: no session"),
                }
            } else {
                info!("client clipboard PNG refused (size or limits)");
            }
            return;
        }
        if self.asked == ClipboardFormatId::CF_DIB {
            info!(bytes = response.data().len(), "client clipboard image received");
            if response.data().len() > 4 * MAX_CLIPBOARD_IMAGE {
                info!("client clipboard image refused: too big");
                return;
            }
            match crate::clipimage::dib_to_png(response.data()) {
                Some(png) if png.len() <= MAX_CLIPBOARD_IMAGE => match self.st.slot.link() {
                    Some(link) => link.send(Down::ClipboardImage { png }),
                    None => debug!("client clipboard image dropped: no session"),
                },
                _ => info!("client clipboard image refused (format, size or limits)"),
            }
            return;
        }
        let text = from_unicode_text(response.data());
        info!(bytes = response.data().len(), chars = text.chars().count(), "client clipboard text received");
        if text.is_empty() || text.len() > MAX_CLIPBOARD {
            return;
        }
        match self.st.slot.link() {
            Some(link) => link.send(Down::Clipboard { data: text.into_bytes() }),
            None => debug!("client clipboard text dropped: no session"),
        }
    }

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], clip_data_id: Option<u32>) {
        if !self.st.files_in {
            return;
        }
        let Some(link) = self.st.slot.link() else { return };
        // Checked here to refuse early; the session checks again.
        let total: u64 = files.iter().filter_map(|f| f.file_size).fold(0, u64::saturating_add);
        let bad = files.is_empty()
            || files.len() > MAX_FILES
            || total > MAX_FILES_TOTAL
            || files.iter().any(|f| {
                f.file_size.is_none_or(|s| s > MAX_FILE_BYTES)
                    || f.relative_path.is_some()
                    || f.attributes.is_some_and(|a| a.contains(ClipboardFileAttributes::DIRECTORY))
                    || crate::sessionfiles::clean_name(&f.name).is_none()
            });
        if bad {
            info!(files = files.len(), total, "clipboard files refused: over the limits, a folder, or an unacceptable name");
            return;
        }
        let id = self.st.next_id.fetch_add(1, Ordering::Relaxed);
        let sizes: Vec<u64> = files.iter().map(|f| f.file_size.unwrap_or(0)).collect();
        let now = Instant::now();
        *self.st.xfer.lock().unwrap() =
            Some(Xfer { id, clip_data_id, sizes, index: 0, offset: 0, ready: false, in_flight: None, stream: 0, started: now, last: now });
        info!(id, files = files.len(), total, "clipboard files offered by the client");
        link.send(Down::FilesBegin { id, files: files.iter().map(|f| (f.name.clone(), f.file_size.unwrap_or(0))).collect() });
        // Watchdog: a client that stops answering must not hold the transfer (and the spool) for good.
        let st = self.st.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(2));
            let verdict = match st.xfer.lock().unwrap().as_ref() {
                Some(t) if t.id == id => (t.last.elapsed() > FILE_IDLE || t.started.elapsed() > FILE_TOTAL).then_some(true),
                _ => return,
            };
            if verdict.is_some() {
                st.fail_transfer(id, "timed out");
                return;
            }
        });
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        let st = &self.st;
        let error = || st.send(ClipboardMessage::SendFileContentsResponse(FileContentsResponse::new_error(request.stream_id)));
        let Some(link) = st.slot.link() else { return error() };
        let mut guard = st.out_offer.lock().unwrap();
        let Some(o) = guard.as_mut() else { return error() };
        let Some(&size) = usize::try_from(request.index).ok().and_then(|i| o.sizes.get(i)) else { return error() };
        if request.flags.contains(FileContentsFlags::SIZE) {
            drop(guard);
            return st.send(ClipboardMessage::SendFileContentsResponse(FileContentsResponse::new_size_response(request.stream_id, size)));
        }
        // A range: at most 1 MiB, cut at the end of the file, answered by the session.
        if !request.flags.contains(FileContentsFlags::RANGE) || request.requested_size > MAX_FILE_READ || request.position > size || o.pending.len() >= MAX_PENDING_READS {
            drop(guard);
            return error();
        }
        let len = u32::try_from((size - request.position).min(u64::from(request.requested_size))).unwrap_or(0);
        if len == 0 {
            drop(guard);
            return st.send(ClipboardMessage::SendFileContentsResponse(FileContentsResponse::new_data_response(request.stream_id, Vec::new())));
        }
        o.pending.push(Pending { index: request.index as u32, offset: request.position, len, stream: request.stream_id });
        let id = o.id;
        drop(guard);
        link.send(Down::FilesRead { id, index: request.index as u32, offset: request.position, len });
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        let step = {
            let mut guard = self.st.xfer.lock().unwrap();
            let Some(t) = guard.as_mut() else { return };
            let Some((stream, len)) = t.in_flight else { return };
            if response.stream_id() != stream {
                return;
            }
            t.in_flight = None;
            if response.is_error() || response.data().len() != len as usize {
                Err(t.id)
            } else {
                let (id, index, offset) = (t.id, t.index as u32, t.offset);
                t.offset += u64::from(len);
                t.last = Instant::now();
                Ok((id, index, offset, response.data().to_vec()))
            }
        };
        match step {
            Err(id) => self.st.fail_transfer(id, "the client could not give a range"),
            Ok((id, index, offset, data)) => {
                if let Some(link) = self.st.slot.link() {
                    link.send(Down::FilesData { id, index, offset, data });
                }
                self.st.request_next();
            }
        }
    }

    fn on_lock(&mut self, _data_id: LockDataId) {}

    fn on_unlock(&mut self, _data_id: LockDataId) {}
}
