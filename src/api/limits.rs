//! Local Web API cooldowns and diagnostics. Keys and log fields use endpoint
//! templates, never the IDs or query parameters that were sent.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

const WINDOW: Duration = Duration::from_secs(60);
const FALLBACK_QUOTA_WAIT: Duration = Duration::from_secs(3600);

pub(crate) fn endpoint(path: &str) -> &'static str {
    let path = path
        .strip_prefix("https://api.spotify.com/v1")
        .unwrap_or(path);
    let mut parts = path.split('?').next().unwrap_or("").split('/');
    match (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) {
        (Some(""), Some("albums"), Some(_), None, None) => "/albums/{id}",
        (Some(""), Some("albums"), Some(_), Some("tracks"), None) => "/albums/{id}/tracks",
        (Some(""), Some("artists"), Some(_), None, None) => "/artists/{id}",
        (Some(""), Some("artists"), Some(_), Some("albums"), None) => "/artists/{id}/albums",
        (Some(""), Some("artists"), Some(_), Some("top-tracks"), None) => {
            "/artists/{id}/top-tracks"
        }
        (Some(""), Some("artists"), Some(_), Some("related-artists"), None) => {
            "/artists/{id}/related-artists"
        }
        (Some(""), Some("episodes"), Some(_), None, None) => "/episodes/{id}",
        (Some(""), Some("playlists"), Some(_), None, None) => "/playlists/{id}",
        (Some(""), Some("playlists"), Some(_), Some("images"), None) => "/playlists/{id}/images",
        (Some(""), Some("playlists"), Some(_), Some("items"), None) => "/playlists/{id}/items",
        (Some(""), Some("shows"), Some(_), None, None) => "/shows/{id}",
        (Some(""), Some("shows"), Some(_), Some("episodes"), None) => "/shows/{id}/episodes",
        (Some(""), Some("tracks"), Some(_), None, None) => "/tracks/{id}",
        _ => match path.split('?').next().unwrap_or("") {
            "/me" => "/me",
            "/me/albums" => "/me/albums",
            "/me/episodes" => "/me/episodes",
            "/me/following" => "/me/following",
            "/me/library" => "/me/library",
            "/me/library/contains" => "/me/library/contains",
            "/me/playlists" => "/me/playlists",
            "/me/shows" => "/me/shows",
            "/me/top/artists" => "/me/top/artists",
            "/me/top/tracks" => "/me/top/tracks",
            "/me/tracks" => "/me/tracks",
            "/me/player" => "/me/player",
            "/me/player/devices" => "/me/player/devices",
            "/me/player/next" => "/me/player/next",
            "/me/player/pause" => "/me/player/pause",
            "/me/player/play" => "/me/player/play",
            "/me/player/previous" => "/me/player/previous",
            "/me/player/queue" => "/me/player/queue",
            "/me/player/recently-played" => "/me/player/recently-played",
            "/me/player/repeat" => "/me/player/repeat",
            "/me/player/seek" => "/me/player/seek",
            "/me/player/shuffle" => "/me/player/shuffle",
            "/me/player/volume" => "/me/player/volume",
            "/recommendations" => "/recommendations",
            "/search" => "/search",
            _ => "other",
        },
    }
}

pub(crate) fn retry_after(headers: &reqwest::header::HeaderMap, quota: bool) -> Duration {
    let header = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok());
    header
        .and_then(|value| {
            let value = value.trim();
            value
                .parse::<u64>()
                .ok()
                .map(Duration::from_secs)
                .or_else(|| {
                    httpdate::parse_http_date(value)
                        .ok()
                        .map(|at| at.duration_since(SystemTime::now()).unwrap_or_default())
                })
        })
        .unwrap_or(if quota {
            FALLBACK_QUOTA_WAIT
        } else {
            Duration::from_secs(1)
        })
}

pub(crate) fn retry_time(at: i64) -> String {
    jiff::Timestamp::from_millisecond(at)
        .unwrap_or(jiff::Timestamp::MAX)
        .to_zoned(jiff::tz::TimeZone::system())
        .strftime("%Y-%m-%d %H:%M:%S %Z")
        .to_string()
}

