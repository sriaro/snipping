use super::*;
use crate::record::{mp4_file_reader, mp4_movie_has_video, read_mp4_box};
use anyhow::{Context, Result, ensure};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};
use windows::Win32::Storage::FileSystem::*;
use windows::core::{HSTRING, Interface, PCWSTR, w};

const HEADER: [u8; 8] = *b"SNIPMP4\x01";
const ENTRY_SIZE: usize = 64;
pub(super) const MAX_PARAMETERS: usize = 64 * 1024;
pub(super) const MAX_FPS: u64 = crate::recfmt::FPS[crate::recfmt::FPS.len() - 1] as u64;
const MAX_SECONDS: u64 = crate::recfmt::MAX_SECS[crate::recfmt::MAX_SECS.len() - 1] as u64;
pub(super) const MAX_FRAMES: u64 = (MAX_SECONDS * 1_000_000).div_ceil(1_000_000 / MAX_FPS);
const MAX_BOXES: usize = 2 * MAX_FRAMES as usize + 256;

pub(super) fn with_sample_bytes<T>(sample: &IMFSample, inspect: impl FnOnce(&[u8]) -> Result<T>) -> Result<T> {
    let buffer = unsafe { sample.ConvertToContiguousBuffer()? };
    with_locked_buffer(&buffer, |data, capacity, length| {
        ensure!(!data.is_null() && length != 0 && length <= capacity, "MP4: invalid compressed picture");
        inspect(unsafe { std::slice::from_raw_parts(data, length as usize) })
    })
}

fn start_codes(bytes: &[u8]) -> impl Iterator<Item = usize> {
    memchr::memmem::find_iter(bytes, b"\0\0\x01")
}

pub(super) fn has_idr(bytes: &[u8]) -> bool {
    start_codes(bytes).any(|at| bytes.get(at + 3).is_some_and(|kind| kind & 31 == 5))
}

fn annex_b(bytes: &[u8]) -> Result<impl Iterator<Item = Result<&[u8]>>> {
    let mut starts = start_codes(bytes);
    let first = starts.next().context("MP4: missing H.264 start code")?;
    ensure!(bytes[..first].iter().all(|&byte| byte == 0), "MP4: invalid H.264 start code");
    let mut start = first;
    Ok(starts.chain(std::iter::once(bytes.len())).map(move |end| {
        let nal = &bytes[start + 3..end];
        start = end;
        let last = nal.iter().rposition(|&byte| byte != 0).context("MP4: empty H.264 unit")?;
        Ok(&nal[..=last])
    }))
}

pub(super) fn parameters(bytes: &[u8]) -> Result<Vec<Vec<u8>>> {
    let mut sets = Vec::new();
    for nal in annex_b(bytes)? {
        let nal = nal?;
        if matches!(nal[0] & 31, 7 | 8) {
            sets.push(nal.to_vec());
        }
    }
    sets.sort_unstable();
    sets.dedup();
    ensure!([7, 8].iter().all(|&kind| sets.iter().any(|nal| nal[0] & 31 == kind)), "MP4: incomplete H.264 parameters");
    Ok(sets)
}

pub(super) fn media_header(format: &IMFMediaType) -> Result<Vec<u8>> {
    unsafe {
        ensure!(format.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_H264, "MP4: unexpected video codec");
        let len = format.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)? as usize;
        ensure!(len <= MAX_PARAMETERS, "MP4: video parameters exceed the limit");
        let mut data = vec![0; len];
        format.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut data, None)?;
        Ok(data)
    }
}

pub(super) fn recovery_data<T>(result: Result<T>, strict: bool) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if strict => Err(error),
        Err(_) => Ok(None),
    }
}

