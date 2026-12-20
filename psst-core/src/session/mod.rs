pub mod access_token;
pub mod audio_key;
pub mod mercury;
pub mod login5;
pub mod client_token;
pub mod token;

use std::{
    io,
    net::{Shutdown, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crossbeam_channel::{unbounded, Receiver, RecvTimeoutError, Sender};
use parking_lot::Mutex;
use serde::de::DeserializeOwned;

use crate::{
    audio::decrypt::AudioKey,
    connection::{
        shannon_codec::{ShannonDecoder, ShannonEncoder, ShannonMsg},
        Credentials, Transport,
    },
    error::Error,
    item_id::{FileId, ItemId},
};

use self::{
    audio_key::AudioKeyDispatcher,
    mercury::{MercuryDispatcher, MercuryRequest, MercuryResponse},
};

/// How long a request may wait for its answer.  A dead TCP connection (suspended
/// computer, changed network) gives no error by itself, so without this limit the
/// caller would wait forever.
#[cfg(not(test))]
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
const REQUEST_TIMEOUT: Duration = Duration::from_millis(200);

/// The server pings about once a minute; silence for longer than this means that the
/// connection is gone.
const MAX_SILENCE: Duration = Duration::from_secs(180);

/// Configuration values needed to open the session connection.
#[derive(Clone)]
pub struct SessionConfig {
    pub login_creds: Credentials,
    pub proxy_url: Option<String>,
}

/// Cheap to clone, shareable service handle that holds the active session
/// worker.  Session connection is lazily opened in  `connected()`, using config
/// values set in `update_config()`.  In case the session dies or is explicitly
/// shut down, worker is disposed of, and a new session is opened on the next
/// request.
#[derive(Clone)]
pub struct SessionService {
    connected: Arc<Mutex<Option<SessionWorker>>>,
    config: Arc<Mutex<Option<SessionConfig>>>,
    connector: Arc<Connector>,
}

type Connector = dyn Fn(SessionConfig) -> Result<SessionConnection, Error> + Send + Sync;

impl SessionService {
    /// Create a new session service without any configuration.  To open a
    /// session, a config needs to be set up first using `update_config`.
    pub fn empty() -> Self {
        Self {
            connected: Arc::default(),
            config: Arc::default(),
            connector: Arc::new(SessionConnection::open),
        }
    }

    /// Create a new session service with pre-set configuration.
    pub fn with_config(config: SessionConfig) -> Self {
        Self {
            connected: Arc::default(),
            config: Arc::new(Mutex::new(Some(config))),
            connector: Arc::new(SessionConnection::open),
        }
    }

    /// Replace the active session config.  If a session is already connected,
    /// shut it down and wait until it's terminated.
    pub fn update_config(&self, config: SessionConfig) {
        self.config.lock().replace(config);
        self.shutdown();
    }

    /// Returns true if a session worker is actively servicing the connected
    /// session.  We return false here after any case of I/O errors or an
    /// explicit session shutdown.
    pub fn is_connected(&self) -> bool {
        matches!(self.connected.lock().as_ref(), Some(worker) if !worker.has_terminated())
    }

    /// Return a handle for the connected session.  In case no connection is
    /// open, *synchronously* connect, start the worker and keep it as active.
    /// Although a lock is held for the whole duration  of connection setup,
    /// `SessionConnection::open` has an internal timeout, and should give up in
    /// a timely manner.
    pub fn connected(&self) -> Result<SessionHandle, Error> {
        let mut connected = self.connected.lock();
        let is_connected_and_not_terminated =
            matches!(connected.as_ref(), Some(worker) if !worker.has_terminated());
        if !is_connected_and_not_terminated {
            let lost = connected.take();
            if let Some(worker) = &lost {
                log::warn!("audio session: connection lost, reconnecting");
                worker.handle().request_shutdown();
            }
            let config = self
                .config
                .lock()
                .as_ref()
                .ok_or(Error::SessionDisconnected)?
                .clone();
            let connection = (self.connector)(config)
                .inspect_err(|err| log::warn!("audio session: could not connect: {err}"))?;
            log::info!(
                "audio session: {}",
                if lost.is_some() { "reconnected" } else { "connected" }
            );
            // el AP resuelve el username real (canonical_username) durante el
            // handshake; sin esto login_creds.username se queda en None con
            // login por access_token y Login5::get_access_token revienta
            // (unwrap sobre None) al armar el StoredCredential.
            if let Some(config) = self.config.lock().as_mut() {
                config.login_creds.username = connection.credentials.username.clone();
            }
            let worker = SessionWorker::run(connection.transport);
            connected.replace(worker);
        }
        connected
            .as_ref()
            .map(SessionWorker::handle)
            .ok_or(Error::SessionDisconnected)
    }

    /// Signal a shutdown to the active worker and wait until it terminates.
    pub fn shutdown(&self) {
        if let Some(worker) = self.connected.lock().take() {
            worker.handle().request_shutdown();
            worker.join();
        }
    }
}

/// Successful connection through the Spotify Shannon-encrypted TCP channel.
pub struct SessionConnection {
    /// Credentials re-usable in the next authentication (i.e. username and
    /// password are not required anymore).
    pub credentials: Credentials,
    /// I/O codec for the Shannon messages.
    pub transport: Transport,
}

impl SessionConnection {
    /// Synchronously connect to the Spotify servers and authenticate with
    /// credentials provided in `config`.
    pub fn open(config: SessionConfig) -> Result<Self, Error> {
        // Connect to the server and exchange keys.
        let proxy_url = config.proxy_url.as_deref();
        let ap_list = Transport::resolve_ap_with_fallback(proxy_url);
        let mut transport = Transport::connect(&ap_list, proxy_url)?;
        let credentials = transport.authenticate(config.login_creds)?;
        Ok(Self {
            credentials,
            transport,
        })
    }
}

pub struct SessionWorker {
    sender: Sender<DispatchCmd>,
    decoding_thread: JoinHandle<()>,
    encoding_thread: JoinHandle<()>,
    dispatching_thread: JoinHandle<()>,
    terminated: Arc<AtomicBool>,
    last_message: Arc<LastMessage>,
}

/// When the server was last heard, in wall-clock time, so that the time the computer
/// spends suspended counts.
struct LastMessage(AtomicU64);

impl LastMessage {
    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |t| t.as_secs())
    }

    fn touch(&self) {
        self.0.store(Self::now(), Ordering::Relaxed);
    }

    fn is_stale(&self) -> bool {
        Self::now().saturating_sub(self.0.load(Ordering::Relaxed)) > MAX_SILENCE.as_secs()
    }
}

