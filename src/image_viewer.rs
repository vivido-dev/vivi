use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use resvg::{
    tiny_skia::{Pixmap, Transform},
    usvg::{ImageHrefResolver, ImageKind, Options, Tree},
};
use sha2::{Digest, Sha256};
use vivid_protocol::messages::LaneClass;
use vivid_protocol::track::{KindConfiguration, TrackConfiguration, TrackMode};
use vivid_sdk::{
    CoordinateModel, ImageConfiguration, MILESTONE_OUTPUT_READY, MILESTONE_PRESENTED,
    RasterConfiguration, RequestMetadata, SlotBinding, SurfaceDefinition, SurfaceDescriptor,
    SurfaceRole, Track, TrackChannel, TrackWaitCondition,
};

use crate::cli::Config;
use crate::client::VividClient;
use crate::playback_ui::{Command, PaneInput, TerminalSession};
use crate::terminal_geometry::{
    Pane, TerminalGeometry, cells_for_pixels, place_full_window_surface, place_surface,
    reserve_rows, set_node_visible, update_full_window_surface,
};

const FIT_MARGIN_COLS: u16 = 4;
const FIT_MARGIN_ROWS: u16 = 2;
const PRESENTATION_TIMEOUT: Duration = Duration::from_secs(30);
const SLOT_RASTER: u64 = 3;
const SLOT_POSTER: u64 = 4;
const IMAGE_PNG: u64 = 1;
const IMAGE_JPEG: u64 = 2;
const MAX_NESTED_SVG_DEPTH: u8 = 8;
const MAX_ENCODED_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SVG_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ASSET_PIXELS: u64 = 16 * 1024 * 1024;
/// How often a pane or full-window image checks for commands and presenter events.
///
/// Short enough that hiding, closing, and resizing feel immediate; long enough to stay idle.
const STILL_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Where a still image goes.
#[derive(Clone, Copy)]
pub enum Placement<'a> {
    /// At the cursor, scrolling with the text, at natural size or shrunk to fit.
    Inline,
    /// Centered on the alternate screen, scaled to fill it, until a key is pressed.
    FullWindow,
    /// At the top of a file manager's pane, until its stdin closes.
    Pane(&'a PaneInput, Pane),
}

fn bounded_read(reader: impl Read, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "image input exceeds byte budget",
        ));
    }
    Ok(bytes)
}

fn expand_svg(encoded: &[u8]) -> io::Result<Vec<u8>> {
    if encoded.starts_with(&[0x1f, 0x8b]) {
        bounded_read(flate2::read::GzDecoder::new(encoded), MAX_SVG_BYTES)
    } else {
        bounded_read(encoded, MAX_SVG_BYTES)
    }
}

#[derive(Default)]
struct AssetBudget {
    bytes: AtomicU64,
    pixels: AtomicU64,
}
impl AssetBudget {
    fn charge(counter: &AtomicU64, value: u64, limit: u64) -> Option<()> {
        counter
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(value).filter(|next| *next <= limit)
            })
            .ok()
            .map(|_| ())
    }
    fn encoded(&self, data: &[u8]) -> Option<()> {
        Self::charge(&self.bytes, data.len() as u64, MAX_ENCODED_BYTES)?;
        if image::guess_format(data).is_ok() {
            let (width, height) = image::ImageReader::new(io::Cursor::new(data))
                .with_guessed_format()
                .ok()?
                .into_dimensions()
                .ok()?;
            raster_limits(width, height).ok()?;
            Self::charge(
                &self.pixels,
                u64::from(width).checked_mul(u64::from(height))?,
                MAX_ASSET_PIXELS,
            )?;
        }
        Some(())
    }
}

static SVG_FONT_DATABASE: OnceLock<Arc<resvg::usvg::fontdb::Database>> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DisplaySize {
    columns: u32,
    rows: u32,
}

