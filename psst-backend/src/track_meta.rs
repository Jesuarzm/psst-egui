//! Title, artists and cover of the tracks that could not be read at first.  Spotify limits the
//! requests and the network fails, so a track that could not be read stays pending (with an
//! empty name) and is asked for again, slowly, until it arrives.

use std::{
    collections::{HashSet, VecDeque},
    future::Future,
    time::Duration,
};

use futures::future::join_all;
use librespot_core::session::Session;
use tokio::{
    sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender},
    time::{sleep_until, timeout, Instant},
};

use crate::{
    library::{self, TrackRef},
    playback::Playback,
};

/// Tracks asked for at the same time, and the rest between one group and the next: about 6 per
/// second, below the 10 that librespot allows itself.
const BATCH: usize = 8;
const PACE: Duration = Duration::from_millis(1200);
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum FetchError {
    /// Too many requests (HTTP 429, or librespot's own limit).
    RateLimited,
    /// No network, server error…
    Temporary,
    /// The track does not exist.
    Gone,
}

#[derive(Clone)]
pub struct TrackLoader {
    tx: UnboundedSender<Request>,
}

struct Request {
    uris: Vec<String>,
    /// About to be shown or played: goes first, and without waiting for the next attempt.
    urgent: bool,
}

impl TrackLoader {
    /// Must be called inside a tokio runtime.
    pub fn spawn(session: Session, playback: Playback, on_loaded: impl Fn(Vec<TrackRef>) + Send + 'static) -> Self {
        let (tx, rx) = unbounded_channel();
        let loader = Self { tx };
        tokio::spawn(follow_playback(loader.clone(), playback.clone()));
        tokio::spawn(run(
            rx,
            move |uri| {
                let session = session.clone();
                async move { library::fetch_track(&session, &uri).await }
            },
            move |tracks, last| {
                library::remember_tracks(&tracks, last);
                playback.update_tracks(&tracks);
                on_loaded(tracks);
            },
        ));
        loader
    }

    pub fn request(&self, uris: Vec<String>, urgent: bool) {
        if !uris.is_empty() {
            let _ = self.tx.send(Request { uris, urgent });
        }
    }
}

/// When a track starts, it and the next ones go first.
async fn follow_playback(loader: TrackLoader, playback: Playback) {
    let mut track = playback.watch_track();
    while track.changed().await.is_ok() {
        track.borrow_and_update();
        loader.request(playback.pending_tracks(), true);
    }
}

#[derive(Default)]
struct Queue {
    uris: VecDeque<String>,
    known: HashSet<String>,
}

impl Queue {
    fn add(&mut self, request: Request) {
        if request.urgent {
            let wanted: HashSet<&String> = request.uris.iter().collect();
            self.uris.retain(|uri| !wanted.contains(uri));
            for uri in request.uris.into_iter().rev() {
                self.known.insert(uri.clone());
                self.uris.push_front(uri);
            }
        } else {
            for uri in request.uris {
                if self.known.insert(uri.clone()) {
                    self.uris.push_back(uri);
                }
            }
        }
    }

    fn take(&mut self, n: usize) -> Vec<String> {
        let n = n.min(self.uris.len());
        self.uris.drain(..n).collect()
    }
}

fn backoff(failures: u32, limited: bool) -> Duration {
    let (first, max) = if limited { (5, 120) } else { (1, 30) };
    Duration::from_secs((first << failures.saturating_sub(1).min(10)).min(max))
}

