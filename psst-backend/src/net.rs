//! Is there a connection? Nothing is sent while things work: the system's routes are read
//! every couple of seconds, and Spotify's access point list is asked for only after a sign of
//! trouble, or to find out when the connection is back.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        Arc,
    },
    time::Duration,
};

use futures::{future::BoxFuture, FutureExt};
use tokio::{sync::Mutex, time::Instant};

const POLL: Duration = Duration::from_secs(2);
/// Between checks prompted by the same doubt, when they say there is a connection.
const RECHECK: Duration = Duration::from_secs(10);
/// A check this recent is not repeated.
const FRESH: Duration = Duration::from_secs(1);
const PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const PROBE_URL: &str = "https://apresolve.spotify.com/?type=accesspoint";

type Probe = Box<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>;

pub struct Monitor {
    offline: AtomicBool,
    suspected: AtomicBool,
    last_check: Mutex<Option<Instant>>,
    probe: Probe,
    has_route: Box<dyn Fn() -> bool + Send + Sync>,
    on_change: Box<dyn Fn() + Send + Sync>,
}

impl Monitor {
    /// `on_change` is called when the connection is lost or comes back.
    pub fn new(on_change: impl Fn() + Send + Sync + 'static) -> Arc<Self> {
        Self::with(Box::new(|| probe().boxed()), Box::new(has_default_route), Box::new(on_change))
    }

    fn with(probe: Probe, has_route: Box<dyn Fn() -> bool + Send + Sync>, on_change: Box<dyn Fn() + Send + Sync>) -> Arc<Self> {
        Arc::new(Self { offline: AtomicBool::new(false), suspected: AtomicBool::new(false), last_check: Mutex::new(None), probe, has_route, on_change })
    }

    /// Last known state.
    pub fn offline(&self) -> bool {
        self.offline.load(Relaxed)
    }

    /// Something that needs the network failed: look into it soon.
    pub fn suspect(&self) {
        self.suspected.store(true, Relaxed);
    }

    /// Whether it is worth asking the network for something now.
    pub async fn online(&self) -> bool {
        if self.offline() {
            return false;
        }
        (self.has_route)() || self.check().await
    }

    /// Finds out now. `true` = there is a connection.
    pub async fn check(&self) -> bool {
        let mut last = self.last_check.lock().await;
        if last.is_some_and(|at| at.elapsed() < FRESH) {
            return !self.offline();
        }
        let online = (self.probe)().await;
        *last = Some(Instant::now());
        if self.offline.swap(!online, Relaxed) == online {
            log::info!("network: {}", if online { "back" } else { "lost" });
            (self.on_change)();
        }
        online
    }

    pub async fn run(self: Arc<Self>) {
        let mut had_route = true;
        loop {
            let route = (self.has_route)();
            let lost = had_route && !route;
            had_route = route;
            let doubt = self.suspected.swap(false, Relaxed) || !route;
            let rested = self.last_check.lock().await.is_none_or(|at| at.elapsed() >= RECHECK);
            if self.offline() || lost || (doubt && rested) {
                self.check().await;
            }
            tokio::time::sleep(POLL).await;
        }
    }
}

/// With its own client: a shared one may hold connections that died with the network.
async fn probe() -> bool {
    let Ok(client) = reqwest::Client::builder().timeout(PROBE_TIMEOUT).build() else { return false };
    client.get(PROBE_URL).send().await.is_ok_and(|r| r.status().is_success())
}

const RTF_REJECT: u32 = 0x0200;

/// A default route in the main table. Without one there is usually no network, but a VPN may
/// keep its own in another table, so this only raises the doubt.
fn has_default_route() -> bool {
    let read = |path| std::fs::read_to_string(path).unwrap_or_default();
    let (v4, v6) = (read("/proc/net/route"), read("/proc/net/ipv6_route"));
    // unreadable: can't tell
    (v4.is_empty() && v6.is_empty()) || default_v4(&v4) || default_v6(&v6)
}

fn usable(flags: Option<&&str>) -> bool {
    flags.and_then(|f| u32::from_str_radix(f, 16).ok()).is_some_and(|f| f & RTF_REJECT == 0)
}

fn default_v4(table: &str) -> bool {
    table.lines().skip(1).map(|l| l.split_whitespace().collect::<Vec<_>>()).any(|f| {
        f.get(1) == Some(&"00000000") && f.get(7) == Some(&"00000000") && usable(f.get(3))
    })
}

fn default_v6(table: &str) -> bool {
    table.lines().map(|l| l.split_whitespace().collect::<Vec<_>>()).any(|f| {
        f.first().is_some_and(|d| d.bytes().all(|b| b == b'0')) && f.get(1) == Some(&"00") && f.get(9) != Some(&"lo") && usable(f.get(8))
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    use super::*;

    #[derive(Default)]
    struct World {
        down: AtomicBool,
        no_route: AtomicBool,
        probes: AtomicUsize,
        changes: AtomicUsize,
    }

    fn monitor() -> (Arc<World>, Arc<Monitor>) {
        let w = Arc::new(World::default());
        let (a, b, c) = (w.clone(), w.clone(), w.clone());
        let probe = move || {
            a.probes.fetch_add(1, SeqCst);
            futures::future::ready(!a.down.load(SeqCst)).boxed()
        };
        let on_change = move || {
            c.changes.fetch_add(1, SeqCst);
        };
        let m = Monitor::with(Box::new(probe), Box::new(move || !b.no_route.load(SeqCst)), Box::new(on_change));
        (w, m)
    }

    async fn secs(s: u64) {
        tokio::time::sleep(Duration::from_secs(s)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn quiet_while_all_is_well_and_notices_a_lost_route() {
        let (w, m) = monitor();
        tokio::spawn(m.clone().run());
        secs(60).await;
        assert_eq!(w.probes.load(SeqCst), 0, "no requests without a reason");
        w.no_route.store(true, SeqCst);
        w.down.store(true, SeqCst);
        secs(3).await;
        assert!(m.offline() && !m.online().await);
        w.no_route.store(false, SeqCst);
        w.down.store(false, SeqCst);
        secs(3).await;
        assert!(!m.offline() && m.online().await);
        assert_eq!(w.changes.load(SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_route_alone_is_not_a_connection() {
        let (w, m) = monitor();
        tokio::spawn(m.clone().run());
        secs(1).await;
        w.down.store(true, SeqCst);
        secs(10).await;
        assert!(!m.offline(), "nobody has complained yet");
        m.suspect();
        secs(3).await;
        assert!(m.offline());
    }

    #[tokio::test(start_paused = true)]
    async fn no_default_route_but_connected() {
        // policy routing: the check settles it, and is not repeated every time
        let (w, m) = monitor();
        w.no_route.store(true, SeqCst);
        tokio::spawn(m.clone().run());
        secs(60).await;
        assert!(!m.offline());
        assert!((4..=7).contains(&w.probes.load(SeqCst)));
    }

    #[test]
    fn route_tables() {
        let head = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n";
        assert!(default_v4(&format!("{head}wlan0\t00000000\t0100A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n")));
        assert!(!default_v4(&format!("{head}wlan0\t0000A8C0\t00000000\t0001\t0\t0\t600\t00FFFFFF\t0\t0\t0\n")));
        assert!(!default_v4(head));
        let zero = "0".repeat(32);
        let v6 = |flags: &str, dev: &str| format!("{zero} 00 {zero} 00 {zero} 00000400 00000001 00000000 {flags} {dev}\n");
        assert!(default_v6(&v6("00000003", "wlan0")));
        assert!(!default_v6(&v6("00200200", "lo")));
    }
}
