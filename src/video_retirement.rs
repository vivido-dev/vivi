//! Linked native media retirement without replacing the owning surface.

// Rust guideline compliant 2026-10-07
use super::*;

pub(super) enum Step {
    Next,
    End,
    Quit,
}

pub(super) struct AudioIdentity {
    track: Track,
    packet_ids: Arc<AtomicU64>,
    rate: u64,
    epoch: u32,
}
impl AudioIdentity {
    pub(super) fn capture(audio: &PresenterAudio) -> Self {
        Self {
            track: audio.track.clone(),
            packet_ids: audio.packet_ids.clone(),
            rate: audio.records_per_second,
            epoch: 1,
        }
    }

    /// A packet error may have retired the sound track while video kept playing.
    /// An explicit seek can reopen the decoder at the new source position.
    pub(super) fn prepare_seek(
        &mut self,
        client: &mut VividClient,
        metadata: &RequestMetadata,
        gain: vivid_sdk::AudioGain,
    ) -> io::Result<AdvancedPresenterAudio> {
        let (configuration, _) = retire(client, &self.track, None, metadata)?;
        if let Some(mut configuration) = configuration {
            configuration.track_id = client.allocate_id()?;
            self.track = client.create_track(configuration, &RequestMetadata::default())?;
            if client.supports(vivid_protocol::registry::AUDIO_GAIN)
                && let Err(error) = client.set_audio_gain(&self.track, gain)
            {
                let _ = client.destroy_track(&self.track, &RequestMetadata::default());
                return Err(error);
            }
        }
        Ok(AdvancedPresenterAudio {
            track: self.track.clone(),
            packet_ids: self.packet_ids.clone(),
            records_per_second: self.rate,
        })
    }
}

pub(super) fn needs_restart(
    client: &vivid_sdk::Session,
    video: &Track,
    replacing: Option<u64>,
) -> bool {
    client.query_track(video).is_ok_and(|status| {
        status.playback_hold.is_some_and(|hold| {
            hold.recovery_required
                && (hold.held
                    || replacing.is_none_or(|serial| hold.serial > serial)
                    || status.lifecycle == 6
                    || hold.reasons
                        & (vivid_protocol::timed::HOLD_DETACHED
                            | vivid_protocol::timed::HOLD_DOWNSTREAM)
                        != 0)
        })
    })
}

pub(super) fn pending(video: &Track, replacing: Option<u64>) -> bool {
    video.playback_hold().is_some_and(|hold| {
        hold.recovery_required
            && (hold.held
                || replacing.is_none_or(|serial| hold.serial > serial)
                || hold.reasons
                    & (vivid_protocol::timed::HOLD_DETACHED
                        | vivid_protocol::timed::HOLD_DOWNSTREAM)
                    != 0)
    })
}

pub(super) fn fence(
    client: &mut VividClient,
    video: &Track,
    channel: &TrackChannel,
    pending: &mut Option<RequestMetadata>,
) -> io::Result<()> {
    let status = client.query_track(video)?;
    if status.lifecycle != 6 && channel.generation() == video.channel_generation() {
        // A blocked writer has to retire before detach completes. Its advance and the later
        // linked audio advance are halves of the same producer transaction, even when the
        // foreground bridge is replaced in between.
        let metadata = match pending {
            Some(metadata) => metadata,
            None => pending.insert(seek_request_metadata()?),
        };
        client.advance_channel(
            video,
            vivid_protocol::registry::channel_advance_reason::TIMELINE_DISCONTINUITY,
            metadata,
        )?;
    }
    Ok(())
}