/// `on_loaded` gets the tracks read, and whether there is nothing left to do for now.
async fn run<F, Fut>(mut rx: UnboundedReceiver<Request>, fetch: F, on_loaded: impl Fn(Vec<TrackRef>, bool))
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<TrackRef, FetchError>>,
{
    let mut queue = Queue::default();
    let mut failures = 0;
    // when to go on, and whether it is Spotify who asked to wait
    let mut wait: Option<(Instant, bool)> = None;
    loop {
        let request = if let Some((until, limited)) = wait {
            tokio::select! {
                _ = sleep_until(until) => {
                    wait = None;
                    None
                }
                request = rx.recv() => {
                    let Some(request) = request else { return };
                    if request.urgent && !limited {
                        wait = None;
                    }
                    Some(request)
                }
            }
        } else if queue.uris.is_empty() {
            let Some(request) = rx.recv().await else { return };
            Some(request)
        } else {
            None
        };
        if let Some(request) = request {
            queue.add(request);
            continue;
        }
        while let Ok(request) = rx.try_recv() {
            queue.add(request);
        }
        let batch = queue.take(BATCH);
        if batch.is_empty() {
            continue;
        }

        let results = join_all(batch.iter().map(|uri| timeout(REQUEST_TIMEOUT, fetch(uri.clone())))).await;
        let mut loaded = Vec::new();
        let (mut limited, mut temporary) = (Vec::new(), Vec::new());
        for (uri, result) in batch.into_iter().zip(results) {
            match result.unwrap_or(Err(FetchError::Temporary)) {
                Ok(track) => {
                    queue.known.remove(&uri);
                    loaded.push(track);
                }
                Err(FetchError::Gone) => {
                    queue.known.remove(&uri);
                    loaded.push(library::unavailable_track(uri));
                }
                Err(FetchError::RateLimited) => limited.push(uri),
                Err(FetchError::Temporary) => temporary.push(uri),
            }
        }
        let is_limited = !limited.is_empty();
        let failed = limited.len() + temporary.len();
        // a track that fails by itself must not hold back the rest, so it goes to the end
        queue.uris.extend(temporary);
        for uri in limited.into_iter().rev() {
            queue.uris.push_front(uri);
        }
        let delay = if failed == 0 {
            failures = 0;
            PACE
        } else {
            failures = if loaded.is_empty() || is_limited { failures + 1 } else { 1 };
            let delay = backoff(failures, is_limited).max(PACE);
            log::warn!(
                "metadata: {failed} of {} tracks failed ({}); {} pending, trying again in {} s",
                failed + loaded.len(),
                if is_limited { "too many requests" } else { "temporary error" },
                queue.uris.len(),
                delay.as_secs()
            );
            delay
        };
        wait = Some((Instant::now() + delay, is_limited));
        if !loaded.is_empty() {
            on_loaded(loaded, queue.uris.is_empty());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        collections::HashMap,
        rc::Rc,
    };

    use super::*;

    fn uri(i: usize) -> String {
        format!("spotify:track:{i:022}")
    }

    /// An invented Spotify: what it answers to each request, and when it was asked.
    struct Server {
        answer: Box<dyn Fn(&str, usize) -> Result<(), FetchError>>,
        asked: RefCell<Vec<(String, Duration)>>,
        tries: RefCell<HashMap<String, usize>>,
        start: Instant,
    }

    struct Loaded {
        names: Rc<RefCell<HashMap<String, String>>>,
        finished: Rc<Cell<bool>>,
    }

    /// Runs the loader for `time` (simulated) with the given requests, each at its moment.
    async fn simulate(
        requests: Vec<(u64, Vec<String>, bool)>,
        time: u64,
        answer: impl Fn(&str, usize) -> Result<(), FetchError> + 'static,
    ) -> (Rc<Server>, Loaded) {
        let server = Rc::new(Server {
            answer: Box::new(answer),
            asked: RefCell::default(),
            tries: RefCell::default(),
            start: Instant::now(),
        });
        let loaded = Loaded { names: Rc::default(), finished: Rc::default() };
        let (tx, rx) = unbounded_channel();
        let fetch = {
            let server = server.clone();
            move |uri: String| {
                let server = server.clone();
                async move {
                    server.asked.borrow_mut().push((uri.clone(), server.start.elapsed()));
                    let n = {
                        let mut tries = server.tries.borrow_mut();
                        let n = tries.entry(uri.clone()).or_default();
                        *n += 1;
                        *n
                    };
                    (server.answer)(&uri, n)?;
                    Ok(TrackRef { name: format!("invented {n}"), ..library::pending_track(uri, None) })
                }
            }
        };
        let (names, finished) = (loaded.names.clone(), loaded.finished.clone());
        let on_loaded = move |tracks: Vec<TrackRef>, last| {
            names.borrow_mut().extend(tracks.into_iter().map(|t| (t.uri, t.name)));
            finished.set(last);
        };
        let start = server.start;
        let send = async move {
            for (at, uris, urgent) in requests {
                sleep_until(start + Duration::from_secs(at)).await;
                tx.send(Request { uris, urgent }).unwrap();
            }
            // keep the channel open
            std::future::pending::<()>().await;
        };
        tokio::select! {
            _ = run(rx, fetch, on_loaded) => {}
            _ = send => {}
            _ = sleep_until(start + Duration::from_secs(time)) => {}
        }
        (server, loaded)
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_track_is_asked_for_again() {
        // the request fails, the server answers with an error, and then it works
        let (server, loaded) = simulate(vec![(0, vec![uri(1)], false)], 60, |_, n| {
            if n < 3 { Err(FetchError::Temporary) } else { Ok(()) }
        })
        .await;
        assert_eq!(loaded.names.borrow()[&uri(1)], "invented 3");
        assert!(loaded.finished.get());
        let times: Vec<u64> = server.asked.borrow().iter().map(|a| a.1.as_secs()).collect();
        assert_eq!(times, [0, 1, 3]);
    }

    #[tokio::test(start_paused = true)]
    async fn waits_when_spotify_says_too_many_requests() {
        let limited_until = 20;
        let start = Instant::now();
        let (server, loaded) = simulate(
            vec![(0, (0..20).map(uri).collect(), false), (2, vec![uri(50)], true)],
            120,
            move |_, _| {
                if start.elapsed().as_secs() < limited_until { Err(FetchError::RateLimited) } else { Ok(()) }
            },
        )
        .await;
        assert_eq!(loaded.names.borrow().len(), 21);
        // groups at 0, 5, 15 and 35 s; the urgent request does not break the wait
        let before: HashSet<u64> =
            server.asked.borrow().iter().map(|a| a.1.as_secs()).filter(|t| *t < 35).collect();
        assert_eq!(before, HashSet::from([0, 5, 15]));
    }

    #[tokio::test(start_paused = true)]
    async fn what_plays_goes_first() {
        let (server, _) = simulate(
            vec![(0, (0..100).map(uri).collect(), false), (3, vec![uri(90), uri(91)], true)],
            60,
            |_, _| Ok(()),
        )
        .await;
        let asked = server.asked.borrow();
        let at = |i| asked.iter().position(|a| a.0 == uri(i)).unwrap();
        assert!(at(90) < 40 && at(91) == at(90) + 1);
        assert_eq!(asked.len(), 100, "each track once");
    }

    #[tokio::test(start_paused = true)]
    async fn playing_breaks_the_wait_after_losing_the_network() {
        let start = Instant::now();
        let (server, loaded) = simulate(
            vec![(0, vec![uri(1)], false), (40, vec![uri(1)], true)],
            41,
            move |_, _| if start.elapsed().as_secs() < 35 { Err(FetchError::Temporary) } else { Ok(()) },
        )
        .await;
        assert_eq!(server.asked.borrow().last().unwrap().1.as_secs(), 40);
        assert_eq!(loaded.names.borrow().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_track_that_does_not_exist_is_not_asked_for_again() {
        let (server, loaded) = simulate(vec![(0, vec![uri(1)], false)], 600, |_, _| Err(FetchError::Gone)).await;
        assert_eq!(server.asked.borrow().len(), 1);
        assert!(!loaded.names.borrow()[&uri(1)].is_empty());
    }
}
