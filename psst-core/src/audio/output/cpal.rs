//! Output through cpal.  The stream is watched while it should be sounding: when the device
//! stops taking samples (sound server restarted, headset turned off, computer suspended) it is
//! opened again on the current default device, and the source goes on where it was.

use std::{
    panic::{self, AssertUnwindSafe},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use crossbeam_channel::{bounded, Sender};
use num_traits::Pow;
use parking_lot::Mutex;

use crate::{
    actor::{Act, Actor, ActorHandle},
    audio::{
        output::{AudioOutput, AudioSink},
        source::{AudioSource, Empty},
    },
    error::Error,
};

#[cfg(not(test))]
mod timing {
    use std::time::Duration;
    /// How often a sounding stream is checked.
    pub const CHECK: Duration = Duration::from_secs(1);
    /// Without samples taken for this long, the stream is dead.
    pub const STALL: Duration = Duration::from_secs(3);
    /// Same, when the stream has also reported errors.
    pub const STALL_WITH_ERRORS: Duration = Duration::from_secs(1);
    /// Limit for the wait between attempts.
    pub const MAX_WAIT: Duration = Duration::from_secs(20);
}
#[cfg(test)]
mod timing {
    use std::time::Duration;
    pub const CHECK: Duration = Duration::from_millis(20);
    pub const STALL: Duration = Duration::from_millis(150);
    pub const STALL_WITH_ERRORS: Duration = Duration::from_millis(40);
    pub const MAX_WAIT: Duration = Duration::from_millis(300);
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Format {
    pub channels: u16,
    pub sample_rate: u32,
}

/// An open stream.  Dropping it may block if the device is dead.
pub(crate) trait OutputStream {
    fn play(&self) -> Result<(), Error>;
    fn pause(&self) -> Result<(), Error>;
    fn close(self: Box<Self>);
}

/// Opens streams on the default device, with the preferred format if the device has it.
/// `Callbacks` are what the stream calls from its own thread.
pub(crate) trait Opener: Send + 'static {
    fn open(
        &mut self,
        preferred: Option<Format>,
        callbacks: &dyn Fn(Format) -> Callbacks,
    ) -> Result<(Box<dyn OutputStream>, Format), Error>;
}

pub struct CpalOutput {
    _handle: ActorHandle<StreamMsg>,
    sink: CpalSink,
}

impl CpalOutput {
    pub fn open() -> Result<Self, Error> {
        Self::open_with(CpalOpener)
    }

    pub(crate) fn open_with(opener: impl Opener) -> Result<Self, Error> {
        let shared = Arc::new(Shared::new());
        // cpal streams cannot move between threads, so the actor opens it
        let (opened_send, opened_recv) = bounded(1);
        let handle = Stream::spawn_with_default_cap("audio_output", {
            let shared = shared.clone();
            move |_| {
                let mut stream = Stream {
                    opener: Box::new(opener),
                    shared,
                    stream: None,
                    playing: false,
                    since: Instant::now(),
                    failures: 0,
                };
                let _ = opened_send.send(stream.open());
                stream
            }
        });
        opened_recv.recv().map_err(|_| Error::JoinError)??;
        let sink = CpalSink {
            shared,
            stream_send: handle.sender(),
        };
        Ok(Self {
            _handle: handle,
            sink,
        })
    }
}

impl AudioOutput for CpalOutput {
    type Sink = CpalSink;

    fn sink(&self) -> Self::Sink {
        self.sink.clone()
    }
}

#[derive(Clone)]
pub struct CpalSink {
    shared: Arc<Shared>,
    stream_send: Sender<StreamMsg>,
}

impl CpalSink {
    fn send_to_stream(&self, msg: StreamMsg) {
        if self.stream_send.send(msg).is_err() {
            log::error!("output stream actor is dead");
        }
    }
}

impl AudioSink for CpalSink {
    fn channel_count(&self) -> usize {
        self.shared.format.lock().channels as usize
    }

    fn sample_rate(&self) -> u32 {
        self.shared.format.lock().sample_rate
    }

    fn set_volume(&self, volume: f32) {
        self.shared.mixer.lock().volume = volume;
    }

    fn play(&self, source: impl AudioSource) {
        self.shared.set_source(Box::new(source));
    }

    fn pause(&self) {
        self.send_to_stream(StreamMsg::Pause);
        self.shared.mixer.lock().playing = false;
    }

    fn resume(&self) {
        self.shared.mixer.lock().playing = true;
        self.send_to_stream(StreamMsg::Resume);
    }

    fn stop(&self) {
        self.play(Empty);
        self.pause();
    }

    fn close(&self) {
        self.send_to_stream(StreamMsg::Close);
    }

    fn is_broken(&self) -> bool {
        self.shared.broken.load(Ordering::Relaxed)
    }
}

/// What sounds.  It outlives the streams, so a new one goes on where the last one stopped.
struct Mixer {
    source: Box<dyn AudioSource>,
    playing: bool,
    volume: f32,
}

struct Shared {
    mixer: Mutex<Mixer>,
    format: Mutex<Format>,
    /// Identifies the open stream; the callbacks of older ones do nothing.
    generation: AtomicU64,
    epoch: Instant,
    /// Milliseconds from `epoch` to the last time the device took samples.
    last_samples: AtomicU64,
    /// Errors since the last samples.
    errors: AtomicU32,
    broken: AtomicBool,
}

impl Shared {
    fn new() -> Self {
        Self {
            mixer: Mutex::new(Mixer {
                source: Box::new(Empty),
                playing: false,
                volume: 1.0, // We start with the full volume.
            }),
            format: Mutex::new(Format {
                channels: 2,
                sample_rate: 44_100,
            }),
            generation: AtomicU64::new(0),
            epoch: Instant::now(),
            last_samples: AtomicU64::new(0),
            errors: AtomicU32::new(0),
            broken: AtomicBool::new(false),
        }
    }

    fn set_source(&self, source: Box<dyn AudioSource>) {
        let old = std::mem::replace(&mut self.mixer.lock().source, source);
        // dropped with the mixer unlocked, the audio thread must not wait for it
        drop(old);
    }

    fn last_samples(&self) -> Instant {
        self.epoch + Duration::from_millis(self.last_samples.load(Ordering::Relaxed))
    }
}

/// The two callbacks of a stream.
#[derive(Clone)]
pub(crate) struct Callbacks {
    shared: Arc<Shared>,
    generation: u64,
}

impl Callbacks {
    fn is_current(&self) -> bool {
        self.shared.generation.load(Ordering::SeqCst) == self.generation
    }

    pub fn write_samples(&self, output: &mut [f32]) {
        let mut written = 0;
        if self.is_current() {
            let now = self.shared.epoch.elapsed().as_millis() as u64;
            self.shared.last_samples.store(now, Ordering::Relaxed);
            self.shared.errors.store(0, Ordering::Relaxed);

            let mixer = &mut *self.shared.mixer.lock();
            if mixer.playing {
                // Write out as many samples as possible from the audio source to the
                // output buffer.
                written = mixer.source.write(output);

                // Apply scaled global volume level.
                let scaled_volume = mixer.volume.pow(4);
                output[..written]
                    .iter_mut()
                    .for_each(|s| *s *= scaled_volume);
            }
        }
        // Mute any remaining samples.
        output[written..].iter_mut().for_each(|s| *s = 0.0);
    }

    pub fn error(&self, err: &dyn std::fmt::Display) {
        if !self.is_current() {
            // cpal's ALSA thread retries a failed write for ever, so an abandoned stream
            // would never end: unwind out of it (this does not run the panic hook).
            #[cfg(target_os = "linux")]
            panic::resume_unwind(Box::new("abandoned audio stream"));
            #[cfg(not(target_os = "linux"))]
            return;
        }
        let errors = self.shared.errors.fetch_add(1, Ordering::Relaxed);
        if errors == 0 {
            log::warn!("audio output: stream error: {err}");
        } else if errors > 5 {
            // a dead device fails thousands of times a second
            thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Owns the stream, and replaces it when it dies.
struct Stream {
    opener: Box<dyn Opener>,
    shared: Arc<Shared>,
    stream: Option<Box<dyn OutputStream>>,
    playing: bool,
    /// when the stream was opened, resumed, or last failed to open
    since: Instant,
    /// attempts since it last sounded
    failures: u32,
}

impl Stream {
    fn open(&mut self) -> Result<(), Error> {
        let generation = self.shared.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.shared.errors.store(0, Ordering::Relaxed);
        self.since = Instant::now();
        let old = *self.shared.format.lock();
        // a reopened stream keeps the format if it can, so the source still fits
        let preferred = (generation > 1).then_some(old);
        let shared = &self.shared;
        let (stream, format) = self.opener.open(preferred, &|format| {
            let changed = std::mem::replace(&mut *shared.format.lock(), format) != format;
            if changed && generation > 1 {
                // made for another format; the player notices it and loads the track again
                shared.set_source(Box::new(Empty));
            }
            Callbacks {
                shared: shared.clone(),
                generation,
            }
        })?;
        if format != old {
            log::info!("audio output: format {format:?}");
        }
        if self.playing {
            stream.play()?;
        }
        self.stream = Some(stream);
        Ok(())
    }

    fn close(&mut self) {
        // first, so that the callbacks of this stream stop
        self.shared.generation.fetch_add(1, Ordering::SeqCst);
        if let Some(stream) = self.stream.take() {
            stream.close();
        }
    }

    fn reopen(&mut self) {
        self.shared.broken.store(true, Ordering::Relaxed);
        self.failures += 1;
        log::warn!("audio output: the device stopped, opening it again (attempt {})", self.failures);
        self.close();
        if let Err(err) = self.open() {
            log::warn!("audio output: could not open the device: {err}");
        }
    }

    fn check(&mut self) {
        let last = self.shared.last_samples();
        // errors are counted from the last samples
        let fails = self.shared.errors.load(Ordering::Relaxed) > 0;
        let limit = if fails { timing::STALL_WITH_ERRORS } else { timing::STALL };
        if self.stream.is_some() && last >= self.since && last.elapsed() < limit {
            if self.shared.broken.swap(false, Ordering::Relaxed) {
                log::info!("audio output: sounding again");
            }
            self.failures = 0;
            return;
        }
        let stall = match self.stream {
            Some(_) if self.failures == 0 => limit,
            // it did not help: wait longer each time
            _ => (timing::STALL * 2_u32.pow((self.failures.max(1) - 1).min(8))).min(timing::MAX_WAIT),
        };
        if last.max(self.since).elapsed() >= stall {
            self.reopen();
        }
    }

    /// While it should be sounding, look at it once in a while.
    fn next(&self) -> Act<Self> {
        if self.playing {
            Act::WaitOr {
                timeout: timing::CHECK,
                timeout_msg: StreamMsg::Check,
            }
        } else {
            Act::Continue
        }
    }
}

impl Actor for Stream {
    type Message = StreamMsg;
    type Error = Error;

    fn handle(&mut self, msg: Self::Message) -> Result<Act<Self>, Self::Error> {
        match msg {
            StreamMsg::Pause => {
                log::debug!("pausing audio output stream");
                self.playing = false;
                self.shared.broken.store(false, Ordering::Relaxed);
                if let Some(Err(err)) = self.stream.as_ref().map(|s| s.pause()) {
                    log::error!("failed to stop stream: {err}");
                }
            }
            StreamMsg::Resume => {
                log::debug!("resuming audio output stream");
                if !self.playing {
                    self.playing = true;
                    self.since = Instant::now();
                    self.failures = 0;
                }
                let failed = self.shared.errors.load(Ordering::Relaxed) > 5;
                match self.stream.as_ref().map(|s| s.play()) {
                    Some(Ok(())) if !failed => {}
                    Some(Err(err)) => {
                        log::warn!("failed to start stream: {err}");
                        self.reopen();
                    }
                    // it died while paused
                    _ => self.reopen(),
                }
            }
            StreamMsg::Check => self.check(),
            StreamMsg::Close => {
                log::debug!("closing audio output stream");
                self.close();
                return Ok(Act::Shutdown);
            }
        }
        Ok(self.next())
    }
}

enum StreamMsg {
    Pause,
    Resume,
    Close,
    Check,
}

struct CpalOpener;

impl CpalOpener {
    fn config(
        device: &cpal::Device,
        preferred: Option<Format>,
    ) -> Result<cpal::SupportedStreamConfig, Error> {
        const PREFERRED_SAMPLE_FORMAT: cpal::SampleFormat = cpal::SampleFormat::F32;
        const DEFAULT: Format = Format {
            channels: 2,
            sample_rate: 44_100,
        };

        let supported: Vec<_> = device.supported_output_configs()?.collect();
        for wanted in preferred.into_iter().chain([DEFAULT]) {
            let rate = cpal::SampleRate(wanted.sample_rate);
            for s in &supported {
                if s.channels() == wanted.channels
                    && s.sample_format() == PREFERRED_SAMPLE_FORMAT
                    && (s.min_sample_rate()..=s.max_sample_rate()).contains(&rate)
                {
                    return Ok(s.clone().with_sample_rate(rate));
                }
            }
        }

        Ok(device.default_output_config()?)
    }
}

impl Opener for CpalOpener {
    fn open(
        &mut self,
        preferred: Option<Format>,
        callbacks: &dyn Fn(Format) -> Callbacks,
    ) -> Result<(Box<dyn OutputStream>, Format), Error> {
        // Open the default output device.
        let device = cpal::default_host()
            .default_output_device()
            .ok_or(cpal::DefaultStreamConfigError::DeviceNotAvailable)?;

        if let Ok(name) = device.name() {
            log::info!("using audio device: {name:?}");
        }

        // Get the default device config, so we know what sample format and sample rate
        // the device supports.
        let config = Self::config(&device, preferred)?.config();
        let format = Format {
            channels: config.channels,
            sample_rate: config.sample_rate.0,
        };
        let callbacks = callbacks(format);

        log::info!("opening output stream: {config:?}");
        // TODO: Support additional sample formats.
        let stream = device.build_output_stream(
            &config,
            {
                let callbacks = callbacks.clone();
                move |output: &mut [f32], _| callbacks.write_samples(output)
            },
            move |err| callbacks.error(&err),
            None,
        )?;

        Ok((
            Box::new(CpalStream {
                stream,
                _device: device,
            }),
            format,
        ))
    }
}

struct CpalStream {
    stream: cpal::Stream,
    _device: cpal::Device,
}

// SAFETY: cpal marks every stream as `!Send` because of other platforms.  The ALSA one is a
// thread handle, a pipe and an `Arc` of the PCM, which its own thread shares already; here it
// only moves to another thread to be dropped.
#[cfg(target_os = "linux")]
unsafe impl Send for CpalStream {}

impl OutputStream for CpalStream {
    fn play(&self) -> Result<(), Error> {
        Ok(self.stream.play()?)
    }

    fn pause(&self) -> Result<(), Error> {
        Ok(self.stream.pause()?)
    }

    fn close(self: Box<Self>) {
        // the drop joins the thread of the stream, which can be stuck or have unwound
        let drop_it = move || {
            let stream = self;
            let _ = panic::catch_unwind(AssertUnwindSafe(move || drop(stream)));
        };
        #[cfg(target_os = "linux")]
        let _ = thread::Builder::new()
            .name("audio-close".into())
            .spawn(drop_it);
        #[cfg(not(target_os = "linux"))]
        drop_it();
    }
}

impl From<cpal::DefaultStreamConfigError> for Error {
    fn from(err: cpal::DefaultStreamConfigError) -> Error {
        Error::AudioOutputError(Box::new(err))
    }
}

impl From<cpal::SupportedStreamConfigsError> for Error {
    fn from(err: cpal::SupportedStreamConfigsError) -> Error {
        Error::AudioOutputError(Box::new(err))
    }
}

impl From<cpal::BuildStreamError> for Error {
    fn from(err: cpal::BuildStreamError) -> Error {
        Error::AudioOutputError(Box::new(err))
    }
}

impl From<cpal::PlayStreamError> for Error {
    fn from(err: cpal::PlayStreamError) -> Error {
        Error::AudioOutputError(Box::new(err))
    }
}

impl From<cpal::PauseStreamError> for Error {
    fn from(err: cpal::PauseStreamError) -> Error {
        Error::AudioOutputError(Box::new(err))
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;

    /// How the fake device behaves.  It can change while a stream is open.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub enum Device {
        Works,
        /// Takes no samples and gives no error (suspended, headset off).
        Silent,
        /// Fails all the time (sound server gone).
        Fails,
        /// Cannot be opened.
        Missing,
    }

    #[derive(Clone)]
    pub struct FakeDevice {
        pub state: Arc<Mutex<Device>>,
        pub format: Arc<Mutex<Format>>,
        pub opened: Arc<AtomicU32>,
        /// Non-silent samples that the device received.
        pub samples: Arc<AtomicU64>,
        /// Stream threads alive.
        pub running: Arc<AtomicU32>,
    }

    impl FakeDevice {
        pub fn new() -> Self {
            Self {
                state: Arc::new(Mutex::new(Device::Works)),
                format: Arc::new(Mutex::new(Format {
                    channels: 2,
                    sample_rate: 44_100,
                })),
                opened: Arc::default(),
                samples: Arc::default(),
                running: Arc::default(),
            }
        }

        pub fn set(&self, state: Device) {
            *self.state.lock() = state;
        }
    }

    struct FakeStream {
        paused: Arc<AtomicBool>,
        closed: Arc<AtomicBool>,
    }

    impl OutputStream for FakeStream {
        fn play(&self) -> Result<(), Error> {
            self.paused.store(false, Ordering::SeqCst);
            Ok(())
        }

        fn pause(&self) -> Result<(), Error> {
            self.paused.store(true, Ordering::SeqCst);
            Ok(())
        }

        fn close(self: Box<Self>) {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    impl Opener for FakeDevice {
        fn open(
            &mut self,
            _preferred: Option<Format>,
            callbacks: &dyn Fn(Format) -> Callbacks,
        ) -> Result<(Box<dyn OutputStream>, Format), Error> {
            self.opened.fetch_add(1, Ordering::SeqCst);
            // a stream opened on a dead device does not come back with it
            let born = *self.state.lock();
            if born == Device::Missing {
                return Err(cpal::DefaultStreamConfigError::DeviceNotAvailable.into());
            }
            let format = *self.format.lock();
            let callbacks = callbacks(format);
            let paused = Arc::new(AtomicBool::new(false));
            let closed = Arc::new(AtomicBool::new(false));
            let stream = FakeStream {
                paused: paused.clone(),
                closed: closed.clone(),
            };
            let device = self.clone();
            thread::spawn(move || {
                device.running.fetch_add(1, Ordering::SeqCst);
                let mut dead = None;
                let mut buffer = [0.0; 2048];
                while !closed.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(1));
                    let state = *device.state.lock();
                    if state != Device::Works {
                        dead = Some(state);
                    }
                    match dead {
                        None if !paused.load(Ordering::SeqCst) => {
                            callbacks.write_samples(&mut buffer);
                            let heard = buffer.iter().filter(|s| **s != 0.0).count();
                            device.samples.fetch_add(heard as u64, Ordering::SeqCst);
                        }
                        Some(Device::Fails) => {
                            let result = panic::catch_unwind(AssertUnwindSafe(|| callbacks.error(&"invented failure")));
                            if result.is_err() {
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                device.running.fetch_sub(1, Ordering::SeqCst);
            });
            Ok((Box::new(stream), format))
        }
    }

    pub fn wait_until(what: &str, condition: impl Fn() -> bool) {
        let start = Instant::now();
        while !condition() {
            assert!(start.elapsed() < Duration::from_secs(5), "timed out: {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{fake::*, *};

    /// Counts up, so it shows whether it goes on or starts again.
    struct Counter(Arc<AtomicU64>);

    impl AudioSource for Counter {
        fn write(&mut self, output: &mut [f32]) -> usize {
            self.0.fetch_add(output.len() as u64, Ordering::SeqCst);
            output.fill(0.5);
            output.len()
        }

        fn channel_count(&self) -> usize {
            2
        }

        fn sample_rate(&self) -> u32 {
            44_100
        }
    }

    fn playing() -> (FakeDevice, CpalOutput, CpalSink, Arc<AtomicU64>) {
        let device = FakeDevice::new();
        let output = CpalOutput::open_with(device.clone()).unwrap();
        let sink = output.sink();
        let count = Arc::new(AtomicU64::new(0));
        sink.play(Counter(count.clone()));
        sink.resume();
        wait_until("first samples", || count.load(Ordering::SeqCst) > 0);
        (device, output, sink, count)
    }

    fn recovers_from(failure: Device) {
        let (device, _output, sink, count) = playing();
        device.set(failure);
        wait_until("the failure shows", || sink.is_broken());
        wait_until("it tries again", || device.opened.load(Ordering::SeqCst) >= 3);
        let before = count.load(Ordering::SeqCst);
        device.set(Device::Works);
        wait_until("it recovers", || !sink.is_broken());
        // the same source goes on
        wait_until("it sounds", || count.load(Ordering::SeqCst) > before);
        wait_until("the old streams end", || device.running.load(Ordering::SeqCst) == 1);
    }

    #[test]
    fn recovers_from_stream_errors() {
        recovers_from(Device::Fails);
    }

    #[test]
    fn recovers_from_a_device_that_stops_without_errors() {
        recovers_from(Device::Silent);
    }

    #[test]
    fn recovers_when_there_is_no_device_for_a_while() {
        let (device, _output, sink, count) = playing();
        device.set(Device::Missing);
        wait_until("the failure shows", || sink.is_broken());
        thread::sleep(Duration::from_millis(300));
        let before = count.load(Ordering::SeqCst);
        device.set(Device::Works);
        wait_until("it sounds", || count.load(Ordering::SeqCst) > before && !sink.is_broken());
    }

    #[test]
    fn a_device_that_dies_while_paused_is_reopened_on_resume() {
        let (device, _output, sink, count) = playing();
        sink.pause();
        device.set(Device::Fails);
        thread::sleep(Duration::from_millis(100));
        assert!(!sink.is_broken());
        assert_eq!(device.opened.load(Ordering::SeqCst), 1);
        device.set(Device::Works);
        let before = count.load(Ordering::SeqCst);
        sink.resume();
        wait_until("it sounds", || count.load(Ordering::SeqCst) > before);
    }

    /// The old channel to the audio thread held 16 messages and then blocked the player.
    #[test]
    fn a_dead_device_does_not_block_the_caller() {
        let (device, _output, sink, _count) = playing();
        device.set(Device::Silent);
        let start = Instant::now();
        for i in 0..200 {
            sink.set_volume(i as f32 / 200.0);
            sink.stop();
        }
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}
