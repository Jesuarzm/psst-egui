use std::{
    fs, io,
    io::{Seek, SeekFrom, Write},
    ops::Range,
    path::PathBuf,
    sync::Arc,
    thread,
    thread::JoinHandle,
    time::Duration,
};

use parking_lot::Mutex;
use symphonia::core::codecs::CodecType;

use crate::{
    audio::{
        decode::{AudioCodecFormat, AudioDecoder},
        decrypt::{AudioDecrypt, AudioKey},
        normalize::NormalizationData,
    },
    cache::CacheHandle,
    cdn::{CdnHandle, CdnUrl},
    error::Error,
    item_id::{FileId, ItemId},
    util::OffsetFile,
};

use librespot_protocol::metadata::audio_file::Format;

use super::storage::{StreamRequest, StreamStorage, StreamWriter};

#[derive(Debug, Clone, Copy)]
pub struct MediaPath {
    pub item_id: ItemId,
    pub file_id: FileId,
    pub file_format: AudioFormat,
    pub duration: Duration,
}

// possibly should be combined with AudioCodecFormat?
#[derive(Debug, Clone, Copy)]
pub enum AudioFormat {
    Mp3,
    OggVorbis,
    Unsupported,
}

impl AudioFormat {
    pub fn from_protocol(format: Format) -> Self {
        use Format::*;
        match format {
            MP3_256 | MP3_320 | MP3_160 | MP3_96 | MP3_160_ENC => Self::Mp3,
            OGG_VORBIS_96 | OGG_VORBIS_160 | OGG_VORBIS_320 => Self::OggVorbis,
            _ => Self::Unsupported,
        }
    }

    pub fn from_codec(codec: CodecType) -> Self {
        use symphonia::core::codecs::*;
        if codec == CODEC_TYPE_MP3 {
            Self::Mp3
        } else if codec == CODEC_TYPE_VORBIS {
            Self::OggVorbis
        } else {
            Self::Unsupported
        }
    }
}

pub enum MediaFile {
    Streamed {
        streamed_file: Arc<StreamedFile>,
        servicing_handle: JoinHandle<()>,
    },
    Cached {
        cached_file: CachedFile,
    },
    Local {
        path: MediaPath,
    },
}

