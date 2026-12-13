// SPDX-FileCopyrightText: 2026 OpenXPlay.org
// SPDX-License-Identifier: AGPL-3.0-only

//! AirPlay screen mirroring into the car browser; off unless the `airPlayMirror` setting is on.
//!
//! UxPlay, a separate GPL-3.0 program found on `PATH`, receives the iPhone's screen. The relay
//! starts it as a child process and never links it: `-vrtp` hands the iPhone's H.264 stream to a
//! local RTP port unchanged and the audio sink sends decoded PCM to another. While an iPhone
//! mirrors, the picture and sound play as an overlay session in `DiPlayInput`, which suspends a
//! CarPlay session and gives the screen back to it afterwards. Audio-only AirPlay (music) sends
//! no video, never takes the screen and is not played.
pub mod rtp;

use crate::*;
use oxp_wire::{Header, Kind, Message};
use std::{
    io::{BufRead, BufReader, Read},
    net::UdpSocket,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// UxPlay's base port: the mirror data connection uses it, the other services the next two.
pub const DEFAULT_PORT: u16 = 7300;
const TOOL: &str = "uxplay";
/// The first UxPlay release with `-vrtp`.
const MINIMUM_VERSION: (u32, u32) = (1, 73);
/// Large RTP packets keep a picture in few FU-A fragments; they only cross the loopback.
const RTP_MTU: u32 = 32000;
/// How often the mirror connection is checked.
const POLL: Duration = Duration::from_millis(500);
/// The overlay ends this long after the mirror connection is gone.
const LINGER: Duration = Duration::from_secs(3);
/// Bytes of the current group of pictures kept for late browsers; beyond it they wait for the
/// iPhone's next key frame. Stream's per-browser queue holds 8 MiB, so a larger replay would
/// overflow it.
const GOP_LIMIT: usize = 6 * 1024 * 1024;
/// Replayed pictures are paced so the producer queue towards Stream never overflows.
const REPLAY_INTERVAL: Duration = Duration::from_millis(2);
const IDLE: Duration = Duration::from_millis(100);
/// CarPlay's media stream number; the overlay has its own session, so it cannot collide.
const AUDIO_STREAM: u8 = 1;
/// UxPlay's output reaches the relay log at most this often.
const LOG_LINES: u32 = 30;
const LOG_WINDOW: Duration = Duration::from_secs(60);

fn monotonic_us() -> i64 {
    oxp_core::monotonic_nanos() / 1000
}

/// What UxPlay runs with; any change restarts it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MirrorConfig {
    pub name: String,
    pub port: u16,
}
impl MirrorConfig {
    pub fn from_settings(settings: &crate::settings::Settings) -> Option<Self> {
        settings.air_play_mirror.then(|| Self {
            name: settings.air_play_mirror_name.clone(),
            port: settings.air_play_mirror_port,
        })
    }
    /// UxPlay's command line. `-vrtp` completes UxPlay's `queue ! h264parse ! rtph264pay`, so it
    /// starts with the payloader's own properties; the audio sink gets ` sync=false` appended.
    pub fn arguments(&self, video_port: u16, audio_port: u16) -> Vec<String> {
        [
            "-n",
            &self.name,
            "-nh",
            "-p",
            &self.port.to_string(),
            "-vsync",
            "no",
            "-vrtp",
            &format!(
                "config-interval=-1 mtu={RTP_MTU} ! udpsink host=127.0.0.1 port={video_port}"
            ),
            "-as",
            &format!(
                "audioconvert ! audioresample ! audio/x-raw,format=S16LE,rate=48000,channels=2 ! udpsink host=127.0.0.1 port={audio_port}"
            ),
        ]
        .map(str::to_owned)
        .to_vec()
    }
}
/// `major.minor` from `uxplay -v` ("UxPlay version 1.74; ...").
fn parse_version(text: &str) -> Option<(u32, u32)> {
    let version = text.split("version ").nth(1)?;
    let mut parts = version
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty());
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// Whether the TCP tables under `root` list an established connection on local `port`; None
/// when neither table can be read.
pub fn mirror_established(root: &Path, port: u16) -> Option<bool> {
    let mut readable = false;
    for table in ["proc/net/tcp", "proc/net/tcp6"] {
        let Ok(text) = std::fs::read_to_string(root.join(table)) else {
            continue;
        };
        readable = true;
        if established(&text, port) {
            return Some(true);
        }
    }
    readable.then_some(false)
}
fn established(table: &str, port: u16) -> bool {
    table.lines().skip(1).any(|line| {
        let mut fields = line.split_whitespace();
        let local = fields.nth(1).and_then(|a| a.rsplit_once(':'));
        let state = fields.nth(1);
        local.and_then(|(_, p)| u16::from_str_radix(p, 16).ok()) == Some(port)
            && state == Some("01")
    })
}