fn fingerprint(sample: &IMFSample, parameters: &[Vec<u8>], data: &mut Vec<u8>, strict: bool) -> Result<Option<[u8; 32]>> {
    with_sample_bytes(sample, |bytes| {
        let mut collect = || {
            data.clear();
            data.reserve(bytes.len());
            let mut picture = false;
            for nal in annex_b(bytes)? {
                let nal = nal?;
                let kind = nal[0] & 31;
                if matches!(kind, 7 | 8) {
                    ensure!(parameters.iter().any(|known| known == nal), "MP4: unexpected H.264 parameters");
                } else {
                    picture |= (1..=5).contains(&kind);
                    data.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    data.extend_from_slice(nal);
                }
            }
            ensure!(picture, "MP4: sample contains no picture");
            Ok(())
        };
        recovery_data(collect(), strict)?.map(|()| sha256(data)).transpose()
    })
}

pub(super) fn sha256(data: &[u8]) -> Result<[u8; 32]> {
    let mut hash = [0; 32];
    unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, data, &mut hash).ok()?; }
    Ok(hash)
}

struct Entries {
    file: BufReader<File>,
    fps: u32,
    parameters: Vec<Vec<u8>>,
    count: u64,
    scratch: Vec<u8>,
}

impl Entries {
    fn open(path: &Path, finished: bool) -> io::Result<Self> {
        let file = open_recording(&path.with_extension("frames"))?;
        let len = file.metadata()?.len();
        let mut file = BufReader::new(file);
        let mut header = [0; 16];
        file.read_exact(&mut header)?;
        let [fps, size] = read_fields(&header[8..], u32::from_le_bytes);
        let size = size as usize;
        if header[..8] != HEADER || !(1..=MAX_FPS as u32).contains(&fps) || size > MAX_PARAMETERS {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "MP4: invalid recovery header"));
        }
        let mut data = vec![0; size];
        file.read_exact(&mut data)?;
        let remaining = len.saturating_sub((16 + size) as u64);
        let count = remaining / ENTRY_SIZE as u64;
        if count > MAX_FRAMES || finished && !remaining.is_multiple_of(ENTRY_SIZE as u64) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "MP4: invalid recovery length"));
        }
        let parameters = parameters(&data).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Ok(Self { file, fps, parameters, count, scratch: Vec::new() })
    }

    fn restore(&mut self, sample: &IMFSample, ordinal: u64, finished: bool) -> Result<bool> {
        if ordinal >= self.count {
            return Ok(false);
        }
        let mut entry = [0; ENTRY_SIZE];
        self.file.read_exact(&mut entry)?;
        let [number, pts, dts, duration] = read_fields(&entry[..32], i64::from_le_bytes);
        if !valid_sample_span(pts, duration) || number as u64 != ordinal
            || fingerprint(sample, &self.parameters, &mut self.scratch, finished)?.is_none_or(|digest| entry[32..] != digest)
        {
            return Ok(false);
        }
        set_sample_time(sample, pts, duration, dts)?;
        Ok(true)
    }
}

pub(super) fn open_recording(path: &Path) -> io::Result<File> {
    let file = File::options().read(true).share_mode(FILE_SHARE_READ.0).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0).open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(io::Error::other("MP4: expected a regular file"));
    }
    Ok(file)
}

fn fragment_prefix(file: &mut File, len: u64) -> io::Result<(u64, Option<std::ops::Range<u64>>)> {
    let (mut at, mut prefix) = (0, 0);
    let (mut header, mut movie, mut pending) = (false, None, false);
    let mut read = mp4_file_reader(file);
    for _ in 0..MAX_BOXES {
        let Some(part) = read_mp4_box(at, len, &mut read)? else { break };
        if part.to_eof {
            break;
        }
        let has_body = part.body < part.end;
        match &part.kind {
            b"ftyp" if !header && has_body => header = true,
            b"moov" if header && movie.is_none() && has_body => movie = Some(part.body..part.end),
            b"moof" if movie.is_some() && !pending && has_body => pending = true,
            b"mdat" if pending && has_body => {
                pending = false;
                prefix = part.end;
            }
            b"uuid" | b"pdin" if header && movie.is_none() => {}
            b"free" | b"skip" | b"sidx" | b"styp" if !pending => {}
            b"mfra" if !pending && prefix != 0 && part.end == len => return Ok((len, movie)),
            _ => break,
        }
        at = part.end;
    }
    Ok((prefix, movie))
}

