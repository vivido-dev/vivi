#[path = "video_retirement.rs"]
mod retirement;
#[cfg(all(test, feature = "native-media-testing"))]
#[path = "video_retirement_tests.rs"]
mod retirement_tests;

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use vivid_protocol::MAX_TRACK_WAIT_TIMEOUT_US;
use vivid_protocol::media::{self, AudioPacket};
use vivid_protocol::messages::{ERROR_TIMEOUT, LaneClass};
use vivid_protocol::revision::ChannelGeneration;
use vivid_protocol::track::{KindConfiguration, TrackConfiguration, TrackMode};
use vivid_sdk::{
    ChannelEvent, CoordinateModel, MILESTONE_OUTPUT_READY, RequestMetadata, SlotBinding,
    SurfaceDefinition, SurfaceDescriptor, SurfaceRole, Track, TrackChannel, TrackWaitCondition,
    VideoConfiguration,
};

use crate::audio_player;
use crate::audio_streamer::audio_track;
use crate::cli::Config;
use crate::client::{DeliveryPacer, VividClient, catchup_delivery_rates};
use crate::ffmpeg::{AudioDemuxer, EncodedMediaPacket, VideoDemuxer, VideoInfo};
use crate::playback_ui::{Command, PaneInput, PlaybackTimeline, PlaybackUi};
use crate::terminal_geometry::{
    Pane, TerminalGeometry, cells_for_pixels, place_full_window_surface, place_surface,
    reserve_rows, resize_placed_surface, set_node_visible, update_full_window_surface,
};

const FIT_MARGIN_COLS: u16 = 4;
const FIT_MARGIN_ROWS: u16 = 2;
const AUDIO_PREBUFFER_US: u64 = 100_000;
/// Reorder depth declared for every relayed video track.
///
/// It is a ceiling rather than a measurement, which is what makes it the right bound on how far a
/// paused seek may feed past its target: no conforming decoder can owe more than this many access
/// units before it releases the picture the seek asked for.
const MAXIMUM_REORDER_DEPTH: u8 = 16;
/// How often a paused seek rechecks for the channel credit its next pre-roll record needs.
const PAUSED_PRE_ROLL_POLL: Duration = Duration::from_millis(2);
/// How long a paused seek keeps waiting for that credit past its target before calling the
/// presenter's silence the end of the pre-roll rather than ordinary relay pacing.
const AUDIO_START_TIMEOUT: Duration = Duration::from_secs(5);
// All video PLAY paths use the same ceiling as the declared track. This leaves
// room for six queued 24 fps pictures beyond the current picture, including
// the 100 ms linked-audio startup interval.
const MAXIMUM_LATENCY_US: u64 = 250_000;
const PLAYBACK_START_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a seek's pre-roll may still be in flight before its silence means end of file.
const SEEK_OUTPUT_GRACE: Duration = Duration::from_secs(2);
const PLAYBACK_COMPLETION_GRACE: Duration = Duration::from_secs(30);
const SLOW_RECOVERY: Duration = Duration::from_secs(10);
// Media §13 NEED_KEYFRAME reason codes.
const DECODER_RESET: u64 = 2;
const RELAY_PACKET_LOSS: u64 = 5;
const SLOT_VIDEO: u64 = 1;
const SLOT_AUDIO: u64 = 2;

#[derive(Clone, Copy, Debug, Default)]
struct AudioProgressState {
    buffered_us: u64,
    last_submitted_end_pts_us: Option<i64>,
    finished: bool,
    failed: bool,
}

#[derive(Default)]
struct AudioProgress {
    state: Mutex<AudioProgressState>,
    changed: Condvar,
}

impl AudioProgress {
    fn observe(&self, pts_us: i64, duration_us: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.buffered_us = state.buffered_us.saturating_add(duration_us);
        if pts_us != i64::MIN {
            let end_pts_us = pts_us.saturating_add(i64::try_from(duration_us).unwrap_or(i64::MAX));
            state.last_submitted_end_pts_us = Some(
                state
                    .last_submitted_end_pts_us
                    .map_or(end_pts_us, |current| current.max(end_pts_us)),
            );
        }
        self.changed.notify_all();
    }

    fn finish(&self, failed: bool) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.finished = true;
        state.failed = failed;
        self.changed.notify_all();
    }

    fn snapshot(&self) -> AudioProgressState {
        *self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Latest media PTS linked audio must reach before resuming after video recovery.
///
/// The video and audio demuxers intentionally run on independent threads. A replacement decoder
/// can skip undecodable video interframes in memory, but without this handoff the audio worker
/// still submits every sample covering that skipped interval. Its normal rate limiter then turns
/// a multi-second GOP into a multi-second blank surface while the outer presenter waits to
/// activate both tracks. Coalescing to the greatest requested PTS keeps repeated recovery
/// requests monotonic and lets the audio demuxer discard that interval locally instead.
#[derive(Default)]
struct AudioRecoveryTarget {
    pts_us: Mutex<Option<i64>>,
}

impl AudioRecoveryTarget {
    fn request(&self, pts_us: i64) {
        if pts_us == i64::MIN {
            return;
        }
        let mut target = self
            .pts_us
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *target = Some(target.map_or(pts_us, |current| current.max(pts_us)));
    }

    fn take(&self) -> Option<i64> {
        self.pts_us
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}

fn merge_recovery_target(target: &mut Option<i64>, requested: Option<i64>) {
    if let Some(requested) = requested {
        *target = Some(target.map_or(requested, |current| current.max(requested)));
    }
}

fn audio_packet_reaches_recovery_target(target: &mut Option<i64>, pts_us: i64) -> bool {
    match *target {
        Some(target_pts) if pts_us == i64::MIN || pts_us < target_pts => false,
        Some(_) => {
            *target = None;
            true
        }
        None => true,
    }
}

struct AudioOutcome {
    channel: Arc<TrackChannel>,
    packet_id: u64,
    error: Option<io::Error>,
}

struct PresenterAudio {
    track: Track,
    channel: Arc<TrackChannel>,
    packet_ids: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    pause: Arc<AudioPause>,
    progress: Arc<AudioProgress>,
    /// The rate this track's timeline plays at, which is the rate it is delivered at.
    records_per_second: u64,
    worker: AudioWorker,
}

struct AudioWorker {
    thread: Option<thread::JoinHandle<AudioOutcome>>,
    stop: Arc<AtomicBool>,
    pause: Arc<AudioPause>,
    channel: Arc<TrackChannel>,
}
impl AudioWorker {
    fn join(mut self) -> thread::Result<AudioOutcome> {
        self.thread
            .take()
            .expect("audio worker owned until join")
            .join()
    }
}
impl std::ops::Deref for AudioWorker {
    type Target = thread::JoinHandle<AudioOutcome>;
    fn deref(&self) -> &Self::Target {
        self.thread.as_ref().expect("audio worker owned until join")
    }
}
impl Drop for AudioWorker {
    fn drop(&mut self) {
        if let Some(worker) = self.thread.take() {
            self.pause.stop(&self.stop);
            let _ = self.channel.close();
            let _ = worker.join();
        }
    }
}

#[derive(Clone, Copy)]
struct PresenterAudioControl<'a> {
    track: &'a Track,
    producer_pause: Option<&'a AudioPause>,
}

impl<'a> PresenterAudioControl<'a> {
    fn running(audio: &'a PresenterAudio) -> Self {
        Self {
            track: &audio.track,
            producer_pause: Some(&audio.pause),
        }
    }

    fn drained(track: &'a Track) -> Self {
        Self {
            track,
            producer_pause: None,
        }
    }
}

struct DrainedPresenterAudio {
    track: Track,
    packet_ids: Arc<AtomicU64>,
    // EOS is a queued media record, not a receipt from the presenter. Keep the reverse reader
    // and socket alive until playback drains (or this generation is retired by a seek).
    // Dropping it here can reset an SSH-forwarded connection before the final packets arrive.
    _channel: Arc<TrackChannel>,
}

impl DrainedPresenterAudio {
    fn finish(
        track: Track,
        packet_ids: Arc<AtomicU64>,
        channel: Arc<TrackChannel>,
    ) -> io::Result<Self> {
        channel.eos()?;
        Ok(Self {
            track,
            packet_ids,
            _channel: channel,
        })
    }
}

/// A linked audio generation that has been advanced and fully quiesced, but is deliberately not
/// open yet. A seek advances both linked generations before either replacement worker can submit
/// media, so an intermediate bridge projection can never contain disposable replacement audio.
struct AdvancedPresenterAudio {
    track: Track,
    packet_ids: Arc<AtomicU64>,
    records_per_second: u64,
}

struct AudioStreamState<'a> {
    packet_ids: &'a AtomicU64,
    stop: &'a Arc<AtomicBool>,
    pause: &'a AudioPause,
    progress: &'a AudioProgress,
    recovery: &'a AudioRecoveryTarget,
}

#[derive(Default)]
struct AudioPause {
    paused: Mutex<bool>,
    changed: Condvar,
}

impl AudioPause {
    fn pause(&self) {
        *self
            .paused
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
    }

    fn resume(&self) {
        *self
            .paused
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = false;
        self.changed.notify_all();
    }

    fn stop(&self, stop: &AtomicBool) {
        let _paused = self
            .paused
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        stop.store(true, Ordering::Release);
        self.changed.notify_all();
    }