#[derive(Debug)]
struct RasterImage {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

pub fn view(
    config: &Config,
    client: &mut VividClient,
    path: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let full_window = config.fullscreen && crate::playback_ui::PlaybackUi::enabled(config);
    view_in(
        config,
        client,
        path,
        if full_window {
            Placement::FullWindow
        } else {
            Placement::Inline
        },
    )
}

/// Shows one still image with `placement`.
///
/// Inline images return once presented and stay in the terminal. Full-window and pane images
/// stay until a key or the end of the pane's input, then remove themselves.
///
/// # Errors
///
/// Returns decoding, presenter, and terminal failures.
pub fn view_in(
    config: &Config,
    client: &mut VividClient,
    path: &Path,
    placement: Placement<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    let encoded = bounded_read(std::fs::File::open(path)?, MAX_ENCODED_BYTES)?;
    let format = image::guess_format(&encoded).ok();
    let svg = if format.is_none() {
        Some(render_svg(path, &encoded)?)
    } else {
        None
    };
    let (width, height) = match &svg {
        Some(svg) => (svg.width, svg.height),
        None => image::ImageReader::new(io::Cursor::new(&encoded))
            .with_guessed_format()?
            .into_dimensions()?,
    };
    // The alternate screen comes first: the presenter geometry is the one it shows.
    let terminal = matches!(placement, Placement::FullWindow)
        .then(TerminalSession::enter)
        .transpose()?;
    let geometry = TerminalGeometry::settled_presenter(client);
    let display = placed_size(placement, width, height, config.zoom, geometry);
    let surface_id = client.allocate_id()?;
    let node_id = client.allocate_id()?;
    let context_id = client.info().root_context_id;
    let surface = client.create_surface(
        image_surface(context_id, surface_id, path, width, height),
        &RequestMetadata::default(),
    )?;
    let mut node = match placement {
        Placement::Inline => {
            place_surface(client, &surface, node_id, display.columns, display.rows)?
        }
        Placement::FullWindow | Placement::Pane(..) => {
            let (column, row) = placed_origin(placement, display, geometry);
            place_full_window_surface(
                client,
                &surface,
                node_id,
                column,
                row,
                display.columns,
                display.rows,
            )?
        }
    };
    if let Placement::Pane(input, _) = placement
        && !input.visible()
    {
        set_node_visible(client, &mut node, false)?;
    }

    let encoded_kind = match format {
        Some(image::ImageFormat::Png) => Some(IMAGE_PNG),
        Some(image::ImageFormat::Jpeg) => Some(IMAGE_JPEG),
        _ => None,
    };
    let (track, channel) = if let Some(encoding) = encoded_kind {
        let configuration =
            encoded_image_track(client, &surface, encoding, width, height, &encoded)?;
        if client
            .probe_track(&probe_configuration(&configuration))?
            .supported
        {
            let (track, channel) = create_encoded_image_track(client, configuration, &encoded)?;
            if channel.is_none() {
                client.verbose(format_args!(
                    "image {}: presenter cache hit; skipped {} encoded bytes",
                    path.display(),
                    encoded.len()
                ));
            }
            (track, channel)
        } else {
            let rgba = decode_raster(&encoded, format, width, height)?;
            create_raster_track(client, &surface, width, height, &rgba)?
        }
    } else {
        let rgba = match svg {
            Some(svg) => svg.rgba,
            None => decode_raster(&encoded, format, width, height)?,
        };
        create_raster_track(client, &surface, width, height, &rgba)?
    };

    activate_and_finish_still_track(
        client,
        &surface,
        &track,
        channel.as_ref(),
        !config.no_wait,
        || {
            if !config.is_dry_run() && matches!(placement, Placement::Inline) {
                reserve_rows(display.rows)?;
            }
            Ok(())
        },
    )?;
    client.verbose(format_args!(
        "image surface {surface_id}: {} is {width}x{height}, presented at {}x{} cells",
        path.display(),
        display.columns,
        display.rows
    ));
    if matches!(placement, Placement::Inline) || config.is_dry_run() {
        return Ok(());
    }
    let shown = hold_still(client, placement, &mut node, (width, height), config.zoom);
    // Grid nodes vanish with the session anyway; deleting them is the polite, prompt way.
    let _ = client.delete_node(context_id, node_id, &RequestMetadata::default());
    let _ = client.destroy_track(&track, &RequestMetadata::default());
    let _ = client.destroy_surface(&surface, &RequestMetadata::default());
    drop(channel);
    drop(terminal);
    shown.map_err(Into::into)
}

/// The size of an image shown with `placement`.
fn placed_size(
    placement: Placement<'_>,
    width: u32,
    height: u32,
    zoom: f32,
    geometry: TerminalGeometry,
) -> DisplaySize {
    match placement {
        Placement::Inline => display_size(width, height, zoom, geometry, false),
        Placement::FullWindow => {
            let screen = Pane {
                column: 0,
                row: 0,
                columns: u32::from(geometry.cols),
                rows: u32::from(geometry.rows),
            };
            let fit = screen.fit_geometry(geometry, FIT_MARGIN_COLS, FIT_MARGIN_ROWS);
            display_size(width, height, zoom, fit, true)
        }
        Placement::Pane(_, pane) => {
            let fit = pane.fit_geometry(geometry, FIT_MARGIN_COLS, FIT_MARGIN_ROWS);
            display_size(width, height, zoom, fit, false)
        }
    }
}

/// The grid cell where a full-window or pane image starts.
fn placed_origin(
    placement: Placement<'_>,
    display: DisplaySize,
    geometry: TerminalGeometry,
) -> (u32, u32) {
    match placement {
        Placement::Pane(_, pane) => pane.origin(display.columns),
        Placement::Inline | Placement::FullWindow => {
            crate::video_player::centered_origin(geometry, display.columns, display.rows)
        }
    }
}

/// Keeps a full-window or pane image up until it is dismissed, following resizes.
///
/// A full-window image ends at any key; a pane image when its stdin closes, hiding and showing
/// on the way as the pane is covered and uncovered.
fn hold_still(
    client: &mut VividClient,
    placement: Placement<'_>,
    node: &mut vivid_sdk::SceneNode,
    (width, height): (u32, u32),
    zoom: f32,
) -> io::Result<()> {
    loop {
        match placement {
            Placement::Pane(input, _) => match input.try_command() {
                Some(Command::Quit) => return Ok(()),
                Some(Command::SetVisible(visible)) => set_node_visible(client, node, visible)?,
                Some(_) => {}
                None => {}
            },
            Placement::FullWindow => {
                if crossterm::event::poll(Duration::ZERO)? {
                    match crossterm::event::read()? {
                        crossterm::event::Event::Key(key)
                            if key.kind != crossterm::event::KeyEventKind::Release =>
                        {
                            return Ok(());
                        }
                        _ => {}
                    }
                }
            }
            Placement::Inline => return Ok(()),
        }
        if take_target_change(client)? {
            let geometry = TerminalGeometry::settled_presenter(client);
            let display = placed_size(placement, width, height, zoom, geometry);
            let (column, row) = placed_origin(placement, display, geometry);
            update_full_window_surface(client, node, column, row, display.columns, display.rows)?;
        }
        std::thread::sleep(STILL_POLL_INTERVAL);
    }
}

/// Applies pending target changes, reporting whether there were any.
///
/// # Errors
///
/// Returns `BrokenPipe` when the presenter closed the session.
fn take_target_change(client: &mut VividClient) -> io::Result<bool> {
    let deadline = Instant::now() + STILL_POLL_INTERVAL;
    let mut changed = false;
    while let Some(event) = client.take_event()? {
        match event {
            vivid_sdk::SessionEvent::TargetChanged(payload) => {
                client.apply_target_changed(&payload)?;
                changed = true;
            }
            vivid_sdk::SessionEvent::ConnectionClosed { diagnostic } => {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, diagnostic));
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    Ok(changed)
}

fn activate_and_finish_still_track(
    session: &mut vivid_sdk::Session,
    surface: &vivid_sdk::Surface,
    track: &Track,
    channel: Option<&TrackChannel>,
    wait_for_presentation: bool,
    after_presentation: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    session.wait_track(
        track,
        TrackWaitCondition::MilestoneSet,
        Some(MILESTONE_OUTPUT_READY),
        timeout_us(PRESENTATION_TIMEOUT),
    )?;
    session.activate_tracks(
        surface,
        &[SlotBinding {
            slot: track.configuration()?.slot,
            track_id: track.id(),
            expected_channel_generation: track.channel_generation(),
            required_milestone: MILESTONE_OUTPUT_READY,
        }],
        &RequestMetadata::default(),
    )?;
    if let Some(channel) = channel {
        // Retained stills finish with protocol EOS. Dropping this live channel as bare socket EOF
        // marks the track lost at a terminating gateway, so its next projection goes blank.
        channel.eos()?;
    }
    if wait_for_presentation {
        session.wait_track(
            track,
            TrackWaitCondition::MilestoneSet,
            Some(MILESTONE_PRESENTED),
            timeout_us(PRESENTATION_TIMEOUT),
        )?;
    }
    // Terminal bytes and Vivid media can use independent transports (notably under vvssh). Do
    // not clear the rows first and expose a blank rectangle while the image is still in flight.
    after_presentation()
}

fn create_encoded_image_track(
    session: &mut vivid_sdk::Session,
    configuration: TrackConfiguration,
    encoded: &[u8],
) -> io::Result<(Track, Option<TrackChannel>)> {
    let track = session.create_track(configuration, &RequestMetadata::default())?;
    let channel = if track.connection_required()? {
        let channel = session.open_track_channel(&track)?;
        channel.send_image(encoded)?;
        Some(channel)
    } else {
        None
    };
    Ok((track, channel))
}

fn image_surface(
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
            role: SurfaceRole::Figure,
            title: bounded_title(path),
            semantic_content_revision: 1,
            semantic_availability: 0,
            locator_hint: String::new(),
        },
        policy: 0,
        profile_parameters: vec![],
    }
}

