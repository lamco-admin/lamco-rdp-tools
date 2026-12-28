//! What the server's graphics were made of, region by region.
//!
//! **Status:** Active (`rdpdo codec-info`, `RDPDO_GFX_TRACE`)
//!
//! The EGFX handler reports every region it paints and the session stamps each PDU it
//! reads, so this module can say, for a run, which codec painted what, how long each
//! region took to decode, which frames mixed codecs, and which codec last painted each
//! part of the screen. Nothing here changes what is painted.
//!
//! Decode time of a region is the gap since the last event of the same PDU: the PDU
//! start for the first region, the end of the previous region after that. The first
//! region of a PDU therefore also carries the ZGFX decompression of the whole PDU, and a
//! frame's later regions of an AVC444 update carry only their color conversion.
//!
//! Wire bytes are not known per region (ironrdp-egfx decodes inside `process`). A large
//! EGFX frame comes as several PDUs of its channel and only the last decodes and paints,
//! so the bytes of the PDUs on that channel before it count as its bytes, and its bytes
//! are split over its regions by area. The channel is learned from the first PDU that
//! paints, and what arrived on it before is credited to that frame. Audio on the same
//! dynamic channel lands in the nearest frame, which makes the figures approximate and
//! they are labeled so wherever they appear. Bytes of other channels and of PDUs between
//! frames that carry nothing for one count as other bytes.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use ironrdp_egfx::pdu::Codec1Type;
use serde::Serialize;
use tracing::warn;

/// Cells of the per-surface map are this many pixels on a side.
const CELL: u16 = 16;

/// Decode times kept per codec for the percentiles. A longer run reports the first
/// `MAX_SAMPLES` regions' percentiles and every region's total.
const MAX_SAMPLES: usize = 200_000;

/// The time the H.264 decoder has spent since it was last read, shared by the decoder,
/// which adds to it, and the graphics handler, which takes it when the picture arrives.
#[derive(Clone, Default)]
pub(crate) struct DecoderClock(Arc<Mutex<Duration>>);

impl DecoderClock {
    pub(crate) fn add(&self, spent: Duration) {
        *self.0.lock().expect("decoder clock mutex poisoned") += spent;
    }

    /// The time added since the last call, if any.
    pub(crate) fn take(&self) -> Option<Duration> {
        let spent = std::mem::take(&mut *self.0.lock().expect("decoder clock mutex poisoned"));
        (!spent.is_zero()).then_some(spent)
    }
}

/// What painted a region.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PaintKind {
    Uncompressed,
    RemoteFx,
    ClearCodec,
    Planar,
    Progressive,
    Avc420,
    Avc444,
    Avc444v2,
    Alpha,
    SolidFill,
    SurfaceCopy,
    CacheBlit,
}

impl PaintKind {
    /// The codec of a decoded bitmap update. Progressive tiles arrive as
    /// `Uncompressed`, so the handler decides that case from the PDU before.
    pub(crate) fn from_codec(codec: Codec1Type) -> Self {
        match codec {
            Codec1Type::Uncompressed => Self::Uncompressed,
            Codec1Type::RemoteFx => Self::RemoteFx,
            Codec1Type::ClearCodec => Self::ClearCodec,
            Codec1Type::Planar => Self::Planar,
            Codec1Type::Avc420 => Self::Avc420,
            Codec1Type::Alpha => Self::Alpha,
            Codec1Type::Avc444 => Self::Avc444,
            Codec1Type::Avc444v2 => Self::Avc444v2,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Uncompressed => "uncompressed",
            Self::RemoteFx => "remote_fx",
            Self::ClearCodec => "clear_codec",
            Self::Planar => "planar",
            Self::Progressive => "progressive",
            Self::Avc420 => "avc420",
            Self::Avc444 => "avc444",
            Self::Avc444v2 => "avc444v2",
            Self::Alpha => "alpha",
            Self::SolidFill => "solid_fill",
            Self::SurfaceCopy => "surface_copy",
            Self::CacheBlit => "cache_blit",
        }
    }

    /// Whether what this paints differs from the server's pixels. Progressive counts:
    /// a tile is lossy until its last refinement pass arrives.
    fn lossy(self) -> bool {
        matches!(
            self,
            Self::RemoteFx | Self::Progressive | Self::Avc420 | Self::Avc444 | Self::Avc444v2
        )
    }
}

/// Where a region is and how big.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Area {
    pub surface: u16,
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    /// Where the surface's corner is on screen, when the surface is mapped to it.
    pub origin: Option<(u16, u16)>,
}