impl SessionWorker {
    pub fn run(transport: Transport) -> Self {
        if let Err(err) = transport.stream.set_read_timeout(Some(MAX_SILENCE)) {
            log::warn!("failed to set TCP read timeout: {err:?}");
        }
        let last_message = Arc::new(LastMessage(AtomicU64::new(LastMessage::now())));
        let (disp_send, disp_recv) = unbounded();
        let (msg_send, msg_recv) = unbounded();
        let terminated = Arc::new(AtomicBool::new(false));
        Self {
            decoding_thread: {
                let decoder = transport.decoder;
                let disp_send = disp_send.clone();
                thread::Builder::new().name("session-decode".into()).spawn(move || decode_shannon_messages(decoder, disp_send)).expect("no se pudo crear el hilo session-decode")
            },
            encoding_thread: {
                let encoder = transport.encoder;
                let disp_send = disp_send.clone();
                thread::Builder::new().name("session-encode".into()).spawn(move || encode_shannon_messages(encoder, msg_recv, disp_send)).expect("no se pudo crear el hilo session-encode")
            },
            dispatching_thread: {
                let stream = transport.stream;
                let terminated = terminated.clone();
                let last_message = last_message.clone();
                thread::Builder::new().name("session-disp".into()).spawn(move || {
                    dispatch_messages(disp_recv, msg_send, stream, &last_message);
                    terminated.store(true, Ordering::SeqCst);
                }).expect("no se pudo crear el hilo session-disp")
            },
            sender: disp_send,
            terminated,
            last_message,
        }
    }