fn encoded_image_track(
    client: &vivid_sdk::Session,
    surface: &vivid_sdk::Surface,
    encoding: u64,
    width: u32,
    height: u32,
    encoded: &[u8],
) -> io::Result<TrackConfiguration> {
    let encoded_length = u32::try_from(encoded.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "encoded image exceeds u32"))?;
    let retained_pixel_charge = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "image pixels overflow"))?;
    Ok(TrackConfiguration {
        direction: Default::default(),
        context_id: surface.context_id(),
        surface_id: surface.id(),
        track_id: client.allocate_id()?,
        slot: SLOT_POSTER,
        mode: TrackMode::Live,
        lane: LaneClass::Bulk,
        maximum_record_body: encoded_length,
        maximum_rate_millihertz: 1,
        maximum_encoded_bits_per_second: u64::from(encoded_length).saturating_mul(8).max(1),
        maximum_records_per_second: 1,
        maximum_inflight_body_bytes: u64::from(encoded_length),
        kind: KindConfiguration::EncodedImage(ImageConfiguration {
            encoding,
            width,
            height,
            encoded_length,
            sha256: Some(Sha256::digest(encoded).into()),
            cache_lookup: true,
        }),
        target_latency_us: 0,
        maximum_latency_us: 1_000_000,
        retained_pixel_charge,
    })
}