impl Area {
    fn pixels(self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

/// One painted region, as written to the trace file.
#[derive(Debug, Serialize)]
struct RegionRecord {
    /// `region`, which tells these lines from the frame lines.
    record: &'static str,
    seq: u64,
    at_ms: f64,
    /// Zero-based index of the frame this region belongs to. Regions with one index
    /// made one frame, so a frame of more than one codec is visible in the file.
    frame: u64,
    kind: PaintKind,
    surface: u16,
    x: u16,
    y: u16,
    width: u16,
    height: u16,
    /// The region's corner on screen. Absent when its surface isn't mapped to the screen.
    out_x: Option<u16>,
    out_y: Option<u16>,
    decode_us: u64,
    /// The time inside the H.264 decoder for the picture this region shows, measured
    /// around the decoder's call. On the first region of a picture only: a picture's
    /// other regions, and regions of other codecs, have none.
    decoder_us: Option<u64>,
    pdu_to_paint_us: Option<u64>,
    wire_bytes_approx: u64,
}

/// One completed frame, as written to the trace file after its regions.
#[derive(Debug, Serialize)]
struct FrameRecord {
    /// `frame`.
    record: &'static str,
    at_ms: f64,
    /// When the session began processing the PDU that painted the frame's first
    /// region. From there to `at_ms` is the time the client took to decode and paint the
    /// frame. Absent for a frame that painted nothing.
    paint_started_ms: Option<f64>,
    /// The index the frame's regions carry.
    frame: u64,
    /// The id the server gave the frame, which its own records carry too.
    egfx_frame_id: Option<u32>,
    kinds: Vec<PaintKind>,
    regions: u64,
    /// The time inside the H.264 decoder for the frame's pictures.
    decoder_us: u64,
}

#[derive(Default)]
struct KindTotals {
    regions: u64,
    pixels: u64,
    wire_bytes: f64,
    decode_total: Duration,
    decode_max: Duration,
    decode_samples_us: Vec<u32>,
    decoder_total: Duration,
    decoder_max: Duration,
    decoder_samples_us: Vec<u32>,
}

/// A region seen during the current PDU, kept until the PDU's bytes can be split.
struct PendingRegion {
    record: RegionRecord,
    area: Area,
}

/// The codec that last painted each cell of one surface.
struct TileMap {
    columns: usize,
    rows: usize,
    cells: Vec<Option<PaintKind>>,
}

impl TileMap {
    fn new(width: u16, height: u16) -> Self {
        let columns = usize::from(width.div_ceil(CELL));
        let rows = usize::from(height.div_ceil(CELL));
        Self {
            columns,
            rows,
            cells: vec![None; columns * rows],
        }
    }

    fn paint(&mut self, area: Area, kind: PaintKind) {
        let first_column = usize::from(area.x / CELL);
        let first_row = usize::from(area.y / CELL);
        let last_column = usize::from(area.x.saturating_add(area.width.saturating_sub(1)) / CELL);
        let last_row = usize::from(area.y.saturating_add(area.height.saturating_sub(1)) / CELL);
        for row in first_row..=last_row.min(self.rows.saturating_sub(1)) {
            for column in first_column..=last_column.min(self.columns.saturating_sub(1)) {
                self.cells[row * self.columns + column] = Some(kind);
            }
        }
    }
}

/// Timing of a set of durations, in milliseconds.
#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct Timing {
    pub total: f64,
    pub p50: f64,
    pub p99: f64,
    pub max: f64,
}

#[derive(Debug, Serialize)]
pub(crate) struct KindReport {
    pub regions: u64,
    pub pixels: u64,
    /// The bytes of the PDUs that painted these regions, with the fragments before them,
    /// split by area, so approximate.
    pub wire_bytes_approx: u64,
    /// Per region: the first region of a PDU also carries the decode of the whole PDU,
    /// so read the total and max, and `pdu_processing_ms` for per-PDU times.
    pub decode_ms: Timing,
    /// Per picture: the time inside the H.264 decoder, measured around its call. Absent
    /// for the codecs rdpdo doesn't decode itself.
    pub decoder_ms: Option<Timing>,
}

#[derive(Debug, Serialize)]
pub(crate) struct CodecReport {
    pub frames: u64,
    /// Frames that carried regions of more than one codec.
    pub mixed_frames: u64,
    pub regions: u64,
    pub pixels: u64,
    pub codecs: BTreeMap<PaintKind, KindReport>,
    /// How many frames were made of which codecs, such as `clear_codec+avc420`.
    pub frame_composition: BTreeMap<String, u64>,
    /// The share of the screen's cells each codec last painted.
    pub screen_share: BTreeMap<PaintKind, f64>,
    /// The share of painted cells whose last painter is lossy.
    pub lossy_share: Option<f64>,
    /// Time to process each PDU that painted something: decompression, decode and
    /// painting, for the whole PDU. Read this and not the per-region decode time for
    /// Progressive and AVC444, where a PDU's whole decode lands on its first region.
    pub pdu_processing_ms: Option<Timing>,
    /// Bytes of PDUs that painted no region and weren't part of a frame that did
    /// (acknowledgements, surface commands, other channels).
    pub other_wire_bytes: u64,
}

pub(crate) struct GfxTrace {
    origin: Instant,
    /// The event the next region's decode time is measured from.
    last_mark: Instant,
    pdu_started_at: Option<Instant>,
    pdu_bytes: u64,
    pdu_regions: Vec<PendingRegion>,
    seq: u64,
    frame_kinds: BTreeSet<PaintKind>,
    frame_regions: u64,
    frame_decoder: Duration,
    /// When the PDU that painted the frame's first region began.
    frame_paint_started: Option<Instant>,
    /// Frames completed inside the PDU being processed. Their lines are written after
    /// the PDU's regions, which are only booked when the PDU ends.
    pending_frames: Vec<FrameRecord>,
    frames: u64,
    mixed_frames: u64,
    composition: BTreeMap<String, u64>,
    kinds: BTreeMap<PaintKind, KindTotals>,
    pdu_channel: Option<u16>,
    /// The channel the PDUs that painted came on, learned from the first of them.
    graphics_channel: Option<u16>,
    /// Bytes of PDUs on the graphics channel since the last one that painted.
    carry_bytes: u64,
    /// Bytes of PDUs that painted nothing, by channel, before the graphics channel is
    /// known. The first frame's fragments are among them.
    early_bytes: BTreeMap<u16, u64>,
    pdu_processing_us: Vec<u32>,
    processing_total: Duration,
    processing_max: Duration,
    other_wire_bytes: u64,
    surfaces: BTreeMap<u16, TileMap>,
    out: Option<std::io::BufWriter<std::fs::File>>,
}

impl GfxTrace {
    /// `trace_path` is `RDPDO_GFX_TRACE`: one JSON line per region goes there.
    pub(crate) fn new(trace_path: Option<&std::path::Path>) -> Self {
        let out = trace_path.and_then(|path| match std::fs::File::create(path) {
            Ok(file) => Some(std::io::BufWriter::new(file)),
            Err(error) => {
                warn!(path = %path.display(), %error, "graphics trace file not opened");
                None
            }
        });
        let now = Instant::now();
        Self {
            origin: now,
            last_mark: now,
            pdu_started_at: None,
            pdu_bytes: 0,
            pdu_regions: Vec::new(),
            seq: 0,
            frame_kinds: BTreeSet::new(),
            frame_regions: 0,
            frame_decoder: Duration::ZERO,
            frame_paint_started: None,
            pending_frames: Vec::new(),
            frames: 0,
            mixed_frames: 0,
            composition: BTreeMap::new(),
            kinds: BTreeMap::new(),
            pdu_channel: None,
            graphics_channel: None,
            carry_bytes: 0,
            early_bytes: BTreeMap::new(),
            pdu_processing_us: Vec::new(),
            processing_total: Duration::ZERO,
            processing_max: Duration::ZERO,
            other_wire_bytes: 0,
            surfaces: BTreeMap::new(),
            out,
        }
    }

