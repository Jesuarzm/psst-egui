//! Log file: `~/.cache/psst-tui/psst.log`, with the previous one in `psst.log.1` (about 5 MB
//! for both).  It holds session, player, audio and metadata events, so a problem can be looked
//! into after it happened.  Nothing personal goes in: messages don't include titles or lyrics,
//! and whatever identifies the user, their music or their login is removed before writing.

use std::{
    env, fs,
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use log::{Level, LevelFilter, Log, Metadata, Record};

/// Two files of this size at most.
const MAX_FILE: u64 = 2_500_000;
const MAX_MESSAGE: usize = 600;

static HIDDEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Never write `text` (the username) to the file.
pub fn hide(text: &str) {
    if text.len() >= 3 {
        HIDDEN.lock().unwrap().push(text.to_string());
    }
}

pub fn path() -> PathBuf {
    PathBuf::from(format!("{}/.cache/psst-tui/psst.log", env::var("HOME").unwrap_or_default()))
}

/// Sends the log to the file, and to `console` with its own filter.
pub fn init(console: Box<dyn Log>, console_level: LevelFilter, version: &str) {
    let file = match RotatingFile::open(path(), MAX_FILE) {
        Ok(file) => Some(Mutex::new(file)),
        Err(e) => {
            eprintln!("log: could not open the log file: {e}");
            None
        }
    };
    if log::set_boxed_logger(Box::new(Logger { console, file })).is_err() {
        return;
    }
    log::set_max_level(console_level.max(LevelFilter::Info));
    log::info!("psst-egui {version} started");

    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let payload = info.payload();
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("?");
        let place = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
        log::error!("panic in thread {} at {place}: {message}", thread.name().unwrap_or("?"));
        previous(info);
    }));
}

struct Logger {
    console: Box<dyn Log>,
    file: Option<Mutex<RotatingFile>>,
}

/// Our own events; from the libraries, only problems.
fn goes_to_file(metadata: &Metadata) -> bool {
    let target = metadata.target();
    let limit = if target.starts_with("psst") {
        Level::Info
    } else if target.starts_with("librespot") {
        Level::Warn
    } else {
        Level::Error
    };
    metadata.level() <= limit
}

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        goes_to_file(metadata) || self.console.enabled(metadata)
    }

    fn log(&self, record: &Record) {
        if self.console.enabled(record.metadata()) {
            self.console.log(record);
        }
        let Some(file) = self.file.as_ref().filter(|_| goes_to_file(record.metadata())) else { return };
        let home = env::var("HOME").unwrap_or_default();
        let message = clean(&record.args().to_string(), &home, &HIDDEN.lock().unwrap());
        let line = format!("{} {:5} {}: {message}\n", timestamp(), record.level(), record.target());
        if let Ok(mut file) = file.lock() {
            let _ = file.write(line.as_bytes());
        }
    }

    fn flush(&self) {
        self.console.flush();
    }
}

