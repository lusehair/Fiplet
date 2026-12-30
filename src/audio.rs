//! Audio: plays the live AAC Icecast stream, decoded in-process (`ureq` +
//! symphonia via rodio). No local files, no ffmpeg.
//!
//! Three kinds of threads, so that none can block the others:
//!
//! - a **stream thread** per connection downloads, decodes and queues audio a
//!   few seconds ahead ([`stream`]);
//! - CoreAudio's **real-time callback** only empties that queue
//!   ([`LiveSource`]): it never waits for the network, it plays silence when
//!   the queue runs dry;
//! - the **audio thread** ([`Session`]) owns the output device and takes the
//!   decisions.
//!
//! Whatever breaks (connection lost or silent, corrupt data, output device
//! gone, panic in a dependency) is reported to the audio thread, which starts a
//! new connection. Meanwhile the broken stream keeps playing what it had
//! buffered, so most reconnections are inaudible. As a last resort, a watchdog
//! rebuilds everything when nothing has been played for a few seconds,
//! whatever the reason.
//!
//! While paused there is no connection, no open device and no timer.

use std::error::Error;
use std::io::{self, Read, Seek, SeekFrom};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};
use std::vec;

use rodio::cpal::traits::{DeviceTrait, HostTrait};
use rodio::cpal::{self, BufferSize, SupportedBufferSize};
use rodio::mixer::Mixer;
use rodio::source::ChannelVolume;
use rodio::{
    ChannelCount, CpalError, CpalErrorKind, Decoder, DeviceSinkBuilder, MixerDeviceSink,
    SampleRate, Source,
};

use crate::model::{AppEvent, EventSender};

/// Commands accepted by the audio thread.
///
/// Pause / resume are explicit (not a toggle): the audio thread keeps track of
/// what the *user* wants, independently of the output's state.
pub enum AudioCmd {
    /// Stops playback and starts the live stream (Icecast URL). Also used to
    /// resume: reconnecting resyncs audio with the live edge.
    PlayStream(String),
    /// Stops playback and releases the connection and the output device.
    Pause,
    /// Starts afresh if playing, else no-op. For when the connection and the
    /// output are known to be stale (the Mac just woke up).
    Restart,
}

/// Seconds of audio buffered before playback starts. The server sends about 4 s
/// at once, then at playback speed: this is all the margin there will ever be
/// to absorb network jitter.
const PREBUFFER_SECS: usize = 4;
/// Same, once the buffer has run dry: long enough not to stutter.
const REBUFFER_SECS: usize = 2;
/// Seconds of audio queued at most; TCP backpressure beyond that.
const QUEUE_SECS: usize = 20;
/// Granularity of the queue. Also how fast a cancelled stream falls silent.
const CHUNKS_PER_SEC: usize = 20;
/// Output buffer, in frames, if the device allows it (many Bluetooth headsets
/// don't). Latency doesn't matter for a radio: a large buffer means fewer
/// wake-ups and more slack when the Mac is busy.
const OUTPUT_FRAMES: u32 = 4096;

/// Delays driving the recovery logic, grouped so that tests can shrink them.
#[derive(Clone, Copy)]
struct Timing {
    /// Finding the server (DNS), then connecting to it (TCP + TLS).
    connect: Duration,
    /// Silence on an open connection before it is declared dead: a socket
    /// killed by sleep or by a network change never errors out. Short enough
    /// for the replacement to be ready before the buffer is empty.
    stall: Duration,
    /// Everything from the connection attempt to a full prebuffer.
    ready: Duration,
    /// How long nothing may be played before everything is rebuilt.
    watchdog: Duration,
    /// How long a stream must have played for its end to be retried at once.
    stable: Duration,
    /// Reconnection backoff: first delay, doubling up to the second one.
    retry_min: Duration,
    retry_max: Duration,
    /// Plugging a device in can change the default output several times in a
    /// row: how long to let it settle.
    settle: Duration,
}

impl Timing {
    const LIVE: Timing = Timing {
        connect: Duration::from_secs(8),
        stall: Duration::from_secs(3),
        ready: Duration::from_secs(15),
        watchdog: Duration::from_secs(6),
        stable: Duration::from_secs(10),
        retry_min: Duration::from_secs(2),
        retry_max: Duration::from_secs(15),
        settle: Duration::from_secs(1),
    };
}

type BoxError = Box<dyn Error>;

/// What the audio thread reacts to. The `id`s tell the current connection or
/// output from the previous ones, whose messages may still be in the queue.
enum Msg {
    Cmd(AudioCmd),
    /// Connected and buffered: ready to be played.
    Ready {
        id: u64,
        source: LiveSource,
    },
    /// The stream thread is done, for whatever reason.
    Ended {
        id: u64,
        error: String,
    },
    /// The stream has been played to its end: silence from now on.
    Finished {
        id: u64,
    },
    /// The default output changed. CoreAudio already moved the sound there.
    OutputChanged {
        id: u64,
    },
    /// The output is dead.
    OutputLost {
        id: u64,
        error: String,
    },
}

/// Handle to the audio thread.
pub struct Audio(Sender<Msg>);

impl Audio {
    pub fn send(&self, cmd: AudioCmd) {
        let _ = self.0.send(Msg::Cmd(cmd));
    }
}

/// Starts the audio thread. `events` is used to report outages / recovery to
/// the UI.
pub fn spawn(events: EventSender) -> Audio {
    spawn_with(events, Timing::LIVE, Box::new(open_device))
}

fn spawn_with(events: EventSender, timing: Timing, open_output: OpenOutput) -> Audio {
    let (tx, rx) = mpsc::channel();
    let handle = Audio(tx.clone());
    std::thread::Builder::new()
        .name("audio".into())
        .spawn(move || run(rx, Session::new(tx, events, timing, open_output)))
        .expect("failed to spawn the audio thread");
    handle
}

fn run(rx: Receiver<Msg>, mut session: Session) {
    loop {
        // `recv` cannot fail: the session itself holds a sender.
        let msg = match session.wake_at() {
            None => rx.recv().ok(),
            Some(at) => rx
                .recv_timeout(at.saturating_duration_since(Instant::now()))
                .ok(),
        };
        let step = catch_unwind(AssertUnwindSafe(|| {
            if let Some(msg) = msg {
                session.handle(msg);
            }
            session.tick();
        }));
        // A dependency panicked (audio driver…): start over rather than leave
        // the app mute until it is restarted.
        if step.is_err() {
            session.recover();
        }
    }
}

