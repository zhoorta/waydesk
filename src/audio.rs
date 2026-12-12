//! Sound (RDPSND): whatever plays in the session goes to a virtual speaker (a PipeWire null sink named
//! `waydesk-server`); its monitor is recorded with `parec` and streamed to the client as 20 ms PCM chunks.

use std::io::{self, Read as _};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use ironrdp_rdpsnd::pdu::{AudioFormat, WaveFormat};
use ironrdp_rdpsnd::server::{NegotiatedFormat, RdpsndError, RdpsndServerHandler, RdpsndServerMessage};
use ironrdp_server::tokio::sync::mpsc::UnboundedSender;
use ironrdp_server::{ServerEvent, ServerEventSender, SoundServerFactory};
use tracing::info;

use crate::link::Link;
use crate::proto::Down;
use crate::Slot;

pub const SINK: &str = "waydesk-server";
pub const RATE: u32 = 44_100;
/// 20 ms of 16-bit stereo.
pub const CHUNK: usize = (RATE as usize / 50) * 4;
/// The client's microphone: 16-bit mono at 48 kHz, in chunks of 20 ms.
pub const MIC_RATE: u32 = 48_000;
pub const MIC_CHUNK: usize = (MIC_RATE as usize / 50) * 2;
/// The session's virtual microphone, an input device the apps can record from.
pub const MIC_SOURCE: &str = "waydesk-mic";

#[derive(Default)]
pub struct Factory {
    sender: Arc<Mutex<Option<UnboundedSender<ServerEvent>>>>,
    /// With sessions of their own (the root helper starts them as the account) the sound is recorded there, in the
    /// account's PipeWire (`sessionaudio.rs`), and only relayed here; without, this process records it itself.
    slot: Option<Arc<Slot>>,
    local: bool,
}

impl Factory {
    /// Records this machine's speaker (no root helper). `slot` tells whether the client has signed in.
    pub fn new(slot: Arc<Slot>) -> Self {
        Self { sender: Arc::default(), slot: Some(slot), local: true }
    }

    /// Relays what the connection's own session records.
    pub fn remote(slot: Arc<Slot>) -> Self {
        Self { sender: Arc::default(), slot: Some(slot), local: false }
    }
}

impl ServerEventSender for Factory {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        *self.sender.lock().unwrap() = Some(sender);
    }
}

impl SoundServerFactory for Factory {
    fn build_backend(&self) -> Box<dyn RdpsndServerHandler> {
        Box::new(Handler {
            sender: self.sender.clone(),
            formats: vec![AudioFormat {
                format: WaveFormat::PCM,
                n_channels: 2,
                n_samples_per_sec: RATE,
                n_avg_bytes_per_sec: RATE * 4,
                n_block_align: 4,
                bits_per_sample: 16,
                data: None,
            }],
            child: None,
            previous_sink: None,
            slot: self.slot.clone(),
            local: self.local,
            remote: Arc::default(),
        })
    }
}

struct Handler {
    sender: Arc<Mutex<Option<UnboundedSender<ServerEvent>>>>,
    formats: Vec<AudioFormat>,
    child: Option<Child>,
    /// The default sink before the session took over, put back when the stream ends.
    previous_sink: Option<String>,
    slot: Option<Arc<Slot>>,
    /// The sound is this machine's own, not a session process's.
    local: bool,
    /// The session whose sound is relayed.
    remote: Arc<Mutex<Option<Arc<Link>>>>,
}

/// Sends the session's speaker to the client.
fn relay(link: Arc<Link>, sender: Arc<Mutex<Option<UnboundedSender<ServerEvent>>>>, remote: &Mutex<Option<Arc<Link>>>) {
    let t0 = std::time::Instant::now();
    link.set_audio_sink(Some(Box::new(move |pcm| {
        if let Some(tx) = sender.lock().unwrap().as_ref() {
            let _ = tx.send(ServerEvent::Rdpsnd(RdpsndServerMessage::Wave(pcm, t0.elapsed().as_millis() as u32)));
        }
    })));
    link.send(Down::AudioOn);
    info!("sound: relaying the session speaker");
    *remote.lock().unwrap() = Some(link);
}