#[derive(Clone, Copy)]
pub(crate) struct Block {
    pub(crate) at: i64,
    pub(crate) quota: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct Registration {
    rate: i64,
    quota: HashMap<String, i64>,
}

#[derive(Default)]
struct State {
    registrations: HashMap<String, Registration>,
    storage: Option<(PathBuf, fastframe_file::Writer)>,
}

pub(crate) struct Limits {
    started: tokio::time::Instant,
    epoch: i64,
    state: Mutex<State>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            started: tokio::time::Instant::now(),
            epoch: jiff::Timestamp::now().as_millisecond(),
            state: Mutex::default(),
        }
    }
}

impl Limits {
    pub(crate) async fn load(&self, path: &Path) {
        let registrations = match tokio::fs::read(path).await {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                log::warn!("Spotify API cooldown state could not be read");
                HashMap::new()
            }),
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    log::warn!("Spotify API cooldown state could not be read");
                }
                HashMap::new()
            }
        };
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.registrations = registrations;
        state.storage = Some((path.to_owned(), fastframe_file::Writer::new()));
    }

    pub(crate) fn flush(&self) {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if let Some((_, writer)) = &state.storage {
            writer.flush(Duration::from_secs(2));
        }
    }

    fn now(&self) -> i64 {
        self.epoch.saturating_add(
            self.started
                .elapsed()
                .as_millis()
                .try_into()
                .unwrap_or(i64::MAX),
        )
    }

    pub(crate) fn remaining(&self, at: i64) -> Duration {
        Duration::from_millis(at.saturating_sub(self.now()).try_into().unwrap_or(0))
    }

    pub(crate) fn block(&self, registration: &str, method: &str, path: &str) -> Option<Block> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let entry = state.registrations.get(registration)?;
        let now = self.now();
        let quota = entry
            .quota
            .get(&format!("{method} {path}"))
            .copied()
            .unwrap_or(0);
        if quota > now {
            return Some(Block {
                at: quota,
                quota: true,
            });
        }
        (entry.rate > now).then_some(Block {
            at: entry.rate,
            quota: false,
        })
    }

    pub(crate) fn record(
        &self,
        registration: &str,
        method: &str,
        path: &str,
        quota: bool,
        wait: Duration,
    ) -> Block {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let now = self.now();
        let wait_ms = i64::try_from(wait.as_millis()).unwrap_or(i64::MAX);
        let at = now
            .saturating_add(wait_ms)
            .saturating_add(i64::from(!wait.is_zero()));
        state.registrations.retain(|_, entry| {
            entry.quota.retain(|_, at| *at > now);
            entry.rate > now || !entry.quota.is_empty()
        });
        let entry = state
            .registrations
            .entry(registration.to_owned())
            .or_default();
        let deadline = if quota {
            entry.quota.entry(format!("{method} {path}")).or_default()
        } else {
            &mut entry.rate
        };
        *deadline = (*deadline).max(at);
        let block = Block {
            at: *deadline,
            quota,
        };
        if let Some((path, writer)) = &state.storage
            && let Ok(bytes) = serde_json::to_vec(&state.registrations)
        {
            writer.write_or(path, bytes, fastframe_file::Access::Private, || {
                log::warn!("Spotify API cooldown state could not be saved");
            });
        }
        block
    }
}

type Route = (&'static str, String, &'static str);

#[derive(Clone, Default)]
struct Counts {
    attempts: u64,
    outcomes: BTreeMap<String, u64>,
    blocked: u64,
}

#[derive(Default)]
pub(crate) struct Diagnostics {
    windows: Mutex<Windows>,
    in_flight: AtomicUsize,
    completed: tokio::sync::Notify,
}

#[derive(Default)]
struct Windows {
    current: BTreeMap<Route, Counts>,
    previous: BTreeMap<Route, Counts>,
}

impl Diagnostics {
    fn update(&self, route: &Route, update: impl FnOnce(&mut Counts)) {
        let mut windows = self
            .windows
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        update(windows.current.entry(route.clone()).or_default());
    }

