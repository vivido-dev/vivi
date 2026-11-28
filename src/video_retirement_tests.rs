//! Real native linked playback and host-replacement conformance.

// Rust guideline compliant 2026-10-07
use super::*;
use crate::audio_streamer::native_recovery_tests::{fixture, snapshot, until};
use clap::Parser;
use vivid_sdk::presenter::NativeVectorHost;

fn display(host: &mut NativeVectorHost) {
    host.poll();
    for pane in [1, 2] {
        let frame = host.prepare(pane, 1.).unwrap();
        host.presented(&frame).unwrap();
    }
}

struct Playing {
    input: Arc<PaneInput>,
    cancel: Arc<dyn Fn() + Send + Sync>,
    worker: Option<thread::JoinHandle<Result<VividClient, String>>>,
}
impl Playing {
    fn start(presenter: &vivid_sdk::presenter::VirtualVivid, mute: bool) -> Self {
        Self::pane(presenter, 1, mute)
    }
    fn pane(presenter: &vivid_sdk::presenter::VirtualVivid, pane: u64, mute: bool) -> Self {
        Self::file(presenter, pane, mute, "recovery.webm")
    }
    fn file(
        presenter: &vivid_sdk::presenter::VirtualVivid,
        pane: u64,
        mute: bool,
        filename: &'static str,
    ) -> Self {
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
        let input = Arc::new(PaneInput::idle());
        let commands = input.clone();
        let cancel = session.cancel_handle();
        let worker = thread::spawn(move || {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(filename);
            let mut args = vec!["vivi", "--preview", path.to_str().unwrap(), "40", "12"];
            if mute {
                args.push("--mute");
            }
            let config = Config::try_parse_from(args).unwrap();
            let (_, pane) = config.preview_target().unwrap();
            let mut client = VividClient::from_session(session);
            play_in(&config, &mut client, &path, Some((&commands, pane)))
                .map_err(|error| error.to_string())?;
            Ok(client)
        });
        Self {
            input,
            cancel,
            worker: Some(worker),
        }
    }
    fn check(&mut self) {
        if self.worker.as_ref().unwrap().is_finished() {
            let result = self.worker.take().unwrap().join().unwrap();
            panic!(
                "video producer exited before expected readiness: {:?}",
                result.err()
            );
        }
    }
    fn finish(mut self, mut host: Option<&mut NativeVectorHost>) {
        until(|| {
            if let Some(host) = &mut host {
                display(host);
            }
            self.worker.as_ref().unwrap().is_finished()
        });
        self.worker
            .take()
            .unwrap()
            .join()
            .unwrap()
            .unwrap()
            .close()
            .unwrap();
    }
}
impl Drop for Playing {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.input.command_for_test(Command::Quit);
            (self.cancel)();
            let _ = worker.join();
        }
    }
}

#[test]
fn native_host_replacement_recovers_both_members_without_remounting_the_pane() {
    let (presenter, mut host) = fixture();
    let mut playing = Playing::start(&presenter, false);
    let initial_deadline = Instant::now() + Duration::from_secs(5);
    until(|| {
        display(&mut host);
        playing.check();
        let tracks = snapshot(&presenter, 1).tracks;
        assert!(
            Instant::now() < initial_deadline,
            "initial clock: {tracks:?}"
        );
        tracks.len() == 2
            && tracks
                .iter()
                .all(|track| track.milestones & vivid_protocol::track::MILESTONE_CLOCK_STARTED != 0)
    });
    let before = snapshot(&presenter, 1);
    drop(host);
    until(|| {
        playing.check();
        snapshot(&presenter, 1)
            .tracks
            .iter()
            .all(|track| track.lifecycle == "lost")
    });
    let mut replacement = NativeVectorHost::attach_replacement(presenter.clone(), "").unwrap();
    replacement.set_visible(1, true).unwrap();
    let recovery_deadline = Instant::now() + Duration::from_secs(5);
    until(|| {
        display(&mut replacement);
        playing.check();
        let tracks = snapshot(&presenter, 1).tracks;
        assert!(
            Instant::now() < recovery_deadline,
            "replacement clock: {tracks:?}"
        );
        tracks.len() == 2
            && tracks.iter().all(|track| {
                track.epoch > 1
                    && track.milestones & vivid_protocol::track::MILESTONE_CLOCK_STARTED != 0
            })
    });
    let resumed = snapshot(&presenter, 1);
    assert_eq!(resumed.nodes, before.nodes);
    assert_eq!(resumed.surfaces.len(), 1);
    assert_eq!(
        resumed.surfaces[0].surface_id,
        before.surfaces[0].surface_id
    );
    playing.finish(Some(&mut replacement));
}