/// The browser drives no touch or keys on a mirrored iPhone.
struct MirrorControl;
impl carplay_airplay::SessionControl for MirrorControl {
    fn send_touch(&self, _: &[carplay_airplay::AirPlayContact]) -> Result<bool> {
        Ok(false)
    }
}

/// Pictures since the last key frame, for browsers that join or lose the stream.
#[derive(Default)]
struct Gop {
    units: Vec<(bool, Arc<[u8]>)>,
    bytes: usize,
    /// Starts with a key frame and fits `GOP_LIMIT`.
    valid: bool,
    /// Units published in the current pass; fewer than `units` while a replay runs.
    sent: usize,
    next: Option<Instant>,
}
#[derive(Default)]
struct Mirror {
    session: Option<u64>,
    /// When the mirror connection or a picture was last seen.
    seen: Option<Instant>,
    sps: Vec<u8>,
    pps: Vec<u8>,
    /// The parameter sets of the published video format.
    format: Option<(Vec<u8>, Vec<u8>)>,
    gop: Gop,
    sequence: u32,
    last_pts: i64,
    audio: bool,
    frames: u64,
    replays: u64,
}
struct Shared {
    input: Arc<DiPlayInput>,
    events: Arc<JsonEvents>,
    state: Mutex<Mirror>,
    linger: Duration,
}
impl Shared {
    fn on_access_unit(self: &Arc<Self>, unit: rtp::AccessUnit, now: Instant) {
        let mut guard = self.state.lock().unwrap();
        let m = &mut *guard;
        let (sps, pps) = unit.parameter_sets();
        if let Some(sps) = sps {
            m.sps = sps.to_vec();
        }
        if let Some(pps) = pps {
            m.pps = pps.to_vec();
        }
        let key = unit.key();
        let payload: Arc<[u8]> = unit.payload().into();
        if payload.is_empty() {
            return;
        }
        m.seen = Some(now);
        if key {
            m.gop = Gop {
                valid: true,
                ..Default::default()
            };
        }
        if m.gop.valid {
            if m.gop.bytes + payload.len() > GOP_LIMIT {
                self.events.log(&format!(
                    "AirPlay mirroring: picture group exceeds {} MiB; late browsers wait for the next key frame",
                    GOP_LIMIT >> 20
                ));
                m.gop = Gop::default();
            } else {
                m.gop.bytes += payload.len();
                m.gop.units.push((key, payload.clone()));
            }
        }
        let id = match m.session {
            Some(id) => id,
            // The overlay starts with a picture the browser can decode.
            None if key && !m.sps.is_empty() && !m.pps.is_empty() => {
                let weak = Arc::downgrade(self);
                let recovery = Arc::new(move || {
                    if let Some(shared) = weak.upgrade() {
                        shared.request_replay();
                    }
                });
                match self.input.begin_overlay(Arc::new(MirrorControl), recovery) {
                    Ok(id) => {
                        m.session = Some(id);
                        self.events.emit(
                            "airplay-mirror",
                            &serde_json::json!({"state":"started","session":id}),
                        );
                        id
                    }
                    Err(e) => {
                        self.events
                            .log(&format!("AirPlay mirroring could not start: {e}"));
                        return;
                    }
                }
            }
            None => return,
        };
        if m.format.as_ref() != Some(&(m.sps.clone(), m.pps.clone())) {
            if let Err(e) = self.publish_format(m, id) {
                // Pictures wait for parameter sets the browser can use.
                self.events
                    .log(&format!("AirPlay mirroring video format rejected: {e}"));
                m.format = None;
                m.gop = Gop::default();
                return;
            }
        }
        if !m.gop.valid {
            self.publish_video(m, id, key, payload);
        } else if m.gop.sent + 1 == m.gop.units.len() {
            // Caught up: publish at once. During a replay the pump publishes it in order.
            m.gop.sent += 1;
            self.publish_video(m, id, key, payload);
        }
    }
    /// Declares the H.264 format of the current parameter sets; a rotation brings new ones.
    fn publish_format(&self, m: &mut Mirror, id: u64) -> Result<()> {
        let mut annex_b = Vec::new();
        for set in [&m.sps, &m.pps] {
            annex_b.extend_from_slice(&[0, 0, 0, 1]);
            annex_b.extend_from_slice(set);
        }
        let config =
            crate::replay_input::clip::decoder_config(carplay_airplay::VideoCodec::H264, &annex_b)?;
        let format = oxp_core::model::VideoFormat::create(
            0,
            oxp_core::model::VideoCodec::H264,
            Arc::from(config.as_slice()),
            None,
        )
        .map_err(std::io::Error::other)?;
        self.input.publish(
            id,
            "1-video-0",
            Message::Json(
                serde_json::json!({"type":"video-format","screen":0,"format":{
                "codec":"H264","codecString":format.codec_string,
                "config":crate::stream_bridge_sink::base64(&config),
                "width":format.width,"height":format.height,
                "fpsHint":self.input.applied_frame_rate()}}),
            ),
        );
        let first = m.format.is_none();
        m.format = Some((m.sps.clone(), m.pps.clone()));
        if first {
            self.input.activate_overlay(id);
        }
        self.events.emit(
            "airplay-mirror",
            &serde_json::json!({"state":"format","codecString":format.codec_string,
                "width":format.width,"height":format.height}),
        );
        Ok(())
    }
    fn publish_video(&self, m: &mut Mirror, id: u64, key: bool, payload: Arc<[u8]>) {
        let now = monotonic_us();
        // Replayed pictures go out now, so presentation times only ever grow.
        let pts = now.max(m.last_pts + 1);
        m.last_pts = pts;
        let header = Header {
            kind: Kind::Video,
            stream: 0,
            flags: if key { oxp_wire::KEYFRAME } else { 0 },
            sequence: m.sequence,
            pts_us: pts,
            sender_clock_us: now,
        };
        m.sequence = m.sequence.wrapping_add(1);
        m.frames += 1;
        self.input.publish(
            id,
            "",
            Message::Binary {
                header,
                payload: payload.to_vec(),
            },
        );
    }
    /// A browser needs a key frame; the iPhone sends one rarely and cannot be asked, so the
    /// cached pictures since its last one go out again.
    fn request_replay(&self) {
        let mut m = self.state.lock().unwrap();
        if m.session.is_some() && m.gop.valid && m.gop.sent == m.gop.units.len() {
            m.gop.sent = 0;
            m.gop.next = None;
            m.replays += 1;
        }
    }
    /// Publishes the next replayed picture when due; true while a replay runs.
    fn pump(&self, now: Instant) -> bool {
        let mut guard = self.state.lock().unwrap();
        let m = &mut *guard;
        let Some(id) = m.session else {
            return false;
        };
        if m.format.is_none() || !m.gop.valid || m.gop.sent >= m.gop.units.len() {
            return false;
        }
        if m.gop.next.is_some_and(|next| now < next) {
            return true;
        }
        let (key, payload) = m.gop.units[m.gop.sent].clone();
        m.gop.sent += 1;
        m.gop.next = Some(now + REPLAY_INTERVAL);
        self.publish_video(m, id, key, payload);
        m.gop.sent < m.gop.units.len()
    }
    fn on_pcm(&self, data: &[u8]) {
        if data.is_empty() || !data.len().is_multiple_of(4) {
            return;
        }
        let mut m = self.state.lock().unwrap();
        let Some(id) = m.session else {
            return;
        };
        if !m.audio {
            let format = oxp_wire::AudioFormat {
                codec: oxp_wire::AudioCodec::PcmS16Le,
                role: oxp_wire::AudioRole::Media,
                sample_rate: 48000,
                channels: 2,
                config: None,
            };
            match Message::audio_format(AUDIO_STREAM, Some(&format)) {
                Ok(message) => self
                    .input
                    .publish(id, &format!("2-audio-{AUDIO_STREAM}"), message),
                Err(e) => {
                    self.events
                        .log(&format!("AirPlay mirroring audio format rejected: {e}"));
                    return;
                }
            }
            m.audio = true;
        }
        let pts = monotonic_us();
        self.input.publish(
            id,
            "",
            Message::Binary {
                header: Header {
                    kind: Kind::Audio,
                    stream: AUDIO_STREAM,
                    flags: 0,
                    sequence: 0,
                    pts_us: pts,
                    sender_clock_us: pts,
                },
                payload: data.to_vec(),
            },
        );
    }
    /// Ends the overlay once the mirror connection has been gone for `linger`.
    fn watch(&self, connected: Option<bool>, now: Instant) {
        let lost = {
            let mut m = self.state.lock().unwrap();
            if connected == Some(true) {
                m.seen = Some(now);
            }
            m.session.is_some()
                && m.seen
                    .is_none_or(|seen| now.saturating_duration_since(seen) >= self.linger)
        };
        if lost {
            self.end("disconnected");
        }
    }
    fn end(&self, reason: &str) {
        let mut m = self.state.lock().unwrap();
        if let Some(id) = m.session {
            let _ = self.input.end(id);
            self.events.emit(
                "airplay-mirror",
                &serde_json::json!({"state":"ended","reason":reason,"frames":m.frames,"replays":m.replays}),
            );
        }
        *m = Mirror::default();
    }
}