// ---------------------------------------------------------------------------
// Audio thread
// ---------------------------------------------------------------------------

/// State of the audio thread.
struct Session {
    /// Given to the stream threads and to the output, to report back.
    tx: Sender<Msg>,
    events: EventSender,
    timing: Timing,
    open_output: OpenOutput,
    agent: ureq::Agent,
    last_id: u64,
    /// What the user wants to hear; `None` while paused.
    url: Option<String>,
    output: Option<OpenedOutput>,
    /// The stream being played, if and only if there is sound. May outlive its
    /// connection, until its buffer is empty or its replacement is ready.
    playing: Option<Playing>,
    phase: Phase,
    /// Delay before the next retry.
    backoff: Duration,
}

enum Phase {
    /// Nothing to prepare: paused, or `playing` is healthy.
    Steady,
    /// A connection is being established and buffered.
    Connecting { conn: Connection, deadline: Instant },
    /// The next connection attempt is scheduled.
    Waiting { until: Instant },
}

struct OpenedOutput {
    id: u64,
    sink: Box<dyn Output>,
    /// To be opened again at the next opportunity.
    outdated: bool,
}

struct Playing {
    conn: Connection,
    since: Instant,
    /// Progress seen by the watchdog, and when to look again.
    played: usize,
    check_at: Instant,
}

impl Session {
    fn new(
        tx: Sender<Msg>,
        events: EventSender,
        timing: Timing,
        open_output: OpenOutput,
    ) -> Session {
        Session {
            tx,
            events,
            timing,
            open_output,
            agent: http(&timing),
            last_id: 0,
            url: None,
            output: None,
            playing: None,
            phase: Phase::Steady,
            backoff: timing.retry_min,
        }
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Cmd(AudioCmd::PlayStream(url)) => self.play(url),
            Msg::Cmd(AudioCmd::Pause) => self.stop(),
            Msg::Cmd(AudioCmd::Restart) => {
                if let Some(url) = self.url.clone() {
                    self.stop();
                    self.play(url);
                }
            }
            Msg::Ready { id, source } => self.ready(id, source),
            Msg::Ended { id, error } => {
                if self.is_playing(id) {
                    self.replace(&error);
                } else if self.is_connecting(id) {
                    self.retry_later(&error, AppEvent::StreamOffline);
                }
            }
            Msg::Finished { id } => {
                if self.is_playing(id) {
                    self.silent("nothing left to play");
                }
            }
            Msg::OutputChanged { id } => {
                if self.output.as_ref().is_some_and(|o| o.id == id) {
                    self.renew_output();
                }
            }
            Msg::OutputLost { id, error } => {
                if self.output.as_ref().is_some_and(|o| o.id == id) {
                    self.output = None;
                    self.silent(&error);
                }
            }
        }
    }

    fn is_playing(&self, id: u64) -> bool {
        self.playing.as_ref().is_some_and(|p| p.conn.link.id == id)
    }

    fn is_connecting(&self, id: u64) -> bool {
        matches!(&self.phase, Phase::Connecting { conn, .. } if conn.link.id == id)
    }

    /// When `tick` has something to do; `None` if only a message can change
    /// anything.
    fn wake_at(&self) -> Option<Instant> {
        let step = match &self.phase {
            Phase::Steady => None,
            Phase::Connecting { deadline: at, .. } | Phase::Waiting { until: at } => Some(*at),
        };
        let check = self.playing.as_ref().map(|p| p.check_at);
        step.into_iter().chain(check).min()
    }

    fn tick(&mut self) {
        let now = Instant::now();
        if self.playing.as_ref().is_some_and(|p| now >= p.check_at) {
            self.check_progress();
        }
        match self.phase {
            Phase::Waiting { until } if now >= until => self.connect(),
            Phase::Connecting { deadline, .. } if now >= deadline => {
                self.retry_later("no audio received in time", AppEvent::StreamOffline);
            }
            _ => {}
        }
    }

    /// Watchdog: the output may stop asking for audio, or the stream stop
    /// providing any, without either reporting it.
    fn check_progress(&mut self) {
        let Some(p) = &mut self.playing else { return };
        let played = p.conn.link.played.load(Ordering::Relaxed);
        let stuck = played == p.played;
        p.played = played;
        p.check_at = Instant::now() + self.timing.watchdog;
        if stuck {
            self.output = None;
            self.silent("playback is stuck");
        } else if (self.output.as_ref()).is_some_and(|o| !o.outdated && o.sink.is_outdated()) {
            self.renew_output();
        }
    }

    fn play(&mut self, url: String) {
        self.url = Some(url);
        // Silence at once: the user asked for something else.
        self.playing = None;
        self.backoff = self.timing.retry_min;
        self.connect();
        // Opening a device takes a moment: do it while the stream is buffering.
        if let Err(e) = self.ensure_output() {
            self.retry_later(&e.to_string(), AppEvent::AudioUnavailable);
        }
    }

    fn stop(&mut self) {
        self.url = None;
        self.phase = Phase::Steady;
        self.playing = None;
        self.output = None;
    }

    /// Starts a connection. Whatever is playing goes on until it is ready.
    fn connect(&mut self) {
        let Some(url) = self.url.clone() else { return };
        self.last_id += 1;
        let link = Link::new(self.last_id, self.tx.clone());
        let conn = Connection { link: link.clone() };
        let agent = self.agent.clone();
        let spawned = std::thread::Builder::new()
            .name("audio-stream".into())
            .spawn(move || stream(&agent, &url, &link));
        match spawned {
            Ok(_) => {
                self.phase = Phase::Connecting {
                    conn,
                    deadline: Instant::now() + self.timing.ready,
                }
            }
            Err(e) => self.retry_later(&e.to_string(), AppEvent::StreamOffline),
        }
    }

    /// The connection is buffered: it replaces whatever was playing. (If the
    /// attempt has been abandoned since, dropping `source` ends its thread.)
    fn ready(&mut self, id: u64, source: LiveSource) {
        if !self.is_connecting(id) {
            return;
        }
        let output = match self.ensure_output() {
            Ok(output) => output,
            Err(e) => return self.retry_later(&e.to_string(), AppEvent::AudioUnavailable),
        };
        output.add(source);
        if let Phase::Connecting { conn, .. } = std::mem::replace(&mut self.phase, Phase::Steady) {
            let now = Instant::now();
            self.playing = Some(Playing {
                conn,
                since: now,
                played: 0,
                check_at: now + self.timing.watchdog,
            });
        }
        self.events.send(AppEvent::StreamOnline);
    }

    /// The output, opened on the current default device if it isn't already.
    fn ensure_output(&mut self) -> Result<&dyn Output, BoxError> {
        if self.output.as_ref().is_none_or(|o| o.outdated) {
            self.last_id += 1;
            let sink = (self.open_output)(self.last_id, &self.tx)?;
            self.output = Some(OpenedOutput {
                id: self.last_id,
                sink,
                outdated: false,
            });
        }
        match &self.output {
            Some(o) => Ok(&*o.sink),
            None => Err("no audio output".into()),
        }
    }

    /// The default output is no longer what it was when it was opened: another
    /// device, or the same in another format. The sound goes on, converted by
    /// CoreAudio, so there is no hurry: open it again along with a new stream,
    /// without interrupting the current one.
    fn renew_output(&mut self) {
        let Some(output) = &mut self.output else {
            return;
        };
        output.outdated = true;
        let settled = Instant::now() + self.timing.settle;
        match &mut self.phase {
            Phase::Steady => self.phase = Phase::Waiting { until: settled },
            Phase::Waiting { until } => *until = settled.min(*until),
            Phase::Connecting { .. } => {}
        }
    }

    /// The sound has stopped (unless it hadn't started yet).
    fn silent(&mut self, why: &str) {
        if self.playing.is_some() {
            self.replace(why);
            self.playing = None;
            self.events.send(AppEvent::StreamOffline);
        }
    }

    /// What is playing broke. If it had been fine until then, reconnect at once:
    /// what is left in the buffer covers for it. If it had barely started, don't
    /// insist.
    fn replace(&mut self, why: &str) {
        if !matches!(self.phase, Phase::Steady) {
            log!("audio: {why}, already reconnecting");
            return;
        }
        let was_stable =
            (self.playing.as_ref()).is_some_and(|p| p.since.elapsed() >= self.timing.stable);
        if was_stable {
            log!("audio: {why}, reconnecting");
            self.backoff = self.timing.retry_min;
            self.connect();
        } else {
            self.retry_later(why, AppEvent::StreamOffline);
        }
    }

    /// The attempt failed: abandons it and schedules the next. Tells the UI,
    /// unless the previous stream is still playing: nobody may ever notice.
    fn retry_later(&mut self, why: &str, event: AppEvent) {
        log!("audio: {why}, retrying in {:?}", self.backoff);
        self.phase = Phase::Waiting {
            until: Instant::now() + self.backoff,
        };
        self.backoff = (self.backoff * 2).min(self.timing.retry_max);
        if self.playing.is_none() {
            // Release the device, which would otherwise keep the Mac awake for
            // as long as the outage lasts.
            self.output = None;
            self.events.send(event);
        }
    }

    /// Back to a known state after a panic.
    fn recover(&mut self) {
        self.playing = None;
        self.output = None;
        self.phase = Phase::Steady;
        if self.url.is_some() {
            self.retry_later("internal error", AppEvent::StreamOffline);
        }
    }
}