    pub(crate) fn attempt(
        &self,
        source: &'static str,
        method: &str,
        path: &'static str,
        trigger: &'static str,
        number: u32,
    ) -> Attempt<'_> {
        let route = (source, method.to_owned(), path);
        self.in_flight.fetch_add(1, Ordering::Relaxed);
        self.update(&route, |counts| counts.attempts += 1);
        Attempt {
            diagnostics: self,
            route,
            trigger,
            number,
            started: std::time::Instant::now(),
            outcome: None,
            status: None,
        }
    }

    pub(crate) fn blocked(&self, source: &'static str, method: &str, path: &'static str) {
        self.update(&(source, method.to_owned(), path), |counts| {
            counts.blocked += 1
        });
    }

    pub(crate) async fn drain(&self) {
        let _ = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let completed = self.completed.notified();
                if self.in_flight.load(Ordering::Acquire) == 0 {
                    break;
                }
                completed.await;
            }
        })
        .await;
    }

    pub(crate) fn flush(&self) {
        let mut windows = self
            .windows
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let report = std::mem::take(&mut windows.current);
        for ((source, method, path), counts) in &report {
            log::info!(
                "Spotify API totals source={source} method={method} endpoint={path} attempts={} outcomes={:?} blocked={}",
                counts.attempts,
                counts.outcomes,
                counts.blocked
            );
        }
        windows.previous = report;
    }

    pub(crate) async fn report(&self) {
        let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + WINDOW, WINDOW);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            self.flush();
        }
    }

    pub(crate) fn limited(
        &self,
        source: &'static str,
        method: &str,
        path: &'static str,
        block: Block,
    ) {
        let windows = self
            .windows
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut recent = BTreeMap::new();
        for window in [&windows.previous, &windows.current] {
            for ((grant, method, endpoint), counts) in window {
                if *grant == source {
                    *recent.entry((method, endpoint)).or_insert(0) += counts.attempts;
                }
            }
        }
        let limit = if block.quota { "quota" } else { "rate" };
        let retry_at = jiff::Timestamp::from_millisecond(block.at).unwrap_or(jiff::Timestamp::MAX);
        log::warn!(
            "Spotify API limited source={source} method={method} endpoint={path} kind={limit} retry_at={retry_at} recent_attempts={recent:?}",
        );
    }
}

/// Reports cancellations too, including when a newer search drops the future.
pub(crate) struct Attempt<'a> {
    diagnostics: &'a Diagnostics,
    route: Route,
    trigger: &'static str,
    number: u32,
    started: std::time::Instant,
    outcome: Option<String>,
    status: Option<u16>,
}