    fn wait_until_resumed(&self, stop: &AtomicBool) {
        let paused = self
            .paused
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _paused = self
            .changed
            .wait_while(paused, |paused| *paused && !stop.load(Ordering::Acquire))
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VideoRecovery {
    minimum_epoch: u32,
    reason: u64,
    presentation_pts_us: Option<i64>,
    hold_serial: Option<u64>,
}

#[derive(Debug)]
enum VideoSendFailure {
    Recover(VideoRecovery),
    Fatal(io::Error),
}

/// Prefer a presenter recovery instruction over the local error it deliberately caused.
///
/// `NEED_KEYFRAME` makes the SDK reject further interframes. The reverse-channel event and the
/// writer result arrive on different threads, so the error may win the race into this loop even
/// though recovery is already queued.
fn classify_video_send_failure(
    error: io::Error,
    recovery: Option<VideoRecovery>,
) -> VideoSendFailure {
    recovery.map_or(VideoSendFailure::Fatal(error), VideoSendFailure::Recover)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StreamingRecoveryPlan {
    resume_pts_us: i64,
    rebase_playback: bool,
}

#[derive(Clone, Copy)]
struct VideoReplay {
    rebase_playback: bool,
    start_pts_us: i64,
    decoder_reset: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum DecoderReplay {
    SendKey,
    Wait,
    RetryGroup,
}

/// One bounded lookahead and one optional jump per recovery operation. The demuxer belongs to
/// this worker, so lookahead never disturbs the exact-target attempt or retains compressed data.
struct RecoveryAttempt {
    target_pts: i64,
    elapsed: Duration,
    sampled_at: Instant,
    last_decoder_replay: Option<(i64, Duration)>,
    skipped: bool,
    next_rap: std::sync::mpsc::Receiver<io::Result<Option<i64>>>,
    stop: Arc<AtomicBool>,
}

impl RecoveryAttempt {
    fn new(path: &Path, target: i64) -> io::Result<Self> {
        let (send, next_rap) = std::sync::mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = stop.clone();
        let path = path.to_owned();
        thread::Builder::new()
            .name("vivi-recovery-lookahead".into())
            .spawn(move || {
                let result = (|| {
                    let mut demuxer = VideoDemuxer::open(&path)?;
                    demuxer.set_cancel(cancelled.clone());
                    demuxer.skip_audio();
                    demuxer.seek_to_us(target)?;
                    while !cancelled.load(Ordering::Relaxed) {
                        let Some(packet) = demuxer.next_media_packet()? else {
                            break;
                        };
                        if let EncodedMediaPacket::Video(packet) = packet
                            && packet.key
                            && packet.pts_us > target
                        {
                            return Ok(Some(packet.pts_us));
                        }
                    }
                    Ok(None)
                })();
                let _ = send.send(result);
            })?;
        Ok(Self {
            target_pts: target,
            elapsed: Duration::ZERO,
            sampled_at: Instant::now(),
            last_decoder_replay: None,
            skipped: false,
            next_rap,
            stop,
        })
    }

    // Allow one immediate exact replay. If the decoder rejects the same group again,
    // keep the coordinator responsive while the existing forward-jump policy runs.
    fn decoder_replay(&mut self, key_pts: i64) -> DecoderReplay {
        if let Some((last_key, last_time)) = self.last_decoder_replay
            && last_key == key_pts
        {
            if self.elapsed - last_time < SLOW_RECOVERY {
                return DecoderReplay::Wait;
            }
            self.last_decoder_replay = Some((key_pts, self.elapsed));
            return DecoderReplay::RetryGroup;
        }
        self.last_decoder_replay = Some((key_pts, self.elapsed));
        DecoderReplay::SendKey
    }

    fn poll(&mut self, visible_unpaused: bool) -> io::Result<Option<i64>> {
        let now = Instant::now();
        if visible_unpaused {
            self.elapsed += now.duration_since(self.sampled_at);
        }
        self.sampled_at = now;
        if !visible_unpaused || self.skipped || self.elapsed < SLOW_RECOVERY {
            return Ok(None);
        }
        match self.next_rap.try_recv() {
            Ok(result) => {
                self.skipped = true;
                // Lookahead is an optional recovery policy. Failure to find/read a later RAP
                // must not tear down an otherwise healthy exact-target decoder transaction.
                let next = result.unwrap_or(None);
                if let Some(target) = next {
                    self.target_pts = target;
                }
                Ok(next)
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.skipped = true;
                Ok(None)
            }
        }
    }
}

impl Drop for RecoveryAttempt {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Whether a seek's published target is still the picture the presenter owes the user.
fn seek_target_outstanding(play_start_override: Option<i64>, last_pts: Option<i64>) -> bool {
    play_start_override.is_some_and(|target| last_pts.is_none_or(|delivered| delivered < target))
}

fn streaming_recovery_plan(
    current_packet_pts_us: i64,
    started: bool,
    seek_target_outstanding: bool,
) -> StreamingRecoveryPlan {
    StreamingRecoveryPlan {
        resume_pts_us: current_packet_pts_us,
        // A seek's target stays authoritative until its pre-roll has reached it. Rebasing the
        // clock onto the random-access unit this recovery restarts from would move the picture the
        // user asked for to wherever the decoder happened to need a key unit - which, over a
        // nested presenter that rebuilds its decoder for the seek, is every seek.
        rebase_playback: started && !seek_target_outstanding,
    }
}

enum AudioWaitEvent {
    Recovery(VideoRecovery),
    Quit,
    Seek(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecoveryControl {
    Pause,
    Advance,
    Flush,
    Open,
}

fn recovery_control_order(started: bool) -> impl Iterator<Item = RecoveryControl> {
    [
        started.then_some(RecoveryControl::Pause),
        Some(RecoveryControl::Advance),
        Some(RecoveryControl::Flush),
        Some(RecoveryControl::Open),
    ]
    .into_iter()
    .flatten()
}

/// Fold one relative seek into the target already queued by the current input batch.
///
/// Applying every key against the same displayed position loses all but one key, while returning
/// on the first key turns a burst into a sequence of complete video/audio generation rebuilds.
/// Accumulating here preserves the user's key order and lets the caller perform one coherent seek.
fn accumulate_seek_by(target: &mut Option<u64>, current_us: u64, delta_us: i64) {
    let base = target.unwrap_or(current_us);
    *target = Some(if delta_us < 0 {
        base.saturating_sub(delta_us.unsigned_abs())
    } else {
        base.saturating_add(delta_us as u64)
    });
}

fn clamp_video_seek(target: u64, origin_us: i64, last_pts_us: Option<i64>) -> u64 {
    // Duration includes the last picture's display interval; no picture starts at duration itself.
    let last = last_pts_us.map(|pts| u64::try_from(pts.saturating_sub(origin_us)).unwrap_or(0));
    target.min(last.unwrap_or(u64::MAX))
}

fn seek_request_metadata() -> io::Result<RequestMetadata> {
    let mut causation_id = [0_u8; vivid_protocol::messages::CAUSATION_ID_BYTES];
    getrandom::fill(&mut causation_id).map_err(io::Error::other)?;
    Ok(RequestMetadata {
        causation_id: Some(causation_id),
        ..RequestMetadata::default()
    })
}

/// Where a video is placed: at the cursor, full window, or in a file manager's preview pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layout {
    Inline,
    FullWindow,
    Pane(Pane),
}

impl Layout {
    /// The terminal geometry media is sized against, before fit margins.
    pub(crate) fn fit_geometry(self, terminal: TerminalGeometry) -> TerminalGeometry {
        match self {
            Self::Inline => terminal,
            Self::FullWindow => media_geometry(terminal, true),
            Self::Pane(pane) => pane.fit_geometry(terminal, FIT_MARGIN_COLS, FIT_MARGIN_ROWS),
        }
    }

    /// The grid cell where media of `columns` x `rows` cells starts.
    pub(crate) fn origin(self, fit: TerminalGeometry, columns: u32, rows: u32) -> (u32, u32) {
        match self {
            Self::Pane(pane) => pane.origin(columns),
            Self::Inline | Self::FullWindow => centered_origin(fit, columns, rows),
        }
    }
}

#[derive(Default)]
enum LocalVideoAudio {
    #[default]
    Disabled,
    Playing(audio_player::AudioPlayback),
    Ended,
    Failed,
}

impl LocalVideoAudio {
    fn open(
        client: &VividClient,
        path: &Path,
        origin_us: Option<i64>,
        gain: vivid_sdk::AudioGain,
    ) -> Self {
        match audio_player::prepare_video(path, origin_us) {
            Ok(output) => {
                output.set_gain(gain);
                Self::Playing(output)
            }
            Err(error) => {
                client.verbose(format_args!(
                    "audio disabled for {} after local output preparation failed: {error}",
                    path.display()
                ));
                Self::Failed
            }
        }
    }

    fn output(&self) -> Option<&audio_player::AudioPlayback> {
        match self {
            Self::Playing(output) => Some(output),
            _ => None,
        }
    }

    fn unavailable(&self) -> bool {
        matches!(self, Self::Disabled | Self::Failed)
    }

    fn stop(&mut self) {
        if matches!(self, Self::Playing(_)) {
            *self = Self::Ended;
        }
    }

    fn reopen(
        &mut self,
        client: &VividClient,
        path: &Path,
        target_pts: i64,
        gain: vivid_sdk::AudioGain,
    ) {
        // Only a route selected for local playback can retry beyond a bad audio packet.
        if !matches!(self, Self::Disabled) && crate::client::local_audio_allowed() {
            *self = Self::open(client, path, Some(target_pts), gain);
        }
    }

    fn reap_finished(&mut self, client: &VividClient) {
        if let Self::Playing(output) = self
            && output.is_finished()
        {
            match output.wait() {
                Ok(()) => *self = Self::Ended,
                Err(error) => self.fail(client, error),
            }
        }
    }

    fn start(&mut self, client: &VividClient) {
        if let Self::Playing(output) = self
            && let Err(error) = output.start()
        {
            self.fail(client, error);
        }
    }

    fn fail(&mut self, client: &VividClient, error: io::Error) {
        *self = Self::Failed;
        client.verbose(format_args!("local audio playback failed: {error}"));
    }
}

pub fn play(
    config: &Config,
    client: &mut VividClient,
    path: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    play_in(config, client, path, None)
}

/// Plays one video, in `pane` when a file manager previews it.
///
/// A pane takes its commands from the [`PaneInput`] and draws nothing in the terminal. Its video
/// plays with sound unless `--mute` was given.
///
/// # Errors
///
/// Returns demuxing, presenter, and audio-output failures.
pub fn play_in(
    config: &Config,
    client: &mut VividClient,
    path: &Path,
    pane: Option<(&PaneInput, Pane)>,
) -> Result<(), Box<dyn std::error::Error>> {
    crate::client::require_timed_sync(client)?;
    let mut info = VideoDemuxer::inspect(path)?;
    if pane.is_some() && config.mute {
        // Muted previews skip both presenter audio and local-device fallback.
        info.has_audio = false;
        info.audio = None;
    }
    let ui = match pane {
        Some((input, _)) => Some(PlaybackUi::pane(input, info.duration_us)),
        None => PlaybackUi::enter(
            config,
            path,
            info.duration_us,
            info.has_audio && client.supports(vivid_protocol::registry::AUDIO_GAIN),
            false,
            Some(client.cancel_handle()),
        )?,
    };
    let layout = match pane {
        Some((_, pane)) => Layout::Pane(pane),
        None if ui.is_some() || config.fullscreen => Layout::FullWindow,
        None => Layout::Inline,
    };
    if info.colorimetry_inferred {
        client.verbose(format_args!(
            "video {}: inferred colorimetry as primaries={}, transfer={}, matrix={}, range={}",
            path.display(),
            info.color_primaries,
            info.transfer,
            info.matrix,
            info.range
        ));
    }
    let geometry = TerminalGeometry::settled_presenter(client);
    let layout_geometry = layout.fit_geometry(geometry);
    let (mut columns, mut rows) = display_size(
        info.width,
        info.height,
        info.sar_num,
        info.sar_den,
        config.zoom,
        layout_geometry,
    );
    let surface_id = client.allocate_id()?;
    let node_id = client.allocate_id()?;
    let context_id = client.info().root_context_id;
    let surface = client.create_surface(
        video_surface(context_id, surface_id, path, info.width, info.height),
        &RequestMetadata::default(),
    )?;
    let (mut column, mut row) = layout.origin(layout_geometry, columns, rows);
    let mut placed_node = if layout == Layout::Inline {
        place_surface(client, &surface, node_id, columns, rows)?
    } else {
        place_full_window_surface(client, &surface, node_id, column, row, columns, rows)?
    };
    if let Some((input, _)) = pane
        && !input.visible()
    {
        // A loop pass that starts while the pane is covered starts hidden too.
        set_node_visible(client, &mut placed_node, false)?;
    }
    if !config.is_dry_run() && ui.is_none() {
        reserve_rows(rows)?;
    }

    let video_configuration = video_track(client, &surface, &info)?;
    let catchup_records = video_configuration.maximum_records_per_second;
    let mut video_probe = video_configuration.clone();
    video_probe.track_id = 0;
    if !client.probe_track(&video_probe)?.supported {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "presenter rejected the video track configuration",
        )
        .into());
    }
    let mut video_track = client.create_track(video_configuration, &RequestMetadata::default())?;
    let mut video_channel = Arc::new(client.open_track_channel(&video_track)?);

    let local_audio_allowed = crate::client::local_audio_allowed();
    let audio_recovery = Arc::new(AudioRecoveryTarget::default());
    let mut volume_percent = 100_u32;
    let mut muted = false;
    let mut presenter_audio = create_presenter_audio(
        client,
        &surface,
        path,
        info.audio.as_ref(),
        audio_recovery.clone(),
        None,
    )?;
    let mut retained_audio = presenter_audio
        .as_ref()
        .map(retirement::AudioIdentity::capture);
    let mut local_audio = if info.has_audio
        && presenter_audio.is_none()
        && !config.no_wait
        && !config.is_dry_run()
        && local_audio_allowed
    {
        LocalVideoAudio::open(client, path, info.first_pts_us, vivid_sdk::AudioGain::UNITY)
    } else {
        LocalVideoAudio::Disabled
    };
    if info.has_audio && presenter_audio.is_none() && !local_audio_allowed {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "presenter audio unavailable and local audio fallback is disabled",
        )
        .into());
    }

    let mut demuxer = VideoDemuxer::open(path)?;
    demuxer.skip_audio();
    let mut packet_id = 0_u64;
    let mut epoch = 1_u32;
    let mut awaiting_keyframe = true;
    let mut started = false;
    let mut first_pts = None;
    let mut last_pts = None;
    let mut pending_replay = None;
    let mut recovery_delivery_target = None;
    let mut recovery_attempt: Option<RecoveryAttempt> = None;
    let mut recovery_seek: Option<i64> = None;
    let mut resume_seek: Option<i64> = None;
    let mut hold_serial = 0;
    let mut resume_serial = 0;
    let mut seek_target_primed = false;
    let mut group_primed = false;
    // Only suppress recovery belonging to this replacement. A later hide/show
    // can arrive before we observe the previous hold being cleared.
    let mut replacing = None;
    let timeline_origin_us = info.first_pts_us.unwrap_or(0);
    let mut timeline = PlaybackTimeline::new(0);
    let mut play_start_override = None;
    let mut paused_seek: Option<PausedSeekPreRoll> = None;
    let mut pending_seek_metadata = None;
    let mut readiness = ReadinessPoll::default();
    let mut video_delivery = DeliveryPacer::new(info.maximum_records_per_second);
    let mut video_catchup = DeliveryPacer::new(catchup_records);
    let mut consecutive_send_failures = 0_u32;
    let mut media_sender = crate::media_sender::MediaSender::new()?;
    'playback: loop {
        let result = (|| -> Result<retirement::Step, Box<dyn std::error::Error>> {
            if resume_seek.is_none()
                && (pending_seek_metadata.is_none() || retirement::pending(&video_track, replacing))
                && retirement::needs_restart(client, &video_track, replacing)
            {
                return Err(
                    io::Error::new(io::ErrorKind::Interrupted, "native group retirement").into(),
                );
            }
            if video_track
                .playback_hold()
                .is_some_and(|hold| !hold.recovery_required)
            {
                replacing = None;
            }

            let continuing_attempt = recovery_seek.is_some();
            if let Some(target_pts) = recovery_seek.take().or_else(|| resume_seek.take()) {
                let from = recovery_delivery_target.unwrap_or(target_pts);
                let (next_audio, activation) = seek_video_generation(
                    client,
                    SeekTransition {
                        path,
                        gain: effective_audio_gain(volume_percent, muted),
                        was_paused: timeline.is_paused(),
                        resume_ui: None,
                        surface: &surface,
                        video: &mut video_track,
                        channel: &mut video_channel,
                        demuxer: &mut demuxer,
                        epoch: &mut epoch,
                        target_pts,
                        metadata: pending_seek_metadata.take(),
                        audio: SeekAudio::Running(presenter_audio.take()),
                        recovery: audio_recovery.clone(),
                        retained: &mut retained_audio,
                        local_audio: &mut local_audio,
                    },
                )?;
                presenter_audio = next_audio;
                (seek_target_primed, group_primed, started) =
                    activation.apply(&mut timeline, ui.as_ref());
                if group_primed {
                    replacing = video_track.playback_hold().map(|hold| hold.serial);
                }

                awaiting_keyframe = true;
                first_pts = None;
                last_pts = None;
                play_start_override = Some(target_pts);
                paused_seek = timeline
                    .is_paused()
                    .then(|| PausedSeekPreRoll::new(target_pts));
                recovery_delivery_target = Some(target_pts);
                pending_replay = None;
                if !continuing_attempt {
                    recovery_attempt = Some(RecoveryAttempt::new(path, target_pts)?);
                }
                timeline.hold(
                    true,
                    Some(target_pts.saturating_sub(timeline_origin_us).max(0) as u64),
                );
                if let Some(ui) = ui.as_ref() {
                    ui.set_message(if continuing_attempt && target_pts > from {
                        format!(
                            "Slow recovery: skipped {:.2}s",
                            target_pts.saturating_sub(from) as f64 / 1_000_000.0
                        )
                    } else {
                        "Buffering at held position".into()
                    });
                    ui.redraw()?;
                }
            }
            let packets_before_generation = packet_id;
            let mut deferred_key = None;
            loop {
                let mut packet = match deferred_key.take() {
                    Some(packet) => packet,
                    None => match demuxer.next_media_packet()? {
                        Some(EncodedMediaPacket::Video(packet)) => packet,
                        Some(_) => continue,
                        None => break,
                    },
                };
                local_audio.reap_finished(client);
                if let Some(geometry) = take_target_geometry(client, video_track.id())? {
                    let layout_geometry = layout.fit_geometry(geometry);
                    let size = display_size(
                        info.width,
                        info.height,
                        info.sar_num,
                        info.sar_den,
                        config.zoom,
                        layout_geometry,
                    );
                    if size != (columns, rows) {
                        if layout != Layout::Inline {
                            (column, row) = layout.origin(layout_geometry, size.0, size.1);
                            update_full_window_surface(
                                client,
                                &mut placed_node,
                                column,
                                row,
                                size.0,
                                size.1,
                            )?;
                        } else {
                            resize_placed_surface(client, &mut placed_node, size.0, size.1)?;
                        }
                        (columns, rows) = size;
                    }
                }
                if let Some(ui) = ui.as_ref() {
                    ui.set_audio_unavailable(
                        info.has_audio && presenter_audio.is_none() && local_audio.unavailable(),
                    );
                    let mut seek_target = None;
                    loop {
                        // Paused input can stay in this loop until Resume or a new seek.
                        if timeline.is_paused()
                            && let Some(attempt) = &mut recovery_attempt
                        {
                            attempt.poll(false)?;
                        }
                        if let Some(hold) = video_track.playback_hold()
                            && hold.serial > hold_serial
                            && hold.serial > resume_serial
                            && replacing.is_none_or(|serial| hold.serial > serial)
                            && !hold.held
                            && hold.recovery_required
                        {
                            hold_serial = hold.serial;
                            resume_serial = hold.serial;
                            resume_seek = Some(timeline.recovery_pts(
                                timeline_origin_us,
                                hold.position.map(|pos| pos.pts_us),
                            ));
                            break;
                        }
                        let current_us = timeline.current_us();
                        ui.set_position_us(current_us.min(info.duration_us.unwrap_or(u64::MAX)));
                        while let Some(command) = ui.try_command() {
                            match command {
                                Command::SetVisible(visible) => {
                                    set_node_visible(client, &mut placed_node, visible)?
                                }
                                Command::Quit => {
                                    let _ = video_channel.close();
                                    cancel_presenter_audio(client, &mut presenter_audio);
                                    cleanup_full_window(
                                        client,
                                        &surface,
                                        &video_track,
                                        placed_node.node_id,
                                    );
                                    return Ok(retirement::Step::Quit);
                                }
                                Command::TogglePause => {
                                    toggle_video_pause(
                                        client,
                                        &video_track,
                                        presenter_audio
                                            .as_ref()
                                            .map(PresenterAudioControl::running),
                                        &mut local_audio,
                                        VideoPauseState {
                                            timeline: &mut timeline,
                                            paused_seek: Some(&mut paused_seek),
                                        },
                                        timeline_origin_us,
                                        started,
                                    )?;
                                    ui.set_paused(timeline.is_paused());
                                    ui.set_message(if timeline.is_paused() {
                                        "Paused"
                                    } else {
                                        "Resumed"
                                    });
                                    ui.redraw()?;
                                }
                                Command::Resize(grid) => {
                                    let geometry = TerminalGeometry::for_resize(client, grid);
                                    let layout_geometry = media_geometry(geometry, true);
                                    let size = display_size(
                                        info.width,
                                        info.height,
                                        info.sar_num,
                                        info.sar_den,
                                        config.zoom,
                                        layout_geometry,
                                    );
                                    (column, row) =
                                        centered_origin(layout_geometry, size.0, size.1);
                                    update_full_window_surface(
                                        client,
                                        &mut placed_node,
                                        column,
                                        row,
                                        size.0,
                                        size.1,
                                    )?;
                                    (columns, rows) = size;
                                    ui.redraw()?;
                                }
                                Command::VolumeBy(delta) => {
                                    let next = (volume_percent as i32 + delta).clamp(0, 200) as u32;
                                    if let Some(audio) = presenter_audio.as_ref()
                                        && client.supports(vivid_protocol::registry::AUDIO_GAIN)
                                    {
                                        client.set_audio_gain(
                                            &audio.track,
                                            effective_audio_gain(next, muted),
                                        )?;
                                        volume_percent = next;
                                        ui.set_volume_percent(Some(next));
                                        ui.set_message(format!("Volume {next}%"));
                                    } else if let Some(audio) = local_audio.output() {
                                        audio.set_volume_percent(if muted { 0 } else { next });
                                        volume_percent = next;
                                        ui.set_volume_percent(Some(next));
                                        ui.set_message(format!("Volume {next}%"));
                                    } else {
                                        ui.set_volume_percent(None);
                                        ui.set_message("Volume unavailable");
                                    }
                                    ui.redraw()?;
                                }
                                Command::ToggleMute => {
                                    toggle_mute(
                                        client,
                                        presenter_audio.as_ref().map(|audio| &audio.track),
                                        local_audio.output(),
                                        volume_percent,
                                        &mut muted,
                                        ui,
                                    )?;
                                }
                                Command::SeekBy(delta) => {
                                    accumulate_seek_by(&mut seek_target, current_us, delta);
                                    break;
                                }
                                Command::SeekTo(target) => {
                                    seek_target = Some(target);
                                    break;
                                }
                            }
                        }
                        let credit = paused_seek.is_some()
                            && video_channel.media_credit_available(
                                media::video_body_len(
                                    u32::try_from(packet.data.len()).unwrap_or(u32::MAX),
                                )
                                .unwrap_or(u32::MAX),
                            );
                        if let Some(pre_roll) = paused_seek.as_mut()
                            && seek_target.is_none()
                            && pre_roll.observation_due(Instant::now())
                            && !(group_primed && pre_roll.feeding_reference_input())
                        {
                            let status = client.query_track(&video_track)?;
                            pre_roll.last_query = Some(Instant::now());
                            pre_roll.observed = status.channel_generation
                                == video_track.channel_generation()
                                && status.media_epoch == epoch
                                && status.last_presentation_id != 0
                                && pre_roll.accepted_picture(
                                    status.milestones,
                                    status.last_presented_pts_us,
                                );
                            if !pre_roll.observed
                                && pre_roll.started_at.elapsed() >= PLAYBACK_START_TIMEOUT
                            {
                                ui.set_message("Seek timed out waiting for the displayed frame; resume or seek again");
                                paused_seek = None;
                            }
                        }
                        let pre_roll_step = paused_seek.as_mut().map(|seek| seek.step(credit));
                        if pre_roll_step == Some(PreRollStep::Done) {
                            paused_seek = None;
                        }
                        if seek_target.is_some()
                            || !timeline.is_paused()
                            || !started
                            || pre_roll_step == Some(PreRollStep::Deliver)
                        {
                            break;
                        }
                        thread::sleep(if paused_seek.is_some() {
                            PAUSED_PRE_ROLL_POLL
                        } else {
                            Duration::from_millis(50)
                        });
                    }
                    if let Some(target) = seek_target {
                        let target = clamp_video_seek(target, timeline_origin_us, info.last_pts_us);
                        let target_pts = timeline_origin_us
                            .saturating_add(i64::try_from(target).unwrap_or(i64::MAX));
                        let (next_audio, activation) = seek_video_generation(
                            client,
                            SeekTransition {
                                path,
                                gain: effective_audio_gain(volume_percent, muted),
                                was_paused: timeline.is_paused(),
                                resume_ui: Some(ui),
                                surface: &surface,
                                video: &mut video_track,
                                channel: &mut video_channel,
                                demuxer: &mut demuxer,
                                epoch: &mut epoch,
                                target_pts,
                                metadata: pending_seek_metadata.take(),
                                audio: SeekAudio::Running(presenter_audio.take()),
                                recovery: audio_recovery.clone(),
                                retained: &mut retained_audio,
                                local_audio: &mut local_audio,
                            },
                        )?;
                        presenter_audio = next_audio;
                        (seek_target_primed, group_primed, started) =
                            activation.apply(&mut timeline, Some(ui));
                        if group_primed {
                            replacing = video_track.playback_hold().map(|hold| hold.serial);
                        }

                        awaiting_keyframe = true;
                        pending_replay = None;
                        recovery_delivery_target = Some(target_pts);
                        recovery_attempt = None;
                        first_pts = None;
                        last_pts = None;
                        play_start_override = Some(target_pts);
                        paused_seek = timeline
                            .is_paused()
                            .then(|| PausedSeekPreRoll::new(target_pts));
                        timeline.user_seek(target);
                        ui.set_position_us(target);
                        ui.set_message(format!("Seek {}", target / 1_000_000));
                        ui.redraw()?;
                        continue;
                    }
                }
                if resume_seek.is_some() {
                    return Ok(retirement::Step::Next);
                }
                if let Some(recovery) =
                    take_video_recovery(&video_channel, &mut resume_serial, replacing)?
                {
                    if recovery.hold_serial.is_some() {
                        let target =
                            timeline.recovery_pts(timeline_origin_us, recovery.presentation_pts_us);
                        resume_seek = Some(target);
                        return Ok(retirement::Step::Next);
                    }
                    let recovery_plan = streaming_recovery_plan(
                        recovery.presentation_pts_us.unwrap_or(packet.pts_us),
                        started,
                        paused_seek.is_some()
                            || seek_target_outstanding(play_start_override, last_pts),
                    );
                    apply_video_recovery(
                        client,
                        &video_track,
                        &mut video_channel,
                        recovery,
                        &mut epoch,
                        started,
                    )?;
                    // A NEED_KEYFRAME can arrive after this packet was read. Waiting for the next
                    // keyframe in file order can strand playback at EOF (and can freeze for a whole
                    // GOP anywhere else). Rewind from the current packet so FFmpeg supplies the
                    // preceding random-access unit immediately. This is especially important for a
                    // vvmux handoff: switching tabs also requests recovery, which used to appear to
                    // "fix" the stalled seek by taking the EOF recovery path below.
                    demuxer.seek_to_us(recovery_plan.resume_pts_us)?;
                    awaiting_keyframe = true;
                    pending_replay = Some(VideoReplay {
                        rebase_playback: recovery_plan.rebase_playback,
                        start_pts_us: recovery_plan.resume_pts_us,
                        decoder_reset: recovery.reason == DECODER_RESET,
                    });
                    return Ok(retirement::Step::Next);
                }
                if packet.data.is_empty() || (awaiting_keyframe && !packet.key) {
                    continue;
                }
                if awaiting_keyframe {
                    awaiting_keyframe = false;
                }
                if let Some(replay) = pending_replay.take()
                    && (replay.rebase_playback || replay.decoder_reset)
                {
                    // A replacement decoder starts at this random-access unit, while linked audio keeps
                    // its original timestamp domain. Fast-forward that audio worker to the same point and
                    // publish the new authoritative clock before the keyframe, so a nested presenter does
                    // not wait in real time for skipped audio or hold the frame forever behind PLAY(0).
                    let start_pts_us = replay.start_pts_us;
                    if recovery_attempt.is_none() {
                        let target = if replay.rebase_playback {
                            start_pts_us
                        } else {
                            play_start_override.unwrap_or(start_pts_us)
                        };
                        recovery_attempt = Some(RecoveryAttempt::new(path, target)?);
                    }
                    if replay.decoder_reset
                        && let Some(attempt) = recovery_attempt.as_mut()
                    {
                        let visible_unpaused = !timeline.is_paused()
                            && video_track.playback_hold().is_none_or(|hold| !hold.held);
                        if let Some(target) = attempt.poll(visible_unpaused)? {
                            recovery_seek = Some(target);
                            return Ok(retirement::Step::Next);
                        }
                        match attempt.decoder_replay(packet.pts_us) {
                            DecoderReplay::SendKey => {}
                            DecoderReplay::Wait => {
                                pending_replay = Some(replay);
                                deferred_key = Some(packet);
                                thread::sleep(READINESS_POLL);
                                continue;
                            }
                            DecoderReplay::RetryGroup => {
                                demuxer.discard_seekable_input_buffer();
                                recovery_seek = Some(attempt.target_pts);
                                return Ok(retirement::Step::Next);
                            }
                        }
                    }
                    if replay.rebase_playback {
                        recovery_delivery_target = Some(start_pts_us);
                        audio_recovery.request(start_pts_us);
                        crate::client::play(
                            client,
                            &video_track,
                            start_pts_us,
                            u64::from(presenter_audio.is_some()),
                            MAXIMUM_LATENCY_US,
                        )?;
                    }
                }
                packet_id = packet_id
                    .checked_add(1)
                    .ok_or_else(|| io::Error::other("video packet ID space exhausted"))?;
                let first_pts_before_send = first_pts;
                first_pts.get_or_insert(packet.pts_us);
                let delivery_kind = if recovery_delivery_target.is_some() {
                    VideoDeliveryKind::CatchUp
                } else {
                    video_delivery_kind(
                        recovery_delivery_target.or(play_start_override),
                        started,
                        packet.pts_us,
                        seek_target_primed,
                    )
                };
                match delivery_kind {
                    VideoDeliveryKind::Timeline => video_delivery.admit_record(),
                    _ => video_catchup.admit_record(),
                }
                media_sender.video(
                    video_channel.clone(),
                    epoch,
                    packet_id,
                    &mut packet,
                    delivery_kind == VideoDeliveryKind::ObserveStart
                        && play_start_override.is_none(),
                )?;
                let send_started = Instant::now();
                let mut waiting_shown = false;
                let send_result = match media_sender.wait(|| {
                if retirement::pending(&video_track, replacing) {
                    retirement::fence(client, &video_track, &video_channel, &mut pending_seek_metadata)?;
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "native group retirement"));
                }
                if let Some(hold) = video_track.playback_hold()
                    && hold.serial > hold_serial {
                        hold_serial = hold.serial;
                        let position = hold.position.map(|position| position.pts_us.saturating_sub(timeline_origin_us).max(0) as u64);
                        timeline.hold(hold.held || hold.recovery_required, position);
                        if !hold.held && !hold.recovery_required { timeline.started(); }
                        if let Some(audio) = local_audio.output() { audio.pause(); }
                        if let Some(ui) = ui.as_ref() {
                            ui.set_message(if hold.held { "Held — pane not visible" } else { "Buffering" });
                            ui.set_position_us(timeline.current_us());
                            ui.redraw()?;
                        }
                        if !hold.held && hold.recovery_required && hold.serial > resume_serial && replacing.is_none_or(|serial| hold.serial > serial) {
                            resume_serial = hold.serial;
                            resume_seek = Some(timeline.recovery_pts(timeline_origin_us, hold.position.map(|pos|pos.pts_us)));
                            let metadata = seek_request_metadata()?;
                            client.advance_channel(&video_track,
                                vivid_protocol::registry::channel_advance_reason::TIMELINE_DISCONTINUITY, &metadata)?;
                            pending_seek_metadata = Some(metadata);
                            return Err(io::Error::new(io::ErrorKind::Interrupted, "presentation resumed"));
                        }
                }
                if !waiting_shown && send_started.elapsed() >= Duration::from_secs(3) {
                    waiting_shown = true;
                    if let Some(ui) = ui.as_ref() { ui.set_message("Waiting for presenter"); ui.redraw()?; }
                }
                let feeding_paused_group = group_primed && paused_seek.is_some_and(|seek| !seek.stalled());
                let playback_poll = if feeding_paused_group
                    || (started && timeline.is_paused())
                {
                    None
                } else {
                    readiness.playback_due(started, recovery_delivery_target.is_some())
                };
                if playback_poll == Some(PlaybackPoll::ClockStarted) {
                    let clock_started = client.poll_clock_started(&video_track, epoch)?;
                    readiness.received();
                    if clock_started {
                        recovery_delivery_target = None;
                        recovery_attempt = None;
                        timeline.hold(false, None);
                        timeline.started();
                        local_audio.start(client);
                    }
                }
                if let Some(attempt) = recovery_attempt.as_mut()
                    && let Some(target) = attempt.poll(!timeline.is_paused()
                        && video_track.playback_hold().is_none_or(|hold| !hold.held))? {
                    let metadata = seek_request_metadata()?;
                    client.advance_channel(&video_track,
                        vivid_protocol::registry::channel_advance_reason::TIMELINE_DISCONTINUITY, &metadata)?;
                    pending_seek_metadata = Some(metadata);
                    recovery_seek = Some(target);
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "coordinated recovery skip"));
                }
                if let Some(ui) = ui.as_ref() {
                    while let Some(command) = ui.try_command() {
                        match command {
                            Command::SetVisible(visible) => set_node_visible(client, &mut placed_node, visible)?,
                            command @ (Command::Quit | Command::SeekBy(_) | Command::SeekTo(_)) => {
                                if !matches!(command, Command::Quit) {
                                    let metadata = seek_request_metadata()?;
                                    client.advance_channel(&video_track,
                                        vivid_protocol::registry::channel_advance_reason::TIMELINE_DISCONTINUITY,
                                        &metadata)?;
                                    pending_seek_metadata = Some(metadata);
                                }
                                ui.defer_command(command);
                                return Err(io::Error::new(
                                    io::ErrorKind::Interrupted,
                                    "playback transition requested",
                                ));
                            }
                            Command::TogglePause => {
                                toggle_video_pause(
                                    client,
                                    &video_track,
                                    presenter_audio.as_ref().map(PresenterAudioControl::running),
                                    &mut local_audio,
                                    VideoPauseState {
                                        timeline: &mut timeline,
                                        paused_seek: Some(&mut paused_seek),
                                    },
                                    timeline_origin_us,
                                    started,
                                )?;
                                ui.set_paused(timeline.is_paused());
                                ui.set_message(if timeline.is_paused() {
                                    "Paused"
                                } else {
                                    "Resumed"
                                });
                                ui.redraw()?;
                            }
                            Command::Resize(grid) => {
                                let geometry = TerminalGeometry::for_resize(client, grid);
                                let layout_geometry = media_geometry(geometry, true);
                                let size = display_size(
                                    info.width,
                                    info.height,
                                    info.sar_num,
                                    info.sar_den,
                                    config.zoom,
                                    layout_geometry,
                                );
                                (column, row) = centered_origin(layout_geometry, size.0, size.1);
                                update_full_window_surface(
                                    client,
                                    &mut placed_node,
                                    column,
                                    row,
                                    size.0,
                                    size.1,
                                )?;
                                (columns, rows) = size;
                                ui.redraw()?;
                            }
                            Command::VolumeBy(delta) => {
                                let next = (volume_percent as i32 + delta).clamp(0, 200) as u32;
                                if let Some(audio) = presenter_audio.as_ref()
                                    && client.supports(vivid_protocol::registry::AUDIO_GAIN)
                                {
                                    client.set_audio_gain(
                                        &audio.track,
                                        effective_audio_gain(next, muted),
                                    )?;
                                    volume_percent = next;
                                    ui.set_volume_percent(Some(next));
                                    ui.set_message(format!("Volume {next}%"));
                                } else if let Some(audio) = local_audio.output() {
                                    audio.set_volume_percent(if muted { 0 } else { next });
                                    volume_percent = next;
                                    ui.set_volume_percent(Some(next));
                                    ui.set_message(format!("Volume {next}%"));
                                } else {
                                    ui.set_volume_percent(None);
                                    ui.set_message("Volume unavailable");
                                }
                                ui.redraw()?;
                            }
                            Command::ToggleMute => {
                                toggle_mute(
                                    client,
                                    presenter_audio.as_ref().map(|audio| &audio.track),
                                    local_audio.output(),
                                    volume_percent,
                                    &mut muted,
                                    ui,
                                )?;
                            }
                        }
                    }
                }
                if playback_poll == Some(PlaybackPoll::OutputReady)
                    && readiness.output_ready(client, &video_track, presenter_audio.as_ref())?
                {
                    start_video_playback(
                        config,
                        client,
                        &surface,
                        &video_track,
                        &mut presenter_audio,
                        play_start_override.unwrap_or_else(|| first_pts.unwrap_or(packet.pts_us)),
                        group_primed && timeline.is_paused(),
                    )?;
                    started = true;
                    recovery_delivery_target = Some(play_start_override.unwrap_or_else(|| first_pts.unwrap_or(timeline_origin_us)));
                    timeline.hold(true, None);
                    if timeline.is_paused() {
                        pause_video_outputs(
                            client,
                            &video_track,
                            presenter_audio.as_ref().map(PresenterAudioControl::running),
                            local_audio.output(),
                        )?;
                    } else {
                        timeline.started();
                    }
                }
                Ok(timeline.is_paused())
            }) {
                Ok(result) => result,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => return Ok(retirement::Step::Next),
                Err(error) => return Err(error.into()),
            };
                if let Err(error) = send_result {
                    if error.kind() == io::ErrorKind::Interrupted {
                        return Ok(retirement::Step::Next);
                    }
                    // A reverse-channel NEED_KEYFRAME can arrive after the pre-send event poll and
                    // before the background writer validates this packet. The SDK then correctly
                    // rejects an interframe because the generation needs recovery. Consume that
                    // instruction before classifying the InvalidInput error: it is a recoverable
                    // decoder transition, not malformed media.
                    let error = match classify_video_send_failure(
                        error,
                        take_video_recovery(&video_channel, &mut resume_serial, replacing)?,
                    ) {
                        VideoSendFailure::Recover(recovery) => {
                            if recovery.hold_serial.is_some() {
                                let target = timeline
                                    .recovery_pts(timeline_origin_us, recovery.presentation_pts_us);
                                resume_seek = Some(target);
                                return Ok(retirement::Step::Next);
                            }
                            let recovery_plan = streaming_recovery_plan(
                                recovery.presentation_pts_us.unwrap_or(packet.pts_us),
                                started,
                                paused_seek.is_some()
                                    || seek_target_outstanding(play_start_override, last_pts),
                            );
                            apply_video_recovery(
                                client,
                                &video_track,
                                &mut video_channel,
                                recovery,
                                &mut epoch,
                                started,
                            )?;
                            demuxer.seek_to_us(recovery_plan.resume_pts_us)?;
                            awaiting_keyframe = true;
                            pending_replay = Some(VideoReplay {
                                rebase_playback: recovery_plan.rebase_playback,
                                start_pts_us: recovery_plan.resume_pts_us,
                                decoder_reset: recovery.reason == DECODER_RESET,
                            });
                            consecutive_send_failures = 0;
                            return Ok(retirement::Step::Next);
                        }
                        VideoSendFailure::Fatal(error) => error,
                    };
                    consecutive_send_failures += 1;
                    if consecutive_send_failures > 3 {
                        return Err(io::Error::other(format!(
                            "video transport failed repeatedly: {error}"
                        ))
                        .into());
                    }
                    if first_pts_before_send.is_none() && !started {
                        first_pts = None;
                    }
                    if matches!(
                        error.kind(),
                        io::ErrorKind::InvalidInput
                            | io::ErrorKind::InvalidData
                            | io::ErrorKind::PermissionDenied
                            | io::ErrorKind::Unsupported
                    ) {
                        return Err(error.into());
                    }
                    client.verbose(format_args!(
                        "video track {} channel failed: {error}; advancing generation",
                        video_track.id()
                    ));
                    client.query_track(&video_track)?;
                    epoch = epoch
                        .checked_add(1)
                        .ok_or_else(|| io::Error::other("video epoch exhausted"))?;
                    replace_video_channel(
                        client,
                        &video_track,
                        &mut video_channel,
                        epoch,
                        started,
                        vivid_protocol::registry::channel_advance_reason::RECOVERY,
                        &RequestMetadata::default(),
                    )?;
                    let recovery_plan = streaming_recovery_plan(
                        packet.pts_us,
                        started,
                        paused_seek.is_some()
                            || seek_target_outstanding(play_start_override, last_pts),
                    );
                    demuxer.seek_to_us(recovery_plan.resume_pts_us)?;
                    awaiting_keyframe = true;
                    pending_replay = Some(VideoReplay {
                        rebase_playback: started,
                        start_pts_us: recovery_plan.resume_pts_us,
                        decoder_reset: false,
                    });
                    return Ok(retirement::Step::Next);
                }
                consecutive_send_failures = 0;
                last_pts = Some(packet.pts_us);
                if let Some(seek) = &mut paused_seek {
                    seek.accept_input(packet.pts_us, packet.dts_us);
                }

                if started
                    && presenter_audio
                        .as_ref()
                        .is_some_and(|audio| audio.progress.snapshot().failed)
                {
                    if retirement::needs_restart(client, &video_track, replacing) {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "native audio retirement",
                        )
                        .into());
                    }
                    clear_audio_slot(client, &surface)?;
                    cancel_presenter_audio(client, &mut presenter_audio);
                }

                let feeding_paused_group =
                    group_primed && paused_seek.is_some_and(|seek| !seek.stalled());
                if !started
                    && !feeding_paused_group
                    && readiness.due()
                    && readiness.output_ready(client, &video_track, presenter_audio.as_ref())?
                {
                    start_video_playback(
                        config,
                        client,
                        &surface,
                        &video_track,
                        &mut presenter_audio,
                        play_start_override.unwrap_or_else(|| first_pts.unwrap_or(packet.pts_us)),
                        group_primed && timeline.is_paused(),
                    )?;
                    started = true;
                    recovery_delivery_target = Some(
                        play_start_override
                            .unwrap_or_else(|| first_pts.unwrap_or(timeline_origin_us)),
                    );
                    timeline.hold(true, None);
                    if timeline.is_paused() {
                        pause_video_outputs(
                            client,
                            &video_track,
                            presenter_audio.as_ref().map(PresenterAudioControl::running),
                            local_audio.output(),
                        )?;
                    } else {
                        timeline.started();
                    }
                }
            }
            if packet_id == 0 {
                return Err(
                    io::Error::new(io::ErrorKind::UnexpectedEof, "video has no keyframes").into(),
                );
            }
            if packet_id == packets_before_generation && play_start_override.is_some() {
                cancel_presenter_audio(client, &mut presenter_audio);
                return Ok(retirement::Step::End);
            }
            // Flush delayed decoder pictures as soon as video input ends. Linked audio may remain
            // paused indefinitely; waiting for its worker before video EOS strands a final B-frame.
            video_channel.eos()?;
            if !started
                && play_start_override.is_some()
                && !video_output_ready(client, &video_track, SEEK_OUTPUT_GRACE)?
            {
                // The seek landed past the last decodable picture: the presenter discards every
                // output before the exact target, so the remaining packets decode to nothing it can
                // show and no priming frame is ever coming. That is the end of the file, not a start
                // to wait thirty seconds for behind a surface the FLUSH already cleared.
                cancel_presenter_audio(client, &mut presenter_audio);
                return Ok(retirement::Step::End);
            }
            // EOS has already flushed the last picture. Stay on this generation while linked
            // output becomes ready; re-entering the demux loop would see an empty seek.
            let mut priming_started = Instant::now();
            let mut recovery_at_eof = None;
            while !started && !video_start_ready(client, &video_track, presenter_audio.as_ref())? {
                if retirement::needs_restart(client, &video_track, replacing) {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "native group retirement",
                    )
                    .into());
                }
                recovery_at_eof =
                    take_video_recovery(&video_channel, &mut resume_serial, replacing)?;
                if recovery_at_eof.is_some() {
                    break;
                }
                if let Some(ui) = ui.as_ref() {
                    let mut seek_target = None;
                    while let Some(command) = ui.try_command() {
                        match command {
                            Command::Quit => {
                                cancel_presenter_audio(client, &mut presenter_audio);
                                return Ok(retirement::Step::Quit);
                            }
                            Command::SetVisible(visible) => {
                                set_node_visible(client, &mut placed_node, visible)?;
                            }
                            Command::SeekTo(target) => {
                                seek_target = Some(target);
                                break;
                            }
                            Command::SeekBy(delta) => {
                                accumulate_seek_by(&mut seek_target, timeline.current_us(), delta);
                                break;
                            }
                            Command::TogglePause => {
                                if timeline.is_paused() {
                                    timeline.unpause_before_start();
                                } else {
                                    timeline.pause();
                                }
                                ui.set_paused(timeline.is_paused());
                            }
                            _ => {}
                        }
                    }
                    if let Some(target) = seek_target {
                        let target = clamp_video_seek(target, timeline_origin_us, info.last_pts_us);
                        timeline.user_seek(target);
                        resume_seek = Some(
                            timeline_origin_us
                                .saturating_add(i64::try_from(target).unwrap_or(i64::MAX)),
                        );
                        return Ok(retirement::Step::Next);
                    }
                    ui.set_message("Buffering");
                    ui.redraw()?;
                }
                if video_track.playback_hold().is_some_and(|hold| hold.held) {
                    priming_started = Instant::now();
                } else if priming_started.elapsed() >= PLAYBACK_START_TIMEOUT {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "linked playback did not become ready at EOF",
                    )
                    .into());
                }
                thread::sleep(READINESS_POLL);
            }
            if !started && recovery_at_eof.is_none() {
                start_video_playback(
                    config,
                    client,
                    &surface,
                    &video_track,
                    &mut presenter_audio,
                    play_start_override.unwrap_or_else(|| first_pts.unwrap_or(0)),
                    group_primed && timeline.is_paused(),
                )?;
                started = true;
                recovery_delivery_target = Some(
                    play_start_override.unwrap_or_else(|| first_pts.unwrap_or(timeline_origin_us)),
                );
                timeline.hold(true, None);
                if timeline.is_paused() {
                    pause_video_outputs(
                        client,
                        &video_track,
                        presenter_audio.as_ref().map(PresenterAudioControl::running),
                        local_audio.output(),
                    )?;
                } else {
                    timeline.started();
                }
            }

            let audio_wait_event = if let Some(recovery) = recovery_at_eof {
                Some(AudioWaitEvent::Recovery(recovery))
            } else if let Some(audio) = presenter_audio.as_ref() {
                let audio_track = audio.track.clone();
                wait_for_worker_or_event(&audio.worker, || {
                    if let Some(hold) = video_track.playback_hold()
                        && hold.held
                    {
                        timeline.hold(
                            true,
                            hold.position.map(|position| {
                                position.pts_us.saturating_sub(timeline_origin_us).max(0) as u64
                            }),
                        );
                    }
                    if let Some(recovery) =
                        take_video_recovery(&video_channel, &mut resume_serial, replacing)?
                    {
                        return Ok(Some(AudioWaitEvent::Recovery(recovery)));
                    }
                    let Some(ui) = ui.as_ref() else {
                        return Ok(None);
                    };
                    let current_us = timeline.current_us();
                    ui.set_position_us(current_us.min(info.duration_us.unwrap_or(u64::MAX)));
                    let mut seek_target = None;
                    while let Some(command) = ui.try_command() {
                        match command {
                            Command::SetVisible(visible) => {
                                set_node_visible(client, &mut placed_node, visible)?
                            }
                            Command::Quit => return Ok(Some(AudioWaitEvent::Quit)),
                            Command::TogglePause => {
                                toggle_video_pause(
                                    client,
                                    &video_track,
                                    Some(PresenterAudioControl {
                                        track: &audio_track,
                                        producer_pause: Some(&audio.pause),
                                    }),
                                    &mut local_audio,
                                    VideoPauseState {
                                        timeline: &mut timeline,
                                        paused_seek: Some(&mut paused_seek),
                                    },
                                    timeline_origin_us,
                                    started,
                                )?;
                                ui.set_paused(timeline.is_paused());
                                ui.set_message(if timeline.is_paused() {
                                    "Paused"
                                } else {
                                    "Resumed"
                                });
                                ui.redraw()?;
                            }
                            Command::SeekBy(delta) => {
                                accumulate_seek_by(&mut seek_target, current_us, delta);
                            }
                            Command::SeekTo(target) => {
                                seek_target = Some(target);
                            }
                            Command::Resize(grid) => {
                                let geometry = TerminalGeometry::for_resize(client, grid);
                                let layout_geometry = media_geometry(geometry, true);
                                let size = display_size(
                                    info.width,
                                    info.height,
                                    info.sar_num,
                                    info.sar_den,
                                    config.zoom,
                                    layout_geometry,
                                );
                                (column, row) = centered_origin(layout_geometry, size.0, size.1);
                                update_full_window_surface(
                                    client,
                                    &mut placed_node,
                                    column,
                                    row,
                                    size.0,
                                    size.1,
                                )?;
                                (columns, rows) = size;
                                ui.redraw()?;
                            }
                            Command::VolumeBy(delta) => {
                                let next = (volume_percent as i32 + delta).clamp(0, 200) as u32;
                                if client.supports(vivid_protocol::registry::AUDIO_GAIN) {
                                    client.set_audio_gain(
                                        &audio_track,
                                        effective_audio_gain(next, muted),
                                    )?;
                                    volume_percent = next;
                                    ui.set_volume_percent(Some(next));
                                    ui.set_message(format!("Volume {next}%"));
                                } else {
                                    ui.set_volume_percent(None);
                                    ui.set_message("Volume unavailable");
                                }
                                ui.redraw()?;
                            }
                            Command::ToggleMute => {
                                toggle_mute(
                                    client,
                                    Some(&audio_track),
                                    None,
                                    volume_percent,
                                    &mut muted,
                                    ui,
                                )?;
                            }
                        }
                    }
                    Ok(seek_target.map(AudioWaitEvent::Seek))
                })?
            } else {
                take_video_recovery(&video_channel, &mut resume_serial, replacing)?
                    .map(AudioWaitEvent::Recovery)
            };
            match audio_wait_event {
                Some(AudioWaitEvent::Recovery(recovery)) => {
                    if recovery.hold_serial.is_some() {
                        let target =
                            timeline.recovery_pts(timeline_origin_us, recovery.presentation_pts_us);
                        resume_seek = Some(target);
                        return Ok(retirement::Step::Next);
                    }
                    // The video demuxer can reach EOF while linked audio is still flow-controlled. A
                    // tab projection change may then require a replacement decoder keyframe. Never
                    // join the audio worker while that request is pending: the linked audio path is
                    // intentionally gated until the keyframe arrives, so joining here would deadlock
                    // both tracks and the playback UI. Seek to the last audio boundary already
                    // accepted by the presenter and use the preceding random-access unit as pre-roll.
                    let resume_pts_us = recovery
                        .presentation_pts_us
                        .or_else(|| {
                            presenter_audio.as_ref().and_then(|audio| {
                                audio.progress.snapshot().last_submitted_end_pts_us
                            })
                        })
                        .or(first_pts)
                        .unwrap_or(timeline_origin_us);
                    apply_video_recovery(
                        client,
                        &video_track,
                        &mut video_channel,
                        recovery,
                        &mut epoch,
                        started,
                    )?;
                    demuxer.seek_to_us(resume_pts_us)?;
                    awaiting_keyframe = true;
                    pending_replay = Some(VideoReplay {
                        rebase_playback: started,
                        start_pts_us: resume_pts_us,
                        decoder_reset: recovery.reason == DECODER_RESET,
                    });
                    return Ok(retirement::Step::Next);
                }
                Some(AudioWaitEvent::Quit) => {
                    let _ = video_channel.close();
                    cancel_presenter_audio(client, &mut presenter_audio);
                    cleanup_full_window(client, &surface, &video_track, placed_node.node_id);
                    return Ok(retirement::Step::Quit);
                }
                Some(AudioWaitEvent::Seek(target)) => {
                    let target = clamp_video_seek(target, timeline_origin_us, info.last_pts_us);
                    let target_pts = timeline_origin_us
                        .saturating_add(i64::try_from(target).unwrap_or(i64::MAX));
                    let (next_audio, activation) = seek_video_generation(
                        client,
                        SeekTransition {
                            path,
                            gain: effective_audio_gain(volume_percent, muted),
                            was_paused: timeline.is_paused(),
                            resume_ui: ui.as_ref(),
                            surface: &surface,
                            video: &mut video_track,
                            channel: &mut video_channel,
                            demuxer: &mut demuxer,
                            epoch: &mut epoch,
                            target_pts,
                            metadata: pending_seek_metadata.take(),
                            audio: SeekAudio::Running(presenter_audio.take()),
                            recovery: audio_recovery.clone(),
                            retained: &mut retained_audio,
                            local_audio: &mut local_audio,
                        },
                    )?;
                    presenter_audio = next_audio;
                    (seek_target_primed, group_primed, started) =
                        activation.apply(&mut timeline, ui.as_ref());
                    if group_primed {
                        replacing = video_track.playback_hold().map(|hold| hold.serial);
                    }

                    awaiting_keyframe = true;
                    pending_replay = None;
                    recovery_delivery_target = Some(target_pts);
                    recovery_attempt = None;
                    first_pts = None;
                    last_pts = None;
                    play_start_override = Some(target_pts);
                    paused_seek = timeline
                        .is_paused()
                        .then(|| PausedSeekPreRoll::new(target_pts));
                    timeline.user_seek(target);
                    if let Some(ui) = ui.as_ref() {
                        ui.set_position_us(target);
                        ui.set_message(format!("Seek {}", target / 1_000_000));
                        ui.redraw()?;
                    }
                    return Ok(retirement::Step::Next);
                }
                None => {}
            }

            if retirement::needs_restart(client, &video_track, replacing) {
                return Err(
                    io::Error::new(io::ErrorKind::Interrupted, "native group retirement").into(),
                );
            }
            let mut audio_to_drain = None;
            let mut presenter_audio_failed = false;
            if let Some(audio) = presenter_audio.take() {
                match audio.worker.join() {
                    Ok(outcome) if outcome.error.is_none() => {
                        audio_to_drain = Some(DrainedPresenterAudio::finish(
                            audio.track,
                            audio.packet_ids,
                            outcome.channel,
                        )?);
                        client.verbose(format_args!(
                            "audio track completed after {} packets",
                            outcome.packet_id
                        ));
                    }
                    Ok(outcome) => {
                        presenter_audio_failed = true;
                        client.verbose(format_args!(
                            "audio track stopped after {} packets: {}",
                            outcome.packet_id,
                            outcome.error.map_or_else(
                                || "channel stopped".into(),
                                |error| error.to_string()
                            )
                        ));
                    }
                    Err(_) => {
                        presenter_audio_failed = true;
                        client.verbose(format_args!("audio track worker panicked"));
                    }
                }
            }
            if presenter_audio_failed && let Err(error) = clear_audio_slot(client, &surface) {
                client.verbose(format_args!("could not clear failed audio slot: {error}"));
            }
            if ui.is_none()
                && let Some(audio) = audio_to_drain.as_ref()
                && let Err(error) = client.drain(&audio.track)
            {
                client.verbose(format_args!("presenter audio drain failed: {error}"));
            }
            if config.no_wait {
                return Ok(retirement::Step::End);
            }
            let media_span = last_pts
                .zip(first_pts)
                .map_or(0, |(last, first)| last.saturating_sub(first).max(0) as u64);
            let timeout =
                Duration::from_micros(media_span).saturating_add(PLAYBACK_COMPLETION_GRACE);
            let outcome = wait_for_playback_end(
                client,
                &video_track,
                audio_to_drain.as_ref().map(|audio| &audio.track),
                ui.as_ref(),
                &mut volume_percent,
                &mut muted,
                &mut timeline,
                &mut local_audio,
                timeline_origin_us,
                info.duration_us,
                &info,
                config.zoom,
                &mut placed_node,
                &mut column,
                &mut row,
                &mut columns,
                &mut rows,
                timeout,
                &mut replacing,
            )?;
            match outcome {
                WaitOutcome::Ended => {
                    if let Some(audio) = audio_to_drain.as_ref()
                        && ui.is_some()
                        && let Err(error) = client.drain(&audio.track)
                    {
                        client.verbose(format_args!("presenter audio drain failed: {error}"));
                    }
                    Ok(retirement::Step::End)
                }
                WaitOutcome::Quit => Ok(retirement::Step::End),
                WaitOutcome::Seek(target) => {
                    let target = clamp_video_seek(target, timeline_origin_us, info.last_pts_us);
                    let target_pts = timeline_origin_us
                        .saturating_add(i64::try_from(target).unwrap_or(i64::MAX));
                    let (next_audio, activation) = seek_video_generation(
                        client,
                        SeekTransition {
                            path,
                            gain: effective_audio_gain(volume_percent, muted),
                            was_paused: timeline.is_paused(),
                            resume_ui: ui.as_ref(),
                            surface: &surface,
                            video: &mut video_track,
                            channel: &mut video_channel,
                            demuxer: &mut demuxer,
                            epoch: &mut epoch,
                            target_pts,
                            metadata: pending_seek_metadata.take(),
                            audio: SeekAudio::Drained(
                                audio_to_drain.take(),
                                info.audio
                                    .as_ref()
                                    .map_or(1, |audio| audio.maximum_records_per_second),
                            ),
                            recovery: audio_recovery.clone(),
                            retained: &mut retained_audio,
                            local_audio: &mut local_audio,
                        },
                    )?;
                    presenter_audio = next_audio;
                    (seek_target_primed, group_primed, started) =
                        activation.apply(&mut timeline, ui.as_ref());
                    if group_primed {
                        replacing = video_track.playback_hold().map(|hold| hold.serial);
                    }

                    awaiting_keyframe = true;
                    pending_replay = None;
                    recovery_delivery_target = Some(target_pts);
                    recovery_attempt = None;
                    first_pts = None;
                    last_pts = None;
                    play_start_override = Some(target_pts);
                    paused_seek = timeline
                        .is_paused()
                        .then(|| PausedSeekPreRoll::new(target_pts));
                    timeline.user_seek(target);
                    if let Some(ui) = ui.as_ref() {
                        ui.set_position_us(target);
                        ui.set_message(format!("Seek {}", target / 1_000_000));
                        ui.redraw()?;
                    }
                    Ok(retirement::Step::Next)
                }
            }
        })();
        match result {
            Ok(retirement::Step::Next) => continue 'playback,
            Ok(retirement::Step::End) => break 'playback,
            Ok(retirement::Step::Quit) => return Ok(()),
            Err(error) => {
                if !retirement::needs_restart(client, &video_track, replacing) {
                    return Err(error);
                }
                // Retire the still-current video writer before cancelling a flow-blocked send.
                retirement::fence(
                    client,
                    &video_track,
                    &video_channel,
                    &mut pending_seek_metadata,
                )?;
                media_sender.cancel_pending();
                if let Some(audio) = presenter_audio.as_ref() {
                    audio.pause.pause();
                }
                if let Some(audio) = local_audio.output() {
                    audio.pause();
                }
                let Some(resume) = retirement::wait(
                    client,
                    &video_track,
                    &info,
                    ui.as_ref(),
                    &mut timeline,
                    &mut volume_percent,
                    &mut muted,
                    &mut placed_node,
                    resume_seek.take(),
                )?
                else {
                    cancel_presenter_audio(client, &mut presenter_audio);
                    cleanup_full_window(client, &surface, &video_track, placed_node.node_id);
                    return Ok(());
                };
                if let Some(geometry) = resume.geometry {
                    let fitted = layout.fit_geometry(geometry);
                    let size = display_size(
                        info.width,
                        info.height,
                        info.sar_num,
                        info.sar_den,
                        config.zoom,
                        fitted,
                    );
                    if layout != Layout::Inline {
                        (column, row) = layout.origin(fitted, size.0, size.1);
                        update_full_window_surface(
                            client,
                            &mut placed_node,
                            column,
                            row,
                            size.0,
                            size.1,
                        )?;
                    } else {
                        resize_placed_surface(client, &mut placed_node, size.0, size.1)?;
                    }
                    (columns, rows) = size;
                }
                resume_seek = Some(resume.target);
                replacing = video_track.playback_hold().map(|hold| hold.serial);
            }
        }
    }
    client.verbose(format_args!(
        "video surface {surface_id}, track {}: {packet_id} packets presented at {columns}x{rows} cells",
        video_track.id()
    ));
    if ui.is_some() {
        cleanup_full_window(client, &surface, &video_track, placed_node.node_id);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn wait_for_playback_end(
    client: &mut VividClient,
    track: &Track,
    audio: Option<&Track>,
    ui: Option<&PlaybackUi>,
    volume_percent: &mut u32,
    muted: &mut bool,
    timeline: &mut PlaybackTimeline,
    local_audio: &mut LocalVideoAudio,
    timeline_origin_us: i64,
    duration_us: Option<u64>,
    info: &VideoInfo,
    zoom: f32,
    placed_node: &mut vivid_sdk::SceneNode,
    column: &mut u32,
    row: &mut u32,
    columns: &mut u32,
    rows: &mut u32,
    overall_timeout: Duration,
    replacing: &mut Option<u64>,
) -> io::Result<WaitOutcome> {
    let mut deadline = Instant::now()
        .checked_add(overall_timeout)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "playback wait is too long"))?;
    let mut paused_at = timeline.is_paused().then(Instant::now);
    let mut video_ended = false;
    let mut audio_ended = audio.is_none();
    let mut hold_checked_at = Instant::now();
    let mut clock_poll = ReadinessPoll::default();
    let mut buffering = true;
    let observed_hold_serial = track.playback_hold().map_or(0, |hold| hold.serial);
    loop {
        local_audio.reap_finished(client);
        if retirement::needs_restart(client, track, *replacing) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "native group retirement",
            ));
        }
        if track
            .playback_hold()
            .is_some_and(|hold| !hold.recovery_required)
        {
            *replacing = None;
        }
        let now = Instant::now();
        if buffering || track.playback_hold().is_some_and(|hold| hold.held) {
            deadline = deadline
                .checked_add(now.saturating_duration_since(hold_checked_at))
                .ok_or_else(|| io::Error::other("playback deadline exhausted"))?;
        }
        hold_checked_at = now;
        if clock_poll.due() {
            let status = client.query_track(track)?;
            buffering = status.playback_state.as_ref().is_none_or(|fields| {
                fields
                    .iter()
                    .any(|(key, value)| *key == 3 && value.as_u64() == Some(1))
            });
            if let Some(hold) = status.playback_hold.as_ref()
                && hold.held
            {
                timeline.hold(
                    true,
                    hold.position.map(|position| {
                        position.pts_us.saturating_sub(timeline_origin_us).max(0) as u64
                    }),
                );
                if let Some(audio) = local_audio.output() {
                    audio.pause();
                }
            } else if status.playback_state.as_ref().is_some_and(|fields| {
                fields
                    .iter()
                    .any(|(key, value)| *key == 3 && value.as_u64() == Some(2))
            }) {
                timeline.hold(false, None);
                timeline.started();
                local_audio.start(client);
            }
        }
        if let Some(ui) = ui {
            ui.set_audio_unavailable(
                info.has_audio && audio.is_none() && local_audio.unavailable(),
            );
            let current = timeline.current_us();
            ui.set_position_us(current.min(duration_us.unwrap_or(u64::MAX)));
            let mut seek_target = None;
            while let Some(command) = ui.try_command() {
                match command {
                    Command::SetVisible(visible) => set_node_visible(client, placed_node, visible)?,
                    Command::Quit => return Ok(WaitOutcome::Quit),
                    Command::TogglePause => {
                        toggle_video_pause(
                            client,
                            track,
                            audio.map(PresenterAudioControl::drained),
                            local_audio,
                            VideoPauseState {
                                timeline,
                                paused_seek: None,
                            },
                            timeline_origin_us,
                            true,
                        )?;
                        if timeline.is_paused() {
                            paused_at = Some(Instant::now());
                        } else if let Some(started) = paused_at.take() {
                            deadline =
                                deadline.checked_add(started.elapsed()).ok_or_else(|| {
                                    io::Error::new(
                                        io::ErrorKind::InvalidInput,
                                        "playback wait is too long",
                                    )
                                })?;
                        }
                        ui.set_paused(timeline.is_paused());
                        ui.set_message(if timeline.is_paused() {
                            "Paused"
                        } else {
                            "Resumed"
                        });
                    }
                    Command::VolumeBy(delta) => {
                        let next = (*volume_percent as i32 + delta).clamp(0, 200) as u32;
                        if let Some(audio) = audio
                            && client.supports(vivid_protocol::registry::AUDIO_GAIN)
                        {
                            client.set_audio_gain(audio, effective_audio_gain(next, *muted))?;
                            *volume_percent = next;
                            ui.set_volume_percent(Some(next));
                            ui.set_message(format!("Volume {next}%"));
                        } else {
                            ui.set_volume_percent(None);
                            ui.set_message("Volume unavailable");
                        }
                    }
                    Command::ToggleMute => {
                        toggle_mute(
                            client,
                            audio,
                            local_audio.output(),
                            *volume_percent,
                            muted,
                            ui,
                        )?;
                    }
                    Command::SeekBy(delta) => {
                        accumulate_seek_by(&mut seek_target, current, delta);
                    }
                    Command::SeekTo(target) => {
                        seek_target = Some(target);
                    }
                    Command::Resize(grid) => {
                        let geometry = TerminalGeometry::for_resize(client, grid);
                        let layout_geometry = media_geometry(geometry, true);
                        let size = display_size(
                            info.width,
                            info.height,
                            info.sar_num,
                            info.sar_den,
                            zoom,
                            layout_geometry,
                        );
                        (*column, *row) = centered_origin(layout_geometry, size.0, size.1);
                        update_full_window_surface(
                            client,
                            placed_node,
                            *column,
                            *row,
                            size.0,
                            size.1,
                        )?;
                        (*columns, *rows) = size;
                    }
                }
            }
            if let Some(target) = seek_target {
                return Ok(WaitOutcome::Seek(
                    target.min(duration_us.unwrap_or(u64::MAX)),
                ));
            }
            ui.redraw()?;
        }
        if let Some(hold) = track.playback_hold()
            && !hold.held
            && hold.recovery_required
            && hold.serial > observed_hold_serial
            && replacing.is_none_or(|serial| hold.serial > serial)
        {
            let target = timeline.recovery_pts(
                timeline_origin_us,
                hold.position.map(|position| position.pts_us),
            );
            return Ok(WaitOutcome::Seek(
                target.saturating_sub(timeline_origin_us).max(0) as u64,
            ));
        }
        // Decoder EOS can be reached while its last picture and linked audio are paused.
        // Keep servicing controls; a synchronous DRAIN here would wait forever for resume.
        if timeline.is_paused() {
            thread::sleep(Duration::from_millis(10));
            continue;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for Vivid playback to finish",
            ));
        }
        let request_timeout = remaining
            .min(Duration::from_micros(MAX_TRACK_WAIT_TIMEOUT_US))
            .min(Duration::from_millis(50));
        let request_timeout_us = timeout_us(request_timeout).max(1);
        let pending_track = if !video_ended {
            track
        } else if !audio_ended {
            audio.expect("pending audio has a track")
        } else if local_audio.output().is_some() {
            thread::sleep(Duration::from_millis(10));
            continue;
        } else {
            return Ok(WaitOutcome::Ended);
        };
        match client.wait_track(
            pending_track,
            TrackWaitCondition::PlaybackEnded,
            None,
            request_timeout_us,
        ) {
            Ok(_) if !video_ended => video_ended = true,
            Ok(_) => audio_ended = true,
            Err(error)
                if (presenter_code(&error) == Some(ERROR_TIMEOUT) && Instant::now() < deadline)
                    || presenter_code(&error)
                        == Some(vivid_protocol::messages::ERROR_NOT_VISIBLE) =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitOutcome {
    Ended,
    Seek(u64),
    Quit,
}

fn cleanup_full_window(
    client: &mut VividClient,
    surface: &vivid_sdk::Surface,
    video_track: &Track,
    node_id: u64,
) {
    let context_id = client.info().root_context_id;
    let _ = client.delete_node(context_id, node_id, &RequestMetadata::default());
    let _ = client.destroy_track(video_track, &RequestMetadata::default());
    let _ = client.destroy_surface(surface, &RequestMetadata::default());
}

fn presenter_code(error: &io::Error) -> Option<u64> {
    error
        .get_ref()
        .and_then(|source| source.downcast_ref::<vivid_sdk::PresenterError>())
        .map(|error| error.code)
}

fn clear_audio_slot(client: &mut VividClient, surface: &vivid_sdk::Surface) -> io::Result<()> {
    client
        .activate_tracks(
            surface,
            &[SlotBinding {
                slot: SLOT_AUDIO,
                track_id: 0,
                expected_channel_generation: ChannelGeneration::ZERO,
                required_milestone: 0,
            }],
            &RequestMetadata::default(),
        )
        .map(|_| ())
}

fn create_presenter_audio(
    client: &mut VividClient,
    surface: &vivid_sdk::Surface,
    path: &Path,
    info: Option<&crate::ffmpeg::AudioInfo>,
    recovery: Arc<AudioRecoveryTarget>,
    start_pts_us: Option<i64>,
) -> io::Result<Option<PresenterAudio>> {
    let Some(info) = info else {
        return Ok(None);
    };
    let configuration = audio_track(client, surface, info)?;
    let mut probe = configuration.clone();
    probe.track_id = 0;
    if !client.probe_track(&probe)?.supported {
        return Ok(None);
    }
    let track = match client.create_track(configuration, &RequestMetadata::default()) {
        Ok(track) => track,
        Err(error) => {
            client.verbose(format_args!("presenter audio track unavailable: {error}"));
            return Ok(None);
        }
    };
    let channel = match client.open_track_channel(&track) {
        Ok(channel) => Arc::new(channel),
        Err(error) => {
            client.verbose(format_args!("presenter audio channel unavailable: {error}"));
            client.destroy_track(&track, &RequestMetadata::default())?;
            return Ok(None);
        }
    };
    spawn_presenter_audio(
        track,
        channel,
        Arc::new(AtomicU64::new(0)),
        path,
        recovery,
        start_pts_us,
        1,
        info.maximum_records_per_second,
    )
    .map(Some)
}

#[allow(clippy::too_many_arguments)]
fn spawn_presenter_audio(
    track: Track,
    channel: Arc<TrackChannel>,
    packet_ids: Arc<AtomicU64>,
    path: &Path,
    recovery: Arc<AudioRecoveryTarget>,
    start_pts_us: Option<i64>,
    epoch: u32,
    records_per_second: u64,
) -> io::Result<PresenterAudio> {
    let progress = Arc::new(AudioProgress::default());
    let stop = Arc::new(AtomicBool::new(false));
    let pause = Arc::new(AudioPause::default());
    let worker_progress = progress.clone();
    let worker_channel = channel.clone();
    let worker_packet_ids = packet_ids.clone();
    let worker_stop = stop.clone();
    let worker_pause = pause.clone();
    let path = path.to_path_buf();
    let worker = thread::Builder::new()
        .name("vivi-audio".into())
        .spawn(move || {
            let result = stream_audio(
                &path,
                &worker_channel,
                AudioStreamState {
                    packet_ids: &worker_packet_ids,
                    stop: &worker_stop,
                    pause: &worker_pause,
                    progress: &worker_progress,
                    recovery: &recovery,
                },
                start_pts_us,
                epoch,
                records_per_second,
            );
            worker_progress.finish(result.is_err());
            match result {
                Ok(packet_id) => AudioOutcome {
                    channel: worker_channel,
                    packet_id,
                    error: None,
                },
                Err(error) => AudioOutcome {
                    channel: worker_channel,
                    packet_id: worker_packet_ids.load(Ordering::Relaxed),
                    error: Some(error),
                },
            }
        })?;
    let worker = AudioWorker {
        thread: Some(worker),
        stop: stop.clone(),
        pause: pause.clone(),
        channel: channel.clone(),
    };
    Ok(PresenterAudio {
        track,
        channel,
        packet_ids,
        stop,
        pause,
        progress,
        records_per_second,
        worker,
    })
}

enum SeekAudio {
    Running(Option<PresenterAudio>),
    Drained(Option<DrainedPresenterAudio>, u64),
}
struct SeekTransition<'a> {
    path: &'a Path,
    surface: &'a vivid_sdk::Surface,
    video: &'a mut Track,
    channel: &'a mut Arc<TrackChannel>,
    demuxer: &'a mut VideoDemuxer,
    epoch: &'a mut u32,
    target_pts: i64,
    gain: vivid_sdk::AudioGain,
    was_paused: bool,
    resume_ui: Option<&'a PlaybackUi>,
    audio: SeekAudio,
    retained: &'a mut Option<retirement::AudioIdentity>,
    metadata: Option<RequestMetadata>,
    recovery: Arc<AudioRecoveryTarget>,
    local_audio: &'a mut LocalVideoAudio,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeekActivation {
    Unbound,
    Video,
    LinkedPaused,
    LinkedPlaying,
}

