use std::io;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(test)]
use vivid_protocol::media::AudioPacket;
use vivid_protocol::messages::{ERROR_TIMEOUT, LaneClass};
use vivid_protocol::track::{KindConfiguration, TrackConfiguration, TrackMode};
use vivid_sdk::{
    AudioConfiguration, CoordinateModel, MILESTONE_OUTPUT_READY, RequestMetadata, SceneNode,
    SessionEvent, SlotBinding, SurfaceDefinition, SurfaceDescriptor, SurfaceRole, Track,
    TrackWaitCondition,
};

use crate::cli::Config;
use crate::client::{VividClient, catchup_delivery_rates};
use crate::ffmpeg::{AudioDemuxer, AudioInfo};
use crate::image_viewer::{raster_track_configuration, send_full_raster_frame};
use crate::playback_ui::{Command, PaneInput, PlaybackTimeline, PlaybackUi};
use crate::terminal_geometry::{
    Pane, TerminalGeometry, place_full_window_surface, place_surface, reserve_rows,
    resize_placed_surface, set_node_visible, update_full_window_surface,
};
use crate::video_player::{Layout, display_size, effective_audio_gain};

const INITIAL_BUFFER_US: u64 = 100_000;
const MAXIMUM_LATENCY_US: u64 = 2_000_000;
const PLAYBACK_TIMEOUT: Duration = Duration::from_secs(30);
const SLOT_AUDIO: u64 = 2;
/// Blank frame dimensions. The pane placement scales the surface (`Fit::Contain`) and a solid
/// frame has no detail to lose, so a small 16:9 raster keeps the Bulk transfer cheap.
const BLANK_WIDTH: u32 = 320;
const BLANK_HEIGHT: u32 = 180;
const UI_POLL_TIMEOUT_US: u64 = 50_000;

pub fn play(
    config: &Config,
    client: &mut VividClient,
    path: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    play_in(config, client, path, None)
}

/// Plays one audio file, optionally inside a file manager's preview pane.
///
/// Pane input owns visibility and cancellation without taking over the terminal.
///
/// # Errors
///
/// Returns demuxing, transport, or presenter failures.
pub fn play_in(
    config: &Config,
    client: &mut VividClient,
    path: &Path,
    preview: Option<(&PaneInput, Pane)>,
) -> Result<(), Box<dyn std::error::Error>> {
    crate::client::require_timed_sync(client)?;
    let info = AudioDemuxer::inspect(path)?;
    let gain_available = client.supports(vivid_protocol::registry::AUDIO_GAIN);
    let ui = match preview {
        Some((input, _)) => Some(PlaybackUi::pane(input, info.duration_us)),
        None => PlaybackUi::enter(
            config,
            path,
            info.duration_us,
            gain_available,
            true,
            Some(client.cancel_handle()),
        )?,
    };

    let geometry = TerminalGeometry::settled_presenter(client);
    let layout = match preview {
        Some((_, pane)) => Layout::Pane(pane),
        None if ui.is_some() => Layout::FullWindow,
        None => Layout::Inline,
    };
    let fit = layout.fit_geometry(geometry);
    let (columns, rows) = display_size(BLANK_WIDTH, BLANK_HEIGHT, 1, 1, config.zoom, fit);
    let surface_id = client.allocate_id()?;
    let node_id = client.allocate_id()?;
    let context_id = client.info().root_context_id;
    let surface = client.create_surface(
        audio_surface(context_id, surface_id, path, BLANK_WIDTH, BLANK_HEIGHT),
        &RequestMetadata::default(),
    )?;
    let (column, row) = layout.origin(fit, columns, rows);
    let placed_node = if layout == Layout::Inline {
        place_surface(client, &surface, node_id, columns, rows)
    } else {
        place_full_window_surface(client, &surface, node_id, column, row, columns, rows)
    };
    let placed_node = match placed_node {
        Ok(node) => node,
        Err(error) => {
            let _ = client.destroy_surface(&surface, &RequestMetadata::default());
            return Err(error.into());
        }
    };
    if !config.is_dry_run() && layout == Layout::Inline {
        reserve_rows(rows)?;
    }
    let mut pane = BlankPane {
        node: placed_node,
        column,
        row,
        columns,
        rows,
        layout,
    };
    if let Some((input, _)) = preview
        && !input.visible()
        && let Err(error) = set_node_visible(client, &mut pane.node, false)
    {
        teardown_audio_surface(client, &surface, None, None, node_id);
        return Err(error.into());
    }

    // The blank frame is presentation only: a presenter that refuses the raster track still
    // plays the audio instead of failing the whole file.
    let mut blank = match blank_track(client, &surface) {
        Ok(track) => Some(track),
        Err(error) => {
            client.verbose(format_args!(
                "audio {}: blank frame unavailable on this presenter ({error}); continuing without a pane",
                path.display()
            ));
            None
        }
    };

    if preview.is_some() && config.mute {
        let result = hold_muted_preview(
            config,
            client,
            &surface,
            blank.as_ref(),
            &mut pane,
            ui.as_ref(),
        );
        teardown_audio_surface(client, &surface, None, blank.as_ref(), node_id);
        return result.map_err(Into::into);
    }

    let mut track = match setup_audio_track(client, &surface, &info) {
        Ok(track) => track,
        Err(error) => {
            teardown_audio_surface(client, &surface, None, blank.as_ref(), node_id);
            return Err(error.into());
        }
    };
    let result = stream_with_controls(
        config,
        client,
        path,
        &info,
        &surface,
        &mut track,
        &mut blank,
        &mut pane,
        ui.as_ref(),
    );
    teardown_audio_surface(client, &surface, Some(&track), blank.as_ref(), node_id);
    result?;
    Ok(())
}

/// The placed blank pane. The surface, node, and raster track are created once and survive every
/// seek generation: a seek freezes the blank frame while audio re-prebuffers.
struct BlankPane {
    node: SceneNode,
    column: u32,
    row: u32,
    columns: u32,
    rows: u32,
    layout: Layout,
}