/// The immutable configuration for a full-frame RGBA raster track on `surface`.
pub(crate) fn raster_track_configuration(
    session: &vivid_sdk::Session,
    surface: &vivid_sdk::Surface,
    width: u32,
    height: u32,
) -> io::Result<TrackConfiguration> {
    let (maximum_record_body, retained_pixel_charge) = raster_limits(width, height)?;
    Ok(TrackConfiguration {
        direction: Default::default(),
        context_id: surface.context_id(),
        surface_id: surface.id(),
        track_id: session.allocate_id()?,
        slot: SLOT_RASTER,
        mode: TrackMode::Live,
        lane: LaneClass::Bulk,
        maximum_record_body,
        maximum_rate_millihertz: 1,
        maximum_encoded_bits_per_second: u64::from(maximum_record_body).saturating_mul(8).max(1),
        maximum_records_per_second: 1,
        maximum_inflight_body_bytes: u64::from(maximum_record_body),
        kind: KindConfiguration::Raster(RasterConfiguration {
            width,
            height,
            alpha_mode: 1,
            delta_enabled: false,
            maximum_delta_operations: 1,
            zstd_enabled: false,
        }),
        target_latency_us: 0,
        maximum_latency_us: 1_000_000,
        retained_pixel_charge,
    })
}

/// Sends one full RGBA frame as the raster track's first (and typically only) record.
pub(crate) fn send_full_raster_frame(
    session: &mut vivid_sdk::Session,
    track: &vivid_sdk::Track,
    rgba: &[u8],
) -> io::Result<()> {
    let channel = session.open_track_channel(track)?;
    channel.send_raster(1, 1, rgba, false)?;
    // The last channel handle shuts down both socket halves. Keep it alive
    // until the presenter has consumed EOS and retained the still.
    channel.eos()?;
    session.wait_track(
        track,
        TrackWaitCondition::MilestoneSet,
        Some(vivid_sdk::MILESTONE_EOS_ACCEPTED),
        timeout_us(PRESENTATION_TIMEOUT),
    )?;
    Ok(())
}

fn create_raster_track(
    client: &mut vivid_sdk::Session,
    surface: &vivid_sdk::Surface,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> io::Result<(Track, Option<TrackChannel>)> {
    let expected_length = usize::try_from(u64::from(width) * u64::from(height))
        .ok()
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "raster size overflow"))?;
    if rgba.len() != expected_length {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "RGBA data length does not match raster dimensions",
        ));
    }
    let configuration = raster_track_configuration(client, surface, width, height)?;
    if !client
        .probe_track(&probe_configuration(&configuration))?
        .supported
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "presenter rejected both encoded-image and raster track configurations",
        ));
    }
    let track = client.create_track(configuration, &RequestMetadata::default())?;
    let channel = client.open_track_channel(&track)?;
    channel.send_raster(1, 1, rgba, false)?;
    Ok((track, Some(channel)))
}

fn decode_raster(
    encoded: &[u8],
    format: Option<image::ImageFormat>,
    width: u32,
    height: u32,
) -> io::Result<Vec<u8>> {
    raster_limits(width, height)?;
    let format = format
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unknown raster image format"))?;
    image::load_from_memory_with_format(encoded, format)
        .map_err(io::Error::other)
        .map(|image| image.into_rgba8().into_raw())
}

fn render_svg(path: &Path, encoded: &[u8]) -> io::Result<RasterImage> {
    let canonical_path = std::fs::canonicalize(path)?;
    let root = canonical_path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "SVG has no parent directory"))?
        .to_path_buf();
    let tree = parse_svg_tree(encoded, &root, &root, 0, Arc::new(AssetBudget::default())).map_err(
        |error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("could not parse SVG: {error}"),
            )
        },
    )?;
    let size = tree.size().to_int_size();
    let width = size.width();
    let height = size.height();
    raster_limits(width, height)?;

    let mut pixmap = Pixmap::new(width, height)
        .ok_or_else(|| io::Error::other("could not allocate SVG raster"))?;
    resvg::render(&tree, Transform::default(), &mut pixmap.as_mut());
    Ok(RasterImage {
        width,
        height,
        rgba: pixmap.take_demultiplied(),
    })
}