impl SeekActivation {
    fn apply(self, timeline: &mut PlaybackTimeline, ui: Option<&PlaybackUi>) -> (bool, bool, bool) {
        let playing = self == Self::LinkedPlaying;
        if playing {
            timeline.unpause_before_start();
            if let Some(ui) = ui {
                ui.set_paused(false);
            }
        }
        (
            self != Self::Unbound,
            matches!(self, Self::LinkedPaused | Self::LinkedPlaying),
            playing,
        )
    }
}

fn seek_video_generation(
    client: &mut VividClient,
    transition: SeekTransition<'_>,
) -> io::Result<(Option<PresenterAudio>, SeekActivation)> {
    let status = client.query_track(transition.video)?;
    if status
        .playback_hold
        .as_ref()
        .is_some_and(|hold| hold.recovery_required)
    {
        return retirement::replace(client, transition);
    }
    // An exact PAUSED observation on the current binding already fenced the linked clock.
    let paused = transition.was_paused
        && crate::playback_ui::confirmed_paused_pts(transition.video, &status).is_some();
    let SeekTransition {
        path,
        surface,
        video,
        channel,
        demuxer,
        epoch,
        target_pts,
        audio,
        metadata,
        recovery,
        local_audio,
        retained,
        gain,
        was_paused,
        resume_ui,
    } = transition;
    if !paused {
        client.pause(video)?;
    }
    // Stop the old local worker before opening the replacement device.
    local_audio.stop();
    *epoch = epoch
        .checked_add(1)
        .ok_or_else(|| io::Error::other("video epoch exhausted"))?;
    let metadata = match metadata {
        Some(metadata) => metadata,
        None => seek_request_metadata()?,
    };
    let reopening_audio = matches!(
        audio,
        SeekAudio::Running(None) | SeekAudio::Drained(None, _)
    ) && retained.is_some();
    let advanced = match audio {
        SeekAudio::Running(Some(audio)) => {
            clear_audio_slot(client, surface)?;
            advance_presenter_audio_for_seek(client, audio, &metadata)
        }
        SeekAudio::Drained(Some(audio), rate) => {
            clear_audio_slot(client, surface)?;
            advance_drained_presenter_audio_for_seek(client, audio, rate, &metadata)
        }
        _ => retained.as_mut().and_then(|identity| {
            match identity.prepare_seek(client, &metadata, gain) {
                Ok(audio) => Some(audio),
                Err(error) => {
                    client.verbose(format_args!("presenter audio unavailable at seek: {error}"));
                    None
                }
            }
        }),
    };
    advance_video_channel(
        client,
        video,
        channel,
        vivid_protocol::registry::channel_advance_reason::TIMELINE_DISCONTINUITY,
        &metadata,
    )?;
    client.flush(video, *epoch)?;
    let advanced = advanced.and_then(|audio| match client.flush(&audio.track, *epoch) {
        Ok(()) => Some(audio),
        Err(error) => {
            retire_unavailable_seek_audio(client, &audio.track, &error);
            None
        }
    });
    demuxer.seek_to_us(target_pts)?;
    let _ = recovery.take();

    // After both fences, the lanes authenticate independently. Querying the unchanged video
    // slot only reads its binding. Join every handshake before binding or starting either lane.
    let session: &vivid_sdk::Session = client;
    let (video_open, audio_open, surface_status) = thread::scope(|scope| -> io::Result<_> {
        let video_open = scope.spawn(|| session.open_track_channel(video));
        let audio_open = advanced
            .as_ref()
            .map(|audio| scope.spawn(|| session.open_track_channel(&audio.track)));
        let surface_status = session.query_surface(surface);
        let video_open = video_open
            .join()
            .map_err(|_| io::Error::other("video channel handshake panicked"))?;
        let audio_open = audio_open.map(|open| {
            open.join()
                .unwrap_or_else(|_| Err(io::Error::other("audio channel handshake panicked")))
        });
        Ok((video_open, audio_open, surface_status?))
    })?;
    *channel = Arc::new(video_open.or_else(|error| reopen_seek_lane(client, video, error))?);
    let next_audio = advanced.zip(audio_open).and_then(|(audio, opened)| {
        match opened.or_else(|error| reopen_seek_lane(client, &audio.track, error)) {
            Ok(channel) => Some((audio, Arc::new(channel))),
            Err(error) => {
                retire_unavailable_seek_audio(client, &audio.track, &error);
                None
            }
        }
    });
    let target_primed = surface_status
        .active_slots
        .iter()
        .any(|(slot, value)| *slot == SLOT_VIDEO && value.as_u64() == Some(video.id()));
    let activation = if target_primed {
        // A fresh audio decoder creates its output on the first packet. The
        // ordinary output-ready path binds it atomically with the primed video.
        if let Some((audio, _)) = &next_audio
            && !reopening_audio
        {
            let resumed = prime_linked_seek(
                client,
                surface,
                video,
                Some(&audio.track),
                target_pts,
                if was_paused { resume_ui } else { None },
            )?;
            if resumed {
                SeekActivation::LinkedPlaying
            } else {
                SeekActivation::LinkedPaused
            }
        } else {
            prime_video_seek(client, video, target_pts)?;
            SeekActivation::Video
        }
    } else {
        SeekActivation::Unbound
    };
    let audio = next_audio
        .map(|(audio, channel)| {
            spawn_presenter_audio(
                audio.track,
                channel,
                audio.packet_ids,
                path,
                recovery,
                Some(target_pts),
                *epoch,
                audio.records_per_second,
            )
        })
        .transpose()?;
    local_audio.reopen(client, path, target_pts, gain);
    Ok((audio, activation))
}