impl BlankPane {
    fn resize(
        &mut self,
        client: &mut VividClient,
        geometry: TerminalGeometry,
        zoom: f32,
    ) -> io::Result<()> {
        let fit = self.layout.fit_geometry(geometry);
        let size = display_size(BLANK_WIDTH, BLANK_HEIGHT, 1, 1, zoom, fit);
        if size == (self.columns, self.rows) {
            return Ok(());
        }
        if self.layout != Layout::Inline {
            (self.column, self.row) = self.layout.origin(fit, size.0, size.1);
            update_full_window_surface(
                client,
                &mut self.node,
                self.column,
                self.row,
                size.0,
                size.1,
            )?;
        } else {
            resize_placed_surface(client, &mut self.node, size.0, size.1)?;
        }
        (self.columns, self.rows) = size;
        Ok(())
    }
}

/// Keeps a muted audio preview visible without opening an audio track or device.
fn hold_muted_preview(
    config: &Config,
    client: &mut VividClient,
    surface: &vivid_sdk::Surface,
    blank: Option<&Track>,
    pane: &mut BlankPane,
    ui: Option<&PlaybackUi>,
) -> io::Result<()> {
    if let Some(track) = blank {
        client.activate_tracks(
            surface,
            &[SlotBinding {
                slot: track.configuration()?.slot,
                track_id: track.id(),
                expected_channel_generation: track.channel_generation(),
                required_milestone: MILESTONE_OUTPUT_READY,
            }],
            &RequestMetadata::default(),
        )?;
    }
    while !config.is_dry_run() {
        let Some(ui) = ui else { return Ok(()) };
        while let Some(command) = ui.try_command() {
            match command {
                Command::Quit => return Ok(()),
                Command::SetVisible(visible) => set_node_visible(client, &mut pane.node, visible)?,
                _ => {}
            }
        }
        // Service transport events even while muted so a closed presenter ends the preview.
        if let Some(geometry) = take_target_geometry(client, 0, false)? {
            pane.resize(client, geometry, config.zoom)?;
        }
        thread::sleep(Duration::from_micros(UI_POLL_TIMEOUT_US));
    }
    Ok(())
}

/// Creates the blank still-frame raster track and submits its single opaque frame, waiting for
/// the presenter to publish it before activation.
fn blank_track(client: &mut vivid_sdk::Session, surface: &vivid_sdk::Surface) -> io::Result<Track> {
    let configuration = raster_track_configuration(client, surface, BLANK_WIDTH, BLANK_HEIGHT)?;
    let mut probe = configuration.clone();
    probe.track_id = 0;
    if !client.probe_track(&probe)?.supported {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "presenter rejected the blank raster track configuration",
        ));
    }
    let track = client.create_track(configuration, &RequestMetadata::default())?;
    send_full_raster_frame(client, &track, &blank_frame(BLANK_WIDTH, BLANK_HEIGHT)?)?;
    client.wait_track(
        &track,
        TrackWaitCondition::MilestoneSet,
        Some(MILESTONE_OUTPUT_READY),
        timeout_us(PLAYBACK_TIMEOUT),
    )?;
    Ok(track)
}

/// Straight-alpha opaque black frame: RGB zero, alpha 255.
fn blank_frame(width: u32, height: u32) -> io::Result<Vec<u8>> {
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|pixels| pixels.checked_mul(4))
        .and_then(|bytes| usize::try_from(bytes).ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "blank frame size overflow"))?;
    let mut rgba = vec![0_u8; pixels];
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel[3] = 255;
    }
    Ok(rgba)
}

fn setup_audio_track(
    client: &mut vivid_sdk::Session,
    surface: &vivid_sdk::Surface,
    info: &AudioInfo,
) -> io::Result<Track> {
    let configuration = audio_track(client, surface, info)?;
    let mut probe = configuration.clone();
    probe.track_id = 0;
    if !client.probe_track(&probe)?.supported {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "presenter rejected the audio track configuration",
        ));
    }
    client.create_track(configuration, &RequestMetadata::default())
}

/// Best-effort teardown in the video player's order: scene node, tracks, surface.
fn teardown_audio_surface(
    client: &mut vivid_sdk::Session,
    surface: &vivid_sdk::Surface,
    audio: Option<&Track>,
    blank: Option<&Track>,
    node_id: u64,
) {
    let context_id = client.info().root_context_id;
    let _ = client.delete_node(context_id, node_id, &RequestMetadata::default());
    if let Some(audio) = audio {
        let _ = client.destroy_track(audio, &RequestMetadata::default());
    }
    if let Some(blank) = blank {
        let _ = client.destroy_track(blank, &RequestMetadata::default());
    }
    let _ = client.destroy_surface(surface, &RequestMetadata::default());
}

pub(crate) fn retire_audio_for_seek(
    client: &mut vivid_sdk::Session,
    track: &Track,
) -> io::Result<()> {
    client.pause(track)?;
    client.advance_channel(
        track,
        vivid_protocol::registry::channel_advance_reason::TIMELINE_DISCONTINUITY,
        &RequestMetadata::default(),
    )?;
    Ok(())
}

#[cfg(all(test, feature = "native-media-testing"))]
#[path = "audio_recovery_native_tests.rs"]
pub(crate) mod native_recovery_tests;
#[path = "audio_recovery.rs"]
mod recovery;

