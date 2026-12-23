use super::mux::*;
use super::*;
use anyhow::Result;
use std::{
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

const MAGIC: [u8; 8] = *b"SNIPRAW\x01";
const HEADER: usize = 72;

pub(super) fn save(
    recording: &Path, (w, h): (u32, u32), fps: u32, bitrate: u32, (start, duration): (i64, i64), pixels: &[u8],
) -> Result<()> {
    let mut header = [0; HEADER];
    header[..8].copy_from_slice(&MAGIC);
    header[8..24].copy_from_slice([w, h, fps, bitrate].map(u32::to_le_bytes).as_flattened());
    header[24..40].copy_from_slice([start, duration].map(i64::to_le_bytes).as_flattened());
    header[40..].copy_from_slice(&sha256(pixels)?);
    let mut file = File::create_new(recording.with_extension("first"))?;
    file.write_all(&header)?;
    file.write_all(pixels)?;
    Ok(())
}

pub(crate) fn discard(recording: &Path) {
    let path = recording.with_extension("first");
    let Ok(mut file) = open_recording(&path) else { return };
    let mut magic = [0; 8];
    if file.read_exact(&mut magic).is_ok() && magic == MAGIC {
        drop(file);
        let _ = remove_stage(&path);
    }
}

pub(super) fn mux(recording: &Path, output: PathBuf) -> Result<Option<StagedFile>> {
    let mut file = match open_recording(&recording.with_extension("first")) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let len = file.metadata()?.len();
    if len < HEADER as u64 {
        return Ok(None);
    }
    let mut header = [0; HEADER];
    file.read_exact(&mut header)?;
    let [w, h, fps, bitrate] = read_fields(&header[8..24], u32::from_le_bytes);
    let [start, duration] = read_fields(&header[24..40], i64::from_le_bytes);
    let Some(pixels) = recorded_pixels(w, h, fps) else { return Ok(None) };
    if header[..8] != MAGIC || w.min(h) < MIN_SIDE || w % 2 != 0 || h % 2 != 0
        || !(500_000..=100_000_000).contains(&bitrate)
        || start < 0 || !valid_sample_span(start, duration)
    {
        return Ok(None);
    }
    let bytes = pixels * 3 / 2;
    if len != HEADER as u64 + bytes {
        return Ok(None);
    }
    let _mf = MfStarted::new()?;
    let Some(sample) = read_checked_sample(&mut file, bytes as usize, encoder_room((w, h)), &header[40..], "MP4: media buffer too small")? else {
        return Ok(None);
    };
    set_sample_time(&sample, start, duration, i64::MIN)?;
    let mut encoder = DirectEncoder::open((w, h), fps, bitrate)?;
    let sequence = encoder.sequence()?;
    let mut encoded = Vec::new();
    let mut collect = |out: &IMFSample| {
        let copy = with_sample_bytes(out, |data| {
            let (s, ()) = media_sample(data.len(), 0, "MP4: media buffer too small", |dst| {
                dst.copy_from_slice(data);
                Ok(())
            })?;
            unsafe {
                let _ = out.GetSampleFlags().map(|v| s.SetSampleFlags(v));
                let _ = out.GetSampleTime().map(|v| s.SetSampleTime(v));
                let _ = out.GetSampleDuration().map(|v| s.SetSampleDuration(v));
                let _ = out.GetUINT32(&MFSampleExtension_CleanPoint).map(|v| s.SetUINT32(&MFSampleExtension_CleanPoint, v));
            }
            Ok(s)
        })?;
        encoded.push(copy);
        Ok(())
    };
    encoder.push(&sample, &mut collect)?;
    encoder.finish(&mut collect)?;
    let mut samples = encoded.into_iter();
    write_movie(output, || h264_type((w, h), fps, &sequence), || Ok(samples.next()))
}