fn reopen_seek_lane(
    session: &mut vivid_sdk::Session,
    track: &Track,
    error: io::Error,
) -> io::Result<TrackChannel> {
    if !matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionRefused
    ) || presenter_code(&error).is_some()
        || crate::ffmpeg::native_io_cancelled()
    {
        return Err(error);
    }
    // The presenter may already have accepted the lost connection. Fence just
    // this lane before its one retry. The seek already flushed the media epoch.
    session.advance_channel(
        track,
        vivid_protocol::registry::channel_advance_reason::RECOVERY,
        &RequestMetadata::default(),
    )?;
    session.open_track_channel(track)
}

fn advance_presenter_audio_for_seek(
    client: &mut VividClient,
    audio: PresenterAudio,
    metadata: &RequestMetadata,
) -> Option<AdvancedPresenterAudio> {
    let PresenterAudio {
        track,
        channel,
        packet_ids,
        stop,
        pause,
        progress: _,
        records_per_second,
        worker,
    } = audio;

    // There must be exactly one audio producer at a time. Advance while the old transport is still
    // owned, then wake and join that producer before either linked replacement starts. This is the
    // seek transaction boundary: vvmux may observe the two ADVANCE_CHANNEL controls in separate
    // snapshots, but there is no replacement audio for either snapshot to discard.
    pause.stop(&stop);
    let advanced = client.advance_channel(
        &track,
        vivid_protocol::registry::channel_advance_reason::TIMELINE_DISCONTINUITY,
        metadata,
    );
    let _ = channel.close();
    let worker_result = worker.join();
    drop(channel);

    if worker_result.is_err() {
        client.verbose(format_args!(
            "presenter audio track {} worker panicked while retiring for seek",
            track.id()
        ));
    }
    match advanced {
        Ok(_) => Some(AdvancedPresenterAudio {
            track,
            packet_ids,
            records_per_second,
        }),
        Err(error) => {
            client.verbose(format_args!(
                "presenter audio track {} could not advance for seek ({error}); continuing with video",
                track.id()
            ));
            let _ = client.destroy_track(&track, &RequestMetadata::default());
            None
        }
    }
}