    pub fn handle(&self) -> SessionHandle {
        SessionHandle {
            sender: self.sender.clone(),
        }
    }

    pub fn join(self) {
        if let Err(err) = self.dispatching_thread.join() {
            log::error!("session dispatching thread panicked: {err:?}");
        }
        if let Err(err) = self.encoding_thread.join() {
            log::error!("session encoding thread panicked: {err:?}");
        }
        if let Err(err) = self.decoding_thread.join() {
            log::error!("session decoding thread panicked: {err:?}");
        }
    }

    pub fn has_terminated(&self) -> bool {
        self.terminated.load(Ordering::SeqCst) || self.last_message.is_stale()
    }
}

#[derive(Clone)]
pub struct SessionHandle {
    sender: Sender<DispatchCmd>,
}

impl SessionHandle {
    /// Wait for the answer to a request.  No answer means that the connection is dead:
    /// it is closed, and the next `SessionService::connected` opens a new one.
    fn wait<T>(&self, receiver: Receiver<T>) -> Result<T, Error> {
        receiver.recv_timeout(REQUEST_TIMEOUT).map_err(|err| {
            if err == RecvTimeoutError::Timeout {
                log::warn!("audio session: the server does not answer, closing the connection");
                self.request_shutdown();
            }
            Error::SessionDisconnected
        })
    }

    pub fn get_mercury_protobuf<T>(&self, uri: String) -> Result<T, Error>
    where
        T: protobuf::Message,
    {
        let payload = self.get_mercury_bytes(uri)?;
        let message = T::parse_from_bytes(&payload)?;
        Ok(message)
    }

    pub fn get_mercury_json<T>(&self, uri: String) -> Result<T, Error>
    where
        T: DeserializeOwned,
    {
        let payload = self.get_mercury_bytes(uri)?;
        let message = serde_json::from_slice(&payload)?;
        Ok(message)
    }

    pub fn get_mercury_bytes(&self, uri: String) -> Result<Vec<u8>, Error> {
        let (callback, receiver) = unbounded();
        let request = MercuryRequest::get(uri);
        self.sender
            .send(DispatchCmd::MercuryReq { callback, request })
            .ok()
            .ok_or(Error::SessionDisconnected)?;
        let response = self.wait(receiver)?;
        let first_part = response
            .payload
            .into_iter()
            .next()
            .ok_or(Error::UnexpectedResponse)?;
        Ok(first_part)
    }

    pub fn get_audio_key(&self, track: ItemId, file: FileId) -> Result<AudioKey, Error> {
        let (callback, receiver) = unbounded();
        self.sender
            .send(DispatchCmd::AudioKeyReq {
                callback,
                track,
                file,
            })
            .ok()
            .ok_or(Error::SessionDisconnected)?;
        self.wait(receiver)?
    }

    pub fn get_country_code(&self) -> Option<String> {
        let (callback, receiver) = unbounded();
        self.sender
            .send(DispatchCmd::CountryCodeReq { callback })
            .ok()?;
        self.wait(receiver).ok()?
    }

    pub fn request_shutdown(&self) {
        let _ = self.sender.send(DispatchCmd::Shutdown);
    }
}

/// Read Shannon messages from the TCP stream one by one and send them to
/// dispatcher for further processing.  In case the decoding fails with an error
/// (this happens also in case we explicitly shutdown the connection), report
/// the error to the dispatcher and quit.  If the dispatcher has already dropped
/// its receiving part, quit silently as well.
fn decode_shannon_messages(mut decoder: ShannonDecoder<TcpStream>, dispatch: Sender<DispatchCmd>) {
    loop {
        match decoder.decode() {
            Ok(msg) => {
                if dispatch.send(DispatchCmd::DecodedMsg(msg)).is_err() {
                    break;
                }
            }
            Err(err) => {
                let _ = dispatch.send(DispatchCmd::DecoderError(err));
                break;
            }
        };
    }
}