/// Stop request shared by the workers.
#[derive(Default)]
struct Stop(Mutex<bool>, Condvar);
impl Stop {
    fn set(&self) {
        *self.0.lock().unwrap() = true;
        self.1.notify_all();
    }
    fn stopped(&self) -> bool {
        *self.0.lock().unwrap()
    }
    /// Waits up to `timeout`; true once stopped.
    fn wait(&self, timeout: Duration) -> bool {
        let stopped = self.0.lock().unwrap();
        *self
            .1
            .wait_timeout_while(stopped, timeout, |stopped| !*stopped)
            .unwrap()
            .0
    }
}
fn bind() -> Result<UdpSocket> {
    let socket = UdpSocket::bind("127.0.0.1:0")?;
    // A key frame arrives as a burst of large datagrams; a deeper queue avoids losing one.
    let size: libc::c_int = 1 << 20;
    unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&size as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
    Ok(socket)
}
fn timed_out(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}
/// Receives UxPlay's video, publishes it and checks the mirror connection.
fn receive_video(
    socket: UdpSocket,
    shared: Arc<Shared>,
    stop: Arc<Stop>,
    proc_root: PathBuf,
    port: u16,
) {
    let mut depacketizer = rtp::Depacketizer::default();
    let mut buffer = vec![0; 65536];
    let mut timeout = None;
    let mut next_watch = Instant::now();
    let mut dropped = 0;
    while !stop.stopped() {
        let now = Instant::now();
        let wait = if shared.pump(now) {
            REPLAY_INTERVAL
        } else {
            IDLE
        };
        if timeout != Some(wait) && socket.set_read_timeout(Some(wait)).is_ok() {
            timeout = Some(wait);
        }
        match socket.recv(&mut buffer) {
            Ok(n) => {
                for unit in depacketizer.push(&buffer[..n]) {
                    shared.on_access_unit(unit, Instant::now());
                }
            }
            Err(e) if timed_out(&e) => {}
            Err(e) => {
                shared
                    .events
                    .log(&format!("AirPlay mirroring video receive failed: {e}"));
                if stop.wait(IDLE) {
                    break;
                }
            }
        }
        if depacketizer.dropped > dropped {
            dropped = depacketizer.dropped;
            shared.events.log(&format!(
                "AirPlay mirroring dropped an incomplete picture ({dropped} so far)"
            ));
        }
        let now = Instant::now();
        if now >= next_watch {
            next_watch = now + POLL;
            shared.watch(mirror_established(&proc_root, port), now);
        }
    }
}
fn receive_audio(socket: UdpSocket, shared: Arc<Shared>, stop: Arc<Stop>) {
    let mut buffer = vec![0; 65536];
    let _ = socket.set_read_timeout(Some(IDLE));
    while !stop.stopped() {
        match socket.recv(&mut buffer) {
            Ok(n) => shared.on_pcm(&buffer[..n]),
            Err(e) if timed_out(&e) => {}
            Err(e) => {
                shared
                    .events
                    .log(&format!("AirPlay mirroring audio receive failed: {e}"));
                if stop.wait(IDLE) {
                    break;
                }
            }
        }
    }
}

