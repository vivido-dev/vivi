//! Authenticated producer playback across native host retirement.

// Rust guideline compliant 2026-10-07
use super::*;
use clap::Parser;
use std::{collections::HashMap, sync::Arc};
use vivid_sdk::presenter::{
    MediaConfig, NativeVectorHost, OuterMediaProjection, PaneMediaStatus, PresenterConfig,
    RelayMetrics, SocketListener, VirtualVivid,
};

pub(crate) fn fixture() -> (Arc<VirtualVivid>, NativeVectorHost) {
    fixture_with_media(MediaConfig::default())
}

pub(crate) fn fixture_with_media(media: MediaConfig) -> (Arc<VirtualVivid>, NativeVectorHost) {
    let presenter = Arc::new(
        VirtualVivid::start_configured_eventless(
            SocketListener::bind("tcp:127.0.0.1:0").unwrap(),
            PresenterConfig::terminal_with_overlay(media),
        )
        .unwrap(),
    );
    let mut host = NativeVectorHost::attach(presenter.clone(), "").unwrap();
    host.enable_audio().unwrap();
    host.use_test_audio_output().unwrap();
    host.use_test_synchronized_media().unwrap();
    for pane in [1, 2] {
        presenter.update_metrics(pane, 80, 24, (8, 16));
    }
    (presenter, host)
}

pub(crate) fn snapshot(presenter: &VirtualVivid, pane: u64) -> PaneMediaStatus {
    presenter.pane_status(
        pane,
        OuterMediaProjection {
            compatibility_revision: 0,
            apply_sequence: 0,
            bridge_instance_id: None,
            bridge_local_revision: 0,
            attachment_generations: &HashMap::new(),
        },
        RelayMetrics::default(),
    )
}

