//! Recordings of whole pictures in the `.llcap` format.
//!
//! **Status:** Active (`RDPDO_GFX_PICTURES`, `rdpdo compare-pictures`)
//!
//! lamco-rdp-server records the pictures it captured in this format, and rdpdo records
//! the pictures it decoded in the same one, so one reader serves both sides of a
//! comparison. The file is a 16-byte header (the magic `LLCAP\0\0\x01`, then the width
//! and the height as 4-byte little-endian integers) and a run of records. A record is a
//! kind byte, the time in microseconds since the recording began (8 bytes, little
//! endian), a payload length (4 bytes) and the payload:
//!
//! * `0` a whole picture: BGRA rows with no padding, deflated;
//! * `1` the 16-pixel tiles that differ from the picture before, deflated: a count (4
//!   bytes), then for each tile its index in rows of tiles (4 bytes) and its pixels row
//!   by row. A tile at the right or bottom edge holds what is left of the picture;
//! * `2` pictures lost between two recorded ones: the count (4 bytes).

use std::{
    fs::File,
    io::{BufReader, BufWriter, Read, Write},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use flate2::{Compression, read::DeflateDecoder, write::DeflateEncoder};

const MAGIC: [u8; 8] = *b"LLCAP\0\0\x01";
const WHOLE: u8 = 0;
const DELTA: u8 = 1;
const GAP: u8 = 2;

/// Tiles of a delta record are this many pixels on a side.
pub(crate) const TILE: usize = 16;

/// A whole picture at least this often, so a reader can start near any point.
const WHOLE_EVERY: u32 = 120;

/// A delta that would carry more than this share of the tiles is written whole.
const WHOLE_ABOVE_PERCENT: usize = 50;

/// No RDP desktop is wider or taller than this.
const MAX_SIDE: usize = 32_768;

#[derive(Clone, Copy)]
struct Grid {
    width: usize,
    height: usize,
}

/// Where a tile lies in the picture.
struct TileBox {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

impl Grid {
    fn new(width: usize, height: usize) -> Result<Self> {
        ensure!(
            (1..=MAX_SIDE).contains(&width) && (1..=MAX_SIDE).contains(&height),
            "a picture of {width}x{height} can't be recorded"
        );
        Ok(Self { width, height })
    }

    fn columns(self) -> usize {
        self.width.div_ceil(TILE)
    }

    fn tiles(self) -> usize {
        self.columns() * self.height.div_ceil(TILE)
    }

    fn row_bytes(self) -> usize {
        self.width * 4
    }

    fn picture_bytes(self) -> usize {
        self.row_bytes() * self.height
    }

    fn tile(self, index: usize) -> TileBox {
        let x = (index % self.columns()) * TILE;
        let y = (index / self.columns()) * TILE;
        TileBox {
            x,
            y,
            width: TILE.min(self.width - x),
            height: TILE.min(self.height - y),
        }
    }

    /// The bytes of row `row` of a tile within a picture.
    fn tile_row(self, tile: &TileBox, row: usize) -> std::ops::Range<usize> {
        let start = (tile.y + row) * self.row_bytes() + tile.x * 4;
        start..start + tile.width * 4
    }
}

/// Writes a recording.
pub(crate) struct Writer<W: Write> {
    out: W,
    grid: Grid,
    /// The last picture written, empty before the first.
    previous: Vec<u8>,
    since_whole: u32,
}

impl Writer<BufWriter<File>> {
    /// Creates the file, replacing one of that name. It holds what was on the screen, so
    /// on Unix only its owner can read it.
    pub(crate) fn create(path: &Path, width: usize, height: usize) -> Result<Self> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(path)
            .with_context(|| format!("creating {}", path.display()))?;
        Self::new(BufWriter::new(file), width, height)
    }
}

impl<W: Write> Writer<W> {
    pub(crate) fn new(mut out: W, width: usize, height: usize) -> Result<Self> {
        let grid = Grid::new(width, height)?;
        out.write_all(&MAGIC)?;
        out.write_all(&u32::try_from(width)?.to_le_bytes())?;
        out.write_all(&u32::try_from(height)?.to_le_bytes())?;
        Ok(Self {
            out,
            grid,
            previous: Vec::new(),
            since_whole: 0,
        })
    }

    /// Writes `picture` (BGRA rows with no padding) as taken `t_us` microseconds after
    /// the recording began.
    pub(crate) fn write_picture(&mut self, t_us: u64, picture: &[u8]) -> Result<()> {
        let grid = self.grid;
        ensure!(
            picture.len() == grid.picture_bytes(),
            "a picture of {} bytes doesn't fit a {}x{} recording",
            picture.len(),
            grid.width,
            grid.height
        );
        let changed = if self.previous.is_empty() || self.since_whole >= WHOLE_EVERY {
            None
        } else {
            let changed: Vec<usize> = (0..grid.tiles())
                .filter(|&index| {
                    let tile = grid.tile(index);
                    (0..tile.height).any(|row| {
                        let bytes = grid.tile_row(&tile, row);
                        picture[bytes.clone()] != self.previous[bytes]
                    })
                })
                .collect();
            (changed.len() * 100 <= grid.tiles() * WHOLE_ABOVE_PERCENT).then_some(changed)
        };

        let mut payload = Vec::new();
        let mut deflate = DeflateEncoder::new(&mut payload, Compression::fast());
        let kind = if let Some(changed) = changed {
            deflate.write_all(&u32::try_from(changed.len())?.to_le_bytes())?;
            for index in changed {
                deflate.write_all(&u32::try_from(index)?.to_le_bytes())?;
                let tile = grid.tile(index);
                for row in 0..tile.height {
                    deflate.write_all(&picture[grid.tile_row(&tile, row)])?;
                }
            }
            self.since_whole += 1;
            DELTA
        } else {
            deflate.write_all(picture)?;
            self.since_whole = 1;
            WHOLE
        };
        deflate.finish()?;
        self.previous.clear();
        self.previous.extend_from_slice(picture);
        self.record(kind, t_us, &payload)
    }

    /// Notes that `lost` pictures between the last one written and the next weren't
    /// recorded.
    pub(crate) fn write_gap(&mut self, t_us: u64, lost: u32) -> Result<()> {
        self.record(GAP, t_us, &lost.to_le_bytes())
    }

    fn record(&mut self, kind: u8, t_us: u64, payload: &[u8]) -> Result<()> {
        self.out.write_all(&[kind])?;
        self.out.write_all(&t_us.to_le_bytes())?;
        self.out
            .write_all(&u32::try_from(payload.len())?.to_le_bytes())?;
        self.out.write_all(payload)?;
        Ok(())
    }

    pub(crate) fn flush(&mut self) -> Result<()> {
        self.out.flush()?;
        Ok(())
    }
}

/// One record of a recording. A picture's pixels are in [`Reader::picture`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Record {
    Picture { t_us: u64 },
    Gap { t_us: u64, lost: u32 },
}