/// Forwards UxPlay's output lines to the relay log, at most `LOG_LINES` per `LOG_WINDOW`.
#[derive(Default)]
struct LineLimit {
    window: Option<Instant>,
    lines: u32,
    suppressed: u32,
}
impl LineLimit {
    fn admit(&mut self, now: Instant) -> (bool, u32) {
        let mut summary = 0;
        if self
            .window
            .is_none_or(|start| now.saturating_duration_since(start) >= LOG_WINDOW)
        {
            self.window = Some(now);
            self.lines = 0;
            summary = std::mem::take(&mut self.suppressed);
        }
        self.lines += 1;
        let admitted = self.lines <= LOG_LINES;
        if !admitted {
            self.suppressed += 1;
        }
        (admitted, summary)
    }
}
fn forward_lines(input: impl Read, limit: &Mutex<LineLimit>, events: &JsonEvents) {
    let mut input = BufReader::new(input);
    let mut line = Vec::new();
    loop {
        line.clear();
        // Bounded: a line without a newline is cut, the rest read as the next one.
        match (&mut input).take(1024).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let (admitted, suppressed) = limit.lock().unwrap().admit(Instant::now());
        if suppressed > 0 {
            events.log(&format!("UxPlay: {suppressed} lines not logged"));
        }
        if admitted {
            events.log(&format!("UxPlay: {text}"));
        }
    }
}
fn terminate(child: &mut Child) {
    if let Ok(None) = child.try_wait() {
        unsafe {
            libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
    }
    let _ = child.wait();
}
/// Runs UxPlay until stopped, restarting it with the supervisor's backoff when it exits.
fn supervise(
    arguments: Vec<String>,
    events: Arc<JsonEvents>,
    stop: Arc<Stop>,
    alive: Arc<AtomicBool>,
) {
    let limit = Arc::new(Mutex::new(LineLimit::default()));
    let mut failures = 0;
    while !stop.stopped() {
        let started = Instant::now();
        match Command::new(TOOL)
            .args(&arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(mut child) => {
                alive.store(true, Ordering::Release);
                events.emit(
                    "airplay-mirror",
                    &serde_json::json!({"state":"receiver-started","pid":child.id()}),
                );
                let readers: Vec<_> = [
                    child
                        .stdout
                        .take()
                        .map(|o| Box::new(o) as Box<dyn Read + Send>),
                    child
                        .stderr
                        .take()
                        .map(|e| Box::new(e) as Box<dyn Read + Send>),
                ]
                .into_iter()
                .flatten()
                .map(|output| {
                    let (limit, events) = (limit.clone(), events.clone());
                    std::thread::spawn(move || forward_lines(output, &limit, &events))
                })
                .collect();
                let status = loop {
                    if stop.wait(IDLE) {
                        terminate(&mut child);
                        break None;
                    }
                    match child.try_wait() {
                        Ok(Some(status)) => break Some(status),
                        Ok(None) => {}
                        Err(e) => {
                            events.log(&format!("UxPlay wait failed: {e}"));
                            terminate(&mut child);
                            break None;
                        }
                    }
                };
                alive.store(false, Ordering::Release);
                for reader in readers {
                    let _ = reader.join();
                }
                if let Some(status) = status {
                    events.emit(
                        "airplay-mirror",
                        &serde_json::json!({"state":"receiver-exited","status":status.to_string()}),
                    );
                }
            }
            Err(e) => events.log(&format!("UxPlay could not start: {e}")),
        }
        if started.elapsed() >= Duration::from_secs(30) {
            failures = 0;
        }
        let delay = crate::supervisor::restart_delay(Default::default(), failures);
        failures = failures.saturating_add(1);
        if stop.wait(delay) {
            break;
        }
    }
}

/// The receiver threads and, outside tests, UxPlay for one configuration.
struct Running {
    config: MirrorConfig,
    stop: Arc<Stop>,
    shared: Arc<Shared>,
    alive: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
}
impl Running {
    fn start(
        config: MirrorConfig,
        input: Arc<DiPlayInput>,
        events: Arc<JsonEvents>,
        proc_root: PathBuf,
        launch: bool,
        linger: Duration,
    ) -> Result<(Self, u16, u16)> {
        let (video, audio) = (bind()?, bind()?);
        let ports = (video.local_addr()?.port(), audio.local_addr()?.port());
        let shared = Arc::new(Shared {
            input,
            events: events.clone(),
            state: Mutex::default(),
            linger,
        });
        let stop = Arc::new(Stop::default());
        let alive = Arc::new(AtomicBool::new(false));
        let mut running = Self {
            config: config.clone(),
            stop: stop.clone(),
            shared: shared.clone(),
            alive: alive.clone(),
            workers: Vec::new(),
        };
        let result = (|| -> Result<()> {
            let (s, x) = (shared.clone(), stop.clone());
            running.workers.push(crate::platform::spawn_worker(
                "airplay-video",
                Box::new(move || receive_video(video, s, x, proc_root, config.port)),
            )?);
            let (s, x) = (shared.clone(), stop.clone());
            running.workers.push(crate::platform::spawn_worker(
                "airplay-audio",
                Box::new(move || receive_audio(audio, s, x)),
            )?);
            if launch {
                let arguments = running.config.arguments(ports.0, ports.1);
                running.workers.push(crate::platform::spawn_worker(
                    "airplay-uxplay",
                    Box::new(move || supervise(arguments, events, stop, alive)),
                )?);
            }
            Ok(())
        })();
        match result {
            Ok(()) => Ok((running, ports.0, ports.1)),
            Err(e) => {
                running.stop();
                Err(e)
            }
        }
    }
    fn stop(self) {
        self.stop.set();
        for worker in self.workers {
            let _ = worker.join();
        }
        self.shared.end("stopped");
    }
}

/// Starts and stops UxPlay as the settings ask and reports its state to the admin page.
pub struct AirPlayMirror {
    input: Arc<DiPlayInput>,
    events: Arc<JsonEvents>,
    root: PathBuf,
    running: Mutex<Option<Running>>,
    /// A wanted configuration that could not start, and when to try again.
    waiting: Mutex<Option<(MirrorConfig, Instant)>>,
}
impl AirPlayMirror {
    pub fn new(input: Arc<DiPlayInput>, events: Arc<JsonEvents>, root: PathBuf) -> Self {
        Self {
            input,
            events,
            root,
            running: Mutex::default(),
            waiting: Mutex::default(),
        }
    }
    /// UxPlay is an executable on `PATH`.
    pub fn available(&self) -> bool {
        crate::host_capabilities::tool_present(
            &self.root,
            &std::env::var_os("PATH").unwrap_or_default(),
            TOOL,
        ) == Some(true)
    }
    /// Starts, restarts or stops UxPlay for `config`. Cheap when nothing changed, so the relay
    /// calls it on every tick and a settings change applies at once.
    pub fn reconcile(&self, config: Option<MirrorConfig>) {
        let mut running = self.running.lock().unwrap();
        if config.is_none() {
            *self.waiting.lock().unwrap() = None;
        }
        if running.as_ref().map(|r| &r.config) == config.as_ref() {
            return;
        }
        if let Some(old) = running.take() {
            old.stop();
            self.events
                .emit("airplay-mirror", &serde_json::json!({"state":"off"}));
        }
        let Some(config) = config else {
            return;
        };
        let now = Instant::now();
        {
            let mut waiting = self.waiting.lock().unwrap();
            if waiting
                .as_ref()
                .is_some_and(|(c, retry)| c == &config && now < *retry)
            {
                return;
            }
            *waiting = Some((config.clone(), now + Duration::from_secs(30)));
        }
        if !self.available() {
            self.events.log(
                "AirPlay mirroring is on, but uxplay is not on PATH; install UxPlay 1.73 or later",
            );
            return;
        }
        if let Ok(text) = crate::platform::command(
            &crate::ProcessCommandRunner::new(),
            &[TOOL, "-v"],
            Duration::from_secs(3),
        ) {
            let text = text.trim();
            self.events.log(&format!("AirPlay mirroring uses {text}"));
            if parse_version(text).is_some_and(|v| v < MINIMUM_VERSION) {
                self.events.log(
                    "AirPlay mirroring needs UxPlay 1.73 or later for -vrtp; this version will fail",
                );
            }
        }
        match Running::start(
            config,
            self.input.clone(),
            self.events.clone(),
            self.root.clone(),
            true,
            LINGER,
        ) {
            Ok((started, _, _)) => {
                *self.waiting.lock().unwrap() = None;
                *running = Some(started);
            }
            Err(e) => self
                .events
                .log(&format!("AirPlay mirroring could not start: {e}")),
        }
    }
    pub fn stop(&self) {
        self.reconcile(None);
    }
    /// For the admin page: whether UxPlay is installed, wanted and running, and an iPhone mirrors.
    pub fn status(&self) -> serde_json::Value {
        let running = self.running.lock().unwrap();
        serde_json::json!({
            "available": self.available(),
            "enabled": running.is_some() || self.waiting.lock().unwrap().is_some(),
            "running": running.as_ref().is_some_and(|r| r.alive.load(Ordering::Acquire)),
            "mirroring": running
                .as_ref()
                .is_some_and(|r| r.shared.state.lock().unwrap().session.is_some()),
        })
    }
}

#[cfg(test)]
mod tests;