impl MediaFile {
    pub fn supported_audio_formats_for_bitrate(bitrate: usize) -> &'static [Format] {
        match bitrate {
            96 => &[
                Format::OGG_VORBIS_96,
                Format::MP3_96,
                Format::OGG_VORBIS_160,
                Format::MP3_160,
                Format::MP3_160_ENC,
                Format::MP3_256,
                Format::OGG_VORBIS_320,
                Format::MP3_320,
            ],
            160 => &[
                Format::OGG_VORBIS_160,
                Format::MP3_160,
                Format::MP3_160_ENC,
                Format::MP3_256,
                Format::OGG_VORBIS_320,
                Format::MP3_320,
                Format::OGG_VORBIS_96,
                Format::MP3_96,
            ],
            320 => &[
                Format::OGG_VORBIS_320,
                Format::MP3_320,
                Format::MP3_256,
                Format::OGG_VORBIS_160,
                Format::MP3_160,
                Format::MP3_160_ENC,
                Format::OGG_VORBIS_96,
                Format::MP3_96,
            ],
            _ => unreachable!(),
        }
    }

    pub fn open(path: MediaPath, cdn: CdnHandle, cache: CacheHandle) -> Result<Self, Error> {
        let cached_path = cache.audio_file_path(path.file_id);
        // un archivo vacío es un guardado que quedó a medias (versiones
        // viejas no guardaban de forma atómica): se borra y se baja de nuevo.
        if cached_path.metadata().is_ok_and(|m| m.len() == 0) {
            log::warn!("cached audio file is empty, re-downloading: {cached_path:?}");
            let _ = std::fs::remove_file(&cached_path);
        }
        if cached_path.exists() {
            let cached_file = CachedFile::open(path, cached_path)?;
            Ok(Self::Cached { cached_file })
        } else {
            let streamed_file = Arc::new(StreamedFile::open(path, cdn, cache)?);
            let servicing_handle = thread::Builder::new().name("audio-stream".into()).spawn({
                let streamed_file = Arc::clone(&streamed_file);
                move || streamed_file.service_streaming()
            }).expect("no se pudo crear el hilo audio-stream");
            Ok(Self::Streamed {
                streamed_file,
                servicing_handle,
            })
        }
    }

    pub fn local(path: MediaPath) -> Self {
        Self::Local { path }
    }

    pub fn path(&self) -> MediaPath {
        match self {
            Self::Streamed { streamed_file, .. } => streamed_file.path,
            Self::Cached { cached_file, .. } => cached_file.path,
            Self::Local { path } => *path,
        }
    }

    pub fn storage(&self) -> Option<&StreamStorage> {
        match self {
            Self::Streamed { streamed_file, .. } => Some(&streamed_file.storage),
            Self::Cached { cached_file, .. } => Some(&cached_file.storage),
            Self::Local { .. } => None,
        }
    }

    pub fn remote_audio_source(
        &self,
        key: AudioKey,
    ) -> Result<(AudioDecoder, NormalizationData), Error> {
        let reader = self
            .storage()
            .expect("storage always set for remote files")
            .reader()?;
        let mut decrypted = AudioDecrypt::new(key, reader);
        let normalization = NormalizationData::parse(&mut decrypted)?;
        let encoded = OffsetFile::new(decrypted, self.header_length())?;
        let decoded = AudioDecoder::new(encoded, self.codec_format())?;
        Ok((decoded, normalization))
    }

    pub fn local_audio_source(&self) -> Result<(AudioDecoder, NormalizationData), Error> {
        let mut reader = fs::File::open(self.path().item_id.to_local())?;
        let normalization = NormalizationData::parse(&mut reader)?;
        let encoded = OffsetFile::new(reader, self.header_length())?;
        let decoded = AudioDecoder::new(encoded, self.codec_format())?;
        Ok((decoded, normalization))
    }

    fn header_length(&self) -> u64 {
        match self.path().file_format {
            AudioFormat::OggVorbis => 167,
            _ => 0,
        }
    }

    fn codec_format(&self) -> AudioCodecFormat {
        match self.path().file_format {
            AudioFormat::OggVorbis => AudioCodecFormat::OggVorbis,
            AudioFormat::Mp3 => AudioCodecFormat::Mp3,
            AudioFormat::Unsupported => unreachable!("unsupported codec"),
        }
    }
}

pub struct StreamedFile {
    path: MediaPath,
    storage: StreamStorage,
    url: Mutex<CdnUrl>,
    cdn: CdnHandle,
    cache: CacheHandle,
}

impl StreamedFile {
    fn open(path: MediaPath, cdn: CdnHandle, cache: CacheHandle) -> Result<StreamedFile, Error> {
        // First, we need to resolve URL of the file contents.
        let url = cdn.resolve_audio_file_url(path.file_id)?;
        log::debug!("resolved file URL: {:?}", url.url);

        // How many bytes we request in the first chunk.
        const INITIAL_REQUEST_LENGTH: u64 = 1024 * 6;

        // Send the initial request, that gives us the total file length and the
        // beginning of the contents.  Use the total length for creating the backing
        // data storage.
        let (total_length, mut initial_data) =
            cdn.fetch_file_range(&url.url, 0, INITIAL_REQUEST_LENGTH)?;
        let storage = StreamStorage::new(total_length)?;

        // Pipe the initial data from the request body into storage.
        io::copy(&mut initial_data, &mut storage.writer()?)?;

        Ok(StreamedFile {
            path,
            storage,
            url: Mutex::new(url),
            cdn,
            cache,
        })
    }