fn parse_svg_tree(
    encoded: &[u8],
    root: &Path,
    resource_directory: &Path,
    depth: u8,
    budget: Arc<AssetBudget>,
) -> io::Result<Tree> {
    let expanded = expand_svg(encoded)?;
    AssetBudget::charge(&budget.bytes, expanded.len() as u64, MAX_ENCODED_BYTES)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "SVG asset budget exhausted"))?;
    let options = svg_options(root, resource_directory, depth, budget);
    Tree::from_data(&expanded, &options).map_err(io::Error::other)
}

fn svg_options(
    root: &Path,
    resource_directory: &Path,
    depth: u8,
    budget: Arc<AssetBudget>,
) -> Options<'static> {
    let confined_root = root.to_path_buf();
    let current_directory = resource_directory.to_path_buf();
    let string_budget = budget.clone();
    let resolve_string = Box::new(move |href: &str, _options: &Options| {
        if depth >= MAX_NESTED_SVG_DEPTH {
            return None;
        }
        let path = confined_resource_path(&confined_root, &current_directory, href)?;
        let data =
            Arc::new(bounded_read(std::fs::File::open(&path).ok()?, MAX_ENCODED_BYTES).ok()?);
        string_budget.encoded(&data)?;
        match image::guess_format(&data).ok() {
            Some(image::ImageFormat::Jpeg) => Some(ImageKind::JPEG(data)),
            Some(image::ImageFormat::Png) => Some(ImageKind::PNG(data)),
            Some(image::ImageFormat::Gif) => Some(ImageKind::GIF(data)),
            Some(image::ImageFormat::WebP) => Some(ImageKind::WEBP(data)),
            _ => {
                let directory = path.parent()?;
                parse_svg_tree(
                    &data,
                    &confined_root,
                    directory,
                    depth + 1,
                    string_budget.clone(),
                )
                .ok()
                .map(ImageKind::SVG)
            }
        }
    });
    let data_root = root.to_path_buf();
    let data_directory = resource_directory.to_path_buf();
    Options {
        resources_dir: Some(resource_directory.to_path_buf()),
        image_href_resolver: ImageHrefResolver {
            resolve_data: Box::new(move |mime, data, options| {
                budget.encoded(&data)?;
                if mime == "image/svg+xml" {
                    if depth >= MAX_NESTED_SVG_DEPTH {
                        return None;
                    }
                    return parse_svg_tree(
                        &data,
                        &data_root,
                        &data_directory,
                        depth + 1,
                        budget.clone(),
                    )
                    .ok()
                    .map(ImageKind::SVG);
                }
                ImageHrefResolver::default_data_resolver()(mime, data, options)
            }),
            resolve_string,
        },
        fontdb: svg_font_database(),
        ..Options::default()
    }
}

fn svg_font_database() -> Arc<resvg::usvg::fontdb::Database> {
    SVG_FONT_DATABASE
        .get_or_init(|| {
            let mut database = resvg::usvg::fontdb::Database::new();
            database.load_system_fonts();
            Arc::new(database)
        })
        .clone()
}

fn confined_resource_path(root: &Path, current: &Path, href: &str) -> Option<std::path::PathBuf> {
    use std::path::Component;

    let relative = Path::new(href);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::Prefix(_)))
    {
        return None;
    }
    let canonical = std::fs::canonicalize(current.join(relative)).ok()?;
    canonical.starts_with(root).then_some(canonical)
}

fn raster_limits(width: u32, height: u32) -> io::Result<(u32, u64)> {
    let maximum_record_body =
        vivid_protocol::media::rgba8_raw_frame_body_len(width, height).map_err(io::Error::other)?;
    if width > 8192 || height > 8192 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "raster dimensions exceed the Vivid 8192-pixel limit",
        ));
    }
    let retained_pixel_charge = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "raster pixels overflow"))?;
    Ok((maximum_record_body, retained_pixel_charge))
}

fn probe_configuration(configuration: &TrackConfiguration) -> TrackConfiguration {
    let mut probe = configuration.clone();
    probe.track_id = 0;
    probe
}

fn bounded_title(path: &Path) -> String {
    let title = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("image");
    title.chars().take(256).collect()
}