fn advance_drained_presenter_audio_for_seek(
    client: &mut VividClient,
    audio: DrainedPresenterAudio,
    records_per_second: u64,
    metadata: &RequestMetadata,
) -> Option<AdvancedPresenterAudio> {
    match client.advance_channel(
        &audio.track,
        vivid_protocol::registry::channel_advance_reason::TIMELINE_DISCONTINUITY,
        metadata,
    ) {
        Ok(_) => Some(AdvancedPresenterAudio {
            track: audio.track,
            packet_ids: audio.packet_ids,
            records_per_second,
        }),
        Err(error) => {
            client.verbose(format_args!(
                "presenter audio track {} could not advance for seek ({error}); continuing with video",
                audio.track.id()
            ));
            let _ = client.destroy_track(&audio.track, &RequestMetadata::default());
            None
        }
    }
}

fn retire_unavailable_seek_audio(client: &mut VividClient, track: &Track, error: &io::Error) {
    client.verbose(format_args!(
        "presenter audio track {} could not open after seek ({error}); continuing with video",
        track.id()
    ));
    let _ = client.destroy_track(track, &RequestMetadata::default());
}

fn stream_audio(
    path: &Path,
    channel: &TrackChannel,
    state: AudioStreamState<'_>,
    start_pts_us: Option<i64>,
    epoch: u32,
    records_per_second: u64,
) -> io::Result<u64> {
    let mut demuxer = AudioDemuxer::open(path)?;
    demuxer.set_cancel(state.stop.clone());
    let mut delivery = DeliveryPacer::new(records_per_second);
    if let Some(start_pts_us) = start_pts_us {
        demuxer.seek_to_us(start_pts_us)?;
    }
    let mut recovery_target = None;
    while !state.stop.load(Ordering::Acquire) {
        // PAUSE is a producer boundary as well as an output clock edge. In particular, a nested
        // presenter rejects timed packets submitted after an already-started source is paused. If
        // this demuxer keeps advancing, those rejected packets become an audible skip on resume.
        state.pause.wait_until_resumed(state.stop);
        if state.stop.load(Ordering::Acquire) {
            break;
        }
        let Some(packet) = demuxer.next_packet()? else {
            break;
        };
        if start_pts_us.is_some_and(|start| {
            packet
                .pts_us
                .saturating_add(i64::try_from(packet.duration_us).unwrap_or(i64::MAX))
                <= start
        }) {
            continue;
        }
        merge_recovery_target(&mut recovery_target, state.recovery.take());
        if !audio_packet_reaches_recovery_target(&mut recovery_target, packet.pts_us) {
            continue;
        }
        if packet.data.is_empty() {
            continue;
        }
        if state.stop.load(Ordering::Acquire) {
            break;
        }
        // Pause may have arrived while FFmpeg was reading this packet. Hold the packet itself
        // across the pause rather than dropping it or advancing the demuxer past it.
        state.pause.wait_until_resumed(state.stop);
        if state.stop.load(Ordering::Acquire) {
            break;
        }
        // Audio is all presented media, so it is paced at the rate it plays from the first
        // packet. The pacer's one second of burst is what fills the presenter's prebuffer.
        delivery.admit_record();
        // The pacer sleeps in bounded slices. A PAUSE during that wait must still prevent this
        // exact packet from crossing the paused producer boundary.
        state.pause.wait_until_resumed(state.stop);
        if state.stop.load(Ordering::Acquire) {
            break;
        }
        let packet_id = next_audio_packet_id(state.packet_ids)?;
        channel.send_audio(AudioPacket {
            epoch,
            packet_id,
            pts_us: packet.pts_us,
            dts_us: packet.dts_us,
            duration_us: packet.duration_us,
            trim_start_samples: packet.trim_start_samples,
            trim_end_samples: packet.trim_end_samples,
            data: &packet.data,
        })?;
        state.progress.observe(packet.pts_us, packet.duration_us);
    }
    Ok(state.packet_ids.load(Ordering::Relaxed))
}

fn next_audio_packet_id(packet_ids: &AtomicU64) -> io::Result<u64> {
    packet_ids
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
            last.checked_add(1)
        })
        .map(|last| last + 1)
        .map_err(|_| io::Error::other("audio packet ID space exhausted"))
}

fn destroyed_audio_track(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
}

fn unavailable_audio_lifecycle(lifecycle: u64) -> bool {
    matches!(lifecycle, 6 | 7)
}

fn activate_and_play(
    _config: &Config,
    client: &mut VividClient,
    surface: &vivid_sdk::Surface,
    video: &Track,
    audio: Option<&Track>,
    start_pts_us: i64,
    minimum_buffer_us: u64,
) -> io::Result<bool> {
    client.wait_track(
        video,
        TrackWaitCondition::MilestoneSet,
        Some(MILESTONE_OUTPUT_READY),
        timeout_us(PLAYBACK_START_TIMEOUT),
    )?;
    let mut bindings = vec![SlotBinding {
        slot: SLOT_VIDEO,
        track_id: video.id(),
        expected_channel_generation: video.channel_generation(),
        required_milestone: MILESTONE_OUTPUT_READY,
    }];
    let mut audio_active = audio.is_some();
    if let Some(audio) = audio
        && let Err(wait_error) = client.wait_track(
            audio,
            TrackWaitCondition::MilestoneSet,
            Some(MILESTONE_OUTPUT_READY),
            timeout_us(AUDIO_START_TIMEOUT),
        )
    {
        let audio_lost = destroyed_audio_track(&wait_error)
            || client
                .query_track(audio)
                .is_ok_and(|status| unavailable_audio_lifecycle(status.lifecycle));
        if audio_lost || presenter_code(&wait_error) == Some(ERROR_TIMEOUT) {
            client.verbose(format_args!(
                "presenter audio track {} was not ready before activation ({wait_error}); continuing with video",
                audio.id()
            ));
            audio_active = false;
        } else {
            return Err(wait_error);
        }
    }
    if audio_active {
        let audio = audio.expect("active presenter audio track exists");
        bindings.push(SlotBinding {
            slot: SLOT_AUDIO,
            track_id: audio.id(),
            expected_channel_generation: audio.channel_generation(),
            required_milestone: MILESTONE_OUTPUT_READY,
        });
    }
    if let Err(activation_error) =
        client.activate_tracks(surface, &bindings, &RequestMetadata::default())
    {
        let video_status = client.query_track(video)?;
        let audio_lost = if audio_active && let Some(audio) = audio {
            destroyed_audio_track(&activation_error)
                || client
                    .query_track(audio)
                    .is_ok_and(|status| unavailable_audio_lifecycle(status.lifecycle))
        } else {
            false
        };
        if audio_active
            && audio_lost
            && video_status.lifecycle != 6
            && video_status.channel_generation == video.channel_generation()
            && video_status.milestones & MILESTONE_OUTPUT_READY != 0
        {
            client.verbose(format_args!(
                "presenter audio was lost during atomic activation ({activation_error}); retrying video alone"
            ));
            audio_active = false;
            bindings.truncate(1);
            client.activate_tracks(surface, &bindings, &RequestMetadata::default())?;
        } else {
            return Err(activation_error);
        }
    }
    let clock = if audio_active {
        audio.expect("active presenter audio track exists")
    } else {
        video
    };
    if let Err(play_error) = crate::client::play(
        client,
        clock,
        start_pts_us,
        if audio_active { minimum_buffer_us } else { 0 },
        MAXIMUM_LATENCY_US,
    ) {
        let audio_lost = audio_active
            && audio.is_some_and(|audio| {
                destroyed_audio_track(&play_error)
                    || client
                        .query_track(audio)
                        .is_ok_and(|status| unavailable_audio_lifecycle(status.lifecycle))
            });
        if !audio_lost {
            return Err(play_error);
        }
        let audio = audio.expect("lost presenter audio track exists");
        client.verbose(format_args!(
            "presenter audio track {} was lost before PLAY ({play_error}); retrying video alone",
            audio.id()
        ));
        audio_active = false;
        bindings.truncate(1);
        bindings.push(SlotBinding {
            slot: SLOT_AUDIO,
            track_id: 0,
            expected_channel_generation: ChannelGeneration::ZERO,
            required_milestone: 0,
        });
        client.activate_tracks(surface, &bindings, &RequestMetadata::default())?;
        crate::client::play(client, video, start_pts_us, 0, MAXIMUM_LATENCY_US)?;
    }
    // PLAY admission is not clock start. The caller must keep delivering pre-roll while the
    // physical surface waits for its first target picture; waiting here deadlocks that producer.
    Ok(audio_active)
}

/// Whether an access unit is still decoder pre-roll for the seek target published to the presenter.
///
/// Pre-roll is everything between the seek's random-access point and its target. The presenter
/// decodes it as references and discards its pictures against that same target, so none of it can
/// be shown — before or after the authoritative PLAY. It is catch-up traffic either way, and the
/// pacer that carries it has to follow media time rather than the `started` bookkeeping.
///
/// A nested presenter answers `MILESTONE_OUTPUT_READY` on the first accepted record rather than on
/// decoded output, so playback starts a whole key-frame interval before the target. Pacing what is
/// left at playback rate then spends that interval in wall time before the first visible frame,
/// while the linked audio activated beside it starts at the target: picture freezes, sound runs,
/// and every later access unit reaches the outer presenter that same interval late.
fn is_seek_pre_roll(play_start_override: Option<i64>, pts_us: i64) -> bool {
    play_start_override.is_some_and(|target| pts_us < target)
}

/// A seek taken while paused, tracked until the presenter can show the frame it asked for.
#[derive(Debug, Clone, Copy)]
struct PausedSeekPreRoll {
    target_pts_us: i64,
    observed: bool,
    target_input_accepted: bool,
    highest_input_pts: i64,
    started_at: Instant,
    last_input: Instant,
    last_query: Option<Instant>,
}

/// What a paused seek should do with the access unit the demuxer just produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreRollStep {
    /// Hand it to the presenter.
    Deliver,
    /// Hold it and keep servicing the UI; the channel has no room right now.
    Wait,
    /// The presenter has everything it needs to show the target. Hold the pause.
    Done,
}

impl PausedSeekPreRoll {
    fn new(target_pts_us: i64) -> Self {
        let started_at = Instant::now();
        Self {
            target_pts_us,
            observed: false,
            target_input_accepted: false,
            highest_input_pts: i64::MIN,
            started_at,
            last_input: started_at,
            last_query: None,
        }
    }

    fn accept_input(&mut self, pts_us: i64, dts_us: i64) {
        self.last_input = Instant::now();
        self.highest_input_pts = self.highest_input_pts.max(pts_us);
        // With reordered pictures, the first future PTS can precede the target in decode order.
        let decode_time = crate::ffmpeg::packet_timestamp(dts_us, pts_us);
        self.target_input_accepted |=
            pts_us >= self.target_pts_us && decode_time >= self.target_pts_us;
    }

    fn awaiting_target_input(&self) -> bool {
        !self.target_input_accepted && self.started_at.elapsed() < PLAYBACK_START_TIMEOUT
    }