/// Receive Shannon messages from `messages` and encode them into the TCP stream
/// through `encoder`.  In case the encoding fails with an error (this happens
/// also in case we explicitly shutdown the connection), report the error to the
/// dispatcher and quit.  If the dispatcher has already dropped the
/// corresponding sender of `messages`, quit as well.
fn encode_shannon_messages(
    mut encoder: ShannonEncoder<TcpStream>,
    messages: Receiver<ShannonMsg>,
    dispatch: Sender<DispatchCmd>,
) {
    for msg in messages {
        match encoder.encode(msg) {
            Ok(_) => {
                // Message encoded, continue.
            }
            Err(err) => {
                let _ = dispatch.send(DispatchCmd::EncoderError(err));
                break;
            }
        }
    }
}

enum DispatchCmd {
    MercuryReq {
        request: MercuryRequest,
        callback: Sender<MercuryResponse>,
    },
    AudioKeyReq {
        track: ItemId,
        file: FileId,
        callback: Sender<Result<AudioKey, Error>>,
    },
    CountryCodeReq {
        callback: Sender<Option<String>>,
    },
    DecodedMsg(ShannonMsg),
    DecoderError(io::Error),
    EncoderError(io::Error),
    Shutdown,
}

fn dispatch_messages(
    dispatch: Receiver<DispatchCmd>,
    messages: Sender<ShannonMsg>,
    stream: TcpStream,
    last_message: &LastMessage,
) {
    let mut mercury = MercuryDispatcher::new();
    let mut audio_key = AudioKeyDispatcher::new();
    let mut country_code = None;

    for disp in dispatch {
        if matches!(disp, DispatchCmd::DecodedMsg(_)) {
            last_message.touch();
        }
        match disp {
            DispatchCmd::MercuryReq { request, callback } => {
                let msg = mercury.enqueue_request(request, callback);
                let _ = messages.send(msg);
            }
            DispatchCmd::AudioKeyReq {
                track,
                file,
                callback,
            } => {
                let msg = audio_key.enqueue_request(track, file, callback);
                let _ = messages.send(msg);
            }
            DispatchCmd::CountryCodeReq { callback } => {
                let _ = callback.send(country_code.clone());
            }
            DispatchCmd::DecodedMsg(msg) if msg.cmd == ShannonMsg::PING => {
                let _ = messages.send(pong_message());
            }
            DispatchCmd::DecodedMsg(msg) if msg.cmd == ShannonMsg::COUNTRY_CODE => {
                country_code = parse_country_code(msg).ok().or(country_code);
            }
            DispatchCmd::DecodedMsg(msg) if msg.cmd == ShannonMsg::AES_KEY => {
                audio_key.handle_aes_key(msg)
            }
            DispatchCmd::DecodedMsg(msg) if msg.cmd == ShannonMsg::AES_KEY_ERROR => {
                audio_key.handle_aes_key_error(msg)
            }
            DispatchCmd::DecodedMsg(msg) if msg.cmd == ShannonMsg::MERCURY_REQ => {
                mercury.handle_mercury_req(msg)
            }
            DispatchCmd::DecodedMsg(msg) => {
                log::debug!("ignored message: {:?}", msg.cmd);
            }
            DispatchCmd::DecoderError(err) => {
                log::warn!("audio session: connection error: {err}");
                let _ = stream.shutdown(Shutdown::Write);
                break;
            }
            DispatchCmd::EncoderError(err) => {
                log::warn!("audio session: connection error: {err}");
                let _ = stream.shutdown(Shutdown::Read);
                break;
            }
            DispatchCmd::Shutdown => {
                log::info!("audio session: connection closed");
                let _ = stream.shutdown(Shutdown::Both);
                break;
            }
        }
    }
}