fn timeout_us(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

/// The cells an image takes in `geometry`'s drawable area, shrunk to fit and, with `upscale`,
/// grown to fill it.
fn display_size(
    width: u32,
    height: u32,
    zoom: f32,
    geometry: TerminalGeometry,
    upscale: bool,
) -> DisplaySize {
    let desired_width = (width as f64 * f64::from(zoom)).round().max(1.0);
    let desired_height = (height as f64 * f64::from(zoom)).round().max(1.0);
    let maximum_width = f64::from(geometry.drawable_width_px(FIT_MARGIN_COLS));
    let maximum_height = f64::from(geometry.drawable_height_px(FIT_MARGIN_ROWS));
    let fit = (maximum_width / desired_width).min(maximum_height / desired_height);
    let scale = if upscale { fit } else { fit.min(1.0) };
    let target_width = (desired_width * scale).round().clamp(1.0, maximum_width) as u32;
    let target_height = (desired_height * scale).round().clamp(1.0, maximum_height) as u32;

    DisplaySize {
        columns: cells_for_pixels(target_width, geometry.cell_width_px),
        rows: cells_for_pixels(target_height, geometry.cell_height_px),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::io::Cursor;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;
    use vivid_sdk::presenter::{MediaConfig, PresenterListener, SocketListener, VirtualVivid};
    use vivid_sdk::testing::{ROOT_SECRET_HEX, Script, TargetKind, TestPresenter};

    #[test]
    fn input_and_asset_budgets_reject_before_unbounded_growth() {
        assert!(bounded_read(&b"12345"[..], 4).is_err());
        assert_eq!(bounded_read(&b"1234"[..], 4).unwrap(), b"1234");
        let counter = AtomicU64::new(MAX_ASSET_PIXELS - 1);
        assert!(AssetBudget::charge(&counter, 2, MAX_ASSET_PIXELS).is_none());
        assert_eq!(counter.load(Ordering::Relaxed), MAX_ASSET_PIXELS - 1);
    }

    #[test]
    fn compressed_svg_expansion_is_bounded() {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        for _ in 0..=MAX_SVG_BYTES / 8192 {
            encoder.write_all(&[b' '; 8192]).unwrap();
        }
        let encoded = encoder.finish().unwrap();
        assert!(encoded.len() < 100_000);
        assert!(expand_svg(&encoded).is_err());
    }

    static TEMPORARY_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    struct TemporaryDirectory(PathBuf);

    impl TemporaryDirectory {
        fn new() -> Self {
            let sequence = TEMPORARY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("vivi-svg-test-{}-{sequence}", std::process::id()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TemporaryDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn render_temporary_svg(
        directory: &TemporaryDirectory,
        source: &[u8],
    ) -> io::Result<RasterImage> {
        let path = directory.path().join("image.svg");
        std::fs::write(&path, source)?;
        render_svg(&path, source)
    }

    fn test_producer(presenter: &TestPresenter) -> vivid_sdk::ProducerConfig {
        vivid_sdk::ProducerConfig {
            endpoint_control: Some(presenter.endpoint().to_owned()),
            endpoint_realtime: Some(presenter.endpoint().to_owned()),
            endpoint_bulk: Some(presenter.endpoint().to_owned()),
            authentication: vivid_sdk::ProducerAuthentication::root_hex(ROOT_SECRET_HEX).unwrap(),
            ..Default::default()
        }
    }

    #[test]
    fn encoded_image_channel_survives_activation_before_rows_are_reserved() {
        let script = Script::new();
        script.delay(
            vivid_protocol::messages::WAIT_SATISFIED,
            Duration::from_millis(50),
        );
        let presenter = TestPresenter::start_with(
            TargetKind::Terminal {
                columns: 80,
                rows: 24,
            },
            script,
        )
        .unwrap();
        let mut session = vivid_sdk::Session::connect(test_producer(&presenter)).unwrap();
        let context_id = session.info().root_context_id;
        let surface = session
            .create_surface(
                image_surface(context_id, 41, Path::new("image.png"), 1, 1),
                &RequestMetadata::default(),
            )
            .unwrap();
        let mut encoded = Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(1, 1)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        let encoded = encoded.into_inner();
        let configuration =
            encoded_image_track(&session, &surface, IMAGE_PNG, 1, 1, &encoded).unwrap();

        let (track, channel) =
            create_encoded_image_track(&mut session, configuration, &encoded).unwrap();
        let started = Instant::now();
        let mut rows_reserved_after = None;
        activate_and_finish_still_track(
            &mut session,
            &surface,
            &track,
            channel.as_ref(),
            true,
            || {
                rows_reserved_after = Some(started.elapsed());
                Ok(())
            },
        )
        .unwrap();
        assert!(
            rows_reserved_after.unwrap() >= Duration::from_millis(80),
            "row reservation ran before the delayed presentation acknowledgement"
        );
        session.close().unwrap();
    }

    #[test]
    fn clean_close_retains_encoded_image_through_nested_presenter() {
        let listener = SocketListener::bind("tcp:127.0.0.1:0").unwrap();
        let endpoint = listener.endpoint();
        let presenter = VirtualVivid::start_eventless(listener, MediaConfig::default()).unwrap();
        presenter.update_metrics(7, 80, 24, (8, 16));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut producer = test_producer_endpoint(endpoint, &secret);
        producer.producer_name = "vivi-image-retention-test".into();
        let mut session = vivid_sdk::Session::connect(producer).unwrap();
        let session_id = session.info().session_id;
        let context_id = session.info().root_context_id;
        let surface = session
            .create_surface(
                image_surface(context_id, 41, Path::new("image.png"), 1, 1),
                &RequestMetadata::default(),
            )
            .unwrap();
        let marker = session.anchor_marker(context_id, 43).unwrap();
        presenter.observe_marker(7, &marker[2..marker.len() - 2], 2, 3, false);
        session
            .create_node(
                &vivid_sdk::SceneNode {
                    owning_context_id: context_id,
                    node_id: 42,
                    surface_context_id: surface.context_id(),
                    surface_id: surface.id(),
                    geometry: vec![
                        (0, vivid_protocol::cbor::Value::Unsigned(2)),
                        (1, vivid_protocol::cbor::Value::Unsigned(0)),
                        (2, vivid_protocol::cbor::Value::Unsigned(0)),
                        (3, vivid_protocol::cbor::Value::Unsigned(1_u64 << 32)),
                        (4, vivid_protocol::cbor::Value::Unsigned(1_u64 << 32)),
                        (5, vivid_protocol::cbor::Value::Unsigned(1)),
                        (6, vivid_protocol::cbor::Value::Unsigned(context_id)),
                        (7, vivid_protocol::cbor::Value::Unsigned(43)),
                    ],
                    fit: vivid_sdk::Fit::Contain,
                    linear_sampling: true,
                    z_index: 0,
                    visible: true,
                    opacity: u16::MAX,
                    clip: None,
                },
                &RequestMetadata::default(),
            )
            .unwrap();

        let mut encoded = Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(1, 1)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        let encoded = encoded.into_inner();
        let configuration =
            encoded_image_track(&session, &surface, IMAGE_PNG, 1, 1, &encoded).unwrap();
        let (track, channel) =
            create_encoded_image_track(&mut session, configuration, &encoded).unwrap();
        // A real vvmux actor publishes the newly created source before awaiting decoder output.
        presenter.projection_snapshot(&HashSet::from([7]));
        activate_and_finish_still_track(
            &mut session,
            &surface,
            &track,
            channel.as_ref(),
            true,
            || Ok(()),
        )
        .unwrap();
        session.close().unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let snapshot = presenter.projection_snapshot(&HashSet::from([7]));
            if snapshot.sources.len() == 1 && snapshot.nodes.len() == 1 {
                assert_eq!(snapshot.sources[0].key.producer, session_id);
                assert!(snapshot.sources[0].retained.is_some());
                break;
            }
            assert!(
                Instant::now() < deadline,
                "clean image completion disappeared from the nested projection"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn test_producer_endpoint(endpoint: String, secret: &str) -> vivid_sdk::ProducerConfig {
        vivid_sdk::ProducerConfig {
            endpoint_control: Some(endpoint.clone()),
            endpoint_realtime: Some(endpoint.clone()),
            endpoint_bulk: Some(endpoint),
            authentication: vivid_sdk::ProducerAuthentication::root_hex(secret).unwrap(),
            ..Default::default()
        }
    }

    #[test]
    fn pane_image_is_placed_in_the_pane_starts_hidden_when_covered_and_is_removed() {
        use vivid_protocol::cbor::Value;
        use vivid_protocol::messages::{CREATE_NODE, DELETE_NODE, UPDATE_NODE};
        let directory = TemporaryDirectory::new();
        let path = directory.path().join("red.png");
        image::RgbaImage::from_pixel(40, 20, image::Rgba([255, 0, 0, 255]))
            .save(&path)
            .unwrap();
        let presenter = TestPresenter::start(100, 30).unwrap();
        let session = vivid_sdk::Session::connect(test_producer(&presenter)).unwrap();
        let mut client = VividClient::from_session(session);
        let config = <Config as clap::Parser>::try_parse_from([
            "vivi",
            "--control-endpoint",
            "unused",
            "--preview",
            "red.png",
            "48",
            "27",
        ])
        .unwrap();
        let pane = Pane {
            column: 52,
            row: 2,
            columns: 48,
            rows: 27,
        };
        // Stdin already closed while the pane was covered: shown hidden, then removed.
        let input = PaneInput::ended(false);
        view_in(&config, &mut client, &path, Placement::Pane(&input, pane)).unwrap();
        client.close().unwrap();

        let observed = presenter.observed();
        let geometry = |record: u16| {
            let request = observed
                .iter()
                .find(|request| request.record_type == record)
                .unwrap_or_else(|| panic!("no record {record}"));
            let node = request
                .payload
                .iter()
                .find_map(|(key, value)| match value {
                    Value::Map(fields) if *key == 4 => Some(fields.clone()),
                    _ => None,
                })
                .unwrap();
            let cell = |key| {
                node.iter()
                    .find(|(k, _)| *k == key)
                    .and_then(|(_, v)| v.as_u64())
            };
            (
                cell(1).map(|x| x >> 32),
                cell(2).map(|y| y >> 32),
                cell(3).map(|w| w >> 32),
            )
        };
        let (x, y, width) = geometry(CREATE_NODE);
        let width = width.unwrap();
        assert!(width < 48, "a small image is not stretched across the pane");
        assert_eq!((x, y), (Some(52 + (48 - width) / 2), Some(2)));
        assert!(
            observed
                .iter()
                .any(|request| request.record_type == UPDATE_NODE)
        );
        assert!(
            observed
                .iter()
                .any(|request| request.record_type == DELETE_NODE)
        );
    }

    #[test]
    fn natural_size_is_preserved_when_it_fits() {
        let geometry = TerminalGeometry::with_cell_size(120, 40, 10, 20);
        assert_eq!(
            display_size(640, 360, 1.0, geometry, false),
            DisplaySize {
                columns: 64,
                rows: 18
            }
        );
    }

    #[test]
    fn large_media_shrinks_to_terminal_margin() {
        let geometry = TerminalGeometry::with_cell_size(80, 24, 10, 20);
        assert_eq!(
            display_size(1280, 720, 1.0, geometry, false),
            DisplaySize {
                columns: 76,
                rows: 22
            }
        );
    }

    #[test]
    fn full_window_fills_the_screen_and_panes_keep_small_images_small() {
        let geometry = TerminalGeometry::with_cell_size(80, 24, 10, 20);
        let full = placed_size(Placement::FullWindow, 64, 36, 1.0, geometry);
        assert_eq!(
            full,
            DisplaySize {
                columns: 80,
                rows: 23
            }
        );
        assert_eq!(placed_origin(Placement::FullWindow, full, geometry), (0, 0));

        let input = PaneInput::idle();
        let pane = Pane {
            column: 41,
            row: 2,
            columns: 38,
            rows: 20,
        };
        let small = placed_size(Placement::Pane(&input, pane), 100, 100, 1.0, geometry);
        assert_eq!(
            small,
            DisplaySize {
                columns: 10,
                rows: 5
            }
        );
        assert_eq!(
            placed_origin(Placement::Pane(&input, pane), small, geometry),
            (55, 2)
        );
        let large = placed_size(Placement::Pane(&input, pane), 4000, 1000, 1.0, geometry);
        assert_eq!(
            large,
            DisplaySize {
                columns: 38,
                rows: 5
            }
        );
    }

    #[test]
    fn svg_renders_declared_dimensions_color_and_transparency() {
        let directory = TemporaryDirectory::new();
        let image = render_temporary_svg(
            &directory,
            br##"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="1"><rect width="1" height="1" fill="#ff0000"/></svg>"##,
        )
        .unwrap();

        assert_eq!((image.width, image.height), (2, 1));
        assert_eq!(image.rgba, [255, 0, 0, 255, 0, 0, 0, 0]);
    }

    #[test]
    fn svg_uses_resvg_default_size_when_dimensions_are_omitted() {
        let directory = TemporaryDirectory::new();
        let image = render_temporary_svg(
            &directory,
            br#"<svg xmlns="http://www.w3.org/2000/svg"><rect width="100%" height="100%" fill="blue"/></svg>"#,
        )
        .unwrap();

        assert_eq!((image.width, image.height), (100, 100));
    }

    #[test]
    fn malformed_and_oversized_svg_inputs_are_rejected() {
        let malformed_directory = TemporaryDirectory::new();
        let error = render_temporary_svg(&malformed_directory, b"<svg").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);

        let oversized_directory = TemporaryDirectory::new();
        let error = render_temporary_svg(
            &oversized_directory,
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="5000" height="5000"/>"#,
        )
        .unwrap_err();
        let size = error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<vivid_protocol::media::SizeError>());
        assert_eq!(
            size,
            Some(&vivid_protocol::media::SizeError::TooLarge),
            "{error}"
        );
    }

    #[test]
    fn svg_can_render_an_image_from_its_directory() {
        let directory = TemporaryDirectory::new();
        image::RgbaImage::from_pixel(1, 1, image::Rgba([0, 255, 0, 255]))
            .save(directory.path().join("asset.png"))
            .unwrap();
        let image = render_temporary_svg(
            &directory,
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"><image href="asset.png" width="1" height="1"/></svg>"#,
        )
        .unwrap();

        assert_eq!(image.rgba, [0, 255, 0, 255]);
    }

    #[test]
    fn svg_resource_paths_are_confined_without_parent_traversal() {
        let directory = TemporaryDirectory::new();
        let root = directory.path().join("root");
        let child = root.join("child");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::write(root.join("asset.png"), b"asset").unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let child = std::fs::canonicalize(child).unwrap();

        assert_eq!(
            confined_resource_path(&root, &root, "asset.png"),
            Some(root.join("asset.png"))
        );
        assert!(confined_resource_path(&root, &child, "../asset.png").is_none());
        assert!(
            confined_resource_path(&root, &root, root.join("asset.png").to_str().unwrap())
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn svg_resource_symlinks_cannot_escape_the_directory_tree() {
        use std::os::unix::fs::symlink;

        let directory = TemporaryDirectory::new();
        let root = directory.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let outside = directory.path().join("outside.png");
        std::fs::write(&outside, b"outside").unwrap();
        symlink(&outside, root.join("escape.png")).unwrap();
        let root = std::fs::canonicalize(root).unwrap();

        assert!(confined_resource_path(&root, &root, "escape.png").is_none());
    }
}