    // Credit is replenished asynchronously. A temporarily full window while decoding an
    // earlier keyframe cannot produce the target picture. Leave the coordinator free to send
    // newly credited references, but still check presenter state if progress actually stalls.
    fn feeding_reference_input(&self) -> bool {
        self.awaiting_target_input() && !self.stalled()
    }

    fn stalled(&self) -> bool {
        self.last_input.elapsed() >= SEEK_OUTPUT_GRACE
    }

    fn accepted_picture(&self, milestones: u64, presented_pts: i64) -> bool {
        // FLUSH clears PRESENTED. The historical receipt and position may still describe the old frame.
        milestones & vivid_sdk::MILESTONE_PRESENTED != 0
            && (self.target_pts_us..=self.highest_input_pts).contains(&presented_pts)
    }

    // Count the interval from receipt, so a slow status reply leaves time to deliver media.
    // Only the presenter's qualified position can complete the seek.
    fn observation_due(&self, now: Instant) -> bool {
        now.duration_since(self.last_query.unwrap_or(self.started_at)) >= Duration::from_millis(100)
    }

    /// Decide the next step of a paused seek's pre-roll.
    ///
    /// Reaching the target is necessary but not sufficient: a decoder releases a picture only once
    /// it holds the access units that follow it in decode order, so stopping on the target's own
    /// access unit leaves that picture inside the decoder and the pane on the frame before the
    /// seek - or, across a presenter that discards everything before the target, on nothing at
    /// all. Decoder frame threading can add delay beyond codec reorder depth. Keep feeding under
    /// reusable channel credit until physical feedback confirms the picture; a compressed packet
    /// count cannot establish that the decoder has received enough input.
    ///
    /// Never block the caller on the channel: it is the thread that reads the keyboard, and a
    /// paused presenter holds every output past its frozen clock, so the credit a blocked write
    /// waits for cannot come back until the user resumes.
    fn step(&mut self, channel_has_credit: bool) -> PreRollStep {
        if self.observed {
            return PreRollStep::Done;
        }
        if channel_has_credit {
            PreRollStep::Deliver
        } else {
            PreRollStep::Wait
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VideoDeliveryKind {
    /// Decoder reference traffic before a known seek target.
    CatchUp,
    /// Media delivered against an already-running playback clock.
    Timeline,
    /// A packet that may make a stopped generation ready to start.
    ObserveStart,
}

fn video_delivery_kind(
    play_start_override: Option<i64>,
    started: bool,
    pts_us: i64,
    seek_target_primed: bool,
) -> VideoDeliveryKind {
    // Once PLAY(target) has been published, pictures before it are decoder references only.
    // Asking OUTPUT_READY for each of them serializes fast pre-roll on SSH round trips.
    // An unactivated surface still needs the original readiness path to publish its first PLAY.
    if seek_target_primed && is_seek_pre_roll(play_start_override, pts_us) {
        VideoDeliveryKind::CatchUp
    } else if !started {
        VideoDeliveryKind::ObserveStart
    } else if is_seek_pre_roll(play_start_override, pts_us) {
        VideoDeliveryKind::CatchUp
    } else {
        VideoDeliveryKind::Timeline
    }
}

/// How often target-or-later startup traffic asks whether decoded output exists yet.
const READINESS_POLL: Duration = Duration::from_millis(25);

/// Rate limiter for the `OUTPUT_READY` question asked while a startup record is in flight.
///
/// Each answer is a control round trip. Seek pre-roll never enters this poll; after the target, the
/// interval prevents a blocked record from flooding the control plane while still detecting the
/// first visible output below a perceptible delay.
#[derive(Default)]
struct ReadinessPoll {
    last: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlaybackPoll {
    OutputReady,
    ClockStarted,
}

impl ReadinessPoll {
    fn received(&mut self) {
        self.last = Some(Instant::now());
    }

    // Leave room to deliver newly credited decoder input following a slow reply.
    fn output_ready(
        &mut self,
        client: &VividClient,
        video: &Track,
        audio: Option<&PresenterAudio>,
    ) -> io::Result<bool> {
        let ready = video_start_ready(client, video, audio)?;
        self.received();
        Ok(ready)
    }

    fn playback_due(&mut self, started: bool, recovering: bool) -> Option<PlaybackPoll> {
        // A seek sets its recovery target before PLAY is admitted. Querying clock start at
        // that point would consume every polling opportunity needed to admit PLAY itself.
        let phase = if !started {
            PlaybackPoll::OutputReady
        } else if recovering {
            PlaybackPoll::ClockStarted
        } else {
            return None;
        };
        self.due().then_some(phase)
    }

    fn due(&mut self) -> bool {
        if self
            .last
            .is_some_and(|last| last.elapsed() < READINESS_POLL)
        {
            return false;
        }
        self.last = Some(Instant::now());
        true
    }
}

/// Whether the presenter has produced decoded output for the current generation within `grace`.
fn video_output_ready(
    client: &mut VividClient,
    video: &Track,
    grace: Duration,
) -> io::Result<bool> {
    match client.wait_track(
        video,
        TrackWaitCondition::MilestoneSet,
        Some(MILESTONE_OUTPUT_READY),
        timeout_us(grace),
    ) {
        Ok(_) => Ok(true),
        Err(error) if presenter_code(&error) == Some(ERROR_TIMEOUT) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Bind fresh, empty lanes before sending either producer any replacement data. The nonzero
/// startup reserve keeps the callback at the requested PTS throughout the PLAY–PAUSE handshake.
fn prime_linked_seek(
    client: &mut VividClient,
    surface: &vivid_sdk::Surface,
    video: &Track,
    audio: Option<&Track>,
    target_pts: i64,
    resume_ui: Option<&PlaybackUi>,
) -> io::Result<bool> {
    let mut bindings = vec![SlotBinding {
        slot: SLOT_VIDEO,
        track_id: video.id(),
        expected_channel_generation: video.channel_generation(),
        required_milestone: vivid_protocol::track::MILESTONE_CHANNEL_ACCEPTED,
    }];
    if let Some(audio) = audio {
        bindings.push(SlotBinding {
            slot: SLOT_AUDIO,
            track_id: audio.id(),
            expected_channel_generation: audio.channel_generation(),
            required_milestone: vivid_protocol::track::MILESTONE_CHANNEL_ACCEPTED,
        });
    }
    client.activate_tracks(surface, &bindings, &RequestMetadata::default())?;
    client.query_track(video)?;
    crate::client::play(
        client,
        video,
        target_pts,
        AUDIO_PREBUFFER_US,
        MAXIMUM_LATENCY_US,
    )?;
    // Both lanes are still empty. If resume is the next queued user action, this acknowledged
    // PLAY already describes exactly the linked group and target that should start on prebuffer.
    // Leave device recovery and all preceding commands to the normal coordinator.
    if video
        .playback_hold()
        .is_none_or(|hold| !hold.held && !hold.recovery_required)
        && resume_ui.is_some_and(PlaybackUi::take_queued_toggle)
    {
        return Ok(true);
    }
    client.pause(video)?;
    Ok(false)
}

/// Publish the exact seek target to the presenter before decoder pre-roll, without starting time.
///
/// PLAY is the only way to say where a flushed timed track resumes, and the presenter needs that
/// before the pre-roll so it can decode the reference frames ahead of the target while discarding
/// their pictures. It must not also start running: linked audio is unbound and still restarting,
/// so a clock started here would advance in real time through the whole activation handshake and
/// leave picture that far ahead of the sound it belongs with. PAUSE freezes the clock exactly on
/// the target, so the presenter releases the target picture and holds everything after it until
/// activation issues the authoritative PLAY to video and audio together.
///
/// The target is an optimization, not a requirement: a presenter that refuses it — a surface whose
/// video slot was never activated, for instance — still gets the same PLAY at activation.
fn prime_video_seek(
    client: &mut vivid_sdk::Session,
    video: &Track,
    start_pts_us: i64,
) -> io::Result<()> {
    crate::client::play(client, video, start_pts_us, 0, MAXIMUM_LATENCY_US)?;
    client.pause(video)
}

fn pause_video_outputs(
    client: &mut vivid_sdk::Session,
    video: &Track,
    presenter_audio: Option<PresenterAudioControl<'_>>,
    local_audio: Option<&audio_player::AudioPlayback>,
) -> io::Result<()> {
    if let Some(pause) = presenter_audio.and_then(|audio| audio.producer_pause)
        && video
            .playback_hold()
            .is_none_or(|hold| !hold.recovery_required)
    {
        pause.pause();
    }
    if let Err(error) = client.pause(presenter_audio.map_or(video, |audio| audio.track)) {
        if let Some(pause) = presenter_audio.and_then(|audio| audio.producer_pause) {
            pause.resume();
        }
        return Err(error);
    }
    if let Some(audio) = local_audio {
        audio.pause();
    }
    Ok(())
}

/// Presenter gain for the current volume/mute state. Muting silences the audio
/// track without touching the stored volume, so unmuting restores the exact level.
pub(crate) fn effective_audio_gain(volume_percent: u32, muted: bool) -> vivid_sdk::AudioGain {
    if muted {
        vivid_sdk::AudioGain::SILENT
    } else {
        vivid_sdk::AudioGain::from_percent(volume_percent).expect("clamped volume is valid")
    }
}

/// Flip the mute state on whichever audio output is active. Video is untouched:
/// only the audio gain changes, and the stored volume survives for unmute.
fn toggle_mute(
    client: &mut VividClient,
    presenter_audio: Option<&Track>,
    local_audio: Option<&audio_player::AudioPlayback>,
    volume_percent: u32,
    muted: &mut bool,
    ui: &PlaybackUi,
) -> io::Result<()> {
    if let Some(track) = presenter_audio
        && client.supports(vivid_protocol::registry::AUDIO_GAIN)
    {
        *muted = !*muted;
        client.set_audio_gain(track, effective_audio_gain(volume_percent, *muted))?;
        ui.set_muted(*muted);
        ui.set_message(if *muted { "Muted" } else { "Unmuted" });
    } else if let Some(audio) = local_audio {
        *muted = !*muted;
        audio.set_volume_percent(if *muted { 0 } else { volume_percent });
        ui.set_muted(*muted);
        ui.set_message(if *muted { "Muted" } else { "Unmuted" });
    } else {
        ui.set_message("Mute unavailable");
    }
    ui.redraw()?;
    Ok(())
}

struct VideoPauseState<'a> {
    timeline: &'a mut PlaybackTimeline,
    paused_seek: Option<&'a mut Option<PausedSeekPreRoll>>,
}

fn toggle_video_pause(
    client: &mut VividClient,
    video: &Track,
    presenter_audio: Option<PresenterAudioControl<'_>>,
    local_audio: &mut LocalVideoAudio,
    state: VideoPauseState<'_>,
    timeline_origin_us: i64,
    started: bool,
) -> io::Result<()> {
    local_audio.reap_finished(client);
    client.invalidate_clock_observation();
    // A replacement may be paused and healthy while still priming. Resume may
    // admit its synchronized PLAY; the native barrier decides when clocks start.
    // Retired members keep only the local user intent until they are recreated.
    let available = video
        .playback_hold()
        .is_none_or(|hold| !hold.recovery_required)
        || (video.playback_hold().is_some_and(|hold| {
            hold.reasons
                & (vivid_protocol::timed::HOLD_DETACHED | vivid_protocol::timed::HOLD_DOWNSTREAM)
                == 0
        }) && client
            .query_track(video)
            .is_ok_and(|status| status.lifecycle != 6)
            && presenter_audio.is_none_or(|audio| {
                client
                    .query_track(audio.track)
                    .is_ok_and(|status| status.lifecycle != 6)
            }));
    let started = started && available;
    let VideoPauseState {
        timeline,
        paused_seek,
    } = state;
    if timeline.is_paused() {
        if started {
            let resume_pts_us = timeline_origin_us
                .saturating_add(i64::try_from(timeline.current_us()).unwrap_or(i64::MAX));
            crate::client::play(
                client,
                presenter_audio.map_or(video, |audio| audio.track),
                resume_pts_us,
                u64::from(presenter_audio.is_some()),
                MAXIMUM_LATENCY_US,
            )?;
            if let Some(pause) = presenter_audio.and_then(|audio| audio.producer_pause) {
                pause.resume();
            }
            local_audio.start(client);
            timeline.resume();
        } else {
            timeline.unpause_before_start();
        }
    } else {
        if started {
            pause_video_outputs(client, video, presenter_audio, local_audio.output())?;
        }
        timeline.pause();
        if started && let Some(audio) = local_audio.output() {
            timeline.seek(
                audio
                    .position_pts_us()
                    .saturating_sub(timeline_origin_us)
                    .max(0) as u64,
            );
        }
        if started && local_audio.output().is_none() && client.track_query_handle().is_some() {
            let position = crate::playback_ui::paused_position(
                client,
                presenter_audio.map_or(video, |audio| audio.track),
                timeline_origin_us,
            )?;
            if let Some(position) = position {
                timeline.seek(position);
            }
        }
    }
    // A paused seek may still be streaming decoder pre-roll when the user resumes. Its target
    // re-prime publishes PLAY followed by PAUSE on the first access unit at or after the target.
    // Keeping that state armed after this PLAY lets the later access unit pause the presenter
    // again while the UI and producer timeline say "Resumed", permanently stranding both video
    // and linked audio. Resume makes the running clock authoritative, so no paused re-prime is
    // either necessary or valid after this transition.
    if !timeline.is_paused()
        && let Some(paused_seek) = paused_seek
    {
        *paused_seek = None;
    }
    Ok(())
}

fn video_start_ready(
    client: &VividClient,
    video: &Track,
    audio: Option<&PresenterAudio>,
) -> io::Result<bool> {
    if video.playback_hold().is_some_and(|hold| hold.held) {
        return Ok(false);
    }
    if client.query_track(video)?.milestones & MILESTONE_OUTPUT_READY == 0 {
        return Ok(false);
    }
    if let Some(audio) = audio
        && !audio.progress.snapshot().failed
    {
        return Ok(client.query_track(&audio.track)?.milestones & MILESTONE_OUTPUT_READY != 0);
    }
    Ok(true)
}

fn start_video_playback(
    config: &Config,
    client: &mut VividClient,
    surface: &vivid_sdk::Surface,
    video: &Track,
    presenter_audio: &mut Option<PresenterAudio>,
    start_pts_us: i64,
    paused_primed: bool,
) -> io::Result<()> {
    if presenter_audio
        .as_ref()
        .is_some_and(|audio| audio.progress.snapshot().failed)
    {
        if retirement::needs_restart(client, video, video.playback_hold().map(|hold| hold.serial)) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "native audio retirement",
            ));
        }
        cancel_presenter_audio(client, presenter_audio);
    }
    if paused_primed {
        return Ok(());
    }
    let audio_ready = presenter_audio
        .as_ref()
        .map(|audio| audio.progress.snapshot());
    let audio_active = activate_and_play(
        config,
        client,
        surface,
        video,
        presenter_audio.as_ref().map(|audio| &audio.track),
        start_pts_us,
        audio_ready.map_or(0, |state| state.buffered_us.clamp(1, AUDIO_PREBUFFER_US)),
    )?;
    if !audio_active {
        cancel_presenter_audio(client, presenter_audio);
    }
    Ok(())
}

fn cancel_presenter_audio(client: &mut VividClient, presenter_audio: &mut Option<PresenterAudio>) {
    let Some(audio) = presenter_audio.take() else {
        return;
    };
    let failed = audio.progress.snapshot().failed && !crate::ffmpeg::native_io_cancelled();
    audio.pause.stop(&audio.stop);
    let _ = audio.channel.close();
    match audio.worker.join() {
        Err(_) => client.verbose(format_args!(
            "presenter audio track {} worker panicked while stopping",
            audio.track.id()
        )),
        Ok(AudioOutcome {
            error: Some(error), ..
        }) if failed => {
            client.verbose(format_args!(
                "presenter audio track {} worker failed with {:?}",
                audio.track.id(),
                error.kind()
            ));
        }
        Ok(_) => {}
    }
    if let Err(error) = client.destroy_track(&audio.track, &RequestMetadata::default()) {
        client.verbose(format_args!(
            "could not destroy unusable presenter audio track {}: {error}",
            audio.track.id()
        ));
    }
}

fn wait_for_worker_or_event<T, E, F>(
    worker: &thread::JoinHandle<T>,
    mut take_event: F,
) -> io::Result<Option<E>>
where
    F: FnMut() -> io::Result<Option<E>>,
{
    loop {
        // Prefer an already queued recovery or UI command over completion. This keeps the last
        // accepted video packet and CHANNEL_EOS ordered around a projection change instead of
        // racing the worker, and leaves the playback UI responsive throughout the drain.
        if let Some(event) = take_event()? {
            return Ok(Some(event));
        }
        if worker.is_finished() {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(1));
    }
}

fn apply_video_recovery(
    client: &mut vivid_sdk::Session,
    video_track: &Track,
    video_channel: &mut Arc<TrackChannel>,
    recovery: VideoRecovery,
    epoch: &mut u32,
    started: bool,
) -> io::Result<()> {
    if recovery.reason != RELAY_PACKET_LOSS {
        *epoch = epoch
            .checked_add(1)
            .ok_or_else(|| io::Error::other("video epoch exhausted"))?
            .max(recovery.minimum_epoch);
        replace_video_channel(
            client,
            video_track,
            video_channel,
            *epoch,
            started,
            vivid_protocol::registry::channel_advance_reason::RECOVERY,
            &RequestMetadata::default(),
        )?;
    } else {
        *epoch = (*epoch).max(recovery.minimum_epoch);
    }
    Ok(())
}

fn advance_video_channel(
    client: &mut vivid_sdk::Session,
    track: &Track,
    channel: &TrackChannel,
    reason: u64,
    metadata: &RequestMetadata,
) -> io::Result<()> {
    if channel.generation() == track.channel_generation() {
        client.advance_channel(track, reason, metadata)?;
    }
    let _ = channel.close();
    Ok(())
}

fn replace_video_channel(
    client: &mut vivid_sdk::Session,
    video_track: &Track,
    video_channel: &mut Arc<TrackChannel>,
    epoch: u32,
    started: bool,
    reason: u64,
    metadata: &RequestMetadata,
) -> io::Result<()> {
    let mut replacement = None;
    for control in recovery_control_order(started) {
        match control {
            // Control and media use independent transports. Advancing first scopes every queued
            // old-epoch record to the retired generation; flushing the current generation first
            // lets such a record close that current channel and lose the whole track.
            RecoveryControl::Pause => client.pause(video_track)?,
            RecoveryControl::Advance => {
                advance_video_channel(client, video_track, video_channel, reason, metadata)?;
            }
            RecoveryControl::Flush => client.flush(video_track, epoch)?,
            RecoveryControl::Open => {
                replacement = Some(Arc::new(client.open_track_channel(video_track)?));
            }
        }
    }
    let replacement = replacement
        .ok_or_else(|| io::Error::other("video recovery did not open a replacement channel"))?;
    let retired = std::mem::replace(video_channel, replacement);
    drop(retired);
    Ok(())
}

fn take_video_recovery(
    channel: &TrackChannel,
    resume_serial: &mut u64,
    replacing: Option<u64>,
) -> io::Result<Option<VideoRecovery>> {
    let mut recovery = None;
    while let Some(event) = channel.take_event()? {
        match event {
            ChannelEvent::NeedKeyframe(payload) => {
                let request = vivid_protocol::timed::NeedKeyframe::decode(
                    &vivid_protocol::cbor::Value::Map(payload),
                )?;
                if let Some(serial) = request.hold_serial {
                    if serial <= *resume_serial {
                        continue;
                    }
                    *resume_serial = serial;
                    if replacing.is_some_and(|active| serial <= active) {
                        continue;
                    }
                }
                recovery = Some(VideoRecovery {
                    minimum_epoch: request.minimum_epoch,
                    reason: request.reason,
                    presentation_pts_us: request.presentation_pts_us,
                    hold_serial: request.hold_serial,
                });
            }
            ChannelEvent::Error(error) => return Err(io::Error::other(error)),
            ChannelEvent::NeedFullFrame(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "video channel received a raster recovery request",
                ));
            }
        }
    }
    Ok(recovery)
}