#[test]
fn paused_linked_replacement_primes_both_members_without_starting_clocks() {
    let (presenter, mut host) = fixture();
    let mut playing = Playing::start(&presenter, false);
    until(|| {
        display(&mut host);
        playing.check();
        let tracks = snapshot(&presenter, 1).tracks;
        tracks.len() == 2
            && tracks
                .iter()
                .all(|track| track.milestones & vivid_protocol::track::MILESTONE_CLOCK_STARTED != 0)
    });
    drop(host);
    until(|| {
        playing.check();
        snapshot(&presenter, 1)
            .tracks
            .iter()
            .all(|track| track.lifecycle == "lost")
    });
    assert!(playing.input.command_for_test(Command::TogglePause));
    assert!(playing.input.command_for_test(Command::VolumeBy(50)));
    assert!(playing.input.command_for_test(Command::SeekTo(500_000)));
    until(|| {
        playing.check();
        !playing.input.commands_pending_for_test()
    });
    let mut replacement = NativeVectorHost::attach_replacement(presenter.clone(), "").unwrap();
    replacement.set_visible(1, true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    until(|| {
        display(&mut replacement);
        playing.check();
        let tracks = snapshot(&presenter, 1).tracks;
        assert!(Instant::now() < deadline, "paused replacement: {tracks:?}");
        tracks.len() == 2
            && tracks
                .iter()
                .all(|track| track.epoch > 1 && track.milestones & MILESTONE_OUTPUT_READY != 0)
    });
    thread::sleep(Duration::from_millis(100));
    display(&mut replacement);
    assert!(
        snapshot(&presenter, 1)
            .tracks
            .iter()
            .all(|track| track.milestones & vivid_protocol::track::MILESTONE_CLOCK_STARTED == 0)
    );
    assert!(playing.input.command_for_test(Command::TogglePause));
    until(|| {
        display(&mut replacement);
        playing.check();
        snapshot(&presenter, 1).tracks.iter().all(|track| {
            track.epoch > 1
                && track.milestones & vivid_protocol::track::MILESTONE_CLOCK_STARTED != 0
        })
    });
    playing.finish(Some(&mut replacement));
}

#[test]
fn video_only_replacement_restarts_with_its_software_clock() {
    let (presenter, mut host) = fixture();
    let mut playing = Playing::start(&presenter, true);
    until(|| {
        display(&mut host);
        playing.check();
        let tracks = snapshot(&presenter, 1).tracks;
        tracks.len() == 1
            && tracks[0].kind == "video"
            && tracks[0].milestones & vivid_protocol::track::MILESTONE_CLOCK_STARTED != 0
    });
    drop(host);
    until(|| {
        playing.check();
        snapshot(&presenter, 1)
            .tracks
            .iter()
            .all(|track| track.lifecycle == "lost")
    });
    let mut replacement = NativeVectorHost::attach_replacement(presenter.clone(), "").unwrap();
    replacement.set_visible(1, true).unwrap();
    until(|| {
        display(&mut replacement);
        playing.check();
        let tracks = snapshot(&presenter, 1).tracks;
        tracks.len() == 1
            && tracks[0].epoch > 1
            && tracks[0].milestones & vivid_protocol::track::MILESTONE_CLOCK_STARTED != 0
    });
    playing.finish(Some(&mut replacement));
}

#[test]
fn linked_playback_can_quit_before_a_frontend_replacement_exists() {
    let (presenter, mut host) = fixture();
    let mut playing = Playing::start(&presenter, false);
    until(|| {
        display(&mut host);
        playing.check();
        let tracks = snapshot(&presenter, 1).tracks;
        tracks.len() == 2
            && tracks
                .iter()
                .all(|track| track.milestones & vivid_protocol::track::MILESTONE_CLOCK_STARTED != 0)
    });
    drop(host);
    until(|| {
        playing.check();
        snapshot(&presenter, 1)
            .tracks
            .iter()
            .all(|track| track.lifecycle == "lost")
    });
    assert!(playing.input.command_for_test(Command::Quit));
    playing.finish(None);
    assert!(snapshot(&presenter, 1).tracks.is_empty());
    assert!(snapshot(&presenter, 1).surfaces.is_empty());
}

#[test]
fn one_device_failure_recovers_its_group_without_retiring_a_same_id_peer() {
    let (presenter, mut host) = fixture();
    let control = host.visibility_control(1).unwrap();
    let foreign = host.visibility_control(2).unwrap();
    let mut a = Playing::pane(&presenter, 1, false);
    let mut b = Playing::pane(&presenter, 2, false);
    until(|| {
        display(&mut host);
        a.check();
        b.check();
        [1, 2].into_iter().all(|pane| {
            let tracks = snapshot(&presenter, pane).tracks;
            tracks.len() == 2
                && tracks.iter().all(|track| {
                    track.milestones & vivid_protocol::track::MILESTONE_CLOCK_STARTED != 0
                })
        })
    });
    let before = snapshot(&presenter, 1);
    let peer = snapshot(&presenter, 2);
    assert!(b.input.command_for_test(Command::TogglePause));
    until(|| {
        display(&mut host);
        b.check();
        !b.input.commands_pending_for_test()
    });
    assert_eq!(
        before
            .tracks
            .iter()
            .map(|track| (track.context_id, track.surface_id, track.track_id))
            .collect::<Vec<_>>(),
        peer.tracks
            .iter()
            .map(|track| (track.context_id, track.surface_id, track.track_id))
            .collect::<Vec<_>>()
    );
    let audio = before
        .tracks
        .iter()
        .find(|track| track.kind == "audio")
        .unwrap();
    assert!(!foreign.stop_test_audio(
        audio.producer_id,
        audio.context_id,
        audio.surface_id,
        audio.track_id,
        audio.inner_channel_generation
    ));
    assert!(control.stop_test_audio(
        audio.producer_id,
        audio.context_id,
        audio.surface_id,
        audio.track_id,
        audio.inner_channel_generation
    ));
    until(|| {
        display(&mut host);
        a.check();
        b.check();
        snapshot(&presenter, 1)
            .tracks
            .iter()
            .any(|track| track.kind == "audio" && track.lifecycle == "lost")
    });
    assert!(control.recover_media());
    let deadline = Instant::now() + Duration::from_secs(5);
    until(|| {
        display(&mut host);
        a.check();
        b.check();
        let tracks = snapshot(&presenter, 1).tracks;
        assert!(Instant::now() < deadline, "device replacement: {tracks:?}");
        tracks.len() == 2
            && tracks.iter().all(|track| {
                track.epoch > 1
                    && track.milestones & vivid_protocol::track::MILESTONE_CLOCK_STARTED != 0
            })
    });
    assert_eq!(snapshot(&presenter, 1).nodes, before.nodes);
    let peer_after = snapshot(&presenter, 2);
    assert_eq!(peer_after.nodes, peer.nodes);
    assert!(
        peer_after
            .tracks
            .iter()
            .all(|track| track.epoch == 1 && track.lifecycle != "lost")
    );
    assert!(b.input.command_for_test(Command::TogglePause));
    a.finish(Some(&mut host));
    b.finish(Some(&mut host));
}

#[test]
fn linked_playback_survives_two_frontend_replacements() {
    let (presenter, mut host) = fixture();
    let old = host.visibility_control(1).unwrap();
    let mut playing = Playing::start(&presenter, false);
    for minimum in [1, 2, 3] {
        until(|| {
            display(&mut host);
            playing.check();
            let tracks = snapshot(&presenter, 1).tracks;
            tracks.len() == 2
                && tracks.iter().all(|track| {
                    track.epoch >= minimum
                        && track.milestones & vivid_protocol::track::MILESTONE_CLOCK_STARTED != 0
                })
        });
        if minimum != 3 {
            drop(host);
            host = NativeVectorHost::attach_replacement(presenter.clone(), "").unwrap();
            host.set_visible(1, true).unwrap();
        }
    }
    let audio = snapshot(&presenter, 1)
        .tracks
        .into_iter()
        .find(|track| track.kind == "audio")
        .unwrap();
    assert!(!old.stop_test_audio(
        audio.producer_id,
        audio.context_id,
        audio.surface_id,
        audio.track_id,
        audio.inner_channel_generation
    ));
    playing.finish(Some(&mut host));
}

#[test]
fn device_replacement_keeps_user_pause_and_seek_while_video_survives() {
    let (presenter, mut host) = fixture();
    let control = host.visibility_control(1).unwrap();
    let mut playing = Playing::start(&presenter, false);
    until(|| {
        display(&mut host);
        playing.check();
        let tracks = snapshot(&presenter, 1).tracks;
        tracks.len() == 2
            && tracks
                .iter()
                .all(|track| track.milestones & vivid_protocol::track::MILESTONE_CLOCK_STARTED != 0)
    });
    let has_user_gain = || {
        presenter
            .inspect_projection_snapshot_with_viewports(&[1].into(), &Default::default())
            .sources
            .iter()
            .any(|source| source.audio_gain == Some(effective_audio_gain(50, false)))
    };
    assert!(playing.input.command_for_test(Command::VolumeBy(-50)));
    until(|| {
        display(&mut host);
        playing.check();
        has_user_gain()
    });
    let audio = snapshot(&presenter, 1)
        .tracks
        .into_iter()
        .find(|track| track.kind == "audio")
        .unwrap();
    assert!(!control.stop_test_audio(
        audio.producer_id,
        audio.context_id,
        audio.surface_id,
        audio.track_id,
        audio.inner_channel_generation + 1
    ));
    assert!(control.stop_test_audio(
        audio.producer_id,
        audio.context_id,
        audio.surface_id,
        audio.track_id,
        audio.inner_channel_generation
    ));
    until(|| {
        display(&mut host);
        playing.check();
        snapshot(&presenter, 1)
            .tracks
            .iter()
            .any(|track| track.kind == "audio" && track.lifecycle == "lost")
    });
    assert!(playing.input.command_for_test(Command::TogglePause));
    assert!(playing.input.command_for_test(Command::SeekTo(500_000)));
    until(|| {
        display(&mut host);
        playing.check();
        !playing.input.commands_pending_for_test()
    });
    assert!(control.recover_media());
    let deadline = Instant::now() + Duration::from_secs(5);
    until(|| {
        display(&mut host);
        playing.check();
        let tracks = snapshot(&presenter, 1).tracks;
        assert!(
            Instant::now() < deadline,
            "paused device replacement: {tracks:?}"
        );
        tracks.len() == 2
            && tracks
                .iter()
                .all(|track| track.epoch > 1 && track.milestones & MILESTONE_OUTPUT_READY != 0)
    });
    thread::sleep(Duration::from_millis(100));
    display(&mut host);
    assert!(
        snapshot(&presenter, 1)
            .tracks
            .iter()
            .all(|track| track.milestones & vivid_protocol::track::MILESTONE_CLOCK_STARTED == 0)
    );
    assert!(has_user_gain(), "replacement audio lost the user's gain");
    assert!(playing.input.command_for_test(Command::TogglePause));
    playing.finish(Some(&mut host));
}

#[test]
fn replacement_advances_each_members_own_media_epoch() {
    let (presenter, mut host) = fixture();
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/recovery.webm");
    let info = VideoDemuxer::inspect(&path).unwrap();
    let secret = presenter.issue_pane_capability(1).unwrap();
    let mut client = VividClient::from_session(
        vivid_sdk::Session::connect(vivid_sdk::ProducerConfig {
            endpoint_control: Some(presenter.endpoint()),
            authentication: vivid_sdk::ProducerAuthentication::root_hex(&secret).unwrap(),
            ..Default::default()
        })
        .unwrap(),
    );
    let surface = client
        .create_surface(
            video_surface(1, 1, &path, info.width, info.height),
            &RequestMetadata::default(),
        )
        .unwrap();
    place_full_window_surface(&mut client, &surface, 2, 0, 0, 40, 12).unwrap();
    let video_configuration = video_track(&client, &surface, &info).unwrap();
    let audio_configuration = audio_track(&client, &surface, info.audio.as_ref().unwrap()).unwrap();
    let mut video = client
        .create_track(video_configuration, &RequestMetadata::default())
        .unwrap();
    let track = client
        .create_track(audio_configuration, &RequestMetadata::default())
        .unwrap();
    client.flush(&video, 5).unwrap();
    client.flush(&track, 42).unwrap();
    let mut channel = Arc::new(client.open_track_channel(&video).unwrap());
    let ac = Arc::new(client.open_track_channel(&track).unwrap());
    client
        .activate_tracks(
            &surface,
            &[(&video, SLOT_VIDEO), (&track, SLOT_AUDIO)].map(|(track, slot)| SlotBinding {
                slot,
                track_id: track.id(),
                expected_channel_generation: track.channel_generation(),
                required_milestone: vivid_protocol::track::MILESTONE_CHANNEL_ACCEPTED,
            }),
            &RequestMetadata::default(),
        )
        .unwrap();
    let recovery = Arc::new(AudioRecoveryTarget::default());
    let audio = spawn_presenter_audio(
        track,
        ac,
        Arc::new(AtomicU64::new(0)),
        &path,
        recovery.clone(),
        None,
        42,
        info.audio.as_ref().unwrap().maximum_records_per_second,
    )
    .unwrap();
    let mut retained = Some(retirement::AudioIdentity::capture(&audio));
    let mut demuxer = VideoDemuxer::open(&path).unwrap();
    demuxer.skip_audio();
    for packet_id in 1..=3 {
        let Some(EncodedMediaPacket::Video(packet)) = demuxer.next_media_packet().unwrap() else {
            panic!("fixture video missing");
        };
        channel
            .send_video(media::VideoPacket {
                epoch: 5,
                packet_id,
                pts_us: packet.pts_us,
                dts_us: packet.dts_us,
                duration_us: packet.duration_us,
                key: packet.key,
                data: &packet.data,
            })
            .unwrap();
    }
    crate::client::play(&mut client, &video, 0, 100_000, MAXIMUM_LATENCY_US).unwrap();
    until(|| {
        display(&mut host);
        client.query_track(&video).unwrap().milestones
            & vivid_protocol::track::MILESTONE_CLOCK_STARTED
            != 0
    });
    let mut metadata = None;
    retirement::fence(&mut client, &video, &channel, &mut metadata).unwrap();
    let group = metadata.as_ref().unwrap().causation_id.unwrap();
    let fenced_generation = video.channel_generation();
    retirement::fence(&mut client, &video, &channel, &mut metadata).unwrap();
    assert_eq!(video.channel_generation(), fenced_generation);
    assert_eq!(metadata.as_ref().unwrap().causation_id, Some(group));
    let sources = presenter
        .inspect_projection_snapshot_with_viewports(&[1].into(), &Default::default())
        .sources;
    assert_eq!(sources.len(), 2);
    assert!(
        sources
            .iter()
            .any(|source| source.key.track == video.id() && source.causation_id == Some(group))
    );
    drop(host);
    let mut replacement = NativeVectorHost::attach_replacement(presenter.clone(), "").unwrap();
    replacement.set_visible(1, true).unwrap();
    let mut epoch = 5;
    let (mut next, _) = seek_video_generation(
        &mut client,
        SeekTransition {
            path: &path,
            surface: &surface,
            video: &mut video,
            channel: &mut channel,
            demuxer: &mut demuxer,
            epoch: &mut epoch,
            target_pts: 0,
            gain: vivid_sdk::AudioGain::UNITY,
            was_paused: false,
            resume_ui: None,
            audio: SeekAudio::Running(Some(audio)),
            retained: &mut retained,
            metadata,
            recovery,
            local_audio: &mut LocalVideoAudio::default(),
        },
    )
    .unwrap();
    assert_eq!(client.query_track(&video).unwrap().media_epoch, 6);
    assert_eq!(
        client
            .query_track(&next.as_ref().unwrap().track)
            .unwrap()
            .media_epoch,
        43
    );
    // Decoder readiness can precede the startup reserve. Keep ingress moving
    // while native paused recovery still needs PCM or a target picture.
    pause_video_outputs(
        &mut client,
        &video,
        next.as_ref().map(PresenterAudioControl::running),
        None,
    )
    .unwrap();
    assert!(!*next.as_ref().unwrap().pause.paused.lock().unwrap());
    let mut timeline = PlaybackTimeline::new(0);
    timeline.pause();
    replacement.set_visible(1, false).unwrap();
    assert!(
        client
            .query_track(&video)
            .unwrap()
            .playback_hold
            .unwrap()
            .held
    );
    toggle_video_pause(
        &mut client,
        &video,
        next.as_ref().map(PresenterAudioControl::running),
        &mut LocalVideoAudio::default(),
        VideoPauseState {
            timeline: &mut timeline,
            paused_seek: None,
        },
        0,
        true,
    )
    .unwrap();
    assert!(!timeline.is_paused());
    assert!(
        snapshot(&presenter, 1)
            .tracks
            .iter()
            .all(|track| track.milestones & vivid_protocol::track::MILESTONE_CLOCK_STARTED == 0)
    );
    assert!(
        snapshot(&presenter, 1)
            .tracks
            .iter()
            .any(|track| track.kind == "video" && track.lifecycle == "playing")
    );
    cancel_presenter_audio(&mut client, &mut next);
    client.close().unwrap();
}

#[test]
fn linked_360p_starts_and_drains_with_the_compositors_64_mib_budget() {
    let (presenter, mut host) = crate::audio_streamer::native_recovery_tests::fixture_with_media(
        vivid_sdk::presenter::MediaConfig {
            aggregate_retained_bytes: 64 * 1024 * 1024,
            ..Default::default()
        },
    );
    let mut playing = Playing::file(&presenter, 1, false, "linked-360p.webm");
    until(|| {
        display(&mut host);
        playing.check();
        let tracks = snapshot(&presenter, 1).tracks;
        tracks.len() == 2
            && tracks
                .iter()
                .all(|track| track.milestones & vivid_protocol::track::MILESTONE_CLOCK_STARTED != 0)
    });
    assert!(playing.input.command_for_test(Command::TogglePause));
    assert!(playing.input.command_for_test(Command::SeekTo(500_000)));
    until(|| {
        display(&mut host);
        playing.check();
        let tracks = snapshot(&presenter, 1).tracks;
        tracks.len() == 2
            && tracks.iter().all(|track| {
                track.inner_channel_generation > 1
                    && track.test_position.as_ref().is_some_and(|p| {
                        !p.playing
                            && if track.kind == "audio" {
                                p.clock_pts_us == Some(500_000)
                            } else {
                                p.presented_pts_us >= 500_000
                            }
                    })
            })
    });
    assert!(playing.input.command_for_test(Command::TogglePause));
    playing.finish(Some(&mut host));
}