fn pong_message() -> ShannonMsg {
    ShannonMsg::new(ShannonMsg::PONG, vec![0, 0, 0, 0])
}

fn parse_country_code(msg: ShannonMsg) -> Result<String, Error> {
    String::from_utf8(msg.payload)
        .ok()
        .ok_or(Error::UnexpectedResponse)
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Error::JsonError(Box::new(error))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::{Ipv4Addr, TcpListener},
        sync::atomic::AtomicUsize,
        time::Instant,
    };

    use super::*;
    use crate::item_id::ItemIdType;

    const KEY: [u8; 32] = [7; 32];

    /// What the fake server does once the client has connected.
    #[derive(Clone, Copy)]
    enum Server {
        /// Accepts the connection and never says anything, like a network that went away.
        Silent,
        /// Closes the connection, like a session that Spotify invalidated.
        Closes,
        /// Answers the first audio key request.
        Answers,
    }

    /// A service that connects to one local server after another.
    fn service(servers: Vec<Server>) -> (SessionService, Arc<AtomicUsize>) {
        let connections = Arc::new(AtomicUsize::new(0));
        let mut service = SessionService::with_config(SessionConfig {
            login_creds: Credentials::from_access_token(String::new()),
            proxy_url: None,
        });
        service.connector = Arc::new({
            let connections = connections.clone();
            move |config| {
                let server = *servers
                    .get(connections.fetch_add(1, Ordering::SeqCst))
                    .ok_or(Error::ConnectionFailed)?;
                let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
                let stream = TcpStream::connect(listener.local_addr()?)?;
                let (remote, _) = listener.accept()?;
                thread::spawn(move || serve(server, remote));
                Ok(SessionConnection {
                    credentials: config.login_creds,
                    transport: Transport {
                        encoder: ShannonEncoder::new(stream.try_clone()?, &KEY),
                        decoder: ShannonDecoder::new(stream.try_clone()?, &KEY),
                        stream,
                    },
                })
            }
        });
        (service, connections)
    }

    fn serve(server: Server, stream: TcpStream) {
        match server {
            Server::Silent => thread::sleep(Duration::from_secs(5)),
            Server::Closes => {}
            Server::Answers => {
                let mut decoder = ShannonDecoder::new(stream.try_clone().unwrap(), &KEY);
                let request = decoder.decode().unwrap();
                let seq = &request.payload[36..40];
                let mut encoder = ShannonEncoder::new(stream.try_clone().unwrap(), &KEY);
                encoder
                    .encode(ShannonMsg::new(ShannonMsg::AES_KEY, [seq, &[9; 16]].concat()))
                    .unwrap();
                thread::sleep(Duration::from_secs(1));
            }
        }
    }

    fn audio_key(service: &SessionService) -> Result<AudioKey, Error> {
        let track = ItemId::from_base16(&"1".repeat(32), ItemIdType::Track).unwrap();
        service.connected()?.get_audio_key(track, FileId::default())
    }

    #[test]
    fn a_silent_connection_is_replaced() {
        let (service, connections) = service(vec![Server::Silent, Server::Answers]);
        let start = Instant::now();
        assert!(matches!(audio_key(&service), Err(Error::SessionDisconnected)));
        assert!(start.elapsed() < Duration::from_secs(2), "the request waited too long");
        thread::sleep(Duration::from_millis(50));
        assert!(audio_key(&service).is_ok());
        assert_eq!(connections.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn an_invalidated_session_is_replaced() {
        let (service, connections) = service(vec![Server::Closes, Server::Answers]);
        service.connected().unwrap();
        thread::sleep(Duration::from_millis(50));
        assert!(!service.is_connected());
        assert!(audio_key(&service).is_ok());
        assert_eq!(connections.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_session_not_heard_for_long_is_stale() {
        let last = LastMessage(AtomicU64::new(LastMessage::now()));
        assert!(!last.is_stale());
        last.0.fetch_sub(MAX_SILENCE.as_secs() + 5, Ordering::Relaxed);
        assert!(last.is_stale());
    }
}