/// Reads a recording, one record at a time, keeping the current whole picture.
pub(crate) struct Reader<R: Read> {
    input: R,
    grid: Grid,
    picture: Vec<u8>,
    /// A whole picture has been read, so a delta has something to apply to.
    started: bool,
    payload: Vec<u8>,
    inflated: Vec<u8>,
}

impl Reader<BufReader<File>> {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        Self::new(BufReader::new(file)).with_context(|| format!("reading {}", path.display()))
    }
}

impl<R: Read> Reader<R> {
    pub(crate) fn new(mut input: R) -> Result<Self> {
        let mut header = [0u8; 16];
        input
            .read_exact(&mut header)
            .context("the file is shorter than a recording's header")?;
        ensure!(
            header[..8] == MAGIC,
            "not a recording, or one this build can't read"
        );
        let side = |bytes: &[u8]| -> Result<usize> {
            let bytes: [u8; 4] = bytes.try_into()?;
            Ok(usize::try_from(u32::from_le_bytes(bytes))?)
        };
        let grid = Grid::new(side(&header[8..12])?, side(&header[12..16])?)?;
        Ok(Self {
            input,
            grid,
            picture: vec![0; grid.picture_bytes()],
            started: false,
            payload: Vec::new(),
            inflated: Vec::new(),
        })
    }

    /// Width and height of the pictures, in pixels.
    pub(crate) fn size(&self) -> (usize, usize) {
        (self.grid.width, self.grid.height)
    }

    /// The picture of the last [`Record::Picture`] read: BGRA rows with no padding.
    pub(crate) fn picture(&self) -> &[u8] {
        &self.picture
    }