/// Local time, as in `2026-01-31 18:05:09`.
fn timestamp() -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |t| t.as_secs()) as libc::time_t;
    // SAFETY: `localtime_r` fills the struct we own, and an all-zero `tm` is valid
    let tm = unsafe {
        let mut tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        tm
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Removes what could identify the user: the username, emails, the home directory, Spotify
/// IDs, URL paths (they carry IDs and signatures) and anything that looks like a token.
fn clean(message: &str, home: &str, hidden: &[String]) -> String {
    let mut text = message.replace(['\n', '\r'], " ");
    if home.len() > 1 {
        text = text.replace(home, "~");
    }
    for word in hidden {
        text = text.replace(word.as_str(), "<user>");
    }
    let is_end = |c: char| c.is_whitespace() || "\"'`()[]{}<>,;".contains(c);
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while !rest.is_empty() {
        let len = rest.find(is_end).unwrap_or(rest.len());
        out.push_str(&clean_word(&rest[..len]));
        rest = &rest[len..];
        if let Some(c) = rest.chars().next() {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    if out.chars().count() > MAX_MESSAGE {
        out = out.chars().take(MAX_MESSAGE).collect::<String>() + "…";
    }
    out
}

fn clean_word(word: &str) -> String {
    if let Some(scheme) = word.find("://") {
        let host = scheme + 3;
        return match word[host..].find(['/', '?', '#']) {
            Some(end) => format!("{}/…", &word[..host + end]),
            None => word.to_string(),
        };
    }
    if let Some(at) = word.find("spotify:") {
        let kind = word[at + 8..].split(':').next().unwrap_or_default();
        return format!("{}spotify:{kind}:…", &word[..at]);
    }
    if word.split_once('@').is_some_and(|(user, host)| !user.is_empty() && host.contains('.')) {
        return "<email>".into();
    }
    let is_token = |part: &str| {
        part.len() >= 20
            && part.chars().all(|c| c.is_ascii_alphanumeric() || "-_+/=.".contains(c))
            && part.chars().any(|c| c.is_ascii_digit())
            && part.chars().any(|c| c.is_ascii_alphabetic())
            && !part.contains(".rs")
    };
    if word.split(['=', ':']).any(is_token) {
        return "<id>".into();
    }
    word.to_string()
}

struct RotatingFile {
    path: PathBuf,
    file: fs::File,
    size: u64,
    max: u64,
}

impl RotatingFile {
    fn open(path: PathBuf, max: u64) -> io::Result<Self> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let file = Self::append_to(&path)?;
        let size = file.metadata()?.len();
        Ok(Self { path, file, size, max })
    }

    fn append_to(path: &Path) -> io::Result<fs::File> {
        fs::OpenOptions::new().create(true).append(true).mode(0o600).open(path)
    }

    fn write(&mut self, line: &[u8]) -> io::Result<()> {
        if self.size + line.len() as u64 > self.max {
            fs::rename(&self.path, self.path.with_extension("log.1"))?;
            self.file = Self::append_to(&self.path)?;
            self.size = 0;
        }
        self.file.write_all(line)?;
        self.size += line.len() as u64;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_personal_is_written() {
        let hidden = vec!["inventeduser".to_string()];
        let clean = |s: &str| super::clean(s, "/home/someone", &hidden);
        assert_eq!(clean("Authenticated as 'inventeduser' !"), "Authenticated as '<user>' !");
        assert_eq!(clean("write to someone.else@mail.test now"), "write to <email> now");
        assert_eq!(clean("no file /home/someone/.config/Psst/config.json"), "no file ~/.config/Psst/config.json");
        assert_eq!(clean("failed: spotify:track:5TRPicyLGbAF2LGBFbHGvO, again"), "failed: spotify:track:…, again");
        assert_eq!(
            clean("error for url (https://audio.host.test/audio/abc?verify=123-xyz): timed out"),
            "error for url (https://audio.host.test/…): timed out"
        );
        assert_eq!(clean("token=BQDx3kfjSDF8sdfkj234kjsdfKJH rejected"), "<id> rejected");
        assert_eq!(clean("one\ntwo"), "one two");
    }

    #[test]
    fn ordinary_messages_stay() {
        for text in [
            "audio output: the device stopped, opening it again (attempt 2)",
            "playlists: 17 unchanged, 1 fetched from Spotify, 0 kept from cache after errors",
            "panic in thread audio-load at psst-core/src/player/file.rs:120: broken",
            "opening output stream: StreamConfig { channels: 2, sample_rate: SampleRate(44100) }",
        ] {
            assert_eq!(clean(text, "/home/someone", &[]), text);
        }
        assert!(clean(&"word ".repeat(1000), "", &[]).chars().count() <= MAX_MESSAGE + 1);
    }

    #[test]
    fn the_size_is_limited() {
        let dir = env::temp_dir().join(format!("psst-log-test-{}", std::process::id()));
        let path = dir.join("psst.log");
        let mut file = RotatingFile::open(path.clone(), 1000).unwrap();
        for i in 0..100 {
            file.write(format!("line {i:04} {}\n", "x".repeat(40)).as_bytes()).unwrap();
        }
        let sizes = [&path, &dir.join("psst.log.1")].map(|p| fs::metadata(p).unwrap().len());
        assert!(sizes.iter().all(|s| (1..=1000).contains(s)), "{sizes:?}");
        assert!(fs::read_to_string(&path).unwrap().contains("line 0099"));
        // opened again, it goes on with the same file
        let before = sizes[0];
        assert_eq!(RotatingFile::open(path, 1000).unwrap().size, before);
        fs::remove_dir_all(dir).unwrap();
    }
}