// ---------------------------------------------------------------------------
// Connection: stream thread -> queue -> output callback
// ---------------------------------------------------------------------------

/// State of a connection, shared by the stream thread (which fills the queue),
/// the output callback (which empties it) and the audio thread.
struct Link {
    id: u64,
    /// To report to the audio thread.
    tx: Sender<Msg>,
    /// The audio thread has lost interest: everybody stops.
    cancelled: AtomicBool,
    /// The stream thread is done: nothing more will be queued.
    ended: AtomicBool,
    /// Chunks queued and not played yet.
    queued: AtomicUsize,
    /// Chunks played. Only moves if audio comes in *and* the output asks for it,
    /// hence a proof of life for the whole chain.
    played: AtomicUsize,
}

impl Link {
    fn new(id: u64, tx: Sender<Msg>) -> Arc<Link> {
        Arc::new(Link {
            id,
            tx,
            cancelled: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            queued: AtomicUsize::new(0),
            played: AtomicUsize::new(0),
        })
    }
}

/// The audio thread's end of a connection: dropping it stops the other two.
struct Connection {
    link: Arc<Link>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.link.cancelled.store(true, Ordering::Relaxed);
    }
}

/// HTTP agent for the stream, which must stay open indefinitely: every wait is
/// limited, so that a dead connection is always noticed and its thread never
/// lingers, but not the response as a whole (`timeout_recv_body` would).
fn http(timing: &Timing) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_resolve(Some(timing.connect))
        .timeout_connect(Some(timing.connect))
        .timeout_per_read(Some(timing.stall))
        .user_agent(crate::USER_AGENT)
        .build()
        .new_agent()
}

/// Body of a stream thread: runs a connection until it breaks or is cancelled,
/// and always reports its end.
fn stream(agent: &ureq::Agent, url: &str, link: &Arc<Link>) {
    let error = match catch_unwind(AssertUnwindSafe(|| pump(agent, url, link))) {
        Ok(Ok(())) => "the stream ended".into(),
        Ok(Err(e)) => e.to_string(),
        Err(_) => "the decoder crashed".into(),
    };
    link.ended.store(true, Ordering::Release);
    let _ = link.tx.send(Msg::Ended { id: link.id, error });
}