    /// The next record, or `None` at the end of the file. A recording cut off inside a
    /// record is an error, and the picture read before it is still good.
    pub(crate) fn next_record(&mut self) -> Result<Option<Record>> {
        let mut kind = [0u8; 1];
        if self.input.read(&mut kind)? == 0 {
            return Ok(None);
        }
        let mut head = [0u8; 12];
        self.input
            .read_exact(&mut head)
            .context("the recording ends inside a record")?;
        let t_us = u64::from_le_bytes(head[..8].try_into()?);
        let length = usize::try_from(u32::from_le_bytes(head[8..].try_into()?))?;
        // A delta of every tile is the picture plus a count and an index per tile, and
        // deflate adds little to what it can't shrink.
        let bound = self.grid.picture_bytes() + self.grid.tiles() * 4 + 4;
        ensure!(
            length <= bound + bound / 8 + 1024,
            "a record of {length} bytes is larger than any picture of this size"
        );
        self.payload.resize(length, 0);
        self.input
            .read_exact(&mut self.payload)
            .context("the recording ends inside a record")?;

        match kind[0] {
            WHOLE => {
                let mut inflate = DeflateDecoder::new(self.payload.as_slice());
                inflate
                    .read_exact(&mut self.picture)
                    .context("a whole picture is shorter than the recording's size")?;
                self.started = true;
                Ok(Some(Record::Picture { t_us }))
            }
            DELTA => {
                ensure!(self.started, "a delta comes before any whole picture");
                self.inflated.clear();
                let limit = u64::try_from(bound)? + 1;
                DeflateDecoder::new(self.payload.as_slice())
                    .take(limit)
                    .read_to_end(&mut self.inflated)
                    .context("a delta doesn't inflate")?;
                self.apply_delta()?;
                Ok(Some(Record::Picture { t_us }))
            }
            GAP => {
                let lost: [u8; 4] = self
                    .payload
                    .as_slice()
                    .try_into()
                    .context("a gap record isn't 4 bytes")?;
                Ok(Some(Record::Gap {
                    t_us,
                    lost: u32::from_le_bytes(lost),
                }))
            }
            other => bail!("unknown record kind {other}"),
        }
    }

    fn apply_delta(&mut self) -> Result<()> {
        let grid = self.grid;
        let mut rest = self.inflated.as_slice();
        let count = usize::try_from(u32::from_le_bytes(take(&mut rest, 4)?.try_into()?))?;
        for _ in 0..count {
            let index = usize::try_from(u32::from_le_bytes(take(&mut rest, 4)?.try_into()?))?;
            ensure!(
                index < grid.tiles(),
                "a delta names tile {index} of {}",
                grid.tiles()
            );
            let tile = grid.tile(index);
            for row in 0..tile.height {
                let pixels = take(&mut rest, tile.width * 4)?;
                self.picture[grid.tile_row(&tile, row)].copy_from_slice(pixels);
            }
        }
        ensure!(rest.is_empty(), "a delta carries bytes after its last tile");
        Ok(())
    }
}