    /// The current URL of the file.  Resolved again when it has expired, or when `rejected`
    /// is the URL that the server does not accept any more.
    fn fresh_url(&self, rejected: Option<&str>) -> Result<String, Error> {
        let mut url = self.url.lock();
        if url.is_expired() || rejected == Some(url.url.as_str()) {
            *url = self.cdn.resolve_audio_file_url(self.path.file_id)?;
        }
        Ok(url.url.clone())
    }

    fn service_streaming(self: &Arc<Self>) {
        while let Ok(req) = self.storage.receiver().recv() {
            match req {
                StreamRequest::Preload { offset, length } => {
                    let name = format!(
                        "cdn-{}-{}..{}",
                        self.path.file_id.to_base16(),
                        offset,
                        offset + length
                    );
                    let this = Arc::clone(self);
                    // TODO: We spawn threads here without any accounting.  Seems wrong.
                    let spawned = thread::Builder::new()
                        .name(name)
                        .spawn(move || this.download(offset, length));
                    if let Err(err) = spawned {
                        log::error!("failed to start an audio download: {err}");
                        self.storage.close();
                    }
                }
                StreamRequest::Blocked { offset } => {
                    log::debug!("blocked at {offset}");
                }
                StreamRequest::Close => break,
            }
        }
    }

    /// Download a range, and save the file to the cache once it is complete.
    fn download(&self, offset: u64, length: u64) {
        let mut writer = match self.storage.writer() {
            Ok(writer) => writer,
            Err(err) => {
                log::error!("failed to open the audio buffer: {err}");
                return self.storage.close();
            }
        };
        let done = download_with_retries(
            &mut writer,
            offset..offset + length,
            || self.storage.is_closed(),
            |rejected| self.fresh_url(rejected),
            |url, offset, length| self.cdn.fetch_file_range(url, offset, length),
        );
        if !done {
            return self.storage.close();
        }
        if writer.is_complete() && !self.cache.audio_file_path(self.path.file_id).exists() {
            let path = self.storage.path().to_path_buf();
            if let Err(err) = self.cache.save_audio_file(self.path.file_id, path) {
                log::warn!("failed to save audio file to cache: {err:?}");
            }
        }
    }
}

impl Drop for MediaFile {
    /// Without this the servicing thread, and with it the temporary file, would stay until
    /// the program ends.
    fn drop(&mut self) {
        if let Self::Streamed { streamed_file, .. } = self {
            streamed_file.storage.close();
        }
    }
}

/// Wait before attempt number `attempt` (from 1) to download something again.
fn download_delay(attempt: u32) -> Duration {
    const MAX: Duration = Duration::from_secs(5);
    #[cfg(not(test))]
    const FIRST: Duration = Duration::from_secs(1);
    #[cfg(test)]
    const FIRST: Duration = Duration::from_millis(5);
    (FIRST * 2_u32.pow(attempt.saturating_sub(1).min(8))).min(MAX)
}

/// Give up after this many refusals in a row (as opposed to having no network).
const MAX_REFUSALS: u32 = 8;

/// Download `range` into `writer`.  Without network it keeps trying, from the last byte
/// received, until the data arrives or the stream is closed: the reader is waiting for it and
/// playback goes on from the same position.  Returns false when the stream was closed or the
/// server keeps refusing.
fn download_with_retries<R: io::Read>(
    writer: &mut StreamWriter,
    range: Range<u64>,
    is_closed: impl Fn() -> bool,
    url: impl Fn(Option<&str>) -> Result<String, Error>,
    fetch: impl Fn(&str, u64, u64) -> Result<(u64, R), Error>,
) -> bool {
    let mut offset = range.start;
    let mut attempt = 0;
    let mut refusals = 0;
    let mut rejected: Option<String> = None;
    loop {
        let before = offset;
        let mut used_url = None;
        let result = url(rejected.as_deref()).and_then(|url| {
            let url = used_url.insert(url);
            let (total, mut reader) = fetch(url, offset, range.end - offset)?;
            let end = range.end.min(total);
            writer.seek(SeekFrom::Start(offset))?;
            let mut buffer = [0; 16 * 1024];
            while offset < end {
                let left = buffer.len().min((end - offset) as usize);
                match reader.read(&mut buffer[..left])? {
                    0 => return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
                    read => {
                        writer.write_all(&buffer[..read])?;
                        offset += read as u64;
                    }
                }
            }
            Ok(())
        });
        let Err(err) = result else { return true };
        if is_closed() {
            return false;
        }
        rejected = None;
        if offset > before {
            // slow, but it advances: go on from there
            attempt = 0;
            refusals = 0;
            log::debug!("audio download interrupted, going on: {err}");
        } else if matches!(err.http_status(), Some(400..=499)) {
            refusals += 1;
            rejected = used_url;
            if refusals > MAX_REFUSALS {
                log::error!("giving up on an audio file: {err}");
                return false;
            }
        }
        attempt += 1;
        let delay = download_delay(attempt);
        if attempt > 1 || offset == before {
            log::warn!("audio download failed (attempt {attempt}): {err}; trying again in {delay:.0?}");
        }
        thread::sleep(delay);
        if is_closed() {
            return false;
        }
    }
}