/// Downloads, decodes and queues audio until the stream ends, or until nobody
/// listens any more.
fn pump(agent: &ureq::Agent, url: &str, link: &Arc<Link>) -> Result<(), BoxError> {
    let body = Body {
        reader: agent.get(url).call()?.into_body().into_reader(),
        link: link.clone(),
    };
    let mut decoder = Decoder::builder()
        .with_data(body)
        .with_hint("aac")
        .with_mime_type("audio/aac")
        .with_seekable(false)
        .build()?;
    let format = (decoder.channels(), decoder.sample_rate());
    // Whole frames only, or left and right would end up swapped.
    let chunk_len = format.1.get() as usize / CHUNKS_PER_SEC * format.0.get() as usize;

    let (queue, rx) = mpsc::sync_channel(QUEUE_SECS * CHUNKS_PER_SEC);
    let mut source = Some(LiveSource::new(rx, link.clone(), format));
    loop {
        let chunk: Vec<f32> = decoder.by_ref().take(chunk_len).collect();
        // Stopped short: the stream has ended, or is broken. Asking for more
        // would only mean waiting again. (Too bad for the last milliseconds.)
        if chunk.len() < chunk_len {
            return Ok(());
        }
        if (decoder.channels(), decoder.sample_rate()) != format {
            return Err("the audio format changed".into());
        }
        link.queued.fetch_add(1, Ordering::Relaxed);
        // Blocks while the queue is full; fails once the source is dropped.
        if queue.send(chunk).is_err() {
            return Ok(());
        }
        if link.queued.load(Ordering::Relaxed) >= PREBUFFER_SECS * CHUNKS_PER_SEC
            && let Some(source) = source.take()
        {
            let id = link.id;
            link.tx.send(Msg::Ready { id, source })?;
        }
    }
}

/// Adapts the HTTP body to the decoder's `Read + Seek` interface. The stream is
/// infinite and non-rewindable: `seek` fails (non-seekable decoder).
struct Body<R> {
    reader: R,
    link: Arc<Link>,
}

impl<R: Read> Read for Body<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // Checked here because the decoder goes through corrupt data without
        // ever returning.
        if self.link.cancelled.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        // The decoder doesn't say why it stopped: log it.
        self.reader
            .read(buf)
            .inspect_err(|e| log!("audio: stream read error: {e}"))
    }
}

impl<R> Seek for Body<R> {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Playing end of the queue, read by the output's real-time callback: must
/// never block. Yields silence when there is nothing to play, and ends once the
/// stream is over or cancelled.
struct LiveSource {
    rx: Receiver<Vec<f32>>,
    link: Arc<Link>,
    channels: ChannelCount,
    sample_rate: SampleRate,
    chunk: vec::IntoIter<f32>,
    /// Samples of silence to play before checking the queue again.
    silence: usize,
    /// The queue ran dry: wait for some margin before resuming.
    dry: bool,
}

impl LiveSource {
    fn new(
        rx: Receiver<Vec<f32>>,
        link: Arc<Link>,
        (channels, sample_rate): (ChannelCount, SampleRate),
    ) -> LiveSource {
        LiveSource {
            rx,
            link,
            channels,
            sample_rate,
            chunk: Vec::new().into_iter(),
            silence: 0,
            dry: false,
        }
    }

    /// Next chunk of audio, else a stretch of silence, else the end.
    fn refill(&mut self) -> Option<f32> {
        if self.link.cancelled.load(Ordering::Relaxed) {
            return None;
        }
        let resume = !self.dry
            || self.link.queued.load(Ordering::Relaxed) >= REBUFFER_SECS * CHUNKS_PER_SEC
            || self.link.ended.load(Ordering::Acquire);
        if resume {
            match self.rx.try_recv() {
                Ok(chunk) => {
                    self.dry = false;
                    self.link.queued.fetch_sub(1, Ordering::Relaxed);
                    self.link.played.fetch_add(1, Ordering::Relaxed);
                    self.chunk = chunk.into_iter();
                    return self.chunk.next();
                }
                Err(TryRecvError::Disconnected) => {
                    let id = self.link.id;
                    let _ = self.link.tx.send(Msg::Finished { id });
                    return None;
                }
                Err(TryRecvError::Empty) => self.dry = true,
            }
        }
        let (rate, channels) = (self.sample_rate.get(), self.channels.get());
        self.silence = rate as usize / CHUNKS_PER_SEC * channels as usize - 1;
        Some(0.0)
    }
}

impl Iterator for LiveSource {
    type Item = f32;

    #[inline]
    fn next(&mut self) -> Option<f32> {
        if let Some(sample) = self.chunk.next() {
            return Some(sample);
        }
        if self.silence > 0 {
            self.silence -= 1;
            return Some(0.0);
        }
        self.refill()
    }
}

impl Source for LiveSource {
    fn current_span_len(&self) -> Option<usize> {
        None // The format never changes.
    }