/// Splits the first `count` bytes off `rest`.
fn take<'a>(rest: &mut &'a [u8], count: usize) -> Result<&'a [u8]> {
    ensure!(rest.len() >= count, "a delta ends inside a tile");
    let (taken, after) = rest.split_at(count);
    *rest = after;
    Ok(taken)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture whose every pixel holds `value`, with `changes` painted over it.
    fn picture(width: usize, height: usize, value: u8, changes: &[(usize, usize, u8)]) -> Vec<u8> {
        let mut pixels = vec![value; width * height * 4];
        for &(x, y, new) in changes {
            let at = (y * width + x) * 4;
            pixels[at..at + 4].fill(new);
        }
        pixels
    }

    fn records(bytes: &[u8]) -> Vec<(Record, Vec<u8>)> {
        let mut reader = Reader::new(bytes).expect("header");
        let mut read = Vec::new();
        while let Some(record) = reader.next_record().expect("record") {
            read.push((record, reader.picture().to_vec()));
        }
        read
    }

    #[test]
    fn pictures_come_back_as_written_whole_then_as_deltas() {
        // 40x20 leaves a part tile at the right edge and at the bottom.
        let first = picture(40, 20, 7, &[]);
        let second = picture(40, 20, 7, &[(39, 19, 200), (0, 0, 90)]);
        let mut writer = Writer::new(Vec::new(), 40, 20).expect("writer");
        writer.write_picture(10, &first).expect("first");
        writer.write_picture(20, &second).expect("second");
        writer.write_gap(25, 3).expect("gap");
        writer.write_picture(30, &second).expect("third");
        let bytes = writer.out;

        // Whole, then a delta of two tiles, then the gap, then a delta of none.
        assert_eq!(bytes[16], WHOLE);
        let read = records(&bytes);
        assert_eq!(read.len(), 4);
        assert_eq!(read[0], (Record::Picture { t_us: 10 }, first));
        assert_eq!(read[1], (Record::Picture { t_us: 20 }, second.clone()));
        assert_eq!(read[2].0, Record::Gap { t_us: 25, lost: 3 });
        assert_eq!(read[3], (Record::Picture { t_us: 30 }, second));
    }

    #[test]
    fn a_picture_that_changed_mostly_is_written_whole() {
        let mut writer = Writer::new(Vec::new(), 32, 32).expect("writer");
        writer
            .write_picture(0, &picture(32, 32, 1, &[]))
            .expect("first");
        let first_len = writer.out.len();
        writer
            .write_picture(1, &picture(32, 32, 2, &[]))
            .expect("second");
        assert_eq!(writer.out[first_len], WHOLE);
        // One tile of four is under the limit.
        let second_len = writer.out.len();
        writer
            .write_picture(2, &picture(32, 32, 2, &[(20, 20, 9)]))
            .expect("third");
        assert_eq!(writer.out[second_len], DELTA);
    }

    #[test]
    fn a_whole_picture_comes_at_least_every_so_often() {
        let still = picture(16, 16, 5, &[]);
        let mut writer = Writer::new(Vec::new(), 16, 16).expect("writer");
        let mut kinds = Vec::new();
        for t in 0..=u64::from(WHOLE_EVERY) {
            let before = writer.out.len();
            writer.write_picture(t, &still).expect("picture");
            kinds.push(writer.out[before]);
        }
        assert_eq!(kinds[0], WHOLE);
        assert!(kinds[1..kinds.len() - 1].iter().all(|&kind| kind == DELTA));
        assert_eq!(kinds[kinds.len() - 1], WHOLE);
    }

    #[test]
    fn a_file_that_is_not_a_recording_is_refused() {
        assert!(Reader::new(&b"PNG and then some more bytes"[..]).is_err());
        assert!(Reader::new(&b"short"[..]).is_err());
    }

    #[test]
    fn a_recording_cut_off_inside_a_record_is_an_error_after_its_good_pictures() {
        let mut writer = Writer::new(Vec::new(), 16, 16).expect("writer");
        writer
            .write_picture(0, &picture(16, 16, 1, &[]))
            .expect("first");
        let good = writer.out.len();
        writer
            .write_picture(1, &picture(16, 16, 1, &[(1, 1, 3)]))
            .expect("second");
        let cut = &writer.out[..good + 5];

        let mut reader = Reader::new(cut).expect("header");
        assert_eq!(
            reader.next_record().expect("first record"),
            Some(Record::Picture { t_us: 0 })
        );
        assert!(reader.next_record().is_err());
    }

    #[test]
    fn a_delta_naming_a_tile_outside_the_picture_is_refused() {
        let mut writer = Writer::new(Vec::new(), 16, 16).expect("writer");
        writer
            .write_picture(0, &picture(16, 16, 1, &[]))
            .expect("first");
        let mut bytes = writer.out;

        let mut delta = Vec::new();
        let mut deflate = DeflateEncoder::new(&mut delta, Compression::fast());
        deflate.write_all(&1u32.to_le_bytes()).expect("count");
        deflate.write_all(&9u32.to_le_bytes()).expect("index");
        deflate.write_all(&[0; 16 * 16 * 4]).expect("pixels");
        deflate.finish().expect("deflate");
        bytes.push(DELTA);
        bytes.extend_from_slice(&1u64.to_le_bytes());
        bytes.extend_from_slice(&u32::try_from(delta.len()).expect("length").to_le_bytes());
        bytes.extend_from_slice(&delta);

        let mut reader = Reader::new(bytes.as_slice()).expect("header");
        reader.next_record().expect("whole");
        assert!(reader.next_record().is_err());
    }
}
