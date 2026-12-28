//! Compares the pictures a client decoded with the pictures the server captured.
//!
//! **Status:** Active (`rdpdo compare-pictures`)
//!
//! Both sides are `.llcap` recordings ([`crate::picture_log`]) with an index beside
//! them: JSON lines that give, for a picture, its time in the recording (`t_us`) and the
//! EGFX frame it is (`egfx_frame_id`). The client's picture after frame N is compared
//! with the picture the server sent as frame N. With the client's graphics trace
//! (`RDPDO_GFX_TRACE`) the comparison is also made region by region, so a difference
//! can be laid at the codec that painted it, and the part of the picture the frame
//! didn't paint is measured apart. A lossy codec leaves differences there too, so the
//! comparison also counts the pixels that changed between two pictures the server sent
//! and that the later frame didn't paint: those are changes the server didn't send, and
//! they stay counted until a frame paints them.
//!
//! A lossy codec's picture differs from its source by design, so the figures are
//! measures (largest difference of a color channel, mean difference, PSNR), not a
//! verdict. Alpha isn't compared. The PSNR is also given for brightness and for color
//! apart (BT.709, full range), because 4:2:0 H.264 loses color where it keeps brightness.

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    picture_log::{Reader, Record},
    surface_log::index_path,
};

/// A color channel off by more than this counts as over tolerance, unless the caller
/// says otherwise.
pub(crate) const DEFAULT_TOLERANCE: u8 = 16;

/// The regions with the largest differences that the report lists one by one.
const WORST_REGIONS: usize = 20;

/// The frames with the most unsent changes that the report lists one by one.
const WORST_UNSENT_FRAMES: usize = 10;

pub(crate) struct Inputs {
    /// The server's recording of the pictures it captured.
    pub source: PathBuf,
    /// Its index, when it isn't the recording's name with `.index.ndjson` added.
    pub source_index: Option<PathBuf>,
    /// The client's recording of the pictures it decoded.
    pub client: PathBuf,
    pub client_index: Option<PathBuf>,
    /// The client's graphics trace, for the region by region comparison.
    pub trace: Option<PathBuf>,
    /// A color channel that differs by more than this counts as over tolerance.
    pub tolerance: u8,
}

/// A line of an index. Lines that describe the file, or a gap, lack the fields a picture
/// has and are skipped.
#[derive(Deserialize)]
struct IndexLine {
    /// Null on the line of a frame that was sent and whose picture the recording dropped
    /// (the server's index, from its schema 2).
    t_us: Option<u64>,
    egfx_frame_id: Option<u32>,
}

/// A line of the graphics trace: a region or a frame.
#[derive(Deserialize)]
struct TraceLine {
    record: Option<String>,
    frame: Option<u64>,
    egfx_frame_id: Option<u32>,
    kind: Option<String>,
    out_x: Option<u16>,
    out_y: Option<u16>,
    width: Option<u16>,
    height: Option<u16>,
}

#[derive(Debug, Clone, PartialEq)]
struct Region {
    kind: String,
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

/// How two sets of pixels differ.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Measure {
    pixels: u64,
    /// Pixels where any color channel differs.
    differing: u64,
    /// Pixels where a color channel differs by more than the tolerance.
    over_tolerance: u64,
    max_diff: u8,
    sum_abs: u64,
    sum_squares: u64,
    /// Squared differences of brightness (Y), one sample a pixel.
    luma_squares: f64,
    /// Squared differences of color (Cb and Cr), two samples a pixel.
    chroma_squares: f64,
}

impl Measure {
    /// Adds two rows of BGRA pixels of the same length.
    fn add_row(&mut self, a: &[u8], b: &[u8], tolerance: u8) {
        for (a, b) in a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0) {
            self.add_pixel(*a, *b, tolerance);
        }
    }

    fn add_pixel(&mut self, a: [u8; 4], b: [u8; 4], tolerance: u8) {
        let mut largest = 0;
        for channel in 0..3 {
            let diff = a[channel].abs_diff(b[channel]);
            largest = largest.max(diff);
            self.sum_abs += u64::from(diff);
            self.sum_squares += u64::from(diff) * u64::from(diff);
        }
        self.pixels += 1;
        self.differing += u64::from(largest > 0);
        self.over_tolerance += u64::from(largest > tolerance);
        self.max_diff = self.max_diff.max(largest);
        if largest > 0 {
            // The transform is linear, so the difference of two pixels' Y, Cb and Cr is
            // the Y, Cb and Cr of their difference. The pixels are BGRA.
            let [blue, green, red] =
                [0, 1, 2].map(|channel| f64::from(a[channel]) - f64::from(b[channel]));
            let luma = 0.2126 * red + 0.7152 * green + 0.0722 * blue;
            let (cb, cr) = ((blue - luma) / 1.8556, (red - luma) / 1.5748);
            self.luma_squares += luma * luma;
            self.chroma_squares += cb * cb + cr * cr;
        }
    }

    fn merge(&mut self, other: &Self) {
        self.pixels += other.pixels;
        self.differing += other.differing;
        self.over_tolerance += other.over_tolerance;
        self.max_diff = self.max_diff.max(other.max_diff);
        self.sum_abs += other.sum_abs;
        self.sum_squares += other.sum_squares;
        self.luma_squares += other.luma_squares;
        self.chroma_squares += other.chroma_squares;
    }

    fn report(&self) -> MeasureReport {
        let samples = self.pixels as f64 * 3.0;
        let mean_squares = if samples > 0.0 {
            self.sum_squares as f64 / samples
        } else {
            0.0
        };
        MeasureReport {
            pixels: self.pixels,
            differing_pixels: self.differing,
            pixels_over_tolerance: self.over_tolerance,
            max_diff: self.max_diff,
            mean_abs_diff: if samples > 0.0 {
                round3(self.sum_abs as f64 / samples)
            } else {
                0.0
            },
            psnr_db: psnr(mean_squares),
            luma_psnr_db: psnr(self.luma_squares / (self.pixels as f64).max(1.0)),
            chroma_psnr_db: psnr(self.chroma_squares / (self.pixels as f64 * 2.0).max(1.0)),
        }
    }
}

