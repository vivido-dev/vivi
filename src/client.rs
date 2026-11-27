use std::fmt;
use std::io;
use std::ops::{Deref, DerefMut};
use std::thread;
use std::time::{Duration, Instant};

use vivid_protocol::resource::{Resource, TokenBucket};
use vivid_protocol::revision::ChannelGeneration;
use vivid_sdk::{
    ProducerAuthentication, ProducerConfig, Session, Track, TrackQueryHandle, TrackStatus,
};

use crate::cli::Config;
use crate::protocol::registry::{
    AUDIO_GAIN, CORE_CONTROL, LIVE_MEDIA, OBSERVABILITY, TERMINAL_SURFACE, TIMED_MEDIA,
};

pub struct VividClient {
    // Drop the session first so closing its reader releases any pending status request.
    session: Session,
    clock_observation: ClockObservation,
    clock_query: Option<TrackQueryHandle>,
    verbose: bool,
    offline: bool,
}

impl VividClient {
    pub fn connect(config: &Config) -> io::Result<Self> {
        let session = Session::connect(producer_config(config))?;
        if session.info().target_profile != TERMINAL_SURFACE {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "presenter did not select terminal-surface-v1",
            ));
        }
        if let Err(error) = crate::terminal_geometry::TerminalGeometry::from_target_descriptor(
            &session.info().target_descriptor,
        ) && error.kind() != io::ErrorKind::WouldBlock
        {
            return Err(error);
        }
        Ok(Self {
            clock_query: session.track_query_handle(),
            session,
            clock_observation: ClockObservation::default(),
            verbose: config.verbose,
            offline: config.is_dry_run(),
        })
    }

    /// A client over an already connected session, for tests.
    #[cfg(test)]
    pub fn from_session(session: Session) -> Self {
        Self {
            clock_query: session.track_query_handle(),
            session,
            clock_observation: ClockObservation::default(),
            verbose: false,
            offline: false,
        }
    }

    pub fn verbose(&self, message: fmt::Arguments<'_>) {
        if self.verbose {
            eprintln!(
                "vivi: {}",
                crate::playback_ui::safe_text(&message.to_string())
            );
        }
    }

    pub fn close(self) -> io::Result<()> {
        let cancel = self.session.cancel_handle();
        let (done, finished) = std::sync::mpsc::channel();
        let watchdog = thread::Builder::new()
            .name("vivi-shutdown".into())
            .spawn(move || {
                if finished.recv_timeout(Duration::from_secs(2)).is_err() {
                    cancel();
                }
            })?;
        let result = self.session.close();
        let _ = done.send(());
        let _ = watchdog.join();
        result
    }

    pub fn is_offline(&self) -> bool {
        self.offline
    }

    pub fn invalidate_clock_observation(&mut self) {
        self.clock_observation.binding = None;
    }

    /// Observe the presenter's running clock while the coordinator continues feeding video.
    pub fn poll_clock_started(&mut self, track: &Track, epoch: u32) -> io::Result<bool> {
        let binding = ClockBinding {
            context: track.context_id(),
            surface: track.surface_id(),
            track: track.id(),
            generation: track.channel_generation(),
            epoch,
            hold_serial: track.playback_hold().map(|hold| hold.serial),
        };
        let Some(query) = &self.clock_query else {
            return Ok(binding.started(&self.session.query_track(track)?));
        };
        self.clock_observation.poll(binding, || {
            let query = query.clone();
            let track = track.clone();
            thread::Builder::new()
                .name("vivi-clock".into())
                .spawn(move || query(&track).map(|status| binding.started(&status)))
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ClockBinding {
    context: u64,
    surface: u64,
    track: u64,
    generation: ChannelGeneration,
    epoch: u32,
    hold_serial: Option<u64>,
}

impl ClockBinding {
    fn started(self, status: &TrackStatus) -> bool {
        status.context_id == self.context
            && status.surface_id == self.surface
            && status.track_id == self.track
            && status.channel_generation == self.generation
            && status.media_epoch == self.epoch
            && status.playback_hold.as_ref().map(|hold| hold.serial) == self.hold_serial
            && status.playback_state.as_ref().is_some_and(|state| {
                // Playback state key 3 reports the physical clock and key 5 its media epoch.
                let value = |key| {
                    state
                        .iter()
                        .find(|(id, _)| *id == key)
                        .and_then(|(_, v)| v.as_u64())
                };
                value(3) == Some(2) && value(5) == Some(u64::from(self.epoch))
            })
    }
}

#[derive(Default)]
struct ClockObservation {
    binding: Option<ClockBinding>,
    worker: Option<thread::JoinHandle<io::Result<bool>>>,
}

impl ClockObservation {
    fn poll(
        &mut self,
        binding: ClockBinding,
        spawn: impl FnOnce() -> io::Result<thread::JoinHandle<io::Result<bool>>>,
    ) -> io::Result<bool> {
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
        {
            return Ok(false);
        }
        if let Some(worker) = self.worker.take() {
            let result = worker
                .join()
                .map_err(|_| io::Error::other("clock observation worker panicked"))?;
            if self.binding.take() == Some(binding) {
                return result;
            }
        }
        self.worker = Some(spawn()?);
        self.binding = Some(binding);
        Ok(false)
    }
}

impl Drop for ClockObservation {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub fn play(
    client: &mut Session,
    track: &vivid_sdk::Track,
    start_pts_us: i64,
    minimum_buffer_us: u64,
    maximum_latency_us: u64,
) -> io::Result<()> {
    client.play_with(
        track,
        vivid_sdk::PlayOptions {
            start_pts_us,
            minimum_buffer_us,
            maximum_latency_us,
            start_policy: vivid_sdk::StartPolicy::Synchronized,
            hold_serial: track.playback_hold().map(|hold| hold.serial),
        },
    )
}

pub fn require_timed_sync(client: &Session) -> io::Result<()> {
    if client.supports(vivid_protocol::registry::TIMED_MEDIA_SYNC) {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "timed playback requires timed-media-sync-v1 on every terminating presenter",
    ))
}

impl Deref for VividClient {
    type Target = Session;

    fn deref(&self) -> &Self::Target {
        &self.session
    }
}

impl DerefMut for VividClient {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.session
    }
}

/// How much faster than its own timeline a timed track may be delivered.
///
/// Enough to cover any ordinary key-frame interval in a single burst, since the token bucket a
/// presenter shapes with begins full and holds one second of the declared rate.
const TIMELINE_CATCHUP: u64 = 8;

/// The delivery ceilings a timed track declares, given the timeline rates measured from the file.
///
/// Media §5.2 makes the declared rates the sender's pacing contract and lets a presenter shape
/// ingress to them. Timed media is never delivered at its timeline rate: a seek has to hand over
/// every access unit from the preceding random-access point before the first picture at the target
/// can be decoded, so declaring the timeline rate makes that pre-roll take exactly as long as the
/// material it covers — a five-second key-frame interval costs a five-second seek. Declare the
/// catch-up headroom the producer actually uses, bounded by what this session reserves, and keep
/// the timeline rate itself (`maximum_rate_millihertz`, and the decoded pixels reserved from it)
/// honest.
pub fn catchup_delivery_rates(
    session: &Session,
    records_per_second: u64,
    bits_per_second: u64,
) -> (u64, u64) {
    let contract = &session.info().resource_contract;
    (
        catchup_within(
            records_per_second,
            contract.get(Resource::MediaRecordsPerSecond),
        ),
        catchup_within(
            bits_per_second,
            contract.get(Resource::EncodedBitsPerSecond),
        ),
    )
}

/// One rate's catch-up ceiling: never above what the session reserves, never below the timeline.
fn catchup_within(timeline: u64, reserved: u64) -> u64 {
    timeline
        .saturating_mul(TIMELINE_CATCHUP)
        .min(reserved.max(timeline))
        .max(1)
}

/// The longest a single record waits for the timeline rate before the caller gets control back.
const PACING_SLICE: Duration = Duration::from_millis(50);

/// Paces media that will be presented at the rate its own timeline plays.
///
/// The declared ceiling says what a presenter must *admit*. It is not a rate to deliver at: a
/// timed presenter buffers what it needs and paces the rest against its clock, so media handed
/// over faster than it plays only accumulates in whatever queue sits between the producer and the
/// screen. Attached directly that queue is the presenter's own flow window, which pushes back. A
/// nested presenter relays through a bounded queue that drops when it overflows, and every drop
/// costs a recovery episode, so running ahead there is how a producer stalls its own playback.
///
/// The declared headroom is left for the traffic that genuinely has to catch up — the pre-roll a
/// seek must hand over before its target can be shown, which is not admitted through here at all.
pub struct DeliveryPacer {
    bucket: TokenBucket,
    updated: Instant,
}

impl DeliveryPacer {
    pub fn new(records_per_second: u64) -> Self {
        Self {
            // Capacity is `max(rate, charge)`, so a one-record charge asks for one second of burst.
            bucket: TokenBucket::new(records_per_second.max(1), 1),
            updated: Instant::now(),
        }
    }

    /// Block until one more record fits the timeline rate.
    pub fn admit_record(&mut self) {
        loop {
            let now = Instant::now();
            let elapsed = now.saturating_duration_since(self.updated);
            self.updated = now;
            if self.bucket.replenish(elapsed).is_err() {
                return;
            }
            match self.bucket.time_until(1) {
                Ok(None) => {
                    let _ = self.bucket.charge(1);
                    return;
                }
                Ok(Some(wait)) => thread::sleep(wait.min(PACING_SLICE)),
                Err(_) => return,
            }
        }
    }
}

pub fn producer_config(config: &Config) -> ProducerConfig {
    ProducerConfig {
        endpoint_control: config.control_endpoint.clone(),
        endpoint_realtime: config.realtime_endpoint.clone(),
        endpoint_bulk: config.bulk_endpoint.clone(),
        authentication: ProducerAuthentication::RootFromEnvironment,
        producer_name: "vivi".into(),
        producer_version: env!("CARGO_PKG_VERSION").into(),
        target_profile: TERMINAL_SURFACE.into(),
        required_profiles: vec![
            LIVE_MEDIA.into(),
            OBSERVABILITY.into(),
            TERMINAL_SURFACE.into(),
            TIMED_MEDIA.into(),
            CORE_CONTROL.into(),
        ],
        optional_profiles: vec![
            AUDIO_GAIN.into(),
            vivid_protocol::registry::TIMED_MEDIA_SYNC.into(),
        ],
        dry_run: config.dry_run,
        trace_dir: config.trace_dir.clone(),
        ..ProducerConfig::default()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn delayed_clock_reply_cannot_start_a_new_play_or_generation() {
        let first = ClockBinding {
            context: 1,
            surface: 2,
            track: 3,
            generation: ChannelGeneration::ONE,
            epoch: 1,
            hold_serial: None,
        };
        for replacement in [first, ClockBinding { epoch: 2, ..first }] {
            let mut observation = ClockObservation::default();
            let (release, wait) = mpsc::channel();
            assert!(
                !observation
                    .poll(first, || Ok(thread::spawn(move || {
                        wait.recv().unwrap();
                        Err(io::Error::other("retired clock"))
                    })))
                    .unwrap()
            );
            if replacement == first {
                // PAUSE followed by PLAY can reuse the same binding.
                observation.binding = None;
            }
            assert!(
                !observation
                    .poll(replacement, || panic!("second query in flight"))
                    .unwrap()
            );
            release.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut started = 0;
            while !observation
                .poll(replacement, || {
                    started += 1;
                    Ok(thread::spawn(|| Ok(true)))
                })
                .unwrap()
            {
                assert!(Instant::now() < deadline);
                thread::yield_now();
            }
            assert_eq!(started, 1);
        }
    }

    #[test]
    fn timed_delivery_asks_for_catch_up_headroom_within_the_session_contract() {
        // A seek hands over the whole random-access unit before its target can be shown. Declaring
        // only the timeline rate makes a presenter shape that pre-roll to real time, which is a
        // seek as long as the material it covers.
        assert_eq!(catchup_within(30, 4_000), 240);
        // Never past what the session reserves, and never below the timeline the file really has:
        // an under-provisioned contract is the presenter's decision to make at track creation.
        assert_eq!(catchup_within(600, 4_000), 4_000);
        assert_eq!(catchup_within(600, 100), 600);
        assert_eq!(catchup_within(0, 4_000), 1);
        assert_eq!(catchup_within(u64::MAX, u64::MAX), u64::MAX);
    }

    #[test]
    fn presented_media_is_delivered_at_the_rate_its_timeline_plays() {
        // One second of burst is admitted at once, which is what fills a presenter's prebuffer.
        let mut pacer = DeliveryPacer::new(100);
        let burst = Instant::now();
        for _ in 0..100 {
            pacer.admit_record();
        }
        assert!(
            burst.elapsed() < Duration::from_millis(50),
            "the first second of records is the burst, not a wait"
        );
        // Past the burst the rate is the timeline's. Regression: delivering at the declared
        // ceiling instead filled a nested presenter's relay queue until it dropped records, and
        // every drop cost a recovery episode the producer could not see.
        let paced = Instant::now();
        for _ in 0..20 {
            pacer.admit_record();
        }
        assert!(
            paced.elapsed() >= Duration::from_millis(150),
            "twenty records at a hundred per second cannot arrive in {:?}",
            paced.elapsed()
        );
    }

    #[test]
    fn producer_profiles_are_strictly_sorted_and_prerequisite_closed() {
        let config = Config {
            files: vec![PathBuf::from("image.png")],
            zoom: 1.0,
            inline: false,
            control_endpoint: None,
            realtime_endpoint: None,
            bulk_endpoint: None,
            dry_run: true,
            trace_dir: None,
            verbose: false,
            no_wait: false,
            fullscreen: false,
            preview: false,
            mute: false,
        };
        producer_config(&config).validate().unwrap();
    }
}

/// A persistent gateway may be reattached from another host. Its process environment cannot
/// establish output locality; an explicit user override is required to open a local device there.
pub fn local_audio_allowed() -> bool {
    audio_fallback_policy(
        std::env::var("VIVID_AUDIO_FALLBACK").ok().as_deref(),
        std::env::var_os("VIVID_REMOTE").is_some(),
        std::env::var_os("VVMUX_SESSION").is_some(),
    )
}

fn audio_fallback_policy(policy: Option<&str>, remote: bool, gateway: bool) -> bool {
    match policy {
        Some("allow") => true,
        Some(_) => false,
        None => !remote && !gateway,
    }
}

#[cfg(test)]
mod audio_policy_tests {
    use super::*;
    #[test]
    fn fallback_requires_explicit_locality_in_persistent_gateways() {
        assert!(audio_fallback_policy(None, false, false));
        assert!(!audio_fallback_policy(None, true, false));
        assert!(!audio_fallback_policy(None, false, true));
        assert!(!audio_fallback_policy(Some("deny"), false, false));
        assert!(!audio_fallback_policy(Some("typo"), false, false));
        assert!(audio_fallback_policy(Some("allow"), true, true));
    }
}