    /// The session has read a PDU of `bytes` on MCS channel `channel` (when it has one)
    /// and starts processing it at `now`.
    pub(crate) fn begin_pdu(&mut self, now: Instant, bytes: usize, channel: Option<u16>) {
        self.pdu_channel = channel;
        self.pdu_started_at = Some(now);
        self.pdu_bytes = u64::try_from(bytes).unwrap_or(u64::MAX);
        self.last_mark = now;
    }

    /// A region is about to be painted. Its decode time is the gap since the last event.
    pub(crate) fn region(&mut self, at: Instant, kind: PaintKind, area: Area) {
        let decode = at.saturating_duration_since(self.last_mark);
        let pdu_to_paint = self
            .pdu_started_at
            .map(|started| at.saturating_duration_since(started));
        self.seq += 1;
        // Counted here and not when the PDU ends: an EndFrame in the same PDU as its
        // regions completes the frame before the PDU's regions are booked.
        self.frame_kinds.insert(kind);
        self.frame_regions += 1;
        if self.frame_paint_started.is_none() {
            self.frame_paint_started = Some(self.pdu_started_at.unwrap_or(at));
        }
        let record = RegionRecord {
            record: "region",
            seq: self.seq,
            at_ms: at.saturating_duration_since(self.origin).as_secs_f64() * 1000.0,
            frame: self.frames,
            kind,
            surface: area.surface,
            x: area.x,
            y: area.y,
            width: area.width,
            height: area.height,
            out_x: area.origin.map(|(x, _)| x.saturating_add(area.x)),
            out_y: area.origin.map(|(_, y)| y.saturating_add(area.y)),
            decode_us: micros(decode),
            decoder_us: None,
            pdu_to_paint_us: pdu_to_paint.map(micros),
            wire_bytes_approx: 0,
        };
        self.pdu_regions.push(PendingRegion { record, area });
    }