    fn channels(&self) -> ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> SampleRate {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

// ---------------------------------------------------------------------------
// Output device
// ---------------------------------------------------------------------------

/// An open audio output; dropping it releases the device. A trait only so that
/// the recovery logic can be tested without one.
trait Output {
    /// Plays `source`, on top of what is already playing.
    fn add(&self, source: LiveSource);
    /// Whether the device has changed format since it was opened.
    fn is_outdated(&self) -> bool;
}

struct DeviceOutput {
    sink: MixerDeviceSink,
    /// Format of the device once opened. Not necessarily the one asked for: only
    /// its changes matter, or a quirky device would be opened over and over.
    format: Option<(cpal::ChannelCount, cpal::SampleRate)>,
}

impl Output for DeviceOutput {
    fn add(&self, source: LiveSource) {
        mix(
            self.sink.mixer(),
            self.sink.config().channel_count(),
            source,
        );
    }

    /// cpal doesn't report it for the default output, which keeps the format it
    /// was opened with: a Bluetooth headset opened during a call would sound
    /// like a telephone long after it.
    fn is_outdated(&self) -> bool {
        let format = device_format();
        format.is_some() && format != self.format
    }
}

/// Adds `source` to a mixer with that many `channels`. Left to itself, rodio
/// would only play the left one on a mono output (headset during a call, some
/// USB speakers).
fn mix(mixer: &Mixer, channels: ChannelCount, source: LiveSource) {
    if channels.get() == 1 {
        // Despite its documentation, it adds the channels up: hence the volume.
        let volume = 1.0 / f32::from(source.channels.get());
        mixer.add(ChannelVolume::new(source, vec![volume]));
    } else {
        mixer.add(source);
    }
}

/// Opens an output, given its id and where to report its problems.
type OpenOutput = Box<dyn FnMut(u64, &Sender<Msg>) -> Result<Box<dyn Output>, BoxError> + Send>;

/// The system's default output, and the format it is using.
fn default_device() -> Result<(cpal::Device, cpal::SupportedStreamConfig), BoxError> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or("no audio output")?;
    let config = device.default_output_config()?;
    Ok((device, config))
}

fn device_format() -> Option<(cpal::ChannelCount, cpal::SampleRate)> {
    let (_, config) = default_device().ok()?;
    Some((config.channels(), config.sample_rate()))
}

/// Opens the system's default output in the format it is already using: asking
/// for another one would reconfigure the device for every app.
fn open_device(id: u64, tx: &Sender<Msg>) -> Result<Box<dyn Output>, BoxError> {
    let (device, config) = default_device()?;
    if config.channels() == 0 || config.sample_rate() == 0 {
        return Err("the audio output is not ready".into()); // rodio would panic
    }
    let preferred = match config.buffer_size() {
        SupportedBufferSize::Range { max, .. } if *max > 0 => {
            BufferSize::Fixed(OUTPUT_FRAMES.min(*max))
        }
        _ => BufferSize::Default,
    };
    let open = |size| {
        let tx = tx.clone();
        DeviceSinkBuilder::from_device(device.clone())?
            .with_buffer_size(size)
            .with_error_callback(move |e| report(&e, id, &tx))
            .open_stream()
    };
    let mut sink = open(preferred).or_else(|_| open(BufferSize::Default))?;
    sink.log_on_drop(false);
    Ok(Box::new(DeviceOutput {
        sink,
        format: device_format(),
    }))
}

/// Error callback of the output. Some of these "errors" are mere notifications.
fn report(error: &CpalError, id: u64, tx: &Sender<Msg>) {
    let msg = match error.kind() {
        // A glitch, already over. May come from the real-time thread.
        CpalErrorKind::Xrun | CpalErrorKind::RealtimeDenied => return,
        CpalErrorKind::DeviceChanged => Msg::OutputChanged { id },
        _ => Msg::OutputLost {
            id,
            error: error.to_string(),
        },
    };
    let _ = tx.send(msg);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::sync::Mutex;
    use std::sync::atomic::Ordering::SeqCst;
    use std::thread::{self, sleep};

    /// The server sends audio, and the output plays it, this much faster than
    /// in real life.
    const SPEED: usize = 2;

    const fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    /// Short enough not to wait for ages, long enough for a busy CI machine.
    /// Whether a stream was `stable` is not left to chance: tests choose.
    const FAST: Timing = Timing {
        connect: ms(1000),
        stall: ms(1000),
        ready: ms(3000),
        watchdog: ms(1000),
        stable: Duration::ZERO,
        retry_min: ms(50),
        retry_max: ms(400),
        settle: ms(50),
    };
    const NEVER_STABLE: Timing = Timing {
        stable: Duration::MAX,
        ..FAST
    };

    fn wait_for(what: &str, mut condition: impl FnMut() -> bool) {
        let start = Instant::now();
        while !condition() {
            assert!(start.elapsed() < Duration::from_secs(20), "no {what}");
            sleep(ms(5));
        }
    }

    // --- Fake Icecast server ------------------------------------------------

    /// What the server does with a connection.
    #[derive(Clone, Copy, PartialEq)]
    enum Reply {
        /// 5 s of audio at once, then at playback speed. Like the real one.
        Live,
        /// Same start, then closes the connection.
        Closes,
        /// Same start, then nothing, on a connection that stays open.
        Stalls,
        /// Same start, then data that makes no sense.
        TurnsToGarbage,
        /// Only data that makes no sense, forever.
        Garbage,
        /// Accepts the connection, and never answers.
        Mute,
        HangsUp,
        Busy,
    }
    use Reply::*;

    struct Server {
        url: String,
        /// When each connection was accepted.
        hits: Arc<Mutex<Vec<Instant>>>,
        /// Connections still open, as far as the server can tell.
        open: Arc<AtomicUsize>,
    }

    impl Server {
        /// Handles the nth connection as told by the nth reply; the last one
        /// applies to all the following connections.
        fn start(replies: &'static [Reply]) -> Server {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let server = Server {
                url: format!("http://{}/", listener.local_addr().unwrap()),
                hits: Arc::default(),
                open: Arc::default(),
            };
            let (hits, open) = (server.hits.clone(), server.open.clone());
            thread::spawn(move || {
                for socket in listener.incoming() {
                    let n = hits.lock().unwrap().len();
                    hits.lock().unwrap().push(Instant::now());
                    let (reply, open) = (replies[n.min(replies.len() - 1)], open.clone());
                    thread::spawn(move || {
                        open.fetch_add(1, SeqCst);
                        let _ = Self::answer(socket.unwrap(), reply);
                        open.fetch_sub(1, SeqCst);
                    });
                }
            });
            server
        }

        fn answer(mut socket: TcpStream, reply: Reply) -> io::Result<()> {
            if socket.read(&mut [0; 4096])? == 0 {
                return Ok(());
            }
            // Returns when the client goes away.
            let hang = |mut socket: TcpStream| socket.read(&mut [0]).map(|_| ());
            match reply {
                HangsUp => return Ok(()),
                Mute => return hang(socket),
                Busy => {
                    return socket.write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
                    );
                }
                _ => socket.write_all(b"HTTP/1.0 200 OK\r\nContent-Type: audio/aac\r\n\r\n")?,
            }
            if reply != Garbage {
                socket.write_all(&aac(ms(5000)))?;
            }
            match reply {
                Closes => Ok(()),
                Stalls => hang(socket),
                Live => loop {
                    sleep(ms(100));
                    socket.write_all(&aac(ms(100) * SPEED as u32))?;
                },
                _ => loop {
                    sleep(ms(10));
                    socket.write_all(&[0x55; 1024])?;
                },
            }
        }

        fn hits(&self) -> usize {
            self.hits.lock().unwrap().len()
        }

        fn open(&self) -> usize {
            self.open.load(SeqCst)
        }
    }

    /// Silence, as the real server would send it: AAC-LC in ADTS frames, 48 kHz
    /// stereo.
    fn aac(duration: Duration) -> Vec<u8> {
        const FRAME: [u8; 16] = [
            0xFF, 0xF1, 0x4C, 0x80, 0x02, 0x1F, 0xFC, // header
            0x21, 0x00, 0x49, 0x90, 0x02, 0x19, 0x00, 0x23, 0x80, // 1024 samples
        ];
        FRAME.repeat((duration.as_millis() as usize * 48).div_ceil(1024))
    }

    // --- Fake output device ---------------------------------------------------