impl Attempt<'_> {
    pub(crate) fn received(&mut self, status: u16) {
        self.status = Some(status);
    }

    pub(crate) fn finish(&mut self, outcome: impl ToString) {
        self.outcome = Some(outcome.to_string());
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        let (source, method, path) = &self.route;
        let outcome = self.outcome.take().unwrap_or_else(|| {
            self.status.map_or_else(
                || "cancelled".into(),
                |status| format!("{status}-cancelled"),
            )
        });
        self.diagnostics.update(&self.route, |counts| {
            *counts.outcomes.entry(outcome.clone()).or_insert(0) += 1
        });
        let status = self
            .status
            .map_or_else(|| "none".into(), |status| status.to_string());
        log::info!(
            "Spotify API attempt source={source} method={method} endpoint={path} trigger={} attempt={} status={status} outcome={outcome} duration_ms={}",
            self.trigger,
            self.number,
            self.started.elapsed().as_millis()
        );
        if self.diagnostics.in_flight.fetch_sub(1, Ordering::Release) == 1 {
            self.diagnostics.completed.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn deadlines_survive_restart_and_expire_at_the_server_time() {
        let path =
            std::env::temp_dir().join(format!("spotifast-test-limits-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let live = Limits::default();
        live.load(&path).await;
        let delay = Duration::from_secs(3600);
        let quota = live.record("registration-a", "GET", "/me", true, delay);
        live.record("registration-a", "GET", "/me", true, Duration::from_secs(1));
        live.record(
            "registration-b",
            "GET",
            "/me",
            false,
            Duration::from_secs(60),
        );
        live.flush();
        let restarted = Limits::default();
        restarted.load(&path).await;
        assert_eq!(
            restarted.block("registration-a", "GET", "/me").unwrap().at,
            quota.at
        );
        assert!(restarted.block("registration-a", "POST", "/me").is_none());
        assert!(
            restarted
                .block("registration-b", "POST", "/search")
                .is_some()
        );
        assert!(
            restarted
                .block("another-registration", "GET", "/me")
                .is_none()
        );

        tokio::time::advance(Duration::from_secs(61)).await;
        assert!(
            restarted
                .block("registration-b", "POST", "/search")
                .is_none()
        );
        assert!(restarted.block("registration-a", "GET", "/me").is_some());
        tokio::time::advance(delay).await;
        assert!(restarted.block("registration-a", "GET", "/me").is_none());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn retry_after_defaults_and_http_dates() {
        let mut headers = reqwest::header::HeaderMap::new();
        assert_eq!(retry_after(&headers, true), FALLBACK_QUOTA_WAIT);
        assert_eq!(retry_after(&headers, false), Duration::from_secs(1));
        headers.insert(reqwest::header::RETRY_AFTER, "86400".parse().unwrap());
        assert_eq!(retry_after(&headers, false), Duration::from_secs(86400));
        headers.insert(
            reqwest::header::RETRY_AFTER,
            httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(900))
                .parse()
                .unwrap(),
        );
        assert!(retry_after(&headers, true) > Duration::from_secs(895));
    }

    struct TestLogger;

    thread_local! {
        static LOGS: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
    }

    impl log::Log for TestLogger {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            metadata.target() == "spotifast::api::limits"
        }

        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                LOGS.with(|logs| {
                    if let Some(logs) = logs.borrow_mut().as_mut() {
                        logs.push(format!("{} {}", record.level(), record.args()));
                    }
                });
            }
        }

        fn flush(&self) {}
    }

    static TEST_LOGGER: TestLogger = TestLogger;

    #[test]
    fn diagnostics_count_attempts_cancellations_and_skips_by_safe_endpoint() {
        log::set_logger(&TEST_LOGGER).unwrap();
        log::set_max_level(log::LevelFilter::Info);
        LOGS.with(|logs| *logs.borrow_mut() = Some(Vec::new()));
        let diagnostics = Diagnostics::default();
        let path = endpoint("/artists/private-identifier/albums?secret=query");
        let mut attempt = diagnostics.attempt("personal", "GET", path, "test", 1);
        attempt.received(200);
        attempt.finish(200);
        drop(attempt);
        let attempt = diagnostics.attempt("personal", "GET", path, "test", 2);
        drop(attempt);
        diagnostics.blocked("personal", "GET", path);
        diagnostics.limited(
            "personal",
            "GET",
            path,
            Block {
                at: 45,
                quota: true,
            },
        );
        diagnostics.flush();

        let logs = LOGS.with(|logs| logs.borrow_mut().take().unwrap());
        assert_eq!(logs.len(), 4);
        assert!(logs[0].contains("INFO Spotify API attempt") && logs[0].contains("outcome=200"));
        assert!(logs[1].contains("outcome=cancelled"));
        assert!(logs[2].contains("WARN Spotify API limited") && logs[2].contains("kind=quota"));
        assert!(logs[3].contains("attempts=2") && logs[3].contains("blocked=1"));
        assert!(
            logs.iter()
                .all(|line| !line.contains("private-identifier") && !line.contains("secret=query"))
        );

        let windows = diagnostics.windows.lock().unwrap();
        assert_eq!(windows.previous.len(), 1);
        let ((_, _, path), counts) = windows.previous.iter().next().unwrap();
        assert_eq!(*path, "/artists/{id}/albums");
        assert_eq!(counts.attempts, 2);
        assert_eq!(counts.outcomes.get("200"), Some(&1));
        assert_eq!(counts.outcomes.get("cancelled"), Some(&1));
        assert_eq!(counts.blocked, 1);
    }
}
