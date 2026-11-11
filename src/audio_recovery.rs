//! Audio-only producer state retained across native media retirement.

// Rust guideline compliant 2026-10-07
use super::*;

pub(super) struct PlaybackState {
    pub timeline: PlaybackTimeline,
    pub hold_serial: u64,
    pub next_clock_poll: Instant,
    pub epoch: u32,
    pub packet_id: u64,
    pub volume_percent: u32,
    pub muted: bool,
    pub generation: u64,
    pub requested_seek: Option<u64>,
    pub replacing: bool,
}
impl PlaybackState {
    pub(super) fn new() -> Self {
        Self {
            timeline: PlaybackTimeline::new(0),
            hold_serial: 0,
            next_clock_poll: Instant::now(),
            epoch: 1,
            packet_id: 0,
            volume_percent: 100,
            muted: false,
            generation: 0,
            requested_seek: None,
            replacing: false,
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Coordinates existing playback controls across retirement"
)]
pub(super) fn recover(
    config: &Config,
    client: &mut VividClient,
    info: &AudioInfo,
    surface: &vivid_sdk::Surface,
    track: &mut Track,
    pane: &mut BlankPane,
    ui: Option<&PlaybackUi>,
    state: &mut PlaybackState,
) -> io::Result<bool> {
    let origin = info.first_pts_us.unwrap_or(0);
    let mut seek = state.requested_seek.take();
    let status = loop {
        let status = client.query_track(track)?;
        let hold = status
            .playback_hold
            .as_ref()
            .filter(|hold| hold.recovery_required)
            .ok_or_else(|| io::Error::other("audio recovery hold was withdrawn"))?;
        if seek.is_none() {
            state.timeline.hold(
                true,
                hold.position
                    .map(|position| position.pts_us.saturating_sub(origin).max(0) as u64),
            );
        }
        if let Some(geometry) = take_target_geometry(client, track.id(), true)? {
            pane.resize(client, geometry, config.zoom)?;
        }
        match handle_commands(
            client,
            track,
            ui,
            pane,
            config.zoom,
            &mut state.volume_percent,
            &mut state.muted,
            &mut state.timeline,
            &mut state.replacing,
            &mut state.hold_serial,
            &mut state.next_clock_poll,
            origin,
            false,
            info.duration_us,
        )? {
            Some(ControlAction::Quit) => return Ok(false),
            Some(ControlAction::Seek(target)) => seek = Some(target),
            Some(ControlAction::Recover(_)) | None => {}
        }
        // An explicit seek remains authoritative across later hold refinements.
        if let Some(target) = seek {
            state.timeline.seek(target);
        }
        if !hold.held {
            state.hold_serial = hold.serial;
            break status;
        }
        if let Some(ui) = ui {
            ui.set_position_us(state.timeline.current_us());
            ui.set_message("Waiting for media recovery");
            ui.redraw()?;
        }
        thread::sleep(Duration::from_micros(UI_POLL_TIMEOUT_US));
    };
    if status.lifecycle == 6 {
        let configuration = track.configuration()?;
        // Destroy before creation: old handles and cancelled writes must never
        // become the newly created incarnation, even with identical local IDs.
        client.destroy_track(track, &RequestMetadata::default())?;
        *track = client.create_track(configuration, &RequestMetadata::default())?;
    } else {
        retire_audio_for_seek(client, track)?;
    }
    client.query_surface(surface)?;
    client.query_track(track)?;
    if client.supports(vivid_protocol::registry::AUDIO_GAIN) {
        client.set_audio_gain(
            track,
            effective_audio_gain(state.volume_percent, state.muted),
        )?;
    }
    state.next_clock_poll = Instant::now();
    state.replacing = true;
    state.timeline.hold(true, None);
    Ok(true)
}

pub(super) fn prime_paused(
    client: &mut VividClient,
    surface: &vivid_sdk::Surface,
    track: &Track,
    blank: Option<&Track>,
    target: i64,
) -> io::Result<()> {
    let mut bindings = vec![SlotBinding {
        slot: SLOT_AUDIO,
        track_id: track.id(),
        expected_channel_generation: track.channel_generation(),
        required_milestone: vivid_protocol::track::MILESTONE_CHANNEL_ACCEPTED,
    }];
    if let Some(blank) = blank {
        bindings.push(SlotBinding {
            slot: blank.configuration()?.slot,
            track_id: blank.id(),
            expected_channel_generation: blank.channel_generation(),
            required_milestone: MILESTONE_OUTPUT_READY,
        });
    }
    client.activate_tracks(surface, &bindings, &RequestMetadata::default())?;
    // Install PAUSE while the synchronized startup reserve is still empty.
    // Priming PCM afterward cannot consume a callback between PLAY and PAUSE.
    crate::client::play(client, track, target, INITIAL_BUFFER_US, MAXIMUM_LATENCY_US)?;
    client.pause(track)
}