pub(super) struct StagedFile(PathBuf);

impl StagedFile {
    fn create<T, E: Into<anyhow::Error>>(path: PathBuf, open: impl FnOnce(&Path) -> Result<T, E>) -> Result<(Self, T)> {
        remove_stage(&path)?;
        let file = open(&path).map_err(Into::into)?;
        Ok((Self(path), file))
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(crate) fn remove_stage(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 => fs::remove_file(path),
        Ok(_) => Err(io::Error::other("MP4: invalid recovery file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

const VIDEO_STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

fn video_reader(path: &Path) -> Result<(IMFSourceReader, IMFMediaType)> {
    unsafe {
        let source = MFCreateFile(MF_ACCESSMODE_READ, MF_OPENMODE_FAIL_IF_NOT_EXIST, MF_FILEFLAGS_NONE, &HSTRING::from(path.as_os_str()))?;
        source.cast::<IMFAttributes>()?.SetString(&MF_BYTESTREAM_CONTENT_TYPE, w!("video/mp4"))?;
        let reader = MFCreateSourceReaderFromByteStream(&source, None::<&IMFAttributes>)?;
        let format = reader.GetNativeMediaType(VIDEO_STREAM, 0)?;
        reader.SetCurrentMediaType(VIDEO_STREAM, None, &format)?;
        Ok((reader, format))
    }
}

fn read_sample(reader: &IMFSourceReader) -> Result<(Option<IMFSample>, bool)> {
    let (mut flags, mut sample) = (0, None);
    unsafe { reader.ReadSample(VIDEO_STREAM, 0, None, Some(&mut flags), None, Some(&mut sample))?; }
    ensure!(flags & MF_SOURCE_READERF_ERROR.0 as u32 == 0, "MP4: can't read a fragment");
    Ok((sample, flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0))
}

pub(super) fn write_movie(
    output: PathBuf, format: impl FnOnce() -> Result<IMFMediaType>, mut next: impl FnMut() -> Result<Option<IMFSample>>,
) -> Result<Option<StagedFile>> {
    let Some(first) = next()? else { return Ok(None) };
    let format = format()?;
    let attrs = media_attributes(1, "MP4: no output attributes")?;
    unsafe {
        attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
        write_file_movie(&attrs, output, |writer| {
            let stream = writer.AddStream(&format)?;
            writer.SetInputMediaType(stream, &format, None)?;
            writer.BeginWriting()?;
            let samples = std::iter::once(Ok(first)).chain(std::iter::from_fn(|| next().transpose()));
            for (index, sample) in samples.enumerate() {
                let sample = sample?;
                ensure!(index < MAX_FRAMES as usize, "MP4: too many recorded pictures");
                writer.WriteSample(stream, &sample)?;
            }
            Ok(())
        }).map(Some)
    }
}

pub(super) fn write_file_movie(
    attrs: &IMFAttributes, output: PathBuf, write: impl FnOnce(&IMFSinkWriter) -> Result<()>,
) -> Result<StagedFile> {
    unsafe {
        let (staged, target) = StagedFile::create(output, |path| {
            MFCreateFile(MF_ACCESSMODE_WRITE, MF_OPENMODE_FAIL_IF_EXIST, MF_FILEFLAGS_NONE, &HSTRING::from(path.as_os_str()))
        })?;
        let writer = MFCreateSinkWriterFromURL(PCWSTR::null(), &target, attrs)?;
        write(&writer)?;
        writer.Finalize()?;
        drop(writer);
        let _ = target.Close();
        Ok(staged)
    }
}

fn mux(input: &Path, output: PathBuf, mut entries: Entries, finished: bool) -> Result<Option<StagedFile>> {
    let _mf = MfStarted::new()?;
    let (reader, native) = video_reader(input)?;
    let matching = parameters(&media_header(&native)?).and_then(|sets| {
        ensure!(sets == entries.parameters, "MP4: recovery parameters do not match the video");
        Ok(())
    });
    if recovery_data(matching, finished)?.is_none() {
        return Ok(None);
    }
    let fps = entries.fps;
    let format = || unsafe {
        let format = MFCreateMediaType()?;
        native.CopyAllItems(&format)?;
        format.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
        Ok(format)
    };
    let (mut written, mut end) = (0, false);
    write_movie(output, format, || {
        let mut idle = 0;
        while !end {
            let (sample, last) = read_sample(&reader)?;
            end = last;
            if let Some(sample) = sample {
                if entries.restore(&sample, written, finished)? {
                    written += 1;
                    return Ok(Some(sample));
                }
                ensure!(!finished, "MP4: a finished recording contains an unmatched picture");
                break;
            }
            idle += 1;
            ensure!(idle < 64, "MP4: no progress reading a fragment");
        }
        ensure!(!finished || (written != 0 && written == entries.count), "MP4: not all recorded pictures can be saved");
        Ok(None)
    })
}

fn publish_recovery(path: &Path, output: StagedFile, modified: Option<std::time::SystemTime>, strict_time: bool, source: Option<File>, remove_frames: bool) -> Result<bool> {
    let saved = File::options().write(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0).open(&output.0)?;
    let meta = saved.metadata()?;
    ensure!(meta.is_file() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0, "MP4: expected a regular file");
    if let Some(at) = modified {
        let res = saved.set_times(fs::FileTimes::new().set_modified(at));
        if strict_time {
            res?;
        }
    }
    saved.sync_all()?;
    drop(saved);
    let replace = source.is_some();
    drop(source);
    if replace {
        fs::rename(&output.0, path)?;
    } else {
        crate::convert::rename_new(&output.0, path)?;
    }
    super::first::discard(path);
    if remove_frames {
        let _ = remove_stage(&path.with_extension("frames"));
    }
    Ok(true)
}

pub(crate) fn recover(path: &Path, finished: bool) -> Result<bool> {
    let target = || path.with_extension("mux");
    let mut file = match open_recording(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound && !finished => {
            let Some(output) = super::first::mux(path, target())? else { return Ok(false) };
            let at = fs::symlink_metadata(path.with_extension("first")).ok().and_then(|m| m.modified().ok());
            return publish_recovery(path, output, at, false, None, false);
        }
        Err(error) => return Err(error.into()),
    };
    let meta = file.metadata()?;
    let mut magic = [0; 8];
    let packet_log = meta.len() >= magic.len() as u64 && {
        file.read_exact(&mut magic)?;
        magic == super::packets::MAGIC
    };
    let movie = if packet_log {
        super::packets::mux(&mut file, meta.len(), target(), finished)?
    } else {
        let (end, movie) = fragment_prefix(&mut file, meta.len())?;
        let entries = match (end > 0).then(|| Entries::open(path, finished)).transpose() {
            Err(error) if !finished && matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData) => None,
            result => result?,
        };
        if let Some(entries) = entries {
            let prefix = if !finished && end < meta.len() {
                let (staged, mut out) = StagedFile::create(path.with_extension("prefix"), |stage| File::create_new(stage))?;
                file.rewind()?;
                ensure!(io::copy(&mut (&mut file).take(end), &mut out)? == end, "MP4: recording changed during recovery");
                drop(out);
                let guard = open_recording(&staged.0)?;
                Some((staged, guard))
            } else {
                None
            };
            let input = prefix.as_ref().map_or(path, |(stage, _)| stage.0.as_path());
            let result = match (mux(input, target(), entries, finished), movie) {
                (Err(error), Some(movie))
                    if !finished
                        && error.downcast_ref::<windows::core::Error>().is_some_and(|e| e.code() == MF_E_UNSUPPORTED_BYTESTREAM_TYPE)
                        && !mp4_movie_has_video(&mut file, movie.start, movie.end)? => None,
                (result, _) => result?,
            };
            drop(prefix);
            result
        } else {
            None
        }
    };
    let movie = match movie {
        None if !finished => super::first::mux(path, target())?,
        movie => movie,
    };
    let Some(output) = movie else { return Ok(false) };
    publish_recovery(path, output, meta.modified().ok(), true, Some(file), !packet_log)
}