fn take_target_geometry(
    client: &mut VividClient,
    video_track_id: u64,
) -> io::Result<Option<TerminalGeometry>> {
    let mut changed = false;
    while let Some(event) = client.take_event()? {
        match event {
            vivid_sdk::SessionEvent::TargetChanged(payload) => {
                client.apply_target_changed(&payload)?;
                changed = true;
            }
            vivid_sdk::SessionEvent::TrackLost { object_id, payload }
                if object_id == video_track_id =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    payload
                        .iter()
                        .find_map(|(key, value)| (*key == 6).then(|| value.as_text()).flatten())
                        .unwrap_or("presenter reported the video track lost")
                        .to_owned(),
                ));
            }
            vivid_sdk::SessionEvent::ConnectionClosed { diagnostic } => {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, diagnostic));
            }
            _ => {}
        }
    }
    if !changed {
        return Ok(None);
    }
    match TerminalGeometry::from_target_descriptor(&client.info().target_descriptor) {
        Ok(geometry) => Ok(Some(geometry)),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error),
    }
}

fn video_surface(
    context_id: u64,
    surface_id: u64,
    path: &Path,
    width: u32,
    height: u32,
) -> SurfaceDefinition {
    SurfaceDefinition {
        context_id,
        surface_id,
        semantic_profile: vivid_sdk::GENERIC_CONTENT.into(),
        coordinate_model: CoordinateModel::DesktopLogicalPixels,
        logical_width: u64::from(width),
        logical_height: u64::from(height),
        scale_numerator: 1,
        scale_denominator: 1,
        rotation: 0,
        descriptor: SurfaceDescriptor {
            role: SurfaceRole::TimedMedia,
            title: path
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("video")
                .chars()
                .take(256)
                .collect(),
            semantic_content_revision: 1,
            semantic_availability: 0,
            locator_hint: String::new(),
        },
        policy: 0,
        profile_parameters: vec![],
    }
}

/// Size the timed video window for one maximum record plus the declared latency horizon.
fn video_window_bytes(record_bytes: u32, bits_per_second: u64, available_bytes: u64) -> u64 {
    let record = u64::from(record_bytes);
    let horizon =
        (u128::from(bits_per_second) * u128::from(MAXIMUM_LATENCY_US)).div_ceil(8_000_000);
    let desired = record.saturating_add(u64::try_from(horizon).unwrap_or(u64::MAX));
    // Preserve the existing eight-record allowance on small claims. Additional pre-roll credit
    // must fit beside the linked audio reservation, including its maximum-sized packets.
    desired.max(record * 8).min(available_bytes).max(record)
}

fn video_track(
    client: &VividClient,
    surface: &vivid_sdk::Surface,
    info: &VideoInfo,
) -> io::Result<TrackConfiguration> {
    let maximum_record_body = vivid_protocol::media::video_body_len(info.max_access_unit_bytes)
        .map_err(io::Error::other)?;
    let retained_pixel_charge = u64::from(info.width)
        .checked_mul(u64::from(info.height))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "video pixels overflow"))?;
    let (maximum_records_per_second, maximum_encoded_bits_per_second) = catchup_delivery_rates(
        client,
        info.maximum_records_per_second.max(1),
        info.maximum_encoded_bits_per_second.max(1),
    );
    let audio_window = info.audio.as_ref().map_or(Ok(0), |audio| {
        media::audio_body_len(audio.max_access_unit_bytes)
            .map(crate::audio_streamer::audio_window_bytes)
            .map_err(io::Error::other)
    })?;
    let inflight = client
        .info()
        .resource_contract
        .get(vivid_protocol::resource::Resource::InflightMediaBytes);
    Ok(TrackConfiguration {
        direction: Default::default(),
        context_id: surface.context_id(),
        surface_id: surface.id(),
        track_id: client.allocate_id()?,
        slot: SLOT_VIDEO,
        mode: TrackMode::Timed,
        lane: LaneClass::Bulk,
        maximum_record_body,
        maximum_rate_millihertz: info.maximum_rate_millihertz.max(1),
        maximum_encoded_bits_per_second,
        maximum_records_per_second,
        maximum_inflight_body_bytes: video_window_bytes(
            maximum_record_body,
            maximum_encoded_bits_per_second,
            inflight.saturating_sub(audio_window),
        ),
        kind: KindConfiguration::Video(VideoConfiguration {
            codec: info.codec.clone(),
            packetization: info.packetization.clone(),
            extradata: info.extradata.clone(),
            coded_width: info.width,
            coded_height: info.height,
            profile: info.profile,
            level: info.level,
            maximum_reorder_depth: MAXIMUM_REORDER_DEPTH,
            color_primaries: info.color_primaries,
            transfer: info.transfer,
            matrix: info.matrix,
            signal_range: info.range,
            aspect_numerator: u64::from(info.sar_num.max(1)),
            aspect_denominator: u64::from(info.sar_den.max(1)),
            maximum_access_unit_bytes: info.max_access_unit_bytes,
            codec_string: info.codec_string.clone(),
            decoder_configuration: info.decoder_config.clone(),
        }),
        target_latency_us: 0,
        maximum_latency_us: MAXIMUM_LATENCY_US,
        retained_pixel_charge,
    })
}

pub(crate) fn display_size(
    width: u32,
    height: u32,
    sar_num: u32,
    sar_den: u32,
    zoom: f32,
    geometry: TerminalGeometry,
) -> (u32, u32) {
    let sar = f64::from(sar_num.max(1)) / f64::from(sar_den.max(1));
    let desired_width = f64::from(width) * sar * f64::from(zoom);
    let desired_height = f64::from(height) * f64::from(zoom);
    let max_width = f64::from(geometry.drawable_width_px(FIT_MARGIN_COLS));
    let max_height = f64::from(geometry.drawable_height_px(FIT_MARGIN_ROWS));
    let scale = (max_width / desired_width)
        .min(max_height / desired_height)
        .min(1.0);
    let pixel_width = (desired_width * scale).round().clamp(1.0, max_width) as u32;
    let pixel_height = (desired_height * scale).round().clamp(1.0, max_height) as u32;
    (
        cells_for_pixels(pixel_width, geometry.cell_width_px),
        cells_for_pixels(pixel_height, geometry.cell_height_px),
    )
}

pub(crate) fn media_geometry(
    mut geometry: TerminalGeometry,
    full_window: bool,
) -> TerminalGeometry {
    if full_window && geometry.rows >= 2 {
        geometry.rows -= 1;
    }
    geometry
}

pub(crate) fn centered_origin(geometry: TerminalGeometry, columns: u32, rows: u32) -> (u32, u32) {
    (
        u32::from(geometry.cols).saturating_sub(columns) / 2,
        u32::from(geometry.rows).saturating_sub(rows) / 2,
    )
}