/// The PSNR, in decibels, of 8-bit samples whose mean squared difference is
/// `mean_squares`. None when they don't differ.
fn psnr(mean_squares: f64) -> Option<f64> {
    // Below this the difference is rounding in the color transform, not in the pixels.
    (mean_squares > 1e-9).then(|| round3(10.0 * (255.0 * 255.0 / mean_squares).log10()))
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct MeasureReport {
    pub pixels: u64,
    pub differing_pixels: u64,
    pub pixels_over_tolerance: u64,
    /// The largest difference of a color channel, 0 to 255.
    pub max_diff: u8,
    pub mean_abs_diff: f64,
    /// Absent when the pixels are identical.
    pub psnr_db: Option<f64>,
    /// The PSNR of brightness alone (Y of BT.709, full range). Absent when it is identical.
    pub luma_psnr_db: Option<f64>,
    /// The PSNR of color alone (Cb and Cr). Absent when it is identical.
    pub chroma_psnr_db: Option<f64>,
}

#[derive(Default)]
struct KindTotals {
    regions: u64,
    exact: u64,
    over_tolerance: u64,
    measure: Measure,
}

#[derive(Debug, Serialize)]
pub(crate) struct KindReport {
    pub regions: u64,
    /// Regions identical to their source.
    pub exact_regions: u64,
    /// Regions with a pixel over the tolerance.
    pub regions_over_tolerance: u64,
    #[serde(flatten)]
    pub measure: MeasureReport,
}

#[derive(Debug, Serialize)]
pub(crate) struct RegionReport {
    pub egfx_frame_id: u32,
    pub kind: String,
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
    #[serde(flatten)]
    pub measure: MeasureReport,
}

#[derive(Debug, Serialize)]
pub(crate) struct Comparison {
    pub width: usize,
    pub height: usize,
    pub tolerance: u8,
    /// Client pictures compared with the source picture of the same frame.
    pub frames_compared: u64,
    /// Client pictures whose frame the source's index doesn't name, or whose source
    /// picture isn't in the recording.
    pub frames_without_source: u64,
    /// Those of `frames_without_source` whose frame the source's index names without a
    /// picture: the server sent the frame and its recording dropped the picture.
    pub frames_source_unrecorded: u64,
    /// Client pictures its own index doesn't give a frame for.
    pub frames_without_frame_id: u64,
    /// Pictures the client's recorder dropped.
    pub client_pictures_lost: u64,
    /// Frames with a pixel over the tolerance anywhere.
    pub frames_over_tolerance: u64,
    /// Every compared picture, whole.
    pub whole: MeasureReport,
    /// The regions the compared frames painted, by what painted them. Absent without a
    /// trace.
    pub kinds: Option<BTreeMap<String, KindReport>>,
    /// The part of each compared picture its frame didn't paint. Absent without a trace.
    pub unpainted: Option<MeasureReport>,
    /// Changes between two sent pictures that the later frame didn't paint. Absent
    /// without a trace.
    pub unsent_changes: Option<UnsentReport>,
    /// The regions that differ most, largest first.
    pub worst_regions: Vec<RegionReport>,
}

fn read_lines<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Vec<T>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(number, line)| {
            serde_json::from_str(line)
                .with_context(|| format!("{} line {}", path.display(), number + 1))
        })
        .collect()
}

