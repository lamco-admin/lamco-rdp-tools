//! Records the picture rdpdo has decoded at the end of each EGFX frame.
//!
//! **Status:** Active (`RDPDO_GFX_PICTURES`)
//!
//! With `RDPDO_GFX_PICTURES` naming a file, the composited picture is written there at
//! every `EndFrame`, in the `.llcap` format of [`crate::picture_log`], and a line per
//! picture goes to an index beside it (the same name with `.index.ndjson` added) saying
//! which EGFX frame the picture is. A server that records the pictures it captured, with
//! the frame id each was sent as, can then be compared with what this client decoded,
//! frame by frame (`rdpdo compare-pictures`).
//!
//! The pictures are copied on the session's thread and written on another, so a slow
//! disk doesn't delay the frame acknowledgments. When the writer falls behind, pictures
//! are dropped and counted: the recording gets a gap record and the index a gap line.
//!
//! A recording holds pictures of one size. When the desktop's size changes, the pictures
//! after it go to a new file, the name with `-2`, `-3` and so on before its extension.

use std::{
    fs::File,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel},
    thread::JoinHandle,
    time::Instant,
};

use anyhow::{Context, Result};
use serde_json::json;
use tracing::warn;

use crate::picture_log::{TILE, Writer};

/// Pictures waiting for the writer. A 4K picture is 33 MB, so this stays small.
const QUEUE: usize = 4;

/// Version of the index's lines.
const INDEX_SCHEMA: u32 = 1;

struct Job {
    t_us: u64,
    /// Pictures dropped since the one queued before this.
    lost_before: u32,
    frame_id: u32,
    width: usize,
    height: usize,
    rgba: Vec<u8>,
}

pub(crate) struct SurfaceLog {
    jobs: Option<SyncSender<Job>>,
    worker: Option<JoinHandle<()>>,
    origin: Instant,
    lost: u32,
}

impl SurfaceLog {
    /// The recorder `RDPDO_GFX_PICTURES` asks for, if it is set.
    pub(crate) fn from_env() -> Option<Self> {
        std::env::var_os("RDPDO_GFX_PICTURES")
            .filter(|path| !path.is_empty())
            .map(|path| Self::start(PathBuf::from(path)))
    }

    pub(crate) fn start(path: PathBuf) -> Self {
        let (jobs, queue) = sync_channel(QUEUE);
        let worker = std::thread::Builder::new()
            .name("rdpdo-pictures".to_owned())
            .spawn(move || {
                if let Err(error) = write_jobs(&path, &queue) {
                    warn!(path = %path.display(), error = format!("{error:#}"), "picture recording stopped");
                }
            });
        match worker {
            Ok(worker) => Self {
                jobs: Some(jobs),
                worker: Some(worker),
                origin: Instant::now(),
                lost: 0,
            },
            Err(error) => {
                warn!(%error, "picture recording not started");
                Self {
                    jobs: None,
                    worker: None,
                    origin: Instant::now(),
                    lost: 0,
                }
            }
        }
    }

    /// EGFX frame `frame_id` is complete and `rgba` (rows with no padding) is the
    /// picture after it.
    pub(crate) fn frame(&mut self, frame_id: u32, width: u16, height: u16, rgba: &[u8]) {
        let Some(jobs) = self.jobs.as_ref() else {
            return;
        };
        let job = Job {
            t_us: u64::try_from(self.origin.elapsed().as_micros()).unwrap_or(u64::MAX),
            lost_before: self.lost,
            frame_id,
            width: usize::from(width),
            height: usize::from(height),
            rgba: rgba.to_vec(),
        };
        match jobs.try_send(job) {
            Ok(()) => self.lost = 0,
            Err(TrySendError::Full(_)) => self.lost = self.lost.saturating_add(1),
            // The writer stopped and said why.
            Err(TrySendError::Disconnected(_)) => self.jobs = None,
        }
    }
}

impl Drop for SurfaceLog {
    fn drop(&mut self) {
        // Closing the queue lets the writer finish what it holds.
        self.jobs = None;
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            warn!("picture recording thread panicked");
        }
    }
}

/// One recording file and its index.
struct Part {
    pictures: Writer<BufWriter<File>>,
    index: BufWriter<File>,
    width: usize,
    height: usize,
    written: u64,
}

impl Part {
    fn create(path: &Path, width: usize, height: usize) -> Result<Self> {
        let pictures = Writer::create(path, width, height)?;
        let index_path = index_path(path);
        let mut index = BufWriter::new(
            File::create(&index_path)
                .with_context(|| format!("creating {}", index_path.display()))?,
        );
        let header = json!({
            "schema": INDEX_SCHEMA,
            "recording": path.file_name().map(|name| name.to_string_lossy()),
            "width": width,
            "height": height,
            "tile": TILE,
            "side": "client",
        });
        writeln!(index, "{header}")?;
        Ok(Self {
            pictures,
            index,
            width,
            height,
            written: 0,
        })
    }