    /// The H.264 decoder spent `spent` on the picture the region reported last shows.
    pub(crate) fn decoder_time(&mut self, spent: Duration) {
        if let Some(pending) = self.pdu_regions.last_mut() {
            pending.record.decoder_us = Some(micros(spent));
            self.frame_decoder += spent;
        }
    }

    /// The region reported last is painted, so the next one's decode time starts here.
    pub(crate) fn region_done(&mut self, at: Instant) {
        self.last_mark = at;
    }

    /// The PDU is processed at `now`. Its bytes, with those of the fragments before it,
    /// are split over its regions and booked.
    pub(crate) fn end_pdu(&mut self, now: Instant) {
        let regions = std::mem::take(&mut self.pdu_regions);
        let total_pixels: u64 = regions.iter().map(|region| region.area.pixels()).sum();
        let mut bytes = self.pdu_bytes;
        if !regions.is_empty() && total_pixels > 0 {
            // A large EGFX frame comes as several PDUs of its channel, and only the last
            // one decodes and paints, so the bytes of the ones before it belong to it.
            bytes += std::mem::take(&mut self.carry_bytes);
            if self.graphics_channel.is_none()
                && let Some(channel) = self.pdu_channel
            {
                bytes += self.early_bytes.remove(&channel).unwrap_or(0);
                self.other_wire_bytes += self.early_bytes.values().sum::<u64>();
                self.early_bytes.clear();
            }
            self.graphics_channel = self.pdu_channel.or(self.graphics_channel);
            if let Some(started) = self.pdu_started_at {
                let spent = now.saturating_duration_since(started);
                self.processing_total += spent;
                self.processing_max = self.processing_max.max(spent);
                if self.pdu_processing_us.len() < MAX_SAMPLES {
                    self.pdu_processing_us
                        .push(u32::try_from(micros(spent)).unwrap_or(u32::MAX));
                }
            }
        } else if self.pdu_channel.is_some() && self.pdu_channel == self.graphics_channel {
            self.carry_bytes += bytes;
        } else if let (None, Some(channel)) = (self.graphics_channel, self.pdu_channel) {
            *self.early_bytes.entry(channel).or_insert(0) += bytes;
        } else {
            self.other_wire_bytes += bytes;
        }
        for mut pending in regions {
            let share = proportion_of(bytes, pending.area.pixels(), total_pixels);
            pending.record.wire_bytes_approx = rounded(share);
            self.book(pending, share);
        }
        self.pdu_started_at = None;
        self.pdu_bytes = 0;
        if !self.pending_frames.is_empty() {
            for frame in std::mem::take(&mut self.pending_frames) {
                self.write_record(&frame);
            }
            // A frame at a time, so a trace left by a killed run ends at a frame boundary.
            self.flush();
        }
    }

    fn book(&mut self, pending: PendingRegion, wire_bytes: f64) {
        let PendingRegion { record, area } = pending;
        let kind = record.kind;
        let decode = Duration::from_micros(record.decode_us);

        let totals = self.kinds.entry(kind).or_default();
        totals.regions += 1;
        totals.pixels += area.pixels();
        totals.wire_bytes += wire_bytes;
        totals.decode_total += decode;
        totals.decode_max = totals.decode_max.max(decode);
        if totals.decode_samples_us.len() < MAX_SAMPLES {
            totals
                .decode_samples_us
                .push(u32::try_from(record.decode_us).unwrap_or(u32::MAX));
        }
        if let Some(decoder_us) = record.decoder_us {
            let spent = Duration::from_micros(decoder_us);
            totals.decoder_total += spent;
            totals.decoder_max = totals.decoder_max.max(spent);
            if totals.decoder_samples_us.len() < MAX_SAMPLES {
                totals
                    .decoder_samples_us
                    .push(u32::try_from(decoder_us).unwrap_or(u32::MAX));
            }
        }
        if let Some(map) = self.surfaces.get_mut(&area.surface) {
            map.paint(area, kind);
        }
        self.write_record(&record);
    }

    fn write_record(&mut self, record: &impl Serialize) {
        let Some(out) = self.out.as_mut() else {
            return;
        };
        let written = serde_json::to_writer(&mut *out, record)
            .map_err(std::io::Error::from)
            .and_then(|()| out.write_all(b"\n"));
        if let Err(error) = written {
            warn!(%error, "graphics trace write failed, trace stopped");
            self.out = None;
        }
    }