/// The regions each EGFX frame painted, from the client's trace. A region painted on a
/// surface that isn't on screen has no place in the picture and is left out.
fn regions_by_frame(path: &Path) -> Result<HashMap<u32, Vec<Region>>> {
    let mut by_index: HashMap<u64, Vec<Region>> = HashMap::new();
    let mut ids: HashMap<u64, u32> = HashMap::new();
    for line in read_lines::<TraceLine>(path)? {
        let Some(frame) = line.frame else {
            continue;
        };
        if line.record.as_deref() == Some("frame") {
            if let Some(id) = line.egfx_frame_id {
                ids.insert(frame, id);
            }
            continue;
        }
        let (Some(kind), Some(x), Some(y), Some(width), Some(height)) =
            (line.kind, line.out_x, line.out_y, line.width, line.height)
        else {
            continue;
        };
        by_index.entry(frame).or_default().push(Region {
            kind,
            x: usize::from(x),
            y: usize::from(y),
            width: usize::from(width),
            height: usize::from(height),
        });
    }
    Ok(ids
        .into_iter()
        .map(|(index, id)| (id, by_index.remove(&index).unwrap_or_default()))
        .collect())
}

/// The part of `region` that lies inside a picture of `width` by `height`.
fn clipped(region: &Region, width: usize, height: usize) -> Option<(usize, usize, usize, usize)> {
    let right = (region.x + region.width).min(width);
    let bottom = (region.y + region.height).min(height);
    (region.x < right && region.y < bottom).then_some((region.x, region.y, right, bottom))
}

/// Pixels that changed between two pictures the server sent and that the later frame
/// didn't paint.
#[derive(Debug, Serialize)]
pub(crate) struct UnsentReport {
    /// Such pixels, summed over the frames. A pixel that changes again unpainted counts
    /// again.
    pub pixels: u64,
    /// Frames that had any.
    pub frames: u64,
    /// Pixels that were never painted after such a change, by the last compared frame.
    pub still_unsent_at_end: u64,
    /// The frames with the most, largest first.
    pub worst_frames: Vec<UnsentFrame>,
}

/// The unsent changes of one frame and the box around them.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct UnsentFrame {
    pub egfx_frame_id: u32,
    pub pixels: u64,
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

#[derive(Default)]
struct Unsent {
    /// The source picture of the frame compared before this one.
    previous: Vec<u8>,
    /// Pixels changed and not painted since.
    stale: Vec<bool>,
    pixels: u64,
    frames: u64,
    worst: Vec<UnsentFrame>,
}

impl Unsent {
    /// A client picture couldn't be compared, so what its frame painted is unknown and
    /// the next picture has no sent picture before it to be compared with.
    fn skip(&mut self) {
        self.previous.clear();
    }

    fn note(&mut self, frame: UnsentFrame) {
        self.pixels += frame.pixels;
        self.frames += 1;
        self.worst.push(frame);
        self.worst
            .sort_by_key(|frame| std::cmp::Reverse(frame.pixels));
        self.worst.truncate(WORST_UNSENT_FRAMES);
    }

    fn report(&self) -> UnsentReport {
        UnsentReport {
            pixels: self.pixels,
            frames: self.frames,
            still_unsent_at_end: self.stale.iter().map(|&stale| u64::from(stale)).sum(),
            worst_frames: self.worst.clone(),
        }
    }
}

struct Totals {
    width: usize,
    height: usize,
    tolerance: u8,
    whole: Measure,
    unpainted: Measure,
    kinds: BTreeMap<String, KindTotals>,
    worst: Vec<(Measure, u32, Region)>,
    frames_over_tolerance: u64,
    /// Which pixels the frame at hand painted.
    painted: Vec<bool>,
    unsent: Unsent,
}

impl Totals {
    /// Compares one frame's client picture with its source picture.
    fn frame(&mut self, frame_id: u32, source: &[u8], client: &[u8], regions: Option<&[Region]>) {
        let row_bytes = self.width * 4;
        let mut whole = Measure::default();
        let Some(regions) = regions else {
            for (a, b) in source
                .chunks_exact(row_bytes)
                .zip(client.chunks_exact(row_bytes))
            {
                whole.add_row(a, b, self.tolerance);
            }
            self.close_frame(&whole);
            return;
        };

        self.painted.fill(false);
        for region in regions {
            let Some((left, top, right, bottom)) = clipped(region, self.width, self.height) else {
                continue;
            };
            let mut measure = Measure::default();
            for y in top..bottom {
                let bytes = y * row_bytes + left * 4..y * row_bytes + right * 4;
                measure.add_row(&source[bytes.clone()], &client[bytes], self.tolerance);
                self.painted[y * self.width + left..y * self.width + right].fill(true);
            }
            let totals = self.kinds.entry(region.kind.clone()).or_default();
            totals.regions += 1;
            totals.exact += u64::from(measure.max_diff == 0);
            totals.over_tolerance += u64::from(measure.over_tolerance > 0);
            totals.measure.merge(&measure);
            self.note_worst(measure, frame_id, region);
        }

        self.rest_of_frame(frame_id, source, client, &mut whole);
        self.close_frame(&whole);
    }

