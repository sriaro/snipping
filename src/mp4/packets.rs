use super::mux::*;
use super::*;
use anyhow::{Result, ensure};
use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use windows::Win32::Media::MediaFoundation::*;

pub(super) const MAGIC: [u8; 8] = *b"SNIPMP4\x02";
const MAX_PACKET: usize = 64 * 1024 * 1024;
const ENTRY: usize = 68;

pub(super) struct Log {
    file: File,
    buf: Vec<u8>,
    header: Option<Vec<u8>>,
    checkpoint: Option<PathBuf>,
    frames: u64,
    failed: bool,
}

impl Log {
    pub(super) fn create(path: &Path, (w, h): (u32, u32), fps: u32, sequence: Vec<u8>) -> Result<Self> {
        let mut header = Vec::with_capacity(MAGIC.len() + 16 + sequence.len());
        header.extend_from_slice(&MAGIC);
        let fields = [w, h, fps, sequence.len() as u32].map(u32::to_le_bytes);
        header.extend_from_slice(fields.as_flattened());
        header.extend_from_slice(&sequence);
        Ok(Self { file: File::create_new(path)?, buf: Vec::with_capacity(64 * 1024), header: Some(header), checkpoint: Some(path.to_path_buf()), frames: 0, failed: false })
    }

    pub(super) fn write_sample(&mut self, sample: &IMFSample) -> Result<()> {
        ensure!(!self.failed, "MP4: previous packet write failed");
        let mut save = || -> Result<()> {
            with_sample_bytes(sample, |data| {
                ensure!((1..=MAX_PACKET).contains(&data.len()), "MP4: invalid encoded picture");
                let (flags, pts, duration, dts, clean) = unsafe {
                    (
                        sample.GetSampleFlags().unwrap_or(0),
                        sample.GetSampleTime()?,
                        sample.GetSampleDuration()?,
                        sample.GetUINT64(&MFSampleExtension_DecodeTimestamp).map_or(i64::MIN, |n| n as i64),
                        sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or_else(|_| u32::from(has_idr(data))),
                    )
                };
                ensure!(pts >= 0 && valid_sample_span(pts, duration), "MP4: invalid encoded picture");
                ensure!(self.frames < MAX_FRAMES, "MP4: too many recorded pictures");
                let mut entry = [0; ENTRY];
                entry[..12].copy_from_slice([data.len() as u32, flags, clean].map(u32::to_le_bytes).as_flattened());
                entry[12..36].copy_from_slice([pts, duration, dts].map(i64::to_le_bytes).as_flattened());
                entry[36..].copy_from_slice(&sha256(data)?);
                self.buf.clear();
                if let Some(header) = self.header.as_deref() {
                    self.buf.extend_from_slice(header);
                }
                self.buf.extend_from_slice(&entry);
                self.buf.extend_from_slice(data);
                self.file.write_all(&self.buf)?;
                self.header = None;
                self.frames += 1;
                if let Some(path) = self.checkpoint.take() {
                    first::discard(&path);
                }
                Ok(())
            })
        };
        let result = save();
        self.failed = result.is_err();
        result
    }

    pub(super) fn check(&self) -> Result<()> {
        ensure!(!self.failed, "MP4: packet file could not be completed");
        Ok(())
    }

}

pub(super) fn mux(file: &mut File, len: u64, output: PathBuf, finished: bool) -> Result<Option<StagedFile>> {
    if len < (MAGIC.len() + 16) as u64 && !finished {
        return Ok(None);
    }
    let mut file = BufReader::new(file);
    let mut header = [0; 16];
    file.read_exact(&mut header)?;
    let [w, h, fps, size] = read_fields(&header, u32::from_le_bytes);
    let size = size as usize;
    if recorded_pixels(w, h, fps).is_none() || !(1..=MAX_PARAMETERS).contains(&size) {
        ensure!(!finished, "MP4: invalid packet file header");
        return Ok(None);
    }
    let Some(remain) = len.checked_sub((MAGIC.len() + header.len()) as u64) else {
        ensure!(!finished, "MP4: invalid packet file header");
        return Ok(None);
    };
    if size as u64 > remain && !finished {
        return Ok(None);
    }
    let mut sequence = vec![0; size];
    file.read_exact(&mut sequence)?;
    if recovery_data(parameters(&sequence), finished)?.is_none() {
        return Ok(None);
    }
    let _mf = MfStarted::new()?;
    let Some(mut remaining) = remain.checked_sub(size as u64) else {
        ensure!(!finished, "MP4: a finished recording contains an incomplete picture");
        return Ok(None);
    };
    let end = || -> Result<Option<IMFSample>> {
        ensure!(!finished, "MP4: a finished recording contains an incomplete picture");
        Ok(None)
    };
    write_movie(output, || h264_type((w, h), fps, &sequence), || {
        if remaining == 0 {
            return Ok(None);
        }
        if remaining < ENTRY as u64 {
            return end();
        }
        let mut entry = [0; ENTRY];
        file.read_exact(&mut entry)?;
        let Some(after_entry) = remaining.checked_sub(ENTRY as u64) else {
            return end();
        };
        remaining = after_entry;
        let [size, flags, clean] = read_fields(&entry[..12], u32::from_le_bytes);
        let [pts, duration, dts] = read_fields(&entry[12..36], i64::from_le_bytes);
        let size = size as usize;
        if !(1..=MAX_PACKET).contains(&size) || size as u64 > remaining || pts < 0 || !valid_sample_span(pts, duration) {
            return end();
        }
        let sample = read_checked_sample(&mut file, size, 0, &entry[36..], "MP4: compressed picture buffer is too small")?;
        let Some(after_sample) = remaining.checked_sub(size as u64) else {
            return end();
        };
        remaining = after_sample;
        let Some(sample) = sample else { return end() };
        unsafe {
            sample.SetSampleFlags(flags)?;
            sample.SetUINT32(&MFSampleExtension_CleanPoint, clean)?;
        }
        set_sample_time(&sample, pts, duration, dts)?;
        Ok(Some(sample))
    })
}