    /// What the outputs opened by a test do, and what happened to them.
    #[derive(Default)]
    struct Device {
        /// Opening an output fails.
        missing: AtomicBool,
        /// Opening an output panics.
        crashes: AtomicBool,
        /// The outputs stop asking for audio.
        frozen: AtomicBool,
        /// The format has changed since the last output was opened.
        reformatted: AtomicBool,
        /// Outputs opened so far; how many still are.
        opened: AtomicUsize,
        open: AtomicUsize,
        /// Chunks played so far; times when there was nothing to play.
        played: AtomicUsize,
        dry: AtomicUsize,
        /// Id of the last output, and where to report its problems.
        last: Mutex<Option<(u64, Sender<Msg>)>>,
    }

    impl Device {
        fn open(self: &Arc<Self>, id: u64, tx: &Sender<Msg>) -> Result<Box<dyn Output>, BoxError> {
            assert!(!self.crashes.swap(false, SeqCst), "simulated driver crash");
            if self.missing.load(SeqCst) {
                return Err("no such device".into());
            }
            self.reformatted.store(false, SeqCst);
            self.opened.fetch_add(1, SeqCst);
            self.open.fetch_add(1, SeqCst);
            *self.last.lock().unwrap() = Some((id, tx.clone()));
            let output = FakeOutput {
                device: self.clone(),
                sources: Arc::default(),
            };
            let (device, sources) = (self.clone(), Arc::downgrade(&output.sources));
            thread::spawn(move || {
                // A real clock: `sleep` takes longer than asked.
                let mut last = Instant::now();
                while let Some(sources) = sources.upgrade() {
                    let elapsed = last.elapsed();
                    last += elapsed;
                    if !device.frozen.load(SeqCst) {
                        let frames = elapsed.as_secs_f64() * (48_000 * SPEED) as f64;
                        device.play(&mut sources.lock().unwrap(), frames as usize);
                    }
                    drop(sources);
                    sleep(ms(10));
                }
            });
            Ok(Box::new(output))
        }

        fn play(&self, sources: &mut Vec<LiveSource>, frames: usize) {
            let silent = !sources.is_empty() && sources.iter().all(|s| s.dry);
            self.dry.fetch_add(silent as usize, SeqCst);
            sources.retain_mut(|source| {
                let before = source.link.played.load(SeqCst);
                let alive = (0..2 * frames).all(|_| source.next().is_some());
                self.played
                    .fetch_add(source.link.played.load(SeqCst) - before, SeqCst);
                alive
            });
        }

        fn report(&self, msg: impl Fn(u64) -> Msg) {
            let last = self.last.lock().unwrap();
            let (id, tx) = last.as_ref().unwrap();
            tx.send(msg(*id)).unwrap();
        }
    }

    struct FakeOutput {
        device: Arc<Device>,
        sources: Arc<Mutex<Vec<LiveSource>>>,
    }

    impl Output for FakeOutput {
        fn add(&self, source: LiveSource) {
            self.sources.lock().unwrap().push(source);
        }

        fn is_outdated(&self) -> bool {
            self.device.reformatted.load(SeqCst)
        }
    }

    impl Drop for FakeOutput {
        fn drop(&mut self) {
            self.device.open.fetch_sub(1, SeqCst);
        }
    }

    // --- Everything together --------------------------------------------------

    struct Player {
        audio: Audio,
        device: Arc<Device>,
        events: Receiver<AppEvent>,
    }

    impl Drop for Player {
        fn drop(&mut self) {
            self.audio.send(AudioCmd::Pause);
        }
    }

    impl Player {
        fn new(timing: Timing) -> Player {
            let (tx, events) = mpsc::channel();
            let device = Arc::new(Device::default());
            let opener = device.clone();
            Player {
                audio: spawn_with(
                    EventSender::new(tx, || {}),
                    timing,
                    Box::new(move |id, tx| opener.open(id, tx)),
                ),
                device,
                events,
            }
        }

        fn play(&self, server: &Server) {
            self.audio.send(AudioCmd::PlayStream(server.url.clone()));
        }

        /// The next thing the UI is told.
        fn event(&self) -> &'static str {
            match self.events.recv_timeout(Duration::from_secs(20)) {
                Ok(AppEvent::StreamOnline) => "online",
                Ok(AppEvent::StreamOffline) => "offline",
                Ok(AppEvent::AudioUnavailable) => "no output",
                Ok(e) => panic!("unexpected {e:?}"),
                Err(e) => panic!("no event: {e}"),
            }
        }

        /// Waits for the outage to end.
        fn recovers(&self) {
            while !matches!(self.event(), "online") {}
        }

        /// Waits until `secs` more seconds of audio have been played.
        fn hears(&self, secs: f32) {
            let goal =
                self.device.played.load(SeqCst) + (secs * CHUNKS_PER_SEC as f32).ceil() as usize;
            wait_for("sound", || self.device.played.load(SeqCst) >= goal);
        }

        fn opened(&self) -> usize {
            self.device.opened.load(SeqCst)
        }

        fn is_released(&self) -> bool {
            self.device.open.load(SeqCst) == 0
        }