    /// An EGFX frame is complete at `at`. `frame_id` is the id the server gave it.
    pub(crate) fn frame_complete(&mut self, at: Instant, frame_id: Option<u32>) {
        let record = FrameRecord {
            record: "frame",
            at_ms: at.saturating_duration_since(self.origin).as_secs_f64() * 1000.0,
            paint_started_ms: self.frame_paint_started.take().map(|started| {
                started.saturating_duration_since(self.origin).as_secs_f64() * 1000.0
            }),
            frame: self.frames,
            egfx_frame_id: frame_id,
            kinds: self.frame_kinds.iter().copied().collect(),
            regions: std::mem::take(&mut self.frame_regions),
            decoder_us: micros(std::mem::take(&mut self.frame_decoder)),
        };
        if self.pdu_started_at.is_some() {
            self.pending_frames.push(record);
        } else {
            self.write_record(&record);
            self.flush();
        }
        self.frames += 1;
        if self.frame_kinds.len() > 1 {
            self.mixed_frames += 1;
        }
        if !self.frame_kinds.is_empty() {
            let key = self
                .frame_kinds
                .iter()
                .map(|kind| kind.name())
                .collect::<Vec<_>>()
                .join("+");
            *self.composition.entry(key).or_insert(0) += 1;
        }
        self.frame_kinds.clear();
    }

    pub(crate) fn surface_created(&mut self, surface: u16, width: u16, height: u16) {
        self.surfaces.insert(surface, TileMap::new(width, height));
    }

    pub(crate) fn surface_deleted(&mut self, surface: u16) {
        self.surfaces.remove(&surface);
    }

    /// A graphics reset drops every surface; the server creates them again.
    pub(crate) fn surfaces_reset(&mut self) {
        self.surfaces.clear();
    }

    /// Writes buffered trace lines out. The session calls it when it ends.
    pub(crate) fn flush(&mut self) {
        if let Some(out) = self.out.as_mut()
            && let Err(error) = out.flush()
        {
            warn!(%error, "graphics trace flush failed");
        }
    }

    pub(crate) fn report(&self) -> CodecReport {
        let codecs: BTreeMap<PaintKind, KindReport> = self
            .kinds
            .iter()
            .map(|(kind, totals)| {
                (
                    *kind,
                    KindReport {
                        regions: totals.regions,
                        pixels: totals.pixels,
                        wire_bytes_approx: rounded(totals.wire_bytes),
                        decode_ms: timing(
                            totals.decode_total,
                            totals.decode_max,
                            &totals.decode_samples_us,
                        ),
                        decoder_ms: (!totals.decoder_samples_us.is_empty()).then(|| {
                            timing(
                                totals.decoder_total,
                                totals.decoder_max,
                                &totals.decoder_samples_us,
                            )
                        }),
                    },
                )
            })
            .collect();

        let mut painted = 0u64;
        let mut lossy = 0u64;
        let mut cells_by_kind: BTreeMap<PaintKind, u64> = BTreeMap::new();
        for kind in self
            .surfaces
            .values()
            .flat_map(|map| map.cells.iter().flatten())
        {
            painted += 1;
            lossy += u64::from(kind.lossy());
            *cells_by_kind.entry(*kind).or_insert(0) += 1;
        }
        let share = |cells: u64| proportion_of(1, cells, painted);
        CodecReport {
            frames: self.frames,
            mixed_frames: self.mixed_frames,
            regions: self.kinds.values().map(|totals| totals.regions).sum(),
            pixels: self.kinds.values().map(|totals| totals.pixels).sum(),
            codecs,
            frame_composition: self.composition.clone(),
            screen_share: cells_by_kind
                .into_iter()
                .map(|(kind, cells)| (kind, share(cells)))
                .collect(),
            lossy_share: (painted > 0).then(|| share(lossy)),
            pdu_processing_ms: (!self.pdu_processing_us.is_empty()).then(|| {
                timing(
                    self.processing_total,
                    self.processing_max,
                    &self.pdu_processing_us,
                )
            }),
            other_wire_bytes: self.other_wire_bytes
                + self.carry_bytes
                + self.early_bytes.values().sum::<u64>(),
        }
    }
}

/// `bytes` times `part` over `whole`, or 0 for an empty whole.
#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "byte, pixel and cell counts are far below 2^53"
)]
fn proportion_of(bytes: u64, part: u64, whole: u64) -> f64 {
    if whole == 0 {
        return 0.0;
    }
    bytes as f64 * part as f64 / whole as f64
}

#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a rounded, non-negative byte count"
)]
fn rounded(value: f64) -> u64 {
    value.round() as u64
}

fn micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