    /// Measures the whole picture and the part of it the frame didn't paint, and finds
    /// the pixels that changed since the picture sent before and weren't painted.
    fn rest_of_frame(&mut self, frame_id: u32, source: &[u8], client: &[u8], whole: &mut Measure) {
        let mut unpainted = Measure::default();
        let mut changed = 0u64;
        // The box around the unsent changes: left, top, right and bottom, inclusive.
        let mut around = (usize::MAX, usize::MAX, 0, 0);
        self.unsent.stale.resize(self.painted.len(), false);
        let previous = self.unsent.previous.as_chunks::<4>().0;
        let pixels = source
            .as_chunks::<4>()
            .0
            .iter()
            .zip(client.as_chunks::<4>().0);
        for (index, (a, b)) in pixels.enumerate() {
            whole.add_pixel(*a, *b, self.tolerance);
            if self.painted[index] {
                self.unsent.stale[index] = false;
                continue;
            }
            unpainted.add_pixel(*a, *b, self.tolerance);
            if previous
                .get(index)
                .is_some_and(|before| before[..3] != a[..3])
            {
                changed += 1;
                self.unsent.stale[index] = true;
                let (x, y) = (index % self.width, index / self.width);
                around = (
                    around.0.min(x),
                    around.1.min(y),
                    around.2.max(x),
                    around.3.max(y),
                );
            }
        }
        self.unpainted.merge(&unpainted);
        if changed > 0 {
            self.unsent.note(UnsentFrame {
                egfx_frame_id: frame_id,
                pixels: changed,
                x: around.0,
                y: around.1,
                width: around.2 - around.0 + 1,
                height: around.3 - around.1 + 1,
            });
        }
        self.unsent.previous.clear();
        self.unsent.previous.extend_from_slice(source);
    }

    fn close_frame(&mut self, whole: &Measure) {
        self.frames_over_tolerance += u64::from(whole.over_tolerance > 0);
        self.whole.merge(whole);
    }

    /// Keeps the regions that differ most, by largest difference and then by how many
    /// pixels are over the tolerance.
    fn note_worst(&mut self, measure: Measure, frame_id: u32, region: &Region) {
        if measure.max_diff == 0 {
            return;
        }
        let rank = |measure: &Measure| (measure.max_diff, measure.over_tolerance);
        if self.worst.len() == WORST_REGIONS
            && self
                .worst
                .last()
                .is_some_and(|(least, ..)| rank(least) >= rank(&measure))
        {
            return;
        }
        self.worst.push((measure, frame_id, region.clone()));
        self.worst
            .sort_by_key(|(measure, ..)| std::cmp::Reverse(rank(measure)));
        self.worst.truncate(WORST_REGIONS);
    }
}

/// What the indexes and the trace say about the two recordings.
struct Frames {
    /// The time in the source's recording of the picture sent as each frame, or None
    /// when the frame was sent and the recording dropped its picture.
    source_times: HashMap<u32, Option<u64>>,
    /// The frame each client picture is, by the picture's time in the client's recording.
    client_ids: HashMap<u64, u32>,
    regions: Option<HashMap<u32, Vec<Region>>>,
}

impl Frames {
    fn load(inputs: &Inputs) -> Result<Self> {
        let index_of = |recording: &Path, given: &Option<PathBuf>| {
            given.clone().unwrap_or_else(|| index_path(recording))
        };
        // When the server sent a frame id more than once (a reconnect starts them again),
        // the first line with it is the one a client's first session saw. That holds for
        // a frame whose picture wasn't recorded too: a later picture with its id is
        // another frame.
        let mut source_times = HashMap::new();
        for line in read_lines::<IndexLine>(&index_of(&inputs.source, &inputs.source_index))? {
            if let Some(id) = line.egfx_frame_id {
                source_times.entry(id).or_insert(line.t_us);
            }
        }
        let client_index = index_of(&inputs.client, &inputs.client_index);
        Ok(Self {
            source_times,
            client_ids: read_lines::<IndexLine>(&client_index)?
                .into_iter()
                .filter_map(|line| Some((line.t_us?, line.egfx_frame_id?)))
                .collect(),
            regions: inputs.trace.as_deref().map(regions_by_frame).transpose()?,
        })
    }
}

/// Client pictures by what became of them.
#[derive(Default)]
struct Counts {
    compared: u64,
    without_source: u64,
    source_unrecorded: u64,
    without_frame_id: u64,
    client_lost: u64,
}