        fn had_gaps(&self) -> bool {
            self.device.dry.load(SeqCst) > 0
        }
    }

    #[test]
    fn a_healthy_stream_is_left_alone_until_paused() {
        let (player, server) = (Player::new(FAST), Server::start(&[Live]));
        player.play(&server);
        assert_eq!(player.event(), "online");
        // Longer than any of the timeouts: none must apply to the whole stream.
        player.hears(4.0 * SPEED as f32);
        assert_eq!((server.hits(), player.opened()), (1, 1));
        assert!(!player.had_gaps());

        player.audio.send(AudioCmd::Pause);
        wait_for("release", || player.is_released() && server.open() == 0);
        assert!(player.events.try_recv().is_err());
    }

    #[test]
    fn a_broken_stream_is_replaced_without_a_gap() {
        // The server sends 2.5 s in advance (at this `SPEED`): enough to notice
        // the silence once, but not twice, nor to wait before reconnecting.
        let player = Player::new(Timing {
            stall: ms(1500),
            retry_min: ms(1500),
            retry_max: ms(1500),
            ..FAST
        });
        let server = Server::start(&[Closes, Stalls, TurnsToGarbage, Live]);
        player.play(&server);
        for _ in 0..3 {
            assert_eq!(player.event(), "online");
        }
        assert!(!player.had_gaps());
        // Nothing tells garbage from a pause in the stream: this one is only
        // noticed once there is nothing left to play.
        assert_eq!(player.event(), "offline");
        assert_eq!(player.event(), "online");
        player.hears(1.0);
        // The previous ones are really gone.
        wait_for("clean-up", || server.open() == 1);
        assert_eq!(server.hits(), 4);
    }

    #[test]
    fn an_outage_is_reported_and_outlasted() {
        let player = Player::new(FAST);
        let server = Server::start(&[HangsUp, Busy, Mute, Garbage, Live]);
        player.play(&server);
        for _ in 0..4 {
            assert_eq!(player.event(), "offline");
            // An open device would keep the Mac awake.
            assert!(player.is_released());
        }
        assert_eq!(player.event(), "online");
        player.hears(1.0);
        wait_for("clean-up", || server.open() == 1);
    }

    #[test]
    fn an_outage_is_reported_when_it_can_be_heard() {
        // Two failures, during which the buffer keeps playing: not a word.
        let player = Player::new(NEVER_STABLE);
        let server = Server::start(&[Closes, Busy, Live]);
        player.play(&server);
        assert_eq!(player.event(), "online");
        assert_eq!(player.event(), "online");
        assert!(!player.had_gaps());

        // Same, but the buffer runs out.
        let server = Server::start(&[Closes, Busy]);
        player.play(&server);
        assert_eq!(player.event(), "online");
        assert_eq!(player.event(), "offline");
        wait_for("release", || player.is_released());

        // Same, in the middle of an attempt that will take ages to fail.
        let player = Player::new(Timing {
            stall: Duration::from_secs(3600),
            ready: Duration::from_secs(3600),
            watchdog: Duration::from_secs(3600),
            ..NEVER_STABLE
        });
        let server = Server::start(&[Closes, Mute]);
        player.play(&server);
        assert_eq!(player.event(), "online");
        assert_eq!(player.event(), "offline");
        assert_eq!((server.hits(), server.open()), (2, 1));
    }

    #[test]
    fn a_server_that_keeps_failing_is_not_hammered() {
        let (player, server) = (Player::new(NEVER_STABLE), Server::start(&[Closes]));
        player.play(&server);
        wait_for("retries", || server.hits() >= 6);
        let hits = server.hits.lock().unwrap();
        for (i, delay) in [50, 100, 200, 400, 400].into_iter().enumerate() {
            assert!(hits[i + 1] - hits[i] >= ms(delay), "retry {i}");
        }
    }

    #[test]
    fn a_missing_output_is_waited_for() {
        let (player, server) = (Player::new(FAST), Server::start(&[Live]));
        player.device.missing.store(true, SeqCst);
        player.play(&server);
        for _ in 0..3 {
            assert_eq!(player.event(), "no output");
        }
        player.device.missing.store(false, SeqCst);
        player.recovers();
        player.hears(1.0);

        // The new default output can't be opened, but the sound goes on.
        player.device.missing.store(true, SeqCst);
        player.device.report(|id| Msg::OutputChanged { id });
        player.hears(2.0);
        assert!(player.events.try_recv().is_err() && !player.had_gaps());
        // Then there is no output at all.
        player.device.report(|id| Msg::OutputLost {
            id,
            error: "unplugged".into(),
        });
        assert_eq!(player.event(), "offline");
        assert_eq!(player.event(), "no output");
        player.device.missing.store(false, SeqCst);
        player.recovers();
        player.hears(1.0);
    }

    #[test]
    fn a_change_of_output_is_followed_without_a_gap() {
        let (player, server) = (Player::new(FAST), Server::start(&[Live]));
        player.play(&server);
        assert_eq!(player.event(), "online");
        // Headphones, then USB, then speakers…
        for opened in 2..5 {
            player.hears(0.5);
            player.device.report(|id| Msg::OutputChanged { id });
            assert_eq!(player.event(), "online");
            assert_eq!(player.opened(), opened);
        }
        // Same device, in another format.
        player.device.reformatted.store(true, SeqCst);
        assert_eq!(player.event(), "online");
        assert_eq!(player.opened(), 5);
        player.hears(1.0);
        assert!(!player.had_gaps());
        assert_eq!(player.device.open.load(SeqCst), 1);
        wait_for("clean-up", || server.open() == 1);
    }

    #[test]
    fn a_new_output_is_tried_without_waiting() {
        let player = Player::new(Timing {
            retry_min: Duration::from_secs(3600),
            ..NEVER_STABLE
        });
        let server = Server::start(&[Closes, Live]);
        player.play(&server);
        assert_eq!(player.event(), "online");
        wait_for("disconnection", || server.open() == 0);
        sleep(ms(200)); // For the player to notice.
        player.device.report(|id| Msg::OutputChanged { id });
        assert_eq!(player.event(), "online");
        assert_eq!(player.opened(), 2);
    }

    #[test]
    fn a_dead_output_is_replaced_whether_or_not_it_says_so() {
        let (player, server) = (Player::new(FAST), Server::start(&[Live]));
        player.play(&server);
        assert_eq!(player.event(), "online");

        player.device.report(|id| Msg::OutputLost {
            id,
            error: "unplugged".into(),
        });
        assert_eq!(player.event(), "offline");
        assert_eq!(player.event(), "online");
        assert_eq!(player.opened(), 2);
        player.hears(0.5);

        player.device.frozen.store(true, SeqCst);
        assert_eq!(player.event(), "offline");
        player.device.frozen.store(false, SeqCst);
        assert_eq!(player.event(), "online");
        assert_eq!(player.opened(), 3);
        player.hears(1.0);
    }

    #[test]
    fn a_dead_output_is_noticed_even_while_reconnecting() {
        let player = Player::new(Timing {
            retry_min: Duration::from_secs(3600),
            ..NEVER_STABLE
        });
        let server = Server::start(&[Closes]);
        player.play(&server);
        assert_eq!(player.event(), "online");
        // The buffer will never be played to its end.
        player.device.frozen.store(true, SeqCst);
        assert_eq!(player.event(), "offline");
        wait_for("release", || player.is_released());
    }

    #[test]
    fn a_crash_is_survived() {
        let (player, server) = (Player::new(FAST), Server::start(&[Live]));
        player.device.crashes.store(true, SeqCst);
        player.play(&server);
        assert_eq!(player.event(), "offline");
        assert_eq!(player.event(), "online");
        player.hears(1.0);
    }

    #[test]
    fn only_the_last_station_asked_for_is_played() {
        let player = Player::new(FAST);
        let (a, b) = (Server::start(&[Live]), Server::start(&[Live]));
        for _ in 0..10 {
            player.play(&a);
            player.play(&b);
        }
        player.hears(1.0);
        wait_for("clean-up", || (a.open(), b.open()) == (0, 1));
        assert_eq!(player.device.open.load(SeqCst), 1);
    }

    #[test]
    fn a_connection_given_up_on_is_ignored() {
        let (tx, rx) = mpsc::channel();
        let (events_tx, events) = mpsc::channel();
        let (server, device) = (Server::start(&[Live]), Arc::new(Device::default()));
        let mut session = Session::new(
            tx,
            EventSender::new(events_tx, || {}),
            FAST,
            Box::new(move |id, tx| device.open(id, tx)),
        );
        let play = || Msg::Cmd(AudioCmd::PlayStream(server.url.clone()));
        session.handle(play());
        let too_late = rx.recv().unwrap();
        assert!(matches!(too_late, Msg::Ready { .. }));
        session.handle(play());
        session.handle(too_late);
        assert!(matches!(session.phase, Phase::Connecting { .. }));
        assert!(session.playing.is_none() && events.try_recv().is_err());
    }

    #[test]
    fn pausing_does_not_wait_for_the_network() {
        let (player, server) = (Player::new(FAST), Server::start(&[Mute]));
        player.play(&server);
        wait_for("connection", || server.hits() == 1);
        player.audio.send(AudioCmd::Pause);
        let asked = Instant::now();
        wait_for("release", || player.is_released());
        assert!(asked.elapsed() < FAST.stall);
        // And the connection gives up on its own, without a word.
        wait_for("clean-up", || server.open() == 0);
        sleep(FAST.retry_max);
        assert!(player.events.try_recv().is_err());
        assert_eq!(server.hits(), 1);
    }

    #[test]
    fn restarting_only_matters_while_playing() {
        let (player, server) = (Player::new(FAST), Server::start(&[Live]));
        player.audio.send(AudioCmd::Restart);
        player.play(&server);
        assert_eq!(player.event(), "online");
        player.audio.send(AudioCmd::Restart);
        assert_eq!(player.event(), "online");
        assert_eq!((server.hits(), player.opened()), (2, 2));

        player.audio.send(AudioCmd::Pause);
        player.audio.send(AudioCmd::Restart);
        wait_for("clean-up", || player.is_released() && server.open() == 0);
        assert_eq!(server.hits(), 2);
    }

    // --- Playing end of the queue ---------------------------------------------

    const CHUNK: usize = 48_000 / CHUNKS_PER_SEC * 2;

    /// A stereo source, the queue it plays, and what it reports.
    fn queue() -> (mpsc::SyncSender<Vec<f32>>, LiveSource, Receiver<Msg>) {
        let (tx, rx) = mpsc::sync_channel(QUEUE_SECS * CHUNKS_PER_SEC);
        let (msg_tx, msgs) = mpsc::channel();
        let format = (2.try_into().unwrap(), 48_000.try_into().unwrap());
        (tx, LiveSource::new(rx, Link::new(1, msg_tx), format), msgs)
    }

    fn push(tx: &mpsc::SyncSender<Vec<f32>>, source: &LiveSource, chunks: usize) {
        for _ in 0..chunks {
            source.link.queued.fetch_add(1, SeqCst);
            tx.send(vec![1.0; CHUNK]).unwrap();
        }
    }

    /// `None` once the source has ended.
    fn play_chunk(source: &mut LiveSource) -> Option<f32> {
        let samples: Vec<f32> = source.take(CHUNK).collect();
        assert!(samples.iter().all(|s| *s == samples[0]), "torn chunk");
        assert!(samples.is_empty() || samples.len() == CHUNK);
        samples.first().copied()
    }

    #[test]
    fn a_dry_queue_plays_silence_until_there_is_some_margin() {
        let (tx, mut source, _msgs) = queue();
        push(&tx, &source, 1);
        assert_eq!(play_chunk(&mut source), Some(1.0));
        assert_eq!(play_chunk(&mut source), Some(0.0));
        push(&tx, &source, REBUFFER_SECS * CHUNKS_PER_SEC - 1);
        assert_eq!(play_chunk(&mut source), Some(0.0));
        push(&tx, &source, 1);
        for _ in 0..REBUFFER_SECS * CHUNKS_PER_SEC {
            assert_eq!(play_chunk(&mut source), Some(1.0));
        }
        assert_eq!(play_chunk(&mut source), Some(0.0));
        let played = source.link.played.load(SeqCst);
        assert_eq!(played, 1 + REBUFFER_SECS * CHUNKS_PER_SEC);
    }

    #[test]
    fn a_stream_is_played_to_its_end_but_not_beyond_its_cancellation() {
        let (tx, mut source, msgs) = queue();
        assert_eq!(play_chunk(&mut source), Some(0.0));
        push(&tx, &source, 2);
        drop(tx);
        source.link.ended.store(true, SeqCst);
        assert_eq!(play_chunk(&mut source), Some(1.0));
        assert_eq!(play_chunk(&mut source), Some(1.0));
        assert!(msgs.try_recv().is_err());
        assert_eq!(play_chunk(&mut source), None);
        assert!(matches!(msgs.try_recv(), Ok(Msg::Finished { id: 1 })));

        let (tx, mut source, msgs) = queue();
        push(&tx, &source, 2);
        assert_eq!(play_chunk(&mut source), Some(1.0));
        source.link.cancelled.store(true, SeqCst);
        assert_eq!(play_chunk(&mut source), None);
        assert!(msgs.try_recv().is_err());
    }

    #[test]
    fn a_mono_output_plays_both_channels() {
        let (tx, source, _msgs) = queue();
        let left_only = [1.0, 0.0].repeat(CHUNK / 2);
        source.link.queued.fetch_add(1, SeqCst);
        tx.send(left_only).unwrap();
        let mono = 1.try_into().unwrap();
        let (mixer, output) = rodio::mixer::mixer(mono, source.sample_rate);
        mix(&mixer, mono, source);
        assert!(output.take(CHUNK / 2).all(|sample| sample == 0.5));
    }
}