fn timeout_us(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_opens_audio_by_default_and_only_mute_disables_it() {
        use vivid_protocol::cbor::Value;
        use vivid_protocol::messages::CREATE_TRACK;
        use vivid_sdk::testing::{ROOT_SECRET_HEX, TestPresenter};

        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/preview.webm");
        for (options, audio_expected) in [(&[][..], true), (&["--mute"][..], false)] {
            let config = <Config as clap::Parser>::try_parse_from(
                ["vivi", "--preview"]
                    .into_iter()
                    .chain(options.iter().copied())
                    .chain(["preview.webm", "48", "20"]),
            )
            .unwrap();
            let (_, pane) = config.preview_target().unwrap();
            let presenter = TestPresenter::start(80, 24).unwrap();
            let session = vivid_sdk::Session::connect(vivid_sdk::ProducerConfig {
                endpoint_control: Some(presenter.endpoint().to_owned()),
                endpoint_realtime: Some(presenter.endpoint().to_owned()),
                endpoint_bulk: Some(presenter.endpoint().to_owned()),
                authentication: vivid_sdk::ProducerAuthentication::root_hex(ROOT_SECRET_HEX)
                    .unwrap(),
                ..Default::default()
            })
            .unwrap();
            let mut client = VividClient::from_session(session);
            // Quit after setup: this presenter validates transport without decoding or a device.
            let input = PaneInput::ended(true);
            play_in(&config, &mut client, &path, Some((&input, pane))).unwrap();
            client.close().unwrap();

            let tracks: Vec<_> = presenter
                .observed()
                .into_iter()
                .filter(|request| request.record_type == CREATE_TRACK)
                .map(|request| {
                    TrackConfiguration::decode(
                        request.object_id,
                        &Value::Map(request.payload),
                        false,
                    )
                    .unwrap()
                })
                .collect();
            assert!(
                tracks
                    .iter()
                    .any(|track| matches!(track.kind, KindConfiguration::Video(_)))
            );
            assert_eq!(
                tracks
                    .iter()
                    .any(|track| matches!(track.kind, KindConfiguration::Audio(_))),
                audio_expected,
                "preview audio with {options:?}"
            );
        }
    }

    #[test]
    fn mute_silences_audio_gain_and_unmute_restores_the_stored_volume() {
        assert_eq!(
            effective_audio_gain(100, true),
            vivid_sdk::AudioGain::SILENT
        );
        assert_eq!(
            effective_audio_gain(150, true),
            vivid_sdk::AudioGain::SILENT,
            "mute silences regardless of the stored level"
        );
        assert_eq!(
            effective_audio_gain(150, false),
            vivid_sdk::AudioGain::from_percent(150).unwrap()
        );
        assert_eq!(effective_audio_gain(0, false), vivid_sdk::AudioGain::SILENT);
    }

    #[test]
    fn end_seek_clamps_to_the_last_picture_in_the_original_timestamp_domain() {
        assert_eq!(
            clamp_video_seek(224_560_000, 0, Some(224_520_000)),
            224_520_000
        );
        assert_eq!(clamp_video_seek(u64::MAX, -7_000, Some(10_000)), 17_000);
        assert_eq!(clamp_video_seek(5_000, -7_000, Some(10_000)), 5_000);
    }

    #[test]
    fn repeated_relative_seeks_fold_into_one_cumulative_target() {
        let current_us = 18_000_000;
        let mut target = None;
        for _ in 0..5 {
            accumulate_seek_by(&mut target, current_us, 10_000_000);
        }
        assert_eq!(target, Some(68_000_000));

        target = Some(3_000_000);
        accumulate_seek_by(&mut target, current_us, -10_000_000);
        assert_eq!(target, Some(0), "relative seeks must remain saturating");

        target = Some(u64::MAX - 1);
        accumulate_seek_by(&mut target, current_us, 10_000_000);
        assert_eq!(target, Some(u64::MAX));
    }

    #[test]
    fn linked_audio_recovery_coalesces_and_skips_directly_to_the_video_pts() {
        let recovery = AudioRecoveryTarget::default();
        recovery.request(8_000_000);
        recovery.request(7_000_000);
        recovery.request(8_400_000);

        let mut target = None;
        merge_recovery_target(&mut target, recovery.take());
        assert_eq!(target, Some(8_400_000));
        assert!(!audio_packet_reaches_recovery_target(&mut target, i64::MIN));
        assert!(!audio_packet_reaches_recovery_target(
            &mut target,
            8_399_999
        ));
        assert!(audio_packet_reaches_recovery_target(&mut target, 8_400_000));
        assert_eq!(target, None);
        assert!(audio_packet_reaches_recovery_target(&mut target, 8_420_000));
    }

    #[test]
    fn seek_poll_admits_play_before_waiting_for_its_physical_clock() {
        let mut poll = ReadinessPoll::default();
        // `f` installs a target and retires the old generation. The replacement can exhaust
        // vvmux's pre-PLAY credit, so its blocked writer must still poll OUTPUT_READY.
        for _ in 0..3 {
            poll.last = None;
            assert_eq!(
                poll.playback_due(false, true),
                Some(PlaybackPoll::OutputReady)
            );
            assert_eq!(poll.playback_due(false, true), None);

            // PLAY admission permits the physical-clock check, but does not assert that the
            // synchronized barrier has started. Keep polling it while video/audio buffer.
            poll.last = None;
            assert_eq!(
                poll.playback_due(true, true),
                Some(PlaybackPoll::ClockStarted)
            );
            poll.last = None;
            assert_eq!(poll.playback_due(true, false), None);
        }
        assert_eq!(
            poll.playback_due(false, false),
            Some(PlaybackPoll::OutputReady)
        );
    }

    /// Seek startup observes readiness on the first replacement keyframe so bounded pre-PLAY flow
    /// cannot deadlock before a long GOP reaches the exact target. Once started, every remaining
    /// packet before the target is still catch-up traffic rather than timeline-paced media.
    #[test]
    fn seek_pre_roll_starts_on_readiness_then_remains_catch_up_traffic() {
        let target = 47_641_088;
        assert!(is_seek_pre_roll(Some(target), 43_320_000));
        assert!(is_seek_pre_roll(Some(target), target - 1));
        assert!(!is_seek_pre_roll(Some(target), target));
        assert!(!is_seek_pre_roll(Some(target), target + 40_000));
        assert!(
            !is_seek_pre_roll(None, 0),
            "initial playback publishes no target and has no pre-roll to discard"
        );
        assert_eq!(
            video_delivery_kind(Some(target), false, target - 1, false),
            VideoDeliveryKind::ObserveStart,
            "the replacement keyframe must be able to publish PLAY before bounded pre-roll fills"
        );
        assert_eq!(
            video_delivery_kind(Some(target), true, target - 1, false),
            VideoDeliveryKind::CatchUp,
            "a relay's early readiness must not pace the rest of pre-roll"
        );
        assert_eq!(
            video_delivery_kind(Some(target), false, target, true),
            VideoDeliveryKind::ObserveStart
        );
        assert_eq!(
            video_delivery_kind(None, false, 0, false),
            VideoDeliveryKind::ObserveStart
        );
        assert_eq!(
            video_delivery_kind(Some(target), true, target + 40_000, true),
            VideoDeliveryKind::Timeline
        );
        for pts in (target - 5_000_000..target).step_by(40_000) {
            assert_eq!(
                video_delivery_kind(Some(target), false, pts, true),
                VideoDeliveryKind::CatchUp,
                "primed seek references must not issue per-packet readiness queries"
            );
        }
    }

    #[test]
    fn video_window_allows_catch_up_without_spending_linked_audio_credit() {
        assert_eq!(video_window_bytes(1024, 1_048_576, 65_536), 33_792);
        assert_eq!(video_window_bytes(1024, 1_048_576, 16_384), 16_384);
        assert_eq!(video_window_bytes(1024, 1, 65_536), 8192);
        assert_eq!(video_window_bytes(1024, 1, 2048), 2048);
        assert_eq!(video_window_bytes(1024, 1, 0), 1024);
        assert_eq!(video_window_bytes(1024, u64::MAX, 16_384), 16_384);
    }

    #[test]
    fn a_slow_status_reply_leaves_pre_roll_time_on_the_media_channel() {
        let mut pre_roll = PausedSeekPreRoll::new(20_000_000);
        assert!(pre_roll.awaiting_target_input());
        pre_roll.accept_input(20_041_667, 19_958_333);
        assert!(pre_roll.awaiting_target_input());
        pre_roll.accept_input(20_000_000, i64::MIN);
        assert!(!pre_roll.awaiting_target_input());
        let first_query = pre_roll.started_at + Duration::from_millis(100);
        assert!(!pre_roll.observation_due(pre_roll.started_at));
        assert!(pre_roll.observation_due(first_query));

        let reply = first_query + Duration::from_millis(400);
        pre_roll.last_query = Some(reply);
        assert!(!pre_roll.observation_due(reply + Duration::from_millis(99)));
        assert!(pre_roll.observation_due(reply + Duration::from_millis(100)));
        assert_eq!(pre_roll.step(true), PreRollStep::Deliver);
    }

    /// Pausing, then seeking, then holding the pause.
    ///
    /// `started` flips on the seek's random-access unit, so gating the paused UI on it alone ends
    /// the seek one reference frame in: nothing the presenter may show at the target has been sent
    /// yet, and a presenter that discards everything before the target has nothing at all.
    #[test]
    fn a_paused_seek_delivers_pre_roll_and_then_drains_the_decoder() {
        const TARGET: i64 = 5_000_000;
        let mut pre_roll = PausedSeekPreRoll::new(TARGET);
        // Model a delayed physical decoder behind a relay that recycles one record at a time.
        // It needs more input than the old producer-side codec reorder ceiling allowed.
        for _ in 0..64 {
            assert_eq!(pre_roll.step(false), PreRollStep::Wait);
            assert_eq!(pre_roll.step(true), PreRollStep::Deliver);
        }
        assert_eq!(pre_roll.target_pts_us, TARGET);
        pre_roll.accept_input(TARGET - 20_000, TARGET - 20_000);
        assert!(!pre_roll.accepted_picture(vivid_sdk::MILESTONE_PRESENTED, TARGET));
        pre_roll.accept_input(TARGET, TARGET);
        assert!(!pre_roll.accepted_picture(MILESTONE_OUTPUT_READY, TARGET));
        assert!(!pre_roll.accepted_picture(vivid_sdk::MILESTONE_PRESENTED, TARGET + 1_000_000));
        assert!(pre_roll.accepted_picture(vivid_sdk::MILESTONE_PRESENTED, TARGET));
        pre_roll.observed = true;
        assert_eq!(pre_roll.step(true), PreRollStep::Done);
    }

    /// A paused presenter holds every output past its frozen clock and stops reading once the
    /// picture at that clock is out. Sustained starvation is that stop - but only sustained: a
    /// nested relay forwards pre-roll one record at a time and empties this window routinely.
    #[test]
    fn a_paused_drain_requires_presentation_even_after_sustained_starvation() {
        const TARGET: i64 = 5_000_000;
        let mut pre_roll = PausedSeekPreRoll::new(TARGET);
        assert_eq!(pre_roll.step(false), PreRollStep::Wait);
        assert_eq!(
            pre_roll.step(true),
            PreRollStep::Deliver,
            "credit returning after a shortfall did not resume the drain"
        );
        assert_eq!(
            pre_roll.step(false),
            PreRollStep::Wait,
            "starvation must not claim successful presentation"
        );
        pre_roll.observed = true;
        assert_eq!(pre_roll.step(false), PreRollStep::Done);
    }

    /// A seek's target stays authoritative until its pre-roll reaches it. A nested presenter
    /// rebuilds its decoder for the seek and asks for a key unit, and rebasing onto that unit
    /// moves the picture the user asked for to wherever the decoder happened to need one.
    #[test]
    fn a_keyframe_recovery_does_not_relocate_an_outstanding_seek_target() {
        let target = 47_641_088;
        assert!(seek_target_outstanding(Some(target), None));
        assert!(seek_target_outstanding(Some(target), Some(target - 1)));
        assert!(!seek_target_outstanding(Some(target), Some(target)));
        assert!(!seek_target_outstanding(None, Some(0)));
        assert!(
            !streaming_recovery_plan(43_320_000, true, true).rebase_playback,
            "recovery moved a seek target the pre-roll had not reached"
        );
        assert!(
            streaming_recovery_plan(43_320_000, true, false).rebase_playback,
            "ordinary streaming recovery stopped rebasing its clock"
        );
    }

    #[test]
    fn a_queued_keyframe_request_outranks_its_interframe_validation_error() {
        let recovery = VideoRecovery {
            minimum_epoch: 7,
            reason: DECODER_RESET,
            presentation_pts_us: None,
            hold_serial: None,
        };
        let error = io::Error::new(
            io::ErrorKind::InvalidInput,
            "channel generation must begin with a recovery unit",
        );

        match classify_video_send_failure(error, Some(recovery)) {
            VideoSendFailure::Recover(actual) => assert_eq!(actual, recovery),
            VideoSendFailure::Fatal(error) => {
                panic!("queued recovery was misclassified as fatal: {error}")
            }
        }

        let error = io::Error::new(io::ErrorKind::InvalidInput, "malformed video packet");
        match classify_video_send_failure(error, None) {
            VideoSendFailure::Fatal(error) => {
                assert_eq!(error.to_string(), "malformed video packet")
            }
            VideoSendFailure::Recover(recovery) => {
                panic!("unrequested recovery was invented: {recovery:?}")
            }
        }
    }

    #[test]
    fn slow_recovery_skips_once_and_only_counts_visible_unpaused_time() {
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        send.send(Ok(Some(7_000_000))).unwrap();
        let mut attempt = RecoveryAttempt {
            target_pts: 6_000_000,
            elapsed: Duration::ZERO,
            sampled_at: Instant::now() - Duration::from_secs(300),
            last_decoder_replay: None,
            skipped: false,
            next_rap: receive,
            stop: Arc::new(AtomicBool::new(false)),
        };
        assert_eq!(attempt.poll(false).unwrap(), None);
        assert_eq!(attempt.elapsed, Duration::ZERO);
        attempt.sampled_at = Instant::now() - Duration::from_secs(9);
        assert_eq!(attempt.poll(true).unwrap(), None);
        attempt.sampled_at = Instant::now() - Duration::from_secs(2);
        assert_eq!(attempt.poll(true).unwrap(), Some(7_000_000));
        assert_eq!(attempt.target_pts, 7_000_000);
        attempt.sampled_at = Instant::now() - Duration::from_secs(300);
        assert_eq!(attempt.poll(true).unwrap(), None);
    }

    #[test]
    fn a_rejected_random_access_point_is_retried_after_visible_recovery_time() {
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        send.send(Ok(None)).unwrap();
        let mut attempt = RecoveryAttempt {
            target_pts: 6_000_000,
            elapsed: Duration::ZERO,
            sampled_at: Instant::now(),
            last_decoder_replay: None,
            skipped: false,
            next_rap: receive,
            stop: Arc::new(AtomicBool::new(false)),
        };
        assert_eq!(attempt.decoder_replay(6_000_000), DecoderReplay::SendKey);
        attempt.sampled_at = Instant::now() - SLOW_RECOVERY;
        assert_eq!(attempt.poll(false).unwrap(), None);
        assert_eq!(attempt.decoder_replay(6_000_000), DecoderReplay::Wait);
        assert_eq!(attempt.decoder_replay(7_000_000), DecoderReplay::SendKey);
        assert_eq!(attempt.decoder_replay(7_000_000), DecoderReplay::Wait);
        attempt.sampled_at = Instant::now() - SLOW_RECOVERY;
        assert_eq!(attempt.poll(true).unwrap(), None);
        assert_eq!(attempt.decoder_replay(7_000_000), DecoderReplay::RetryGroup);
    }

    #[test]
    fn decoder_recovery_advances_before_flushing_and_opening() {
        assert_eq!(
            recovery_control_order(true).collect::<Vec<_>>(),
            vec![
                RecoveryControl::Pause,
                RecoveryControl::Advance,
                RecoveryControl::Flush,
                RecoveryControl::Open,
            ]
        );
        assert_eq!(
            recovery_control_order(false).collect::<Vec<_>>(),
            vec![
                RecoveryControl::Advance,
                RecoveryControl::Flush,
                RecoveryControl::Open,
            ]
        );
    }

    #[test]
    fn streaming_recovery_rewinds_from_the_current_packet() {
        assert_eq!(
            streaming_recovery_plan(58_440_000, true, false),
            StreamingRecoveryPlan {
                resume_pts_us: 58_440_000,
                rebase_playback: true,
            },
            "a playing stream must replay the preceding keyframe and rebase its clock"
        );
        assert_eq!(
            streaming_recovery_plan(58_440_000, false, false),
            StreamingRecoveryPlan {
                resume_pts_us: 58_440_000,
                rebase_playback: false,
            },
            "seek pre-roll must replay its keyframe without starting the clock early"
        );
    }

    #[test]
    fn display_size_accounts_for_sample_aspect_ratio() {
        let geometry = TerminalGeometry::with_cell_size(100, 40, 10, 20);
        assert_eq!(display_size(640, 360, 1, 1, 1.0, geometry), (64, 18));
        assert_eq!(display_size(320, 360, 2, 1, 1.0, geometry), (64, 18));
    }

    #[test]
    fn full_window_layout_reserves_status_row_and_centers_video() {
        let geometry = TerminalGeometry::with_cell_size(100, 40, 10, 20);
        let media = media_geometry(geometry, true);
        assert_eq!(media.rows, 39);
        assert_eq!(centered_origin(media, 64, 18), (18, 10));
        assert_eq!(media_geometry(geometry, false), geometry);
    }

    #[test]
    fn audio_prebuffer_wait_finishes_on_failure() {
        let progress = AudioProgress::default();
        progress.finish(true);
        assert!(progress.snapshot().failed);
    }

    #[test]
    fn audio_progress_records_the_absolute_recovery_boundary() {
        let progress = AudioProgress::default();
        progress.observe(4_000_000, 20_000);
        progress.observe(4_020_000, 20_000);

        let state = progress.snapshot();
        assert_eq!(state.buffered_us, 40_000);
        assert_eq!(state.last_submitted_end_pts_us, Some(4_040_000));
    }

    #[test]
    fn paused_presenter_audio_holds_the_pending_packet_until_resume() {
        let pause = Arc::new(AudioPause::default());
        let stop = Arc::new(AtomicBool::new(false));
        pause.pause();
        let worker_pause = pause.clone();
        let worker_stop = stop.clone();
        let (ready_sender, ready_receiver) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            ready_sender.send(()).unwrap();
            worker_pause.wait_until_resumed(&worker_stop);
            4_020_000
        });

        ready_receiver.recv().unwrap();
        thread::sleep(Duration::from_millis(20));
        assert!(
            !worker.is_finished(),
            "the producer advanced its pending packet across PAUSE"
        );

        pause.resume();
        assert_eq!(worker.join().unwrap(), 4_020_000);
    }

    #[test]
    fn pause_resume_and_completion_keep_the_audio_channel_alive() {
        use vivid_protocol::messages;
        use vivid_sdk::testing::{ROOT_SECRET_HEX, TestPresenter};

        let presenter = TestPresenter::start(80, 24).unwrap();
        let producer = vivid_sdk::ProducerConfig {
            endpoint_control: Some(presenter.endpoint().to_owned()),
            endpoint_realtime: Some(presenter.endpoint().to_owned()),
            endpoint_bulk: Some(presenter.endpoint().to_owned()),
            authentication: vivid_sdk::ProducerAuthentication::root_hex(ROOT_SECRET_HEX).unwrap(),
            ..Default::default()
        };
        let mut session = vivid_sdk::Session::connect(producer).unwrap();
        let surface = session
            .create_surface(
                video_surface(
                    session.info().root_context_id,
                    51,
                    Path::new("pause-test.webm"),
                    1,
                    1,
                ),
                &RequestMetadata::default(),
            )
            .unwrap();
        let mut opus_head = b"OpusHead".to_vec();
        opus_head.extend_from_slice(&[1, 2, 0, 0, 0x80, 0xbb, 0, 0, 0, 0, 0]);
        let maximum_record_body = vivid_protocol::media::audio_body_len(4_096).unwrap();
        let audio = session
            .create_track(
                TrackConfiguration {
                    direction: Default::default(),
                    context_id: surface.context_id(),
                    surface_id: surface.id(),
                    track_id: 52,
                    slot: SLOT_AUDIO,
                    mode: TrackMode::Timed,
                    lane: LaneClass::Realtime,
                    maximum_record_body,
                    maximum_rate_millihertz: 50_000,
                    maximum_encoded_bits_per_second: 512_000,
                    maximum_records_per_second: 50,
                    maximum_inflight_body_bytes: u64::from(maximum_record_body) * 4,
                    kind: KindConfiguration::Audio(vivid_sdk::AudioConfiguration {
                        codec: "opus".into(),
                        packetization: vivid_protocol::media::AUDIO_PACKETIZATION_OPUS.into(),
                        extradata: opus_head,
                        sample_rate: 48_000,
                        channels: 2,
                        channel_mask: 3,
                        maximum_access_unit_bytes: 4_096,
                        codec_string: Some("opus".into()),
                    }),
                    target_latency_us: 0,
                    maximum_latency_us: MAXIMUM_LATENCY_US,
                    retained_pixel_charge: 0,
                },
                &RequestMetadata::default(),
            )
            .unwrap();
        let channel = session.open_track_channel(&audio).unwrap();
        let generation_before = audio.channel_generation();
        let origin_us = 4_000_000_i64;
        let mut timeline = PlaybackTimeline::new(2_000_000);
        let audio_pause = AudioPause::default();
        timeline.started();

        // This transport fixture does not implement physical clock observations. Seed a frozen
        // presenter observation here; the Vivido/virtual-presenter tests cover its source.
        pause_video_outputs(
            &mut session,
            &audio,
            Some(PresenterAudioControl {
                track: &audio,
                producer_pause: Some(&audio_pause),
            }),
            None,
        )
        .unwrap();
        timeline.pause();
        timeline.seek(1_750_000);
        assert!(
            *audio_pause
                .paused
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            "the presenter-audio producer kept advancing after PAUSE"
        );
        let held_us = timeline.current_us();
        let mut paused_seek = Some(PausedSeekPreRoll::new(
            origin_us.saturating_add(i64::try_from(held_us).unwrap()),
        ));
        let mut client = VividClient::from_session(session);
        toggle_video_pause(
            &mut client,
            &audio,
            Some(PresenterAudioControl {
                track: &audio,
                producer_pause: Some(&audio_pause),
            }),
            &mut LocalVideoAudio::default(),
            VideoPauseState {
                timeline: &mut timeline,
                paused_seek: Some(&mut paused_seek),
            },
            origin_us,
            true,
        )
        .unwrap();
        assert!(
            !*audio_pause
                .paused
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            "the presenter-audio producer did not resume after PLAY"
        );
        assert!(
            paused_seek.is_none(),
            "resume left a paused target re-prime armed to issue a later PAUSE"
        );

        let controls = presenter.observed();
        let pause = &controls[controls.len() - 2];
        let play = &controls[controls.len() - 1];
        assert_eq!(
            (pause.record_type, pause.object_id),
            (messages::PAUSE, audio.id())
        );
        assert_eq!(
            (play.record_type, play.object_id),
            (messages::PLAY, audio.id())
        );
        assert_eq!(
            play.payload
                .iter()
                .find_map(|(key, value)| (*key == 3).then(|| value.as_i64()).flatten()),
            Some(origin_us.saturating_add(i64::try_from(held_us).unwrap()))
        );
        assert_eq!(audio.channel_generation(), generation_before);
        let channel = Arc::new(channel);
        let channel_lifetime = Arc::downgrade(&channel);
        let draining =
            DrainedPresenterAudio::finish(audio.clone(), Arc::new(AtomicU64::new(0)), channel)
                .unwrap();
        assert!(
            channel_lifetime.upgrade().is_some(),
            "sending EOS must not close the channel before playback drains"
        );
        drop(draining);
        assert!(channel_lifetime.upgrade().is_none());

        // This transport-only presenter normally answers QUERY_TRACK with OK. Withhold that
        // reply across GOODBYE to exercise cancellation and joining of the pending observer.
        let requests_before = presenter.observed().len();
        presenter.script().drop_reply(messages::OK, 1);
        assert!(!client.poll_clock_started(&audio, 1).unwrap());
        let deadline = Instant::now() + Duration::from_secs(2);
        while !presenter.observed()[requests_before..]
            .iter()
            .any(|r| r.record_type == messages::QUERY_TRACK)
        {
            assert!(
                Instant::now() < deadline,
                "presenter did not receive clock query"
            );
            thread::sleep(Duration::from_millis(2));
        }
        let (closed, completed) = std::sync::mpsc::channel();
        let cancel = client.cancel_handle();
        let closer = thread::spawn(move || {
            let _ = closed.send(client.close());
        });
        let result = completed.recv_timeout(Duration::from_secs(3));
        if result.is_err() {
            cancel();
        }
        closer.join().unwrap();
        result
            .expect("session close waited for the withheld status")
            .unwrap();
    }

    #[test]
    fn repeated_seeks_preserve_audio_gain_and_advance_before_flush() {
        use vivid_sdk::testing::{ROOT_SECRET_HEX, TestPresenter};

        let presenter = TestPresenter::start(80, 24).unwrap();
        let mut producer = vivid_sdk::ProducerConfig {
            endpoint_control: Some(presenter.endpoint().to_owned()),
            endpoint_realtime: Some(presenter.endpoint().to_owned()),
            endpoint_bulk: Some(presenter.endpoint().to_owned()),
            authentication: vivid_sdk::ProducerAuthentication::root_hex(ROOT_SECRET_HEX).unwrap(),
            ..Default::default()
        };
        producer
            .optional_profiles
            .push(vivid_protocol::registry::AUDIO_GAIN.into());
        producer.optional_profiles.sort();
        let mut session = vivid_sdk::Session::connect(producer).unwrap();
        let surface = session
            .create_surface(
                video_surface(
                    session.info().root_context_id,
                    41,
                    Path::new("seek-test.webm"),
                    1,
                    1,
                ),
                &RequestMetadata::default(),
            )
            .unwrap();
        let mut opus_head = b"OpusHead".to_vec();
        opus_head.extend_from_slice(&[1, 2, 0, 0, 0x80, 0xbb, 0, 0, 0, 0, 0]);
        let maximum_record_body = vivid_protocol::media::audio_body_len(4_096).unwrap();
        let track = session
            .create_track(
                TrackConfiguration {
                    direction: Default::default(),
                    context_id: surface.context_id(),
                    surface_id: surface.id(),
                    track_id: 42,
                    slot: SLOT_AUDIO,
                    mode: TrackMode::Timed,
                    lane: LaneClass::Realtime,
                    maximum_record_body,
                    maximum_rate_millihertz: 50_000,
                    maximum_encoded_bits_per_second: 512_000,
                    maximum_records_per_second: 50,
                    maximum_inflight_body_bytes: u64::from(maximum_record_body) * 4,
                    kind: KindConfiguration::Audio(vivid_sdk::AudioConfiguration {
                        codec: "opus".into(),
                        packetization: vivid_protocol::media::AUDIO_PACKETIZATION_OPUS.into(),
                        extradata: opus_head,
                        sample_rate: 48_000,
                        channels: 2,
                        channel_mask: 3,
                        maximum_access_unit_bytes: 4_096,
                        codec_string: Some("opus".into()),
                    }),
                    target_latency_us: 0,
                    maximum_latency_us: MAXIMUM_LATENCY_US,
                    retained_pixel_charge: 0,
                },
                &RequestMetadata::default(),
            )
            .unwrap();
        let mut channel = Arc::new(session.open_track_channel(&track).unwrap());
        let packet_ids = AtomicU64::new(0);
        session
            .set_audio_gain(&track, vivid_sdk::AudioGain::from_percent(35).unwrap())
            .unwrap();
        channel
            .send_audio(AudioPacket {
                epoch: 1,
                packet_id: next_audio_packet_id(&packet_ids).unwrap(),
                pts_us: 0,
                dts_us: 0,
                duration_us: 20_000,
                trim_start_samples: 0,
                trim_end_samples: 0,
                data: &[0],
            })
            .unwrap();

        for epoch in 2..=7 {
            session
                .advance_channel(&track, 1, &RequestMetadata::default())
                .unwrap();
            session.flush(&track, epoch).unwrap();
            let replacement = Arc::new(session.open_track_channel(&track).unwrap());
            let retired = std::mem::replace(&mut channel, replacement);
            retired.close().unwrap();
            drop(retired);
            channel
                .send_audio(AudioPacket {
                    epoch,
                    packet_id: next_audio_packet_id(&packet_ids).unwrap(),
                    pts_us: i64::from(epoch) * 20_000,
                    dts_us: i64::from(epoch) * 20_000,
                    duration_us: 20_000,
                    trim_start_samples: 0,
                    trim_end_samples: 0,
                    data: &[0],
                })
                .unwrap();
        }

        assert_eq!(track.id(), 42);
        assert_eq!(track.channel_generation(), ChannelGeneration::new(7));
        assert_eq!(packet_ids.load(Ordering::Relaxed), 7);

        let maximum_video_body = vivid_protocol::media::video_body_len(16).unwrap();
        let video = session
            .create_track(
                TrackConfiguration {
                    direction: Default::default(),
                    context_id: surface.context_id(),
                    surface_id: surface.id(),
                    track_id: 43,
                    slot: SLOT_VIDEO,
                    mode: TrackMode::Timed,
                    lane: LaneClass::Bulk,
                    maximum_record_body: maximum_video_body,
                    maximum_rate_millihertz: 30_000,
                    maximum_encoded_bits_per_second: 1_000_000,
                    maximum_records_per_second: 30,
                    maximum_inflight_body_bytes: u64::from(maximum_video_body) * 2,
                    kind: KindConfiguration::Video(VideoConfiguration {
                        codec: "av1".into(),
                        packetization: "av1-low-overhead-tu-v1".into(),
                        extradata: vec![],
                        coded_width: 1,
                        coded_height: 1,
                        profile: 0,
                        level: 0,
                        maximum_reorder_depth: 1,
                        color_primaries: 1,
                        transfer: 1,
                        matrix: 0,
                        signal_range: 1,
                        aspect_numerator: 1,
                        aspect_denominator: 1,
                        maximum_access_unit_bytes: 16,
                        codec_string: None,
                        decoder_configuration: None,
                    }),
                    target_latency_us: 0,
                    maximum_latency_us: MAXIMUM_LATENCY_US,
                    retained_pixel_charge: 1,
                },
                &RequestMetadata::default(),
            )
            .unwrap();
        let mut video_channel = Arc::new(session.open_track_channel(&video).unwrap());
        replace_video_channel(
            &mut session,
            &video,
            &mut video_channel,
            2,
            false,
            vivid_protocol::registry::channel_advance_reason::TIMELINE_DISCONTINUITY,
            &RequestMetadata::default(),
        )
        .unwrap();
        prime_video_seek(&mut session, &video, 7_000_000).unwrap();

        let observed = presenter.observed();
        assert_eq!(
            observed
                .iter()
                .filter(|request| {
                    request.object_id == track.id()
                        && request.record_type == vivid_protocol::messages::CREATE_TRACK
                })
                .count(),
            1
        );
        assert_eq!(
            observed
                .iter()
                .filter(|request| {
                    request.object_id == track.id()
                        && request.record_type == vivid_protocol::messages::ADVANCE_CHANNEL
                })
                .count(),
            6
        );
        assert_eq!(
            observed
                .iter()
                .filter(|request| {
                    request.object_id == track.id()
                        && request.record_type == vivid_protocol::messages::SET_AUDIO_GAIN
                })
                .count(),
            1
        );
        assert_eq!(
            observed
                .iter()
                .filter(|request| {
                    request.object_id == video.id()
                        && matches!(
                            request.record_type,
                            vivid_protocol::messages::ADVANCE_CHANNEL
                                | vivid_protocol::messages::FLUSH
                                | vivid_protocol::messages::PLAY
                                | vivid_protocol::messages::PAUSE
                        )
                })
                .map(|request| request.record_type)
                .collect::<Vec<_>>(),
            vec![
                vivid_protocol::messages::ADVANCE_CHANNEL,
                vivid_protocol::messages::FLUSH,
                vivid_protocol::messages::PLAY,
                vivid_protocol::messages::PAUSE,
            ],
            "a seek publishes its target and immediately freezes that clock on it"
        );
        let seek_play = observed
            .iter()
            .find(|request| {
                request.object_id == video.id()
                    && request.record_type == vivid_protocol::messages::PLAY
            })
            .unwrap();
        assert_eq!(
            seek_play
                .payload
                .iter()
                .find(|(key, _)| *key == 3)
                .and_then(|(_, value)| value.as_i64()),
            Some(7_000_000)
        );
        assert!(presenter.destroys().is_empty());
        drop(video_channel);
        drop(channel);
        session.close().unwrap();
    }

    #[test]
    fn destroyed_replacement_audio_is_treated_as_optional_track_loss() {
        let destroyed = io::Error::new(io::ErrorKind::NotFound, "track is destroyed");
        assert!(destroyed_audio_track(&destroyed));
        assert!(!destroyed_audio_track(&io::Error::other("control failed")));
        assert!(unavailable_audio_lifecycle(6));
        assert!(unavailable_audio_lifecycle(7));
        assert!(!unavailable_audio_lifecycle(1));
    }

    #[test]
    fn audio_completion_wait_keeps_servicing_recovery_and_ui_events() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_gate = gate.clone();
        let worker = thread::spawn(move || {
            let (lock, changed) = &*worker_gate;
            let released = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let _released = changed
                .wait_while(released, |released| !*released)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        });
        let mut polls = 0;
        let event = wait_for_worker_or_event(&worker, || {
            polls += 1;
            Ok((polls == 2).then_some(7_u64))
        })
        .unwrap();
        assert_eq!(event, Some(7));
        assert!(!worker.is_finished());

        let (lock, changed) = &*gate;
        *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        changed.notify_all();
        worker.join().unwrap();
    }

    #[test]
    fn playback_completion_wait_requests_are_protocol_bounded() {
        let long_wait = PLAYBACK_COMPLETION_GRACE.saturating_add(Duration::from_secs(90));
        assert!(timeout_us(long_wait) > MAX_TRACK_WAIT_TIMEOUT_US);
        assert_eq!(
            timeout_us(long_wait.min(Duration::from_micros(MAX_TRACK_WAIT_TIMEOUT_US))),
            MAX_TRACK_WAIT_TIMEOUT_US
        );
        assert_eq!(timeout_us(Duration::from_nanos(1)).max(1), 1);
    }
}