    fn write(&mut self, job: &mut Job) -> Result<()> {
        if job.lost_before > 0 {
            self.pictures.write_gap(job.t_us, job.lost_before)?;
            writeln!(
                self.index,
                "{}",
                json!({ "gap": job.lost_before, "t_us": job.t_us })
            )?;
        }
        // The recording's pixels are BGRA.
        for pixel in job.rgba.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        self.pictures.write_picture(job.t_us, &job.rgba)?;
        writeln!(
            self.index,
            "{}",
            json!({ "picture": self.written, "t_us": job.t_us, "egfx_frame_id": job.frame_id })
        )?;
        self.written += 1;
        // A picture at a time, so a run that is killed leaves whole records behind.
        self.pictures.flush()?;
        self.index.flush()?;
        Ok(())
    }
}

/// The index that belongs to the recording at `path`.
pub(crate) fn index_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".index.ndjson");
    PathBuf::from(name)
}

/// The file for the `number`th size the desktop took, the first being `path` itself.
fn part_path(path: &Path, number: u32) -> PathBuf {
    if number == 1 {
        return path.to_owned();
    }
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = match path.extension() {
        Some(extension) => format!("{stem}-{number}.{}", extension.to_string_lossy()),
        None => format!("{stem}-{number}"),
    };
    path.with_file_name(name)
}

fn write_jobs(path: &Path, queue: &Receiver<Job>) -> Result<()> {
    let mut part: Option<Part> = None;
    let mut parts = 0;
    while let Ok(mut job) = queue.recv() {
        let fits = part
            .as_ref()
            .is_some_and(|part| part.width == job.width && part.height == job.height);
        if !fits {
            parts += 1;
            part = Some(Part::create(
                &part_path(path, parts),
                job.width,
                job.height,
            )?);
        }
        if let Some(part) = part.as_mut() {
            part.write(&mut job)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::picture_log::{Reader, Record};

    fn scratch(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("surface-log-{}-{name}", std::process::id()))
    }

    fn index_lines(path: &Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(index_path(path))
            .expect("index")
            .lines()
            .map(|line| serde_json::from_str(line).expect("JSON line"))
            .collect()
    }

    #[test]
    fn each_frame_is_a_picture_and_an_index_line_with_its_frame_id() {
        let path = scratch("frames.llcap");
        let mut log = SurfaceLog::start(path.clone());
        // One red pixel, RGBA, then one blue.
        log.frame(41, 1, 1, &[255, 0, 0, 255]);
        log.frame(42, 1, 1, &[0, 0, 255, 255]);
        drop(log);

        let mut reader = Reader::open(&path).expect("recording");
        assert_eq!(reader.size(), (1, 1));
        assert!(matches!(
            reader.next_record().expect("first"),
            Some(Record::Picture { .. })
        ));
        // Red comes back as BGRA.
        assert_eq!(reader.picture(), [0, 0, 255, 255]);
        let lines = index_lines(&path);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(index_path(&path)).ok();

        assert_eq!(lines[0]["schema"], 1);
        assert_eq!(lines[0]["side"], "client");
        assert_eq!(lines[1]["picture"], 0);
        assert_eq!(lines[1]["egfx_frame_id"], 41);
        assert_eq!(lines[2]["picture"], 1);
        assert_eq!(lines[2]["egfx_frame_id"], 42);
        assert_eq!(lines.len(), 3);
    }

    #[test]
    fn a_new_size_starts_a_new_file() {
        let path = scratch("sizes.llcap");
        let second = part_path(&path, 2);
        let mut log = SurfaceLog::start(path.clone());
        log.frame(1, 1, 1, &[1, 2, 3, 4]);
        log.frame(2, 2, 1, &[1, 2, 3, 4, 5, 6, 7, 8]);
        drop(log);

        let first_size = Reader::open(&path).expect("first file").size();
        let second_size = Reader::open(&second).expect("second file").size();
        let second_lines = index_lines(&second);
        for file in [&path, &second] {
            std::fs::remove_file(file).ok();
            std::fs::remove_file(index_path(file)).ok();
        }

        assert_eq!(first_size, (1, 1));
        assert_eq!(second_size, (2, 1));
        assert_eq!(second_lines[1]["picture"], 0);
        assert_eq!(second_lines[1]["egfx_frame_id"], 2);
        assert!(second.to_string_lossy().ends_with("sizes-2.llcap"));
    }

    #[test]
    fn pictures_dropped_before_one_are_a_gap_before_it() {
        let path = scratch("gap.llcap");
        let mut part = Part::create(&path, 1, 1).expect("part");
        part.write(&mut Job {
            t_us: 5,
            lost_before: 3,
            frame_id: 9,
            width: 1,
            height: 1,
            rgba: vec![0; 4],
        })
        .expect("write");
        drop(part);

        let mut reader = Reader::open(&path).expect("recording");
        let first = reader.next_record().expect("gap");
        let lines = index_lines(&path);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(index_path(&path)).ok();

        assert_eq!(first, Some(Record::Gap { t_us: 5, lost: 3 }));
        assert_eq!(lines[1]["gap"], 3);
        assert_eq!(lines[2]["egfx_frame_id"], 9);
    }
}