pub(crate) fn until(check: impl FnMut() -> bool) {
    until_named("native recovery", check);
}
fn until_named(label: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !check() {
        assert!(
            Instant::now() < deadline,
            "native producer recovery timed out: {label}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn wav() -> (tempfile::TempDir, std::path::PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("recovery.wav");
    let mut data = crate::audio_player::pcm_wav()[..44].to_vec();
    // Three seconds of deterministic 48 kHz stereo silence need no native device.
    let bytes = 48_000_u32 * 2 * 2 * 3;
    data[4..8].copy_from_slice(&(36 + bytes).to_le_bytes());
    data[22..24].copy_from_slice(&2_u16.to_le_bytes());
    data[24..28].copy_from_slice(&48_000_u32.to_le_bytes());
    data[28..32].copy_from_slice(&192_000_u32.to_le_bytes());
    data[32..34].copy_from_slice(&4_u16.to_le_bytes());
    data[40..44].copy_from_slice(&bytes.to_le_bytes());
    data.resize(44 + bytes as usize, 0);
    std::fs::write(&path, data).unwrap();
    (directory, path)
}

struct Prepared {
    client: VividClient,
    surface: vivid_sdk::Surface,
    track: Track,
    blank: Option<Track>,
    pane: BlankPane,
}
fn prepare(presenter: &VirtualVivid, pane: u64, path: &Path) -> Prepared {
    let secret = presenter.issue_pane_capability(pane).unwrap();
    let mut producer = vivid_sdk::ProducerConfig {
        endpoint_control: Some(presenter.endpoint()),
        authentication: vivid_sdk::ProducerAuthentication::root_hex(&secret).unwrap(),
        ..Default::default()
    };
    producer
        .optional_profiles
        .push(vivid_protocol::registry::AUDIO_GAIN.into());
    producer.optional_profiles.sort();
    producer.optional_profiles.dedup();
    let session = vivid_sdk::Session::connect(producer).unwrap();
    assert!(session.supports(vivid_protocol::registry::TIMED_MEDIA_SYNC));
    let mut client = VividClient::from_session(session);
    let context = client.info().root_context_id;
    let surface_id = client.allocate_id().unwrap();
    let node_id = client.allocate_id().unwrap();
    let surface = client
        .create_surface(
            audio_surface(context, surface_id, path, BLANK_WIDTH, BLANK_HEIGHT),
            &RequestMetadata::default(),
        )
        .unwrap();
    let node = place_full_window_surface(&mut client, &surface, node_id, 0, 0, 40, 12).unwrap();
    let blank = Some(blank_track(&mut client, &surface).unwrap());
    let track =
        setup_audio_track(&mut client, &surface, &AudioDemuxer::inspect(path).unwrap()).unwrap();
    Prepared {
        client,
        surface,
        track,
        blank,
        pane: BlankPane {
            node,
            column: 0,
            row: 0,
            columns: 40,
            rows: 12,
            layout: Layout::FullWindow,
        },
    }
}

struct Running {
    input: Arc<PaneInput>,
    original: Track,
    cancel: Arc<dyn Fn() + Send + Sync>,
    worker: Option<thread::JoinHandle<Result<(VividClient, Track), String>>>,
}
impl Running {
    fn spawn(prepared: Prepared, path: std::path::PathBuf) -> Self {
        let original = prepared.track.clone();
        let cancel = prepared.client.cancel_handle();
        let input = Arc::new(PaneInput::idle());
        let commands = input.clone();
        let worker = thread::spawn(move || {
            let Prepared {
                mut client,
                surface,
                mut track,
                mut blank,
                mut pane,
            } = prepared;
            let config = Config::try_parse_from(["vivi", path.to_str().unwrap()]).unwrap();
            let info = AudioDemuxer::inspect(&path).unwrap();
            let ui = PlaybackUi::pane(&commands, info.duration_us);
            stream_with_controls(
                &config,
                &mut client,
                &path,
                &info,
                &surface,
                &mut track,
                &mut blank,
                &mut pane,
                Some(&ui),
            )
            .map_err(|error| error.to_string())?;
            Ok((client, track))
        });
        Self {
            input,
            original,
            cancel,
            worker: Some(worker),
        }
    }
    fn command(&self, command: Command) {
        assert!(self.input.command_for_test(command));
    }
    fn assert_running(&mut self) {
        if self.worker.as_ref().unwrap().is_finished() {
            let result = self.worker.take().unwrap().join().unwrap();
            panic!(
                "producer stopped before recovery readiness: {:?}",
                result.err()
            );
        }
    }
    fn finish(mut self, mut host: Option<&mut NativeVectorHost>) -> (VividClient, Track) {
        until(|| {
            if let Some(host) = &mut host {
                host.poll();
            }
            self.worker.as_ref().unwrap().is_finished()
        });
        self.worker.take().unwrap().join().unwrap().unwrap()
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.input.command_for_test(Command::Quit);
            (self.cancel)();
            let _ = worker.join();
        }
    }
}

#[test]
fn streaming_audio_recreates_a_lost_track_without_replacing_its_surface_or_peer() {
    let (_directory, path) = wav();
    let (presenter, mut host) = fixture();
    let peer = prepare(&presenter, 2, &path);
    let running = Running::spawn(prepare(&presenter, 1, &path), path);
    assert_eq!(running.original.id(), peer.track.id());
    assert_eq!(running.original.context_id(), peer.track.context_id());
    assert_eq!(running.original.surface_id(), peer.track.surface_id());
    assert!(host.use_test_synchronized_media().is_err());
    until(|| {
        host.poll();
        snapshot(&presenter, 1).tracks.iter().any(|track| {
            track.kind == "audio"
                && track.milestones & vivid_protocol::track::MILESTONE_CLOCK_STARTED != 0
        })
    });
    let before = snapshot(&presenter, 1);
    drop(host);
    until(|| {
        running
            .original
            .playback_hold()
            .is_some_and(|hold| hold.held && hold.recovery_required)
    });
    let peer_before = snapshot(&presenter, 2);
    let mut replacement = NativeVectorHost::attach_replacement(presenter.clone(), "").unwrap();
    replacement.set_visible(1, true).unwrap();
    let (client, track) = running.finish(Some(&mut replacement));
    let status = client.query_track(&track).unwrap();
    assert_eq!(status.lifecycle, 1);
    assert_ne!(
        status.milestones & vivid_protocol::track::MILESTONE_BUFFERED_ENDED,
        0
    );
    assert!(status.media_epoch > 1);
    assert!(!status.playback_hold.unwrap().recovery_required);
    let after = snapshot(&presenter, 1);
    assert_eq!(after.nodes, before.nodes);
    assert_eq!(after.surfaces.len(), 1);
    assert_eq!(after.surfaces[0].surface_id, before.surfaces[0].surface_id);
    assert_eq!(snapshot(&presenter, 2).nodes, peer_before.nodes);
    assert_eq!(peer.client.query_track(&peer.track).unwrap().lifecycle, 6);
    assert_eq!(
        peer.client
            .query_track(peer.blank.as_ref().unwrap())
            .unwrap()
            .lifecycle,
        1
    );
    assert!(peer.client.query_surface(&peer.surface).is_ok());
    client.close().unwrap();
    peer.client.close().unwrap();
}

#[test]
fn paused_replacement_preserves_seek_and_gain_without_starting_a_callback() {
    let (_directory, path) = wav();
    let (presenter, mut host) = fixture();
    let mut running = Running::spawn(prepare(&presenter, 1, &path), path);
    until_named("initial clock", || {
        host.poll();
        snapshot(&presenter, 1).tracks.iter().any(|track| {
            track.kind == "audio"
                && track.milestones & vivid_protocol::track::MILESTONE_CLOCK_STARTED != 0
        })
    });
    drop(host);
    until_named("retirement hold", || {
        running
            .original
            .playback_hold()
            .is_some_and(|hold| hold.held && hold.recovery_required)
    });
    running.command(Command::TogglePause);
    running.command(Command::VolumeBy(50));
    running.command(Command::SeekTo(500_000));
    until_named("commands consumed", || {
        !running.input.commands_pending_for_test()
    });
    let mut replacement = NativeVectorHost::attach_replacement(presenter.clone(), "").unwrap();
    replacement.set_visible(1, true).unwrap();
    until_named("paused output ready", || {
        running.assert_running();
        replacement.poll();
        snapshot(&presenter, 1).tracks.iter().any(|track| {
            track.kind == "audio"
                && track.epoch > 1
                && track.milestones & MILESTONE_OUTPUT_READY != 0
        })
    });
    thread::sleep(Duration::from_millis(100));
    replacement.poll();
    let audio = snapshot(&presenter, 1)
        .tracks
        .into_iter()
        .find(|track| track.kind == "audio")
        .unwrap();
    assert_eq!(
        audio.milestones & vivid_protocol::track::MILESTONE_CLOCK_STARTED,
        0
    );
    running.command(Command::TogglePause);
    until_named("resumed clock", || {
        running.assert_running();
        replacement.poll();
        snapshot(&presenter, 1).tracks.iter().any(|track| {
            track.kind == "audio"
                && track.epoch > 1
                && track.milestones & vivid_protocol::track::MILESTONE_CLOCK_STARTED != 0
        })
    });
    let (client, track) = running.finish(Some(&mut replacement));
    let status = client.query_track(&track).unwrap();
    assert_eq!(
        status.audio_gain,
        Some(vivid_sdk::AudioGain::from_percent(150).unwrap())
    );
    let clock = status
        .playback_state
        .unwrap()
        .into_iter()
        .find(|(key, _)| *key == 4)
        .unwrap()
        .1;
    assert!(clock.as_i64().unwrap() >= 500_000);
    client.close().unwrap();
}

#[test]
fn quit_while_the_frontend_is_unavailable_does_not_wait_for_a_replacement() {
    let (_directory, path) = wav();
    let (presenter, mut host) = fixture();
    let running = Running::spawn(prepare(&presenter, 1, &path), path);
    until(|| {
        host.poll();
        snapshot(&presenter, 1).tracks.iter().any(|track| {
            track.kind == "audio"
                && track.milestones & vivid_protocol::track::MILESTONE_CLOCK_STARTED != 0
        })
    });
    drop(host);
    until(|| {
        running
            .original
            .playback_hold()
            .is_some_and(|hold| hold.held)
    });
    running.command(Command::Quit);
    let (client, track) = running.finish(None);
    assert_eq!(client.query_track(&track).unwrap().media_epoch, 1);
    client.close().unwrap();
}

#[test]
fn explicit_seek_overrides_the_retired_clock_before_replacement_media_opens() {
    let (_directory, path) = wav();
    let (presenter, host) = fixture();
    let mut prepared = prepare(&presenter, 1, &path);
    let old = prepared.track.clone();
    prepared.client.flush(&prepared.track, 1).unwrap();
    let channel = prepared.client.open_track_channel(&prepared.track).unwrap();
    prepared
        .client
        .activate_tracks(
            &prepared.surface,
            &[SlotBinding {
                slot: SLOT_AUDIO,
                track_id: prepared.track.id(),
                expected_channel_generation: prepared.track.channel_generation(),
                required_milestone: vivid_protocol::track::MILESTONE_CHANNEL_ACCEPTED,
            }],
            &RequestMetadata::default(),
        )
        .unwrap();
    for packet in 1..=6 {
        channel
            .send_audio(vivid_protocol::media::AudioPacket {
                epoch: 1,
                packet_id: packet,
                pts_us: (packet as i64 - 1) * 20_000,
                dts_us: (packet as i64 - 1) * 20_000,
                duration_us: 0,
                trim_start_samples: 0,
                trim_end_samples: 0,
                data: &[0; 3840],
            })
            .unwrap();
    }
    crate::client::play(
        &mut prepared.client,
        &prepared.track,
        0,
        100_000,
        MAXIMUM_LATENCY_US,
    )
    .unwrap();
    prepared
        .client
        .wait_track(
            &prepared.track,
            TrackWaitCondition::MilestoneSet,
            Some(vivid_protocol::track::MILESTONE_CLOCK_STARTED),
            5_000_000,
        )
        .unwrap();
    drop(host);
    let mut state = recovery::PlaybackState::new();
    state.timeline.pause();
    state.requested_seek = Some(500_000);
    state.volume_percent = 150;
    let mut replacement = NativeVectorHost::attach_replacement(presenter.clone(), "").unwrap();
    replacement.set_visible(1, true).unwrap();
    let config = Config::try_parse_from(["vivi", path.to_str().unwrap()]).unwrap();
    assert!(
        recovery::recover(
            &config,
            &mut prepared.client,
            &AudioDemuxer::inspect(&path).unwrap(),
            &prepared.surface,
            &mut prepared.track,
            &mut prepared.pane,
            None,
            &mut state
        )
        .unwrap()
    );
    assert_eq!(state.timeline.current_us(), 500_000);
    assert!(state.timeline.is_paused() && state.replacing);
    assert!(prepared.client.open_track_channel(&old).is_err());
    assert_eq!(
        prepared
            .client
            .query_track(&prepared.track)
            .unwrap()
            .audio_gain,
        Some(vivid_sdk::AudioGain::from_percent(150).unwrap())
    );
    assert!(prepared.client.query_surface(&prepared.surface).is_ok());
    let input = PaneInput::idle();
    let ui = PlaybackUi::pane(&input, None);
    assert!(input.command_for_test(Command::VolumeBy(50)));
    handle_commands(
        &mut prepared.client,
        &prepared.track,
        Some(&ui),
        &mut prepared.pane,
        config.zoom,
        &mut state.volume_percent,
        &mut state.muted,
        &mut state.timeline,
        &mut state.replacing,
        &mut state.hold_serial,
        &mut state.next_clock_poll,
        0,
        false,
        None,
    )
    .unwrap();
    assert_eq!(
        prepared
            .client
            .query_track(&prepared.track)
            .unwrap()
            .audio_gain,
        Some(vivid_sdk::AudioGain::from_percent(200).unwrap())
    );
    prepared.client.close().unwrap();
}