pub struct CachedFile {
    path: MediaPath,
    storage: StreamStorage,
}

impl CachedFile {
    fn open(path: MediaPath, file_path: PathBuf) -> Result<Self, Error> {
        Ok(Self {
            path,
            storage: StreamStorage::from_complete_file(file_path)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    const SIZE: u64 = 200_000;

    fn data() -> Vec<u8> {
        (0..SIZE).map(|i| (i % 251) as u8).collect()
    }

    fn storage() -> StreamStorage {
        StreamStorage::new(SIZE).unwrap()
    }

    /// The network goes away in the middle of a range, and later comes back.
    #[test]
    fn goes_on_after_losing_the_network() {
        let storage = storage();
        let calls = RefCell::new(Vec::new());
        let done = download_with_retries(
            &mut storage.writer().unwrap(),
            0..SIZE,
            || storage.is_closed(),
            |_| Ok("url".into()),
            |_, offset, length| {
                calls.borrow_mut().push(offset);
                match calls.borrow().len() {
                    // the connection breaks after 50 000 bytes
                    1 => Ok((SIZE, io::Cursor::new(data()[..50_000].to_vec()))),
                    2..=4 => Err(Error::ConnectionFailed),
                    _ => Ok((SIZE, io::Cursor::new(data()[offset as usize..(offset + length) as usize].to_vec()))),
                }
            },
        );
        assert!(done);
        assert_eq!(*calls.borrow(), [0, 50_000, 50_000, 50_000, 50_000]);
        let mut read = Vec::new();
        io::Read::read_to_end(&mut storage.reader().unwrap(), &mut read).unwrap();
        assert!(read == data());
    }

    #[test]
    fn a_rejected_url_is_resolved_again() {
        let storage = storage();
        let refused = || Error::AudioFetchingError(Box::new(ureq::Error::StatusCode(403)));
        let resolved = Cell::new(0);
        let run = |accepts: bool| {
            download_with_retries(
                &mut storage.writer().unwrap(),
                0..1000,
                || false,
                |rejected| {
                    resolved.set(resolved.get() + rejected.is_some() as u32);
                    Ok(if resolved.get() == 0 { "old".into() } else { "new".into() })
                },
                |url, _, length| match url {
                    "new" if accepts => Ok((SIZE, io::Cursor::new(vec![0; length as usize]))),
                    _ => Err(refused()),
                },
            )
        };
        assert!(run(true));
        assert_eq!(resolved.get(), 1);
        // always refused: it does not go on for ever
        assert!(!run(false));
        assert_eq!(resolved.get(), 1 + MAX_REFUSALS);
    }

    #[test]
    fn closing_wakes_up_the_reader() {
        let storage = Arc::new(storage());
        let mut reader = storage.reader().unwrap();
        let waiting = thread::spawn(move || io::Read::read(&mut reader, &mut [0; 16]));
        thread::sleep(Duration::from_millis(30));
        storage.close();
        let err = waiting.join().unwrap().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }
}