fn timing(total: Duration, max: Duration, samples_us: &[u32]) -> Timing {
    let mut sorted = samples_us.to_vec();
    sorted.sort_unstable();
    let at = |pct: usize| {
        if sorted.is_empty() {
            return 0.0;
        }
        let index = (pct * (sorted.len() - 1)).div_ceil(100);
        f64::from(sorted[index.min(sorted.len() - 1)]) / 1000.0
    };
    Timing {
        total: total.as_secs_f64() * 1000.0,
        p50: at(50),
        p99: at(99),
        max: max.as_secs_f64() * 1000.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(x: u16, y: u16, width: u16, height: u16) -> Area {
        Area {
            surface: 0,
            x,
            y,
            width,
            height,
            origin: Some((100, 50)),
        }
    }

    fn at(origin: Instant, ms: u64) -> Instant {
        origin + Duration::from_millis(ms)
    }

    #[test]
    fn a_regions_decode_time_is_the_gap_since_the_last_event_of_its_pdu() {
        let mut trace = GfxTrace::new(None);
        let t0 = Instant::now();
        trace.begin_pdu(at(t0, 1), 1000, None);
        trace.region(at(t0, 5), PaintKind::Avc420, area(0, 0, 64, 64));
        trace.region_done(at(t0, 6));
        trace.region(at(t0, 9), PaintKind::ClearCodec, area(64, 0, 64, 64));
        trace.region_done(at(t0, 9));
        trace.end_pdu(t0);

        let report = trace.report();
        assert_eq!(report.codecs[&PaintKind::Avc420].decode_ms.total, 4.0);
        assert_eq!(report.codecs[&PaintKind::ClearCodec].decode_ms.total, 3.0);
    }

    #[test]
    fn a_pdus_bytes_split_over_its_regions_by_area() {
        let mut trace = GfxTrace::new(None);
        let t0 = Instant::now();
        trace.begin_pdu(t0, 1000, None);
        trace.region(t0, PaintKind::Avc420, area(0, 0, 96, 64));
        trace.region_done(t0);
        trace.region(t0, PaintKind::ClearCodec, area(96, 0, 32, 64));
        trace.region_done(t0);
        trace.end_pdu(t0);
        // A PDU that painted nothing is other bytes.
        trace.begin_pdu(t0, 40, None);
        trace.end_pdu(t0);

        let report = trace.report();
        assert_eq!(report.codecs[&PaintKind::Avc420].wire_bytes_approx, 750);
        assert_eq!(report.codecs[&PaintKind::ClearCodec].wire_bytes_approx, 250);
        assert_eq!(report.other_wire_bytes, 40);
    }

    #[test]
    fn a_frame_with_two_codecs_is_mixed() {
        let mut trace = GfxTrace::new(None);
        let t0 = Instant::now();
        for (kinds, count) in [
            (vec![PaintKind::Avc420], 2),
            (vec![PaintKind::Avc420, PaintKind::ClearCodec], 1),
        ] {
            for _ in 0..count {
                trace.begin_pdu(t0, 10, None);
                for kind in &kinds {
                    trace.region(t0, *kind, area(0, 0, 16, 16));
                    trace.region_done(t0);
                }
                trace.end_pdu(t0);
                trace.frame_complete(t0, None);
            }
        }

        let report = trace.report();
        assert_eq!(report.frames, 3);
        assert_eq!(report.mixed_frames, 1);
        assert_eq!(report.frame_composition["avc420"], 2);
        assert_eq!(report.frame_composition["clear_codec+avc420"], 1);
    }

    #[test]
    fn the_map_keeps_the_last_painter_of_each_cell() {
        let mut trace = GfxTrace::new(None);
        trace.surface_created(0, 64, 32);
        let t0 = Instant::now();
        trace.begin_pdu(t0, 10, None);
        trace.region(t0, PaintKind::Avc420, area(0, 0, 64, 32));
        trace.region_done(t0);
        // The right half becomes lossless: 2 of the 8 cells' columns repainted.
        trace.region(t0, PaintKind::SolidFill, area(32, 0, 32, 32));
        trace.region_done(t0);
        trace.end_pdu(t0);

        let report = trace.report();
        assert_eq!(report.screen_share[&PaintKind::Avc420], 0.5);
        assert_eq!(report.screen_share[&PaintKind::SolidFill], 0.5);
        assert_eq!(report.lossy_share, Some(0.5));
    }

    #[test]
    fn a_reset_forgets_the_map_and_a_deleted_surface_stops_counting() {
        let mut trace = GfxTrace::new(None);
        trace.surface_created(0, 32, 32);
        trace.surface_created(1, 32, 32);
        let t0 = Instant::now();
        trace.begin_pdu(t0, 10, None);
        trace.region(t0, PaintKind::Planar, area(0, 0, 32, 32));
        trace.region_done(t0);
        trace.end_pdu(t0);
        assert_eq!(trace.report().screen_share[&PaintKind::Planar], 1.0);

        trace.surface_deleted(0);
        assert!(trace.report().screen_share.is_empty());
        trace.surfaces_reset();
        assert_eq!(trace.report().lossy_share, None);
    }

    #[test]
    fn the_fragments_before_a_painting_pdu_count_as_its_bytes() {
        let mut trace = GfxTrace::new(None);
        let t0 = Instant::now();
        let pdu = |trace: &mut GfxTrace, bytes: usize, channel: u16, paints: bool| {
            trace.begin_pdu(t0, bytes, Some(channel));
            if paints {
                trace.region(t0, PaintKind::Avc420, area(0, 0, 16, 16));
                trace.region_done(t0);
            }
            trace.end_pdu(t0);
        };
        // Before the graphics channel is known the bytes wait, by channel, for the first
        // PDU that paints.
        pdu(&mut trace, 800, 1003, false);
        pdu(&mut trace, 90, 1005, false);
        pdu(&mut trace, 200, 1003, true);
        pdu(&mut trace, 600, 1003, false);
        pdu(&mut trace, 700, 1003, false);
        pdu(&mut trace, 400, 1003, true);
        pdu(&mut trace, 50, 1004, false);

        let report = trace.report();
        assert_eq!(
            report.codecs[&PaintKind::Avc420].wire_bytes_approx,
            800 + 200 + 600 + 700 + 400
        );
        assert_eq!(report.other_wire_bytes, 90 + 50);
    }

    #[test]
    fn a_painting_pdus_whole_processing_time_is_reported() {
        let mut trace = GfxTrace::new(None);
        let t0 = Instant::now();
        for (start, end) in [(0, 4), (10, 22)] {
            trace.begin_pdu(at(t0, start), 100, None);
            trace.region(at(t0, start), PaintKind::Progressive, area(0, 0, 64, 64));
            trace.region_done(at(t0, start));
            trace.end_pdu(at(t0, end));
        }

        let spent = trace.report().pdu_processing_ms.expect("two PDUs painted");
        assert_eq!(spent.total, 16.0);
        assert_eq!(spent.max, 12.0);
    }

    #[test]
    fn percentiles_come_from_the_samples() {
        let samples: Vec<u32> = (1..=100).map(|n| n * 1000).collect();
        let result = timing(
            Duration::from_millis(5050),
            Duration::from_millis(100),
            &samples,
        );

        assert_eq!(result.p50, 51.0);
        assert_eq!(result.p99, 100.0);
        assert_eq!(result.max, 100.0);
        assert_eq!(result.total, 5050.0);
        assert_eq!(timing(Duration::ZERO, Duration::ZERO, &[]).p99, 0.0);
    }

    #[test]
    fn the_trace_file_gets_one_line_per_region() {
        let path =
            std::env::temp_dir().join(format!("gfx-trace-test-{}.ndjson", std::process::id()));
        let mut trace = GfxTrace::new(Some(&path));
        let t0 = Instant::now();
        trace.begin_pdu(t0, 100, None);
        trace.region(at(t0, 2), PaintKind::Avc444, area(0, 0, 32, 32));
        trace.region_done(at(t0, 2));
        trace.end_pdu(t0);
        trace.flush();

        let written = std::fs::read_to_string(&path).expect("trace file");
        std::fs::remove_file(&path).ok();
        let line: serde_json::Value = serde_json::from_str(written.trim()).expect("one JSON line");
        assert_eq!(line["record"], "region");
        assert_eq!(line["kind"], "avc444");
        assert_eq!(line["decode_us"], 2000);
        assert_eq!(line["wire_bytes_approx"], 100);
        assert_eq!(written.lines().count(), 1);
    }

    #[test]
    fn a_frame_that_ends_inside_its_pdu_counts_its_own_codecs() {
        // The server sends a frame's regions and its EndFrame in one PDU.
        let mut trace = GfxTrace::new(None);
        let t0 = Instant::now();
        for kinds in [
            vec![PaintKind::Avc420, PaintKind::ClearCodec],
            vec![PaintKind::Avc420],
        ] {
            trace.begin_pdu(t0, 10, None);
            for kind in kinds {
                trace.region(t0, kind, area(0, 0, 16, 16));
                trace.region_done(t0);
            }
            trace.frame_complete(t0, None);
            trace.end_pdu(t0);
        }

        let report = trace.report();
        assert_eq!(report.frames, 2);
        assert_eq!(report.mixed_frames, 1);
        assert_eq!(report.frame_composition["clear_codec+avc420"], 1);
        assert_eq!(report.frame_composition["avc420"], 1);
    }

    #[test]
    fn a_frame_line_follows_its_regions_and_carries_the_servers_frame_id() {
        let path =
            std::env::temp_dir().join(format!("gfx-trace-frames-{}.ndjson", std::process::id()));
        let mut trace = GfxTrace::new(Some(&path));
        let t0 = Instant::now();
        trace.begin_pdu(t0, 100, None);
        trace.region(at(t0, 1), PaintKind::ClearCodec, area(8, 4, 32, 32));
        trace.region_done(at(t0, 1));
        trace.frame_complete(at(t0, 2), Some(77));
        trace.end_pdu(at(t0, 2));

        let written = std::fs::read_to_string(&path).expect("trace file");
        std::fs::remove_file(&path).ok();
        let lines: Vec<serde_json::Value> = written
            .lines()
            .map(|line| serde_json::from_str(line).expect("JSON line"))
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["record"], "region");
        assert_eq!(lines[0]["frame"], 0);
        // The surface's corner is at 100, 50 on screen.
        assert_eq!(lines[0]["out_x"], 108);
        assert_eq!(lines[0]["out_y"], 54);
        assert_eq!(lines[1]["record"], "frame");
        assert_eq!(lines[1]["frame"], 0);
        assert_eq!(lines[1]["egfx_frame_id"], 77);
        assert_eq!(lines[1]["regions"], 1);
        assert_eq!(lines[1]["kinds"][0], "clear_codec");
        // The PDU that painted began two milliseconds before its frame completed.
        let started = lines[1]["paint_started_ms"].as_f64().expect("a time");
        let completed = lines[1]["at_ms"].as_f64().expect("a time");
        assert!((completed - started - 2.0).abs() < 0.001);
    }

    #[test]
    fn a_frames_painting_starts_with_the_pdu_of_its_first_region_not_of_its_end() {
        // The server sends the regions in one PDU and the EndFrame in another.
        let path =
            std::env::temp_dir().join(format!("gfx-trace-started-{}.ndjson", std::process::id()));
        let mut trace = GfxTrace::new(Some(&path));
        let t0 = Instant::now();
        trace.begin_pdu(at(t0, 10), 100, None);
        trace.region(at(t0, 12), PaintKind::Avc420, area(0, 0, 16, 16));
        trace.region_done(at(t0, 13));
        trace.end_pdu(at(t0, 13));
        trace.begin_pdu(at(t0, 20), 10, None);
        trace.frame_complete(at(t0, 20), Some(5));
        trace.end_pdu(at(t0, 20));
        // A frame that paints nothing has no start.
        trace.begin_pdu(at(t0, 30), 10, None);
        trace.frame_complete(at(t0, 30), Some(6));
        trace.end_pdu(at(t0, 30));

        let written = std::fs::read_to_string(&path).expect("trace file");
        std::fs::remove_file(&path).ok();
        let lines: Vec<serde_json::Value> = written
            .lines()
            .map(|line| serde_json::from_str(line).expect("JSON line"))
            .collect();
        let started = lines[1]["paint_started_ms"].as_f64().expect("a time");
        let completed = lines[1]["at_ms"].as_f64().expect("a time");
        assert!((completed - started - 10.0).abs() < 0.001);
        assert!(lines[2]["paint_started_ms"].is_null());
    }

    #[test]
    fn the_decoders_own_time_is_reported_for_the_picture_it_decoded() {
        let clock = DecoderClock::default();
        assert_eq!(clock.take(), None);
        clock.add(Duration::from_micros(700));
        clock.add(Duration::from_micros(300));
        let spent = clock.take().expect("time was added");
        assert_eq!(clock.take(), None);

        let path =
            std::env::temp_dir().join(format!("gfx-trace-decoder-{}.ndjson", std::process::id()));
        let mut trace = GfxTrace::new(Some(&path));
        let t0 = Instant::now();
        trace.begin_pdu(t0, 100, None);
        // One picture painted as two regions, then a region of another codec.
        trace.region(at(t0, 3), PaintKind::Avc420, area(0, 0, 16, 16));
        trace.decoder_time(spent);
        trace.region_done(at(t0, 3));
        trace.region(at(t0, 3), PaintKind::Avc420, area(16, 0, 16, 16));
        trace.region_done(at(t0, 3));
        trace.region(at(t0, 4), PaintKind::ClearCodec, area(32, 0, 16, 16));
        trace.region_done(at(t0, 4));
        trace.frame_complete(at(t0, 4), Some(1));
        trace.end_pdu(at(t0, 4));

        let written = std::fs::read_to_string(&path).expect("trace file");
        std::fs::remove_file(&path).ok();
        let lines: Vec<serde_json::Value> = written
            .lines()
            .map(|line| serde_json::from_str(line).expect("JSON line"))
            .collect();
        assert_eq!(lines[0]["decoder_us"], 1000);
        assert!(lines[1]["decoder_us"].is_null());
        assert!(lines[2]["decoder_us"].is_null());
        assert_eq!(lines[3]["decoder_us"], 1000);

        let report = trace.report();
        let decoder = report.codecs[&PaintKind::Avc420]
            .decoder_ms
            .as_ref()
            .expect("H.264 has decoder times");
        assert_eq!(decoder.total, 1.0);
        assert_eq!(decoder.max, 1.0);
        assert!(report.codecs[&PaintKind::ClearCodec].decoder_ms.is_none());
    }
}