pub(super) struct Resume {
    pub target: i64,
    pub geometry: Option<TerminalGeometry>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "Services the existing coordinator during backend loss"
)]
pub(super) fn wait(
    client: &mut VividClient,
    video: &Track,
    info: &VideoInfo,
    ui: Option<&PlaybackUi>,
    timeline: &mut PlaybackTimeline,
    volume: &mut u32,
    muted: &mut bool,
    node: &mut vivid_sdk::SceneNode,
    requested: Option<i64>,
) -> io::Result<Option<Resume>> {
    let origin = info.first_pts_us.unwrap_or(0);
    let mut seek = requested.map(|pts| pts.saturating_sub(origin).max(0) as u64);
    let mut geometry = None;
    loop {
        let hold = client
            .query_track(video)?
            .playback_hold
            .filter(|hold| hold.recovery_required)
            .ok_or_else(|| io::Error::other("native group recovery hold was withdrawn"))?;
        timeline.hold(
            true,
            if seek.is_none() {
                hold.position
                    .map(|p| p.pts_us.saturating_sub(origin).max(0) as u64)
            } else {
                None
            },
        );
        while let Some(event) = client.take_event()? {
            match event {
                vivid_sdk::SessionEvent::TargetChanged(payload) => {
                    client.apply_target_changed(&payload)?;
                    match TerminalGeometry::from_target_descriptor(&client.info().target_descriptor)
                    {
                        Ok(value) => geometry = Some(value),
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                        Err(error) => return Err(error),
                    }
                }
                vivid_sdk::SessionEvent::ConnectionClosed { diagnostic } => {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, diagnostic));
                }
                _ => {}
            }
        }
        if let Some(ui) = ui {
            while let Some(command) = ui.try_command() {
                match command {
                    Command::Quit => return Ok(None),
                    Command::TogglePause => {
                        if timeline.is_paused() {
                            timeline.unpause_before_start();
                        } else {
                            timeline.pause();
                        }
                        ui.set_paused(timeline.is_paused());
                    }
                    Command::SeekTo(target) => {
                        seek = Some(clamp_video_seek(target, origin, info.last_pts_us))
                    }
                    Command::SeekBy(delta) => {
                        accumulate_seek_by(&mut seek, timeline.current_us(), delta);
                        seek =
                            seek.map(|target| clamp_video_seek(target, origin, info.last_pts_us));
                    }
                    Command::VolumeBy(delta)
                        if client.supports(vivid_protocol::registry::AUDIO_GAIN) =>
                    {
                        *volume = (*volume as i32 + delta).clamp(0, 200) as u32;
                        ui.set_volume_percent(Some(*volume));
                    }
                    Command::ToggleMute
                        if client.supports(vivid_protocol::registry::AUDIO_GAIN) =>
                    {
                        *muted = !*muted;
                        ui.set_muted(*muted);
                    }
                    Command::SetVisible(visible) => set_node_visible(client, node, visible)?,
                    Command::Resize(grid) => {
                        geometry = Some(TerminalGeometry::for_resize(client, grid))
                    }
                    _ => {}
                }
            }
            if let Some(target) = seek {
                timeline.user_seek(target);
            }
            ui.set_position_us(timeline.current_us());
            ui.set_message("Waiting for media recovery");
            ui.redraw()?;
        }
        if !hold.held {
            return Ok(Some(Resume {
                target: seek.map_or_else(
                    || timeline.recovery_pts(origin, hold.position.map(|pos| pos.pts_us)),
                    |target| origin.saturating_add(i64::try_from(target).unwrap_or(i64::MAX)),
                ),
                geometry,
            }));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

// Retire all current members before closing either old writer or opening replacements.
fn retire(
    client: &mut VividClient,
    track: &Track,
    channel: Option<&TrackChannel>,
    metadata: &RequestMetadata,
) -> io::Result<(Option<TrackConfiguration>, u32)> {
    let status = match client.query_track(track) {
        Ok(status) => status,
        Err(error) if presenter_code(&error) == Some(vivid_protocol::messages::ERROR_NOT_FOUND) => {
            return Ok((Some(track.configuration()?), 0));
        }
        Err(error) => return Err(error),
    };
    let configuration = if status.lifecycle == 6 {
        let configuration = track.configuration()?;
        client.destroy_track(track, metadata)?;
        Some(configuration)
    } else {
        if channel.is_none_or(|channel| channel.generation() == track.channel_generation()) {
            client.advance_channel(
                track,
                vivid_protocol::registry::channel_advance_reason::TIMELINE_DISCONTINUITY,
                metadata,
            )?;
        }
        None
    };
    Ok((configuration, status.media_epoch))
}

pub(super) fn replace(
    client: &mut VividClient,
    transition: SeekTransition<'_>,
) -> io::Result<(Option<PresenterAudio>, SeekActivation)> {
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
        was_paused: _,
        resume_ui: _,
    } = transition;
    let metadata = metadata.map_or_else(seek_request_metadata, Ok)?;
    local_audio.stop();
    if let SeekAudio::Running(Some(audio)) = &audio {
        audio.pause.stop(&audio.stop);
    }
    let (video_config, video_epoch) = retire(client, video, Some(channel), &metadata)?;
    let audio_retired = retained
        .as_ref()
        .map(|audio| retire(client, &audio.track, None, &metadata))
        .transpose()?;
    let _ = channel.close();
    match audio {
        SeekAudio::Running(audio) => drop(audio),
        SeekAudio::Drained(audio, _) => {
            if let Some(audio) = audio {
                let _ = audio._channel.close();
            }
        }
    }
    if let Some(configuration) = video_config {
        *video = client.create_track(configuration, &RequestMetadata::default())?;
    }
    if let Some((Some(configuration), _)) = &audio_retired {
        retained.as_mut().expect("retired audio identity").track =
            client.create_track(configuration.clone(), &RequestMetadata::default())?;
    }
    *epoch = (*epoch)
        .max(video_epoch)
        .checked_add(1)
        .ok_or_else(|| io::Error::other("video epoch exhausted"))?;
    client.flush(video, *epoch)?;
    let next_video = Arc::new(client.open_track_channel(video)?);
    let next_audio = if let Some(audio) = retained {
        audio.epoch = audio
            .epoch
            .max(audio_retired.as_ref().map_or(0, |(_, epoch)| *epoch))
            .checked_add(1)
            .ok_or_else(|| io::Error::other("audio epoch exhausted"))?;
        client.flush(&audio.track, audio.epoch)?;
        Some(Arc::new(client.open_track_channel(&audio.track)?))
    } else {
        None
    };
    client.query_surface(surface)?;
    prime_linked_seek(
        client,
        surface,
        video,
        retained.as_ref().map(|audio| &audio.track),
        target_pts,
        None,
    )?;
    *channel = next_video;
    demuxer.seek_to_us(target_pts)?;
    let _ = recovery.take();
    let audio = retained
        .as_ref()
        .zip(next_audio)
        .map(|(audio, channel)| {
            spawn_presenter_audio(
                audio.track.clone(),
                channel,
                audio.packet_ids.clone(),
                path,
                recovery,
                Some(target_pts),
                audio.epoch,
                audio.rate,
            )
        })
        .transpose()?;
    // An ordinary timeline advance preserves track gain. Only retirement can recreate the
    // audio track, which starts at unity and needs the user's gain restored.
    if audio_retired
        .as_ref()
        .is_some_and(|(configuration, _)| configuration.is_some())
        && client.supports(vivid_protocol::registry::AUDIO_GAIN)
        && let Some(audio) = &audio
    {
        client.set_audio_gain(&audio.track, gain)?;
    }
    local_audio.reopen(client, path, target_pts, gain);
    Ok((audio, SeekActivation::LinkedPaused))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vivid_sdk::presenter::{MediaConfig, PresenterConfig, SocketListener, VirtualVivid};

    #[test]
    fn a_new_visibility_hold_supersedes_replacement_without_touching_the_same_id_peer() {
        let presenter = VirtualVivid::start_configured_eventless(
            SocketListener::bind("tcp:127.0.0.1:0").unwrap(),
            PresenterConfig::terminal_with_overlay(MediaConfig::default()),
        )
        .unwrap();
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/recovery.webm");
        let info = VideoDemuxer::inspect(&path).unwrap();
        let mut owners = Vec::new();
        for pane in [1, 2] {
            presenter.update_metrics(pane, 80, 24, (8, 16));
            let secret = presenter.issue_pane_capability(pane).unwrap();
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
            let node = place_full_window_surface(&mut client, &surface, 2, 0, 0, 40, 12).unwrap();
            let configuration = video_track(&client, &surface, &info).unwrap();
            let video = client
                .create_track(configuration, &RequestMetadata::default())
                .unwrap();
            let channel = client.open_track_channel(&video).unwrap();
            client
                .activate_tracks(
                    &surface,
                    &[SlotBinding {
                        slot: SLOT_VIDEO,
                        track_id: video.id(),
                        expected_channel_generation: video.channel_generation(),
                        required_milestone: vivid_protocol::track::MILESTONE_CHANNEL_ACCEPTED,
                    }],
                    &RequestMetadata::default(),
                )
                .unwrap();
            owners.push((client, video, channel, node));
        }
        assert_eq!(owners[0].1.id(), owners[1].1.id());
        presenter.projection_snapshot(&[1, 2].into_iter().collect());
        let peer_before = owners[1].0.query_track(&owners[1].1).unwrap();
        presenter.projection_snapshot(&[2].into_iter().collect());
        presenter.projection_snapshot(&[1, 2].into_iter().collect());
        let first = owners[0]
            .0
            .query_track(&owners[0].1)
            .unwrap()
            .playback_hold
            .unwrap()
            .serial;
        assert!(!needs_restart(&owners[0].0, &owners[0].1, Some(first)));
        // No producer poll observes the intermediate hold. The next resume must
        // still supersede the replacement belonging to the earlier serial.
        presenter.projection_snapshot(&[2].into_iter().collect());
        presenter.projection_snapshot(&[1, 2].into_iter().collect());
        assert!(needs_restart(&owners[0].0, &owners[0].1, Some(first)));
        assert!(pending(&owners[0].1, Some(first)));
        let peer_after = owners[1].0.query_track(&owners[1].1).unwrap();
        assert_eq!(peer_after.revision, peer_before.revision);
        assert_eq!(
            peer_after.channel_generation,
            peer_before.channel_generation
        );
        assert!(peer_after.playback_hold.is_none());
        let (client, _, _, node) = &mut owners[1];
        set_node_visible(client, node, false).unwrap();
        set_node_visible(client, node, true).unwrap();
    }
}