pub(crate) fn compare(inputs: &Inputs) -> Result<Comparison> {
    let frames = Frames::load(inputs)?;
    let mut source = Reader::open(&inputs.source)?;
    let mut client = Reader::open(&inputs.client)?;
    let (width, height) = client.size();
    ensure!(
        source.size() == (width, height),
        "the source's pictures are {}x{} and the client's {width}x{height}",
        source.size().0,
        source.size().1
    );

    let mut totals = Totals {
        width,
        height,
        tolerance: inputs.tolerance,
        whole: Measure::default(),
        unpainted: Measure::default(),
        kinds: BTreeMap::new(),
        worst: Vec::new(),
        frames_over_tolerance: 0,
        painted: vec![false; width * height],
        unsent: Unsent::default(),
    };
    let mut counts = Counts::default();
    // The time of the source picture the reader holds, and whether the source has ended.
    let mut source_at: Option<u64> = None;
    let mut source_ended = false;

    while let Some(record) = client.next_record()? {
        let t_us = match record {
            Record::Gap { lost, .. } => {
                counts.client_lost += u64::from(lost);
                totals.unsent.skip();
                continue;
            }
            Record::Picture { t_us } => t_us,
        };
        let Some(&frame_id) = frames.client_ids.get(&t_us) else {
            counts.without_frame_id += 1;
            totals.unsent.skip();
            continue;
        };
        let sent = frames.source_times.get(&frame_id);
        let Some(&Some(wanted)) = sent else {
            counts.without_source += 1;
            counts.source_unrecorded += u64::from(sent.is_some());
            totals.unsent.skip();
            continue;
        };
        while !source_ended && source_at.is_none_or(|at| at < wanted) {
            match source.next_record()? {
                Some(Record::Picture { t_us }) => source_at = Some(t_us),
                Some(Record::Gap { .. }) => {}
                None => source_ended = true,
            }
        }
        if source_at != Some(wanted) {
            counts.without_source += 1;
            totals.unsent.skip();
            continue;
        }
        let frame_regions = frames
            .regions
            .as_ref()
            .map(|regions| regions.get(&frame_id).map_or(&[][..], Vec::as_slice));
        totals.frame(frame_id, source.picture(), client.picture(), frame_regions);
        counts.compared += 1;
    }
    Ok(totals.report(&counts, frames.regions.is_some()))
}