impl std::fmt::Debug for Handler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("audio::Handler")
    }
}

pub fn pactl(args: &[&str]) -> io::Result<String> {
    let out = Command::new("pactl").args(args).stderr(Stdio::null()).output()?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The virtual speaker apps play into, made the default so the session's apps use it.
pub fn ensure_sink() -> io::Result<()> {
    if !pactl(&["list", "short", "sinks"])?.lines().any(|l| l.split_whitespace().nth(1) == Some(SINK)) {
        pactl(&["load-module", "module-null-sink", &format!("sink_name={SINK}"), "sink_properties=device.description=waydesk-server"])?;
    }
    pactl(&["set-default-sink", SINK])?;
    Ok(())
}

impl RdpsndServerHandler for Handler {
    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn choose_format<'a>(&mut self, common: &'a [NegotiatedFormat]) -> Option<&'a NegotiatedFormat> {
        common.iter().find(|n| n.format().format == WaveFormat::PCM && n.format().n_channels == 2 && n.format().n_samples_per_sec == RATE && n.format().bits_per_sample == 16)
    }

    fn start(&mut self, _format: &NegotiatedFormat) -> Result<(), Box<dyn RdpsndError>> {
        if let Some(slot) = self.slot.as_ref().filter(|_| !self.local) {
            // At the login screen: the sound starts when someone has signed in.
            if slot.link().is_none() && slot.signing_in() {
                let (slot, sender, remote) = (slot.clone(), self.sender.clone(), self.remote.clone());
                tokio::spawn(async move {
                    if let Some(link) = slot.when_linked().await {
                        relay(link, sender, &remote);
                    }
                });
                return Ok(());
            }
            let Some(link) = slot.link() else {
                return Err(Box::new(io::Error::other("sound: no session yet")) as Box<dyn RdpsndError>);
            };
            relay(link, self.sender.clone(), &self.remote);
            return Ok(());
        }
        // Never this machine's sound for a client at the login screen. It stays off on that connection.
        if self.slot.as_ref().is_some_and(|s| s.signing_in()) {
            return Err(Box::new(io::Error::other("sound: not signed in yet")) as Box<dyn RdpsndError>);
        }
        let previous = pactl(&["get-default-sink"]).ok().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty() && s != SINK);
        if previous.is_some() {
            self.previous_sink = previous;
        }
        ensure_sink().map_err(|e| Box::new(io::Error::other(format!("no audio server: {e}"))) as Box<dyn RdpsndError>)?;
        let mut child = Command::new("parec")
            .args([&format!("--device={SINK}.monitor"), "--format=s16le", &format!("--rate={RATE}"), "--channels=2", "--latency-msec=20"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| Box::new(io::Error::other(format!("cannot run parec: {e}"))) as Box<dyn RdpsndError>)?;
        let mut out = child.stdout.take().expect("piped stdout");
        self.child = Some(child);
        let sender = self.sender.clone();
        info!("audio: streaming the session speaker");
        std::thread::spawn(move || {
            let start = std::time::Instant::now();
            let mut buf = vec![0u8; CHUNK];
            let mut sent = 0u64;
            while out.read_exact(&mut buf).is_ok() {
                let ts = start.elapsed().as_millis() as u32;
                let guard = sender.lock().unwrap();
                let Some(tx) = guard.as_ref() else { break };
                if tx.send(ServerEvent::Rdpsnd(RdpsndServerMessage::Wave(buf.clone(), ts))).is_err() {
                    break;
                }
                sent += 1;
                if sent == 1 {
                    info!("audio: first chunk sent");
                }
            }
            info!(chunks = sent, "audio: capture ended");
        });
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(link) = self.remote.lock().unwrap().take() {
            link.send(Down::AudioOff);
            link.set_audio_sink(None);
        }
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        // Give the VM's own speakers back.
        if let Some(sink) = self.previous_sink.take() {
            let _ = pactl(&["set-default-sink", &sink]);
        }
    }
}

impl Drop for Handler {
    fn drop(&mut self) {
        self.stop();
    }
}