#[allow(clippy::too_many_arguments)]
fn stream_with_controls(
    config: &Config,
    client: &mut VividClient,
    path: &Path,
    info: &AudioInfo,
    surface: &vivid_sdk::Surface,
    track: &mut Track,
    blank: &mut Option<Track>,
    pane: &mut BlankPane,
    ui: Option<&PlaybackUi>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut state = recovery::PlaybackState::new();
    loop {
        let error = match stream_generations(
            config, client, path, info, surface, track, blank, pane, ui, &mut state,
        ) {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };
        // A media error is recoverable only with the owner's authoritative hold.
        // Baseline errors and failed control transports retain their normal outcome.
        if !client.query_track(track).is_ok_and(|status| {
            status
                .playback_hold
                .is_some_and(|hold| hold.recovery_required)
        }) {
            return Err(error);
        }
        if !recovery::recover(config, client, info, surface, track, pane, ui, &mut state)? {
            return Ok(());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_generations(
    config: &Config,
    client: &mut VividClient,
    path: &Path,
    info: &AudioInfo,
    surface: &vivid_sdk::Surface,
    track: &Track,
    blank: &mut Option<Track>,
    pane: &mut BlankPane,
    ui: Option<&PlaybackUi>,
    state: &mut recovery::PlaybackState,
) -> Result<(), Box<dyn std::error::Error>> {
    let origin_us = info.first_pts_us.unwrap_or(0);
    let mut media_sender = crate::media_sender::MediaSender::new()?;
    'generation: loop {
        if state.generation != 0 {
            state.epoch = state
                .epoch
                .checked_add(1)
                .ok_or_else(|| io::Error::other("audio epoch exhausted"))?;
            // The previous iteration retired its generation before cancelling or dropping it.
            client.flush(track, state.epoch)?;
        }
        state.generation = state
            .generation
            .checked_add(1)
            .ok_or_else(|| io::Error::other("audio generation counter exhausted"))?;
        let channel = std::sync::Arc::new(client.open_track_channel(track)?);
        let target_pts_us = origin_us
            .saturating_add(i64::try_from(state.timeline.current_us()).unwrap_or(i64::MAX));
        let paused_primed = state.timeline.is_paused()
            && track
                .playback_hold()
                .is_some_and(|hold| hold.recovery_required);
        if paused_primed {
            recovery::prime_paused(client, surface, track, blank.as_ref(), target_pts_us)?;
        }
        let mut demuxer = AudioDemuxer::open(path)?;
        if state.timeline.current_us() != 0 {
            demuxer.seek_to_us(target_pts_us)?;
        }
        let mut started = false;
        let mut buffered_us = 0_u64;
        let mut packets_this_generation = 0_u64;

        while let Some(packet) = demuxer.next_packet()? {
            loop {
                if let Some(geometry) = take_target_geometry(client, track.id(), false)? {
                    pane.resize(client, geometry, config.zoom)?;
                }
                if let Some(action) = handle_commands(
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
                    origin_us,
                    started,
                    info.duration_us,
                )? {
                    match action {
                        ControlAction::Seek(target) | ControlAction::Recover(target) => {
                            if matches!(action, ControlAction::Recover(_)) {
                                state.replacing = true;
                            }
                            if matches!(action, ControlAction::Seek(_)) {
                                state.requested_seek = Some(target);
                            }
                            retire_audio_for_seek(client, track)?;
                            channel.close()?;
                            state.requested_seek = None;
                            state.timeline.seek(target);
                            continue 'generation;
                        }
                        ControlAction::Quit => return Ok(()),
                    }
                }
                if !state.timeline.is_paused() || !started {
                    break;
                }
                thread::sleep(Duration::from_micros(UI_POLL_TIMEOUT_US));
            }
            if packet.data.is_empty()
                || packet
                    .pts_us
                    .saturating_add(i64::try_from(packet.duration_us).unwrap_or(i64::MAX))
                    <= target_pts_us
            {
                continue;
            }
            state.packet_id = state
                .packet_id
                .checked_add(1)
                .ok_or_else(|| io::Error::other("audio packet ID space exhausted"))?;
            packets_this_generation += 1;
            let packet_duration_us = packet.duration_us;
            media_sender.audio(channel.clone(), state.epoch, state.packet_id, packet)?;
            let mut transition = None;
            let send_started = Instant::now();
            let mut waiting_shown = false;
            let result = media_sender.wait(|| {
                if !waiting_shown && send_started.elapsed() >= Duration::from_secs(3) {
                    waiting_shown = true;
                    if let Some(ui) = ui {
                        ui.set_message(if track.playback_hold().is_some_and(|hold| hold.held) {
                            "Held — pane not visible"
                        } else {
                            "Waiting for presenter"
                        });
                        ui.redraw()?;
                    }
                }
                let action = handle_commands(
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
                    origin_us,
                    started,
                    info.duration_us,
                )?;
                if matches!(action, Some(ControlAction::Recover(_))) {
                    state.replacing = true;
                }
                if let Some(ControlAction::Seek(target)) = action {
                    state.requested_seek = Some(target);
                }
                if matches!(
                    action,
                    Some(ControlAction::Seek(_) | ControlAction::Recover(_))
                ) {
                    retire_audio_for_seek(client, track)?;
                }
                transition = action;
                if transition.is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "playback transition requested",
                    ));
                }
                Ok(state.timeline.is_paused())
            });
            if let Some(action) = transition {
                match action {
                    ControlAction::Seek(target) | ControlAction::Recover(target) => {
                        if matches!(action, ControlAction::Recover(_)) {
                            state.replacing = true;
                        }
                        state.requested_seek = None;
                        state.timeline.seek(target);
                        continue 'generation;
                    }
                    ControlAction::Quit => return Ok(()),
                }
            }
            result??;
            buffered_us = buffered_us.saturating_add(packet_duration_us);
            if !started && buffered_us >= INITIAL_BUFFER_US {
                if !paused_primed || !state.timeline.is_paused() {
                    start_playback(
                        client,
                        surface,
                        track,
                        blank,
                        target_pts_us,
                        INITIAL_BUFFER_US,
                    )?;
                }
                started = true;
                state.timeline.hold(true, None);
                if state.timeline.is_paused() {
                    if !paused_primed {
                        client.pause(track)?;
                    }
                } else {
                    state.timeline.started();
                }
            }
            if let Some(ui) = ui {
                ui.set_position_us(state.timeline.current_us());
                ui.redraw()?;
            }
        }
        if packets_this_generation == 0 {
            if state.generation == 1 {
                return Err(
                    io::Error::new(io::ErrorKind::UnexpectedEof, "audio has no packets").into(),
                );
            }
            return Ok(());
        }
        if !started {
            if !paused_primed || !state.timeline.is_paused() {
                start_playback(
                    client,
                    surface,
                    track,
                    blank,
                    target_pts_us,
                    buffered_us.max(1),
                )?;
            }
            started = true;
            state.timeline.hold(true, None);
            if state.timeline.is_paused() {
                if !paused_primed {
                    client.pause(track)?;
                }
            } else {
                state.timeline.started();
            }
        }
        channel.eos()?;
        if config.no_wait {
            break;
        }
        loop {
            let current = state.timeline.current_us();
            if let Some(ui) = ui {
                ui.set_position_us(current.min(info.duration_us.unwrap_or(u64::MAX)));
                ui.redraw()?;
            }
            if let Some(action) = handle_commands(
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
                origin_us,
                started,
                info.duration_us,
            )? {
                match action {
                    ControlAction::Seek(target) | ControlAction::Recover(target) => {
                        if matches!(action, ControlAction::Recover(_)) {
                            state.replacing = true;
                        }
                        if matches!(action, ControlAction::Seek(_)) {
                            state.requested_seek = Some(target);
                        }
                        retire_audio_for_seek(client, track)?;
                        state.requested_seek = None;
                        state.timeline.seek(target);
                        continue 'generation;
                    }
                    ControlAction::Quit => return Ok(()),
                }
            }
            if state.timeline.is_paused() {
                thread::sleep(Duration::from_micros(UI_POLL_TIMEOUT_US));
                continue;
            }
            match client.wait_track(
                track,
                TrackWaitCondition::PlaybackEnded,
                None,
                UI_POLL_TIMEOUT_US,
            ) {
                Ok(_) => {
                    client.drain(track)?;
                    break 'generation;
                }
                Err(error)
                    if matches!(
                        presenter_code(&error),
                        Some(ERROR_TIMEOUT | vivid_protocol::messages::ERROR_NOT_VISIBLE)
                    ) =>
                {
                    thread::sleep(Duration::from_micros(UI_POLL_TIMEOUT_US));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    client.verbose(format_args!(
        "audio track {}: EOS after {} packets",
        track.id(),
        state.packet_id
    ));
    Ok(())
}

#[derive(Debug, Clone, Copy)]
enum ControlAction {
    Seek(u64),
    Recover(u64),
    Quit,
}

#[allow(clippy::too_many_arguments)]
fn handle_commands(
    client: &mut VividClient,
    track: &Track,
    ui: Option<&PlaybackUi>,
    pane: &mut BlankPane,
    zoom: f32,
    volume_percent: &mut u32,
    muted: &mut bool,
    timeline: &mut PlaybackTimeline,
    replacing: &mut bool,
    hold_serial: &mut u64,
    next_clock_poll: &mut Instant,
    origin_us: i64,
    started: bool,
    duration_us: Option<u64>,
) -> io::Result<Option<ControlAction>> {
    let restoring = track
        .playback_hold()
        .is_some_and(|hold| hold.recovery_required);
    let available = !restoring
        || (track.playback_hold().is_some_and(|hold| {
            hold.reasons
                & (vivid_protocol::timed::HOLD_DETACHED | vivid_protocol::timed::HOLD_DOWNSTREAM)
                == 0
        }) && client
            .query_track(track)
            .is_ok_and(|status| status.lifecycle != 6));
    let control_started = started && available;
    let mut resume = None;
    if let Some(hold) = track.playback_hold()
        && hold.serial > *hold_serial
    {
        *hold_serial = hold.serial;
        if !hold.recovery_required {
            *replacing = false;
        }
        let position = hold
            .position
            .map(|p| p.pts_us.saturating_sub(origin_us).max(0) as u64);
        timeline.hold(hold.held || hold.recovery_required, position);
        if let Some(ui) = ui {
            ui.set_message(if hold.held {
                "Held — pane not visible"
            } else {
                "Buffering"
            });
        }
        if !hold.held && hold.recovery_required && !*replacing {
            resume = Some(ControlAction::Recover(
                position.unwrap_or_else(|| timeline.current_us()),
            ));
        }
    }
    if control_started
        && resume.is_none()
        && !timeline.is_paused()
        && track.playback_hold().is_none_or(|hold| !hold.held)
        && Instant::now() >= *next_clock_poll
    {
        *next_clock_poll = Instant::now() + Duration::from_millis(100);
        let status = client.query_track(track)?;
        if let Some(fields) = status.playback_state.as_ref()
            && fields
                .iter()
                .any(|(key, value)| *key == 3 && value.as_u64() == Some(2))
        {
            let position = fields
                .iter()
                .find_map(|(key, value)| (*key == 4).then(|| value.as_i64()).flatten())
                .map(|pts| pts.saturating_sub(origin_us).max(0) as u64);
            timeline.hold(false, position);
            timeline.started();
        }
    }
    let Some(ui) = ui else { return Ok(resume) };
    while let Some(command) = ui.try_command() {
        match command {
            Command::TogglePause => {
                if timeline.is_paused() {
                    if control_started {
                        let resume_pts_us = origin_us.saturating_add(
                            i64::try_from(timeline.current_us()).unwrap_or(i64::MAX),
                        );
                        crate::client::play(client, track, resume_pts_us, 1, MAXIMUM_LATENCY_US)?;
                        timeline.hold(true, None);
                        timeline.resume();
                    } else {
                        timeline.unpause_before_start();
                    }
                    ui.set_paused(false);
                    ui.set_message("Resumed");
                } else {
                    if control_started {
                        client.pause(track)?;
                    }
                    timeline.pause();
                    if control_started
                        && let Some(position) =
                            crate::playback_ui::paused_position(client, track, origin_us)?
                    {
                        timeline.seek(position);
                    }
                    ui.set_paused(true);
                    ui.set_message("Paused");
                }
                ui.set_position_us(timeline.current_us());
                ui.redraw()?;
            }
            Command::SeekBy(delta) => {
                let current_us = timeline.current_us();
                let target = if delta < 0 {
                    current_us.saturating_sub(delta.unsigned_abs())
                } else {
                    current_us.saturating_add(delta as u64)
                };
                return Ok(Some(ControlAction::Seek(
                    target.min(duration_us.unwrap_or(u64::MAX)),
                )));
            }
            Command::SeekTo(target) => {
                return Ok(Some(ControlAction::Seek(
                    target.min(duration_us.unwrap_or(u64::MAX)),
                )));
            }
            Command::VolumeBy(delta) => {
                let next = (*volume_percent as i32 + delta).clamp(0, 200) as u32;
                if client.supports(vivid_protocol::registry::AUDIO_GAIN) {
                    if available {
                        client.set_audio_gain(track, effective_audio_gain(next, *muted))?;
                    }
                    *volume_percent = next;
                    ui.set_volume_percent(Some(next));
                    ui.set_message(format!("Volume {next}%"));
                } else {
                    ui.set_volume_percent(None);
                    ui.set_message("Volume unavailable on this presenter");
                }
                ui.redraw()?;
            }
            Command::ToggleMute => {
                if client.supports(vivid_protocol::registry::AUDIO_GAIN) {
                    *muted = !*muted;
                    if available {
                        client
                            .set_audio_gain(track, effective_audio_gain(*volume_percent, *muted))?;
                    }
                    ui.set_muted(*muted);
                    ui.set_message(if *muted { "Muted" } else { "Unmuted" });
                } else {
                    ui.set_message("Mute unavailable on this presenter");
                }
                ui.redraw()?;
            }
            Command::Resize(grid) => {
                let geometry = TerminalGeometry::for_resize(client, grid);
                pane.resize(client, geometry, zoom)?;
                ui.redraw()?;
            }
            Command::SetVisible(visible) => set_node_visible(client, &mut pane.node, visible)?,
            Command::Quit => return Ok(Some(ControlAction::Quit)),
        }
    }
    Ok(resume)
}

/// Drains presenter events, applying target changes and failing on connection or audio-track
/// loss, mirroring the video player's geometry event handling.
fn take_target_geometry(
    client: &mut VividClient,
    audio_track_id: u64,
    recovering: bool,
) -> io::Result<Option<TerminalGeometry>> {
    let mut changed = false;
    while let Some(event) = client.take_event()? {
        match event {
            SessionEvent::TargetChanged(payload) => {
                client.apply_target_changed(&payload)?;
                changed = true;
            }
            SessionEvent::TrackLost { object_id, payload }
                if object_id == audio_track_id && !recovering =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    payload
                        .iter()
                        .find_map(|(key, value)| (*key == 6).then(|| value.as_text()).flatten())
                        .unwrap_or("presenter reported the audio track lost")
                        .to_owned(),
                ));
            }
            SessionEvent::ConnectionClosed { diagnostic } => {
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

fn presenter_code(error: &io::Error) -> Option<u64> {
    error
        .get_ref()
        .and_then(|source| source.downcast_ref::<vivid_sdk::PresenterError>())
        .map(|error| error.code)
}

fn start_playback(
    client: &mut vivid_sdk::Session,
    surface: &vivid_sdk::Surface,
    track: &Track,
    blank: &mut Option<Track>,
    start_pts_us: i64,
    minimum_buffer_us: u64,
) -> io::Result<()> {
    client.wait_track(
        track,
        TrackWaitCondition::MilestoneSet,
        Some(MILESTONE_OUTPUT_READY),
        timeout_us(PLAYBACK_TIMEOUT),
    )?;
    let audio_binding = || SlotBinding {
        slot: SLOT_AUDIO,
        track_id: track.id(),
        expected_channel_generation: track.channel_generation(),
        required_milestone: MILESTONE_OUTPUT_READY,
    };
    if let Some(blank_track) = blank.as_ref() {
        let joint = [
            SlotBinding {
                slot: blank_track.configuration()?.slot,
                track_id: blank_track.id(),
                expected_channel_generation: blank_track.channel_generation(),
                required_milestone: MILESTONE_OUTPUT_READY,
            },
            audio_binding(),
        ];
        match client.activate_tracks(surface, &joint, &RequestMetadata::default()) {
            Ok(_) => {}
            Err(error) => {
                // A dead raster track drops the pane and retries audio alone; anything else is a
                // real activation failure.
                let blank_lost = error.kind() == io::ErrorKind::NotFound
                    || client
                        .query_track(blank_track)
                        .is_ok_and(|status| matches!(status.lifecycle, 6 | 7));
                if !blank_lost {
                    return Err(error);
                }
                *blank = None;
                client.activate_tracks(surface, &[audio_binding()], &RequestMetadata::default())?;
            }
        }
    } else {
        client.activate_tracks(surface, &[audio_binding()], &RequestMetadata::default())?;
    }
    crate::client::play(
        client,
        track,
        start_pts_us,
        minimum_buffer_us,
        MAXIMUM_LATENCY_US,
    )?;
    // Admission leaves the physical clock buffering; keep the writer and UI serviced.
    Ok(())
}

fn audio_surface(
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
                .unwrap_or("audio")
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

pub(crate) fn audio_window_bytes(maximum_record_body: u32) -> u64 {
    u64::from(maximum_record_body) * 8
}

pub(crate) fn audio_track(
    client: &vivid_sdk::Session,
    surface: &vivid_sdk::Surface,
    info: &AudioInfo,
) -> io::Result<TrackConfiguration> {
    let maximum_record_body = vivid_protocol::media::audio_body_len(info.max_access_unit_bytes)
        .map_err(io::Error::other)?;
    let maximum_inflight_body_bytes = audio_window_bytes(maximum_record_body);
    let (maximum_records_per_second, maximum_encoded_bits_per_second) = catchup_delivery_rates(
        client,
        info.maximum_records_per_second.max(1),
        info.maximum_encoded_bits_per_second.max(1),
    );
    Ok(TrackConfiguration {
        direction: Default::default(),
        context_id: surface.context_id(),
        surface_id: surface.id(),
        track_id: client.allocate_id()?,
        slot: SLOT_AUDIO,
        mode: TrackMode::Timed,
        lane: LaneClass::Realtime,
        maximum_record_body,
        maximum_rate_millihertz: info.maximum_rate_millihertz.max(1),
        maximum_encoded_bits_per_second,
        maximum_records_per_second,
        maximum_inflight_body_bytes,
        kind: KindConfiguration::Audio(AudioConfiguration {
            codec: info.codec.clone(),
            packetization: info.packetization.clone(),
            extradata: info.extradata.clone(),
            sample_rate: info.sample_rate,
            channels: u8::try_from(info.channels).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "audio channels exceed u8")
            })?,
            channel_mask: info.channel_mask,
            maximum_access_unit_bytes: info.max_access_unit_bytes,
            codec_string: info.codec_string.clone(),
        }),
        target_latency_us: 0,
        maximum_latency_us: MAXIMUM_LATENCY_US,
        retained_pixel_charge: 0,
    })
}

fn timeout_us(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use vivid_protocol::cbor::Value;
    use vivid_protocol::messages;
    use vivid_sdk::testing::{ROOT_SECRET_HEX, TestPresenter};

    use super::*;

    fn pane_producer(presenter: &TestPresenter) -> vivid_sdk::ProducerConfig {
        vivid_sdk::ProducerConfig {
            endpoint_control: Some(presenter.endpoint().to_owned()),
            endpoint_realtime: Some(presenter.endpoint().to_owned()),
            endpoint_bulk: Some(presenter.endpoint().to_owned()),
            authentication: vivid_sdk::ProducerAuthentication::root_hex(ROOT_SECRET_HEX).unwrap(),
            ..Default::default()
        }
    }

    fn write_pcm_wav(tag: &str) -> PathBuf {
        static NEXT_FILE: AtomicU64 = AtomicU64::new(0);
        let sequence = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "vivi-audio-pane-{tag}-{}-{sequence}.wav",
            std::process::id()
        ));
        fs::write(&path, crate::audio_player::pcm_wav()).unwrap();
        path
    }

    fn pane_packet(epoch: u32, packet_id: u64, pts_us: i64) -> AudioPacket<'static> {
        AudioPacket {
            epoch,
            packet_id,
            pts_us,
            dts_us: pts_us,
            duration_us: 20_000,
            trim_start_samples: 0,
            trim_end_samples: 0,
            data: &[0],
        }
    }

    fn fixed_blank_track(
        session: &mut vivid_sdk::Session,
        surface: &vivid_sdk::Surface,
        track_id: u64,
    ) -> io::Result<Track> {
        let mut configuration =
            raster_track_configuration(session, surface, BLANK_WIDTH, BLANK_HEIGHT)?;
        configuration.track_id = track_id;
        let track = session.create_track(configuration, &RequestMetadata::default())?;
        send_full_raster_frame(session, &track, &blank_frame(BLANK_WIDTH, BLANK_HEIGHT)?)?;
        Ok(track)
    }

    fn fixed_audio_track(
        session: &mut vivid_sdk::Session,
        surface: &vivid_sdk::Surface,
        info: &AudioInfo,
        track_id: u64,
    ) -> io::Result<Track> {
        let mut configuration = audio_track(session, surface, info)?;
        configuration.track_id = track_id;
        session.create_track(configuration, &RequestMetadata::default())
    }

    fn seek_generation(
        session: &mut vivid_sdk::Session,
        audio: &Track,
        channel: vivid_sdk::TrackChannel,
    ) -> io::Result<vivid_sdk::TrackChannel> {
        channel.close()?;
        drop(channel);
        session.pause(audio)?;
        session.advance_channel(audio, 1, &RequestMetadata::default())?;
        session.flush(audio, 2)?;
        session.open_track_channel(audio)
    }

    #[test]
    fn blank_pane_and_audio_activate_together_across_seek_generations() {
        let path = write_pcm_wav("generations");
        let presenter = TestPresenter::start(80, 24).unwrap();
        let mut session = vivid_sdk::Session::connect(pane_producer(&presenter)).unwrap();

        let info = AudioDemuxer::inspect(&path).unwrap();
        let surface = session
            .create_surface(
                audio_surface(
                    session.info().root_context_id,
                    41,
                    &path,
                    BLANK_WIDTH,
                    BLANK_HEIGHT,
                ),
                &RequestMetadata::default(),
            )
            .unwrap();
        let mut blank = Some(blank_track(&mut session, &surface).unwrap());
        let blank_id = blank.as_ref().unwrap().id();
        let audio = setup_audio_track(&mut session, &surface, &info).unwrap();
        let audio_id = audio.id();

        let channel = session.open_track_channel(&audio).unwrap();
        channel.send_audio(pane_packet(1, 1, 0)).unwrap();
        start_playback(
            &mut session,
            &surface,
            &audio,
            &mut blank,
            0,
            INITIAL_BUFFER_US,
        )
        .unwrap();

        let channel = seek_generation(&mut session, &audio, channel).unwrap();
        channel.send_audio(pane_packet(2, 2, 20_000)).unwrap();
        start_playback(
            &mut session,
            &surface,
            &audio,
            &mut blank,
            20_000,
            INITIAL_BUFFER_US,
        )
        .unwrap();
        assert!(blank.is_some(), "the blank pane survives seek generations");
        channel.eos().unwrap();
        drop(channel);

        teardown_audio_surface(&mut session, &surface, Some(&audio), blank.as_ref(), 44);

        let observed = presenter.observed();
        let count = |object_id: u64, record: u16| {
            observed
                .iter()
                .filter(|request| request.object_id == object_id && request.record_type == record)
                .count()
        };
        assert_eq!(count(blank_id, messages::CREATE_TRACK), 1);
        assert_eq!(count(blank_id, messages::ADVANCE_CHANNEL), 0);
        assert_eq!(
            count(blank_id, messages::PLAY),
            0,
            "the pane is never the clock"
        );
        assert_eq!(count(audio_id, messages::ADVANCE_CHANNEL), 1);
        let audio_control_position = |record_type| {
            observed
                .iter()
                .position(|request| {
                    request.object_id == audio_id && request.record_type == record_type
                })
                .unwrap()
        };
        assert!(
            audio_control_position(messages::ADVANCE_CHANNEL)
                < audio_control_position(messages::FLUSH),
            "a seek must retire the old media generation before publishing its new epoch"
        );

        let plays = observed
            .iter()
            .filter(|request| {
                request.object_id == audio_id && request.record_type == messages::PLAY
            })
            .map(|request| {
                request
                    .payload
                    .iter()
                    .find(|(key, _)| *key == 3)
                    .and_then(|(_, value)| value.as_i64())
            })
            .collect::<Vec<_>>();
        assert_eq!(plays, vec![Some(0), Some(20_000)]);

        let activations = observed
            .iter()
            .filter(|request| {
                request.record_type == messages::ACTIVATE_TRACK && request.object_id == 41
            })
            .collect::<Vec<_>>();
        assert_eq!(activations.len(), 2, "each generation activates once");
        for activation in activations {
            let bindings = activation
                .payload
                .iter()
                .find(|(key, _)| *key == 2)
                .and_then(|(_, value)| match value {
                    Value::Array(bindings) => Some(bindings.clone()),
                    _ => None,
                })
                .expect("activation bindings");
            let slots = bindings
                .iter()
                .map(|binding| match binding {
                    Value::Map(fields) => fields
                        .iter()
                        .find(|(key, _)| *key == 0)
                        .and_then(|(_, value)| value.as_u64()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                slots,
                vec![Some(3), Some(2)],
                "the blank pane and audio activate atomically together"
            );
        }

        let channels = presenter.channels();
        let blank_channel = channels
            .iter()
            .find(|log| log.track_id == blank_id)
            .expect("blank raster channel");
        assert_eq!(blank_channel.media_records, 1);
        assert!(
            channels
                .iter()
                .any(|log| log.track_id == audio_id && log.media_records >= 1)
        );

        let destroys = presenter.destroys();
        assert_eq!(
            destroys
                .iter()
                .map(|destroy| destroy.track_id)
                .collect::<Vec<_>>(),
            vec![audio_id, blank_id],
            "audio tears down before the blank pane"
        );
        assert!(
            destroys
                .iter()
                .find(|destroy| destroy.track_id == audio_id)
                .expect("audio destroy")
                .closed_before_destroy,
            "audio ends its channel with ordered EOS before the destroy"
        );

        let _ = fs::remove_file(&path);
        session.close().unwrap();
    }

    #[test]
    fn owner_isolation_survives_same_local_ids_across_owners() {
        let path = write_pcm_wav("owners");
        let info = AudioDemuxer::inspect(&path).unwrap();

        let presenter_a = TestPresenter::start(80, 24).unwrap();
        let mut session_a = vivid_sdk::Session::connect(pane_producer(&presenter_a)).unwrap();
        let surface_a = session_a
            .create_surface(
                audio_surface(
                    session_a.info().root_context_id,
                    41,
                    &path,
                    BLANK_WIDTH,
                    BLANK_HEIGHT,
                ),
                &RequestMetadata::default(),
            )
            .unwrap();
        let mut blank_a = Some(fixed_blank_track(&mut session_a, &surface_a, 42).unwrap());
        let audio_a = fixed_audio_track(&mut session_a, &surface_a, &info, 43).unwrap();
        let channel_a = session_a.open_track_channel(&audio_a).unwrap();
        channel_a.send_audio(pane_packet(1, 1, 0)).unwrap();
        start_playback(
            &mut session_a,
            &surface_a,
            &audio_a,
            &mut blank_a,
            0,
            INITIAL_BUFFER_US,
        )
        .unwrap();

        // Owner B reuses every local numeric ID owner A is using right now.
        let presenter_b = TestPresenter::start(80, 24).unwrap();
        let mut session_b = vivid_sdk::Session::connect(pane_producer(&presenter_b)).unwrap();
        let surface_b = session_b
            .create_surface(
                audio_surface(
                    session_b.info().root_context_id,
                    41,
                    &path,
                    BLANK_WIDTH,
                    BLANK_HEIGHT,
                ),
                &RequestMetadata::default(),
            )
            .unwrap();
        let mut blank_b = Some(fixed_blank_track(&mut session_b, &surface_b, 42).unwrap());
        let audio_b = fixed_audio_track(&mut session_b, &surface_b, &info, 43).unwrap();
        let channel_b = session_b.open_track_channel(&audio_b).unwrap();
        channel_b.send_audio(pane_packet(1, 1, 0)).unwrap();
        start_playback(
            &mut session_b,
            &surface_b,
            &audio_b,
            &mut blank_b,
            0,
            INITIAL_BUFFER_US,
        )
        .unwrap();

        // Tear owner A down completely while owner B keeps its pane and audio.
        channel_a.close().unwrap();
        drop(channel_a);
        teardown_audio_surface(
            &mut session_a,
            &surface_a,
            Some(&audio_a),
            blank_a.as_ref(),
            44,
        );
        session_a.close().unwrap();
        drop(presenter_a);

        let channel_b = seek_generation(&mut session_b, &audio_b, channel_b).unwrap();
        channel_b.send_audio(pane_packet(2, 2, 20_000)).unwrap();
        start_playback(
            &mut session_b,
            &surface_b,
            &audio_b,
            &mut blank_b,
            20_000,
            INITIAL_BUFFER_US,
        )
        .unwrap();
        assert!(
            blank_b.is_some(),
            "owner B keeps its pane after A's teardown"
        );

        let observed_b = presenter_b.observed();
        let count_b = |object_id: u64, record: u16| {
            observed_b
                .iter()
                .filter(|request| request.object_id == object_id && request.record_type == record)
                .count()
        };
        assert_eq!(count_b(41, messages::ACTIVATE_TRACK), 2);
        assert_eq!(count_b(42, messages::CREATE_TRACK), 1);
        assert_eq!(count_b(43, messages::ADVANCE_CHANNEL), 1);
        assert_eq!(count_b(43, messages::PLAY), 2);
        assert!(
            presenter_b.destroys().is_empty(),
            "owner A's teardown never reaches owner B's objects"
        );

        channel_b.eos().unwrap();
        drop(channel_b);
        teardown_audio_surface(
            &mut session_b,
            &surface_b,
            Some(&audio_b),
            blank_b.as_ref(),
            44,
        );
        session_b.close().unwrap();
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn audio_previews_place_tracks_inside_the_pane_and_clean_up_on_closed_input() {
        use clap::Parser;

        let path = write_pcm_wav("preview");
        for (muted, visible) in [(false, true), (false, false), (true, true)] {
            let options = if muted { vec!["--mute"] } else { vec![] };
            let config =
                Config::try_parse_from(["vivi", "--preview"].into_iter().chain(options).chain([
                    "audio.wav",
                    "48",
                    "20",
                    "52",
                    "2",
                ]))
                .unwrap();
            let (_, rectangle) = config.preview_target().unwrap();
            let presenter = TestPresenter::start(100, 30).unwrap();
            let session = vivid_sdk::Session::connect(pane_producer(&presenter)).unwrap();
            let mut client = VividClient::from_session(session);
            let input = PaneInput::ended(visible);
            play_in(&config, &mut client, &path, Some((&input, rectangle))).unwrap();
            client.close().unwrap();

            let observed = presenter.observed();
            let tracks: Vec<_> = observed
                .iter()
                .filter(|r| r.record_type == messages::CREATE_TRACK)
                .map(|r| {
                    TrackConfiguration::decode(r.object_id, &Value::Map(r.payload.clone()), false)
                        .unwrap()
                })
                .collect();
            assert_eq!(
                tracks
                    .iter()
                    .any(|t| matches!(t.kind, KindConfiguration::Audio(_))),
                !muted
            );
            assert!(
                tracks
                    .iter()
                    .any(|t| matches!(t.kind, KindConfiguration::Raster(_)))
            );
            for track in &tracks {
                assert!(
                    observed
                        .iter()
                        .any(|r| r.record_type == messages::DESTROY_TRACK
                            && r.object_id == track.track_id)
                );
            }
            let nodes: Vec<_> = observed
                .iter()
                .filter(|r| matches!(r.record_type, messages::CREATE_NODE | messages::UPDATE_NODE))
                .map(|r| SceneNode::decode(r.object_id, &Value::Map(r.payload.clone())).unwrap())
                .collect();
            assert!(!nodes.is_empty());
            for node in &nodes {
                let cell = |key| {
                    node.geometry
                        .iter()
                        .find(|(k, _)| *k == key)
                        .unwrap()
                        .1
                        .as_u64()
                        .unwrap()
                        >> 32
                };
                assert!(cell(1) >= 52 && cell(1) + cell(3) <= 100);
                assert!(cell(2) >= 2 && cell(2) + cell(4) <= 22);
            }
            assert_eq!(nodes.last().unwrap().visible, visible);
            assert!(
                observed
                    .iter()
                    .any(|r| r.record_type == messages::DELETE_NODE)
            );
            assert!(
                observed
                    .iter()
                    .any(|r| r.record_type == messages::DESTROY_SURFACE)
            );
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn muted_preview_handles_live_hide_show_and_quit_without_an_audio_device() {
        use clap::Parser;

        let path = write_pcm_wav("preview-visibility");
        let config = Config::try_parse_from([
            "vivi",
            "--preview",
            "--mute",
            "audio.wav",
            "48",
            "20",
            "52",
            "2",
        ])
        .unwrap();
        let (_, rectangle) = config.preview_target().unwrap();
        let presenter = TestPresenter::start(100, 30).unwrap();
        let producer = pane_producer(&presenter);
        let input = PaneInput::idle();
        let controller = PlaybackUi::pane(&input, None);
        let audio_path = path.clone();
        let (done, result) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            let session = vivid_sdk::Session::connect(producer).unwrap();
            let mut client = VividClient::from_session(session);
            let outcome = play_in(&config, &mut client, &audio_path, Some((&input, rectangle)))
                .map_err(|error| error.to_string());
            client.close().unwrap();
            let _ = done.send(outcome);
        });
        let wait_visible = |visible| {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let last = presenter.observed().into_iter().rfind(|r| {
                    matches!(r.record_type, messages::CREATE_NODE | messages::UPDATE_NODE)
                });
                if last.is_some_and(|r| {
                    SceneNode::decode(r.object_id, &Value::Map(r.payload))
                        .unwrap()
                        .visible
                        == visible
                }) {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "audio pane visibility did not become {visible}"
                );
                thread::sleep(Duration::from_millis(5));
            }
        };
        wait_visible(true);
        controller.defer_command(Command::SetVisible(false));
        wait_visible(false);
        controller.defer_command(Command::SetVisible(true));
        wait_visible(true);
        controller.defer_command(Command::Quit);
        result
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        worker.join().unwrap();
        assert!(
            !presenter
                .observed()
                .iter()
                .filter(|r| r.record_type == messages::CREATE_TRACK)
                .any(|r| matches!(
                    TrackConfiguration::decode(r.object_id, &Value::Map(r.payload.clone()), false)
                        .unwrap()
                        .kind,
                    KindConfiguration::Audio(_)
                ))
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn dry_run_audio_only_play_places_the_pane_and_terminates() {
        let path = write_pcm_wav("dry-run");
        let config = Config {
            files: vec![path.clone()],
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
        let mut client = VividClient::connect(&config).unwrap();
        play(&config, &mut client, &path).unwrap();
        client.close().unwrap();
        let _ = fs::remove_file(&path);
    }
}