impl Totals {
    fn report(self, counts: &Counts, traced: bool) -> Comparison {
        Comparison {
            width: self.width,
            height: self.height,
            tolerance: self.tolerance,
            frames_compared: counts.compared,
            frames_without_source: counts.without_source,
            frames_source_unrecorded: counts.source_unrecorded,
            frames_without_frame_id: counts.without_frame_id,
            client_pictures_lost: counts.client_lost,
            frames_over_tolerance: self.frames_over_tolerance,
            whole: self.whole.report(),
            kinds: traced.then(|| {
                self.kinds
                    .iter()
                    .map(|(kind, totals)| {
                        (
                            kind.clone(),
                            KindReport {
                                regions: totals.regions,
                                exact_regions: totals.exact,
                                regions_over_tolerance: totals.over_tolerance,
                                measure: totals.measure.report(),
                            },
                        )
                    })
                    .collect()
            }),
            unpainted: traced.then(|| self.unpainted.report()),
            unsent_changes: traced.then(|| self.unsent.report()),
            worst_regions: self
                .worst
                .into_iter()
                .map(|(measure, egfx_frame_id, region)| RegionReport {
                    egfx_frame_id,
                    kind: region.kind,
                    x: region.x,
                    y: region.y,
                    width: region.width,
                    height: region.height,
                    measure: measure.report(),
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;
    use crate::picture_log::Writer;

    /// A picture of a test recording: its time, the frame id it was sent as (if any), the
    /// gray level of its pixels, and single pixels (x, y) set to another level.
    type Shot<'a> = (u64, Option<u32>, u8, &'a [(usize, usize, u8)]);

    /// A scratch folder for one test's files, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let folder =
                std::env::temp_dir().join(format!("picture-compare-{}-{name}", std::process::id()));
            std::fs::create_dir_all(&folder).expect("scratch folder");
            Self(folder)
        }

        fn file(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }

        /// Writes a recording of 4x4 pictures and its index.
        fn recording(&self, name: &str, pictures: &[Shot<'_>]) -> PathBuf {
            let path = self.file(name);
            let mut writer = Writer::create(&path, 4, 4).expect("recording");
            let mut index = std::fs::File::create(index_path(&path)).expect("index");
            writeln!(index, "{}", serde_json::json!({ "schema": 1 })).expect("header");
            for &(t_us, frame_id, level, changes) in pictures {
                let mut pixels = vec![level; 4 * 4 * 4];
                for &(x, y, value) in changes {
                    pixels[(y * 4 + x) * 4..(y * 4 + x) * 4 + 3].fill(value);
                }
                writer.write_picture(t_us, &pixels).expect("picture");
                writeln!(
                    index,
                    "{}",
                    serde_json::json!({ "t_us": t_us, "egfx_frame_id": frame_id })
                )
                .expect("index line");
            }
            writer.flush().expect("flush");
            path
        }

        fn inputs(&self, source: PathBuf, client: PathBuf, trace: Option<&str>) -> Inputs {
            Inputs {
                source,
                source_index: None,
                client,
                client_index: None,
                trace: trace.map(|text| {
                    let path = self.file("trace.ndjson");
                    std::fs::write(&path, text).expect("trace");
                    path
                }),
                tolerance: 8,
            }
        }
    }

    /// Replaces the index of `recording` with `lines`.
    fn write_index(recording: &Path, lines: &[serde_json::Value]) {
        let mut index = std::fs::File::create(index_path(recording)).expect("index");
        for line in lines {
            writeln!(index, "{line}").expect("index line");
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    #[test]
    fn a_client_picture_is_compared_with_the_source_picture_of_its_frame() {
        let scratch = Scratch::new("join");
        // The source recorded a picture it never sent between the two it did, and the
        // client's clock has nothing to do with the source's.
        let source = scratch.recording(
            "source.llcap",
            &[
                (100, Some(7), 10, &[]),
                (200, None, 99, &[]),
                (300, Some(8), 20, &[]),
            ],
        );
        let client = scratch.recording(
            "client.llcap",
            &[(5, Some(7), 10, &[]), (6, Some(8), 20, &[(1, 1, 30)])],
        );

        let result = compare(&scratch.inputs(source, client, None)).expect("comparison");

        assert_eq!(result.frames_compared, 2);
        assert_eq!(result.frames_without_source, 0);
        assert_eq!(result.whole.pixels, 32);
        assert_eq!(result.whole.differing_pixels, 1);
        assert_eq!(result.whole.max_diff, 10);
        assert_eq!(result.whole.pixels_over_tolerance, 1);
        assert_eq!(result.frames_over_tolerance, 1);
        assert!(result.kinds.is_none());
    }

    #[test]
    fn identical_pictures_have_no_psnr_and_no_difference() {
        let scratch = Scratch::new("same");
        let source = scratch.recording("source.llcap", &[(1, Some(1), 50, &[])]);
        let client = scratch.recording("client.llcap", &[(9, Some(1), 50, &[])]);

        let result = compare(&scratch.inputs(source, client, None)).expect("comparison");

        assert_eq!(result.whole.max_diff, 0);
        assert_eq!(result.whole.psnr_db, None);
        assert_eq!(result.frames_over_tolerance, 0);
    }

    #[test]
    fn a_frame_the_source_does_not_have_is_counted_and_not_compared() {
        let scratch = Scratch::new("missing");
        let source = scratch.recording("source.llcap", &[(1, Some(1), 50, &[])]);
        let client = scratch.recording(
            "client.llcap",
            &[
                (1, Some(1), 50, &[]),
                (2, Some(2), 60, &[]),
                (3, None, 70, &[]),
            ],
        );

        let result = compare(&scratch.inputs(source, client, None)).expect("comparison");

        assert_eq!(result.frames_compared, 1);
        assert_eq!(result.frames_without_source, 1);
        assert_eq!(result.frames_source_unrecorded, 0);
        assert_eq!(result.frames_without_frame_id, 1);
    }

    #[test]
    fn a_sent_frame_whose_picture_was_not_recorded_is_told_from_one_the_index_lacks() {
        let scratch = Scratch::new("unrecorded");
        let source = scratch.recording(
            "source.llcap",
            &[(1, Some(1), 50, &[]), (9, Some(4), 50, &[])],
        );
        // Frame 2 was sent and its picture dropped by the recording. Frame 3 has no line.
        write_index(
            &source,
            &[
                serde_json::json!({ "kind": "header", "schema": 2 }),
                serde_json::json!({ "kind": "picture", "t_us": 1, "egfx_frame_id": 1 }),
                serde_json::json!({ "kind": "picture", "t_us": null, "egfx_frame_id": 2 }),
                serde_json::json!({ "kind": "gap", "t_us": 9, "pictures": 1 }),
                serde_json::json!({ "kind": "picture", "t_us": 9, "egfx_frame_id": 4 }),
            ],
        );
        let client = scratch.recording(
            "client.llcap",
            &[
                (1, Some(1), 50, &[]),
                (2, Some(2), 60, &[]),
                (3, Some(3), 60, &[]),
                (4, Some(4), 50, &[]),
            ],
        );

        let result = compare(&scratch.inputs(source, client, None)).expect("comparison");

        assert_eq!(result.frames_compared, 2);
        assert_eq!(result.frames_without_source, 2);
        assert_eq!(result.frames_source_unrecorded, 1);
        assert_eq!(result.whole.max_diff, 0);
    }

    #[test]
    fn an_unrecorded_frame_is_not_compared_with_a_later_session_that_reuses_its_id() {
        let scratch = Scratch::new("reused");
        let source = scratch.recording(
            "source.llcap",
            &[
                (1, Some(1), 50, &[]),
                (3, Some(3), 50, &[]),
                (100, Some(2), 200, &[]),
            ],
        );
        write_index(
            &source,
            &[
                serde_json::json!({ "kind": "picture", "t_us": 1, "egfx_frame_id": 1 }),
                serde_json::json!({ "kind": "picture", "t_us": null, "egfx_frame_id": 2 }),
                serde_json::json!({ "kind": "picture", "t_us": 3, "egfx_frame_id": 3 }),
                serde_json::json!({ "kind": "picture", "t_us": 100, "egfx_frame_id": 2 }),
            ],
        );
        let client = scratch.recording(
            "client.llcap",
            &[
                (1, Some(1), 50, &[]),
                (2, Some(2), 50, &[]),
                (3, Some(3), 50, &[]),
            ],
        );

        let result = compare(&scratch.inputs(source, client, None)).expect("comparison");

        assert_eq!(result.frames_compared, 2);
        assert_eq!(result.frames_source_unrecorded, 1);
        assert_eq!(result.whole.max_diff, 0);
    }

    #[test]
    fn regions_are_measured_by_kind_and_the_rest_of_the_picture_apart() {
        let scratch = Scratch::new("regions");
        let source = scratch.recording("source.llcap", &[(1, Some(3), 100, &[])]);
        // The client is off by 2 inside the lossy region, exact in the lossless one, and
        // far off at a pixel the frame didn't paint.
        let client = scratch.recording(
            "client.llcap",
            &[(1, Some(3), 100, &[(0, 0, 102), (1, 0, 102), (3, 3, 0)])],
        );
        let trace = [
            serde_json::json!({ "record": "region", "frame": 0, "kind": "avc420",
                "out_x": 0, "out_y": 0, "width": 2, "height": 2 }),
            serde_json::json!({ "record": "region", "frame": 0, "kind": "clear_codec",
                "out_x": 2, "out_y": 0, "width": 2, "height": 2 }),
            // Painted on a surface that isn't on screen.
            serde_json::json!({ "record": "region", "frame": 0, "kind": "planar",
                "width": 4, "height": 4 }),
            serde_json::json!({ "record": "frame", "frame": 0, "egfx_frame_id": 3 }),
        ]
        .map(|line| line.to_string())
        .join("\n");

        let result = compare(&scratch.inputs(source, client, Some(&trace))).expect("comparison");

        let kinds = result.kinds.expect("kinds");
        assert_eq!(kinds.len(), 2);
        assert_eq!(kinds["avc420"].regions, 1);
        assert_eq!(kinds["avc420"].exact_regions, 0);
        assert_eq!(kinds["avc420"].regions_over_tolerance, 0);
        assert_eq!(kinds["avc420"].measure.max_diff, 2);
        assert_eq!(kinds["avc420"].measure.differing_pixels, 2);
        assert_eq!(kinds["clear_codec"].exact_regions, 1);
        let unpainted = result.unpainted.expect("unpainted");
        assert_eq!(unpainted.pixels, 8);
        assert_eq!(unpainted.pixels_over_tolerance, 1);
        assert_eq!(unpainted.max_diff, 100);
        assert_eq!(result.worst_regions.len(), 1);
        assert_eq!(result.worst_regions[0].kind, "avc420");
        assert_eq!(result.worst_regions[0].egfx_frame_id, 3);
    }

    #[test]
    fn a_change_the_server_sent_no_region_for_is_counted_until_a_frame_paints_it() {
        let scratch = Scratch::new("unsent");
        // The second picture changes two pixels. Its frame paints one of them, and the
        // third frame paints the other.
        let pictures: [Shot<'_>; 3] = [
            (1, Some(1), 100, &[]),
            (2, Some(2), 100, &[(0, 0, 9), (3, 3, 9)]),
            (3, Some(3), 100, &[(0, 0, 9), (3, 3, 9)]),
        ];
        let region = |frame: u64, x: u16, y: u16| {
            serde_json::json!({ "record": "region", "frame": frame, "kind": "clear_codec",
                "out_x": x, "out_y": y, "width": 1, "height": 1 })
        };
        let frame = |frame: u64, id: u32| serde_json::json!({ "record": "frame", "frame": frame, "egfx_frame_id": id });
        let lines = |lines: &[serde_json::Value]| {
            lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };

        // Two frames: the change at (3, 3) is never painted.
        let source = scratch.recording("source.llcap", &pictures[..2]);
        let client = scratch.recording(
            "client.llcap",
            &[(1, Some(1), 100, &[]), (2, Some(2), 100, &[(0, 0, 9)])],
        );
        let trace = lines(&[frame(0, 1), region(1, 0, 0), frame(1, 2)]);
        let result = compare(&scratch.inputs(source, client, Some(&trace))).expect("comparison");
        let unsent = result.unsent_changes.expect("unsent changes");
        assert_eq!(unsent.pixels, 1);
        assert_eq!(unsent.frames, 1);
        assert_eq!(unsent.still_unsent_at_end, 1);
        assert_eq!(unsent.worst_frames[0].egfx_frame_id, 2);
        assert_eq!((unsent.worst_frames[0].x, unsent.worst_frames[0].y), (3, 3));
        assert_eq!(
            (unsent.worst_frames[0].width, unsent.worst_frames[0].height),
            (1, 1)
        );

        // Three frames: the third paints it, late.
        let source = scratch.recording("source.llcap", &pictures);
        let client = scratch.recording(
            "client.llcap",
            &[
                (1, Some(1), 100, &[]),
                (2, Some(2), 100, &[(0, 0, 9)]),
                (3, Some(3), 100, &[(0, 0, 9), (3, 3, 9)]),
            ],
        );
        let trace = lines(&[
            frame(0, 1),
            region(1, 0, 0),
            frame(1, 2),
            region(2, 3, 3),
            frame(2, 3),
        ]);
        let result = compare(&scratch.inputs(source, client, Some(&trace))).expect("comparison");
        let unsent = result.unsent_changes.expect("unsent changes");
        assert_eq!(unsent.pixels, 1);
        assert_eq!(unsent.still_unsent_at_end, 0);
    }

    #[test]
    fn a_change_painted_by_a_frame_that_could_not_be_compared_is_not_called_unsent() {
        let scratch = Scratch::new("skipped");
        // The source's index lacks the second frame, which is the one that painted the
        // change.
        let source = scratch.recording(
            "source.llcap",
            &[(1, Some(1), 100, &[]), (3, Some(3), 100, &[(2, 2, 9)])],
        );
        let client = scratch.recording(
            "client.llcap",
            &[
                (1, Some(1), 100, &[]),
                (2, Some(2), 100, &[(2, 2, 9)]),
                (3, Some(3), 100, &[(2, 2, 9)]),
            ],
        );
        let trace = [
            serde_json::json!({ "record": "frame", "frame": 0, "egfx_frame_id": 1 }),
            serde_json::json!({ "record": "region", "frame": 1, "kind": "clear_codec",
                "out_x": 2, "out_y": 2, "width": 1, "height": 1 }),
            serde_json::json!({ "record": "frame", "frame": 1, "egfx_frame_id": 2 }),
            serde_json::json!({ "record": "frame", "frame": 2, "egfx_frame_id": 3 }),
        ]
        .map(|line| line.to_string())
        .join("\n");

        let result = compare(&scratch.inputs(source, client, Some(&trace))).expect("comparison");

        assert_eq!(result.frames_compared, 2);
        assert_eq!(result.frames_without_source, 1);
        assert_eq!(result.unsent_changes.expect("unsent changes").pixels, 0);
    }

    #[test]
    fn pictures_of_different_sizes_are_refused() {
        let scratch = Scratch::new("sizes");
        let source = scratch.recording("source.llcap", &[(1, Some(1), 50, &[])]);
        let client = scratch.file("client.llcap");
        let mut writer = Writer::create(&client, 8, 4).expect("recording");
        writer.write_picture(1, &[0; 8 * 4 * 4]).expect("picture");
        writer.flush().expect("flush");
        std::fs::write(index_path(&client), "").expect("index");

        assert!(compare(&scratch.inputs(source, client, None)).is_err());
    }

    #[test]
    fn psnr_of_a_known_difference() {
        let mut measure = Measure::default();
        // Every channel off by 5: the mean square is 25.
        measure.add_pixel([10, 10, 10, 0], [15, 15, 15, 255], 8);
        let report = measure.report();
        assert_eq!(report.mean_abs_diff, 5.0);
        assert_eq!(
            report.psnr_db,
            Some(round3(10.0 * (65025.0f64 / 25.0).log10()))
        );
        assert_eq!(report.pixels_over_tolerance, 0);
        // A gray difference is all brightness and no color.
        assert_eq!(report.luma_psnr_db, report.psnr_db);
        assert_eq!(report.chroma_psnr_db, None);
    }

    #[test]
    fn a_difference_of_color_alone_shows_in_the_color_figure() {
        // Red up and green down by amounts that leave the brightness where it was:
        // 0.2126 * 100 is 0.7152 * 29.73, so 100 and 30 are within a quarter of a level.
        let mut measure = Measure::default();
        measure.add_pixel([50, 130, 100, 0], [50, 100, 200, 0], 8);
        let report = measure.report();
        let luma = report.luma_psnr_db.expect("a little brightness");
        let chroma = report.chroma_psnr_db.expect("color differs");
        assert!(luma > 55.0, "brightness barely moved: {luma}");
        assert!(chroma < 20.0, "color moved a lot: {chroma}");
    }
}
