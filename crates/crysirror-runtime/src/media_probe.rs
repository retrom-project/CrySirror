// Copyright (c) 2026 CrySirror contributors. MPL-2.0.
//! Scoped metadata/decoder preparation. No Media slot, playback thread, Layer,
//! clock, decoded picture publication or PCM output is created.
use crate::image_processing::Charge;
use anyhow::{ensure, Context};
use crysirror_core::{
    path::{Mount, VfsPath},
    service::{
        AssetReader, ClientStorage, MediaProbe, MediaProbeInfo, MediaProbeJob, MediaProbeState,
    },
    state::ClientId,
    Error,
};
use crysirror_tasks::{Cancellation, Task, TaskPool};
#[cfg(feature = "video-extra")]
use crysirror_video::{amv, avi, cmv, flv, isobmff, webm};
#[cfg(feature = "video-wmv")]
use crysirror_video::asf;
#[cfg(feature = "video-imoavi")]
use crysirror_video::imoavi;
#[cfg(feature = "video-theora")]
use crysirror_video::{mgv, theora};
#[cfg(feature = "video-mpeg")]
use crysirror_video::mpeg;
use std::{
    cell::Cell,
    io::{Read, Seek, SeekFrom},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};
const MAX_HEADER_BYTES: usize = 64 * 1024 * 1024;
struct Reader {
    source: Arc<dyn AssetReader>,
    len: u64,
    left: AtomicUsize,
    cancel: Cancellation,
}
impl AssetReader for Reader {
    fn len(&self) -> crysirror_core::Result<u64> {
        Ok(self.len)
    }
    fn read_at(&self, offset: u64, output: &mut [u8]) -> crysirror_core::Result<usize> {
        self.cancel.check().map_err(core)?;
        if offset >= self.len || output.is_empty() {
            return Ok(0);
        }
        let count = output
            .len()
            .min((self.len - offset).min(usize::MAX as u64) as usize);
        self.left
            .try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                left.checked_sub(count)
            })
            .map_err(|_| Error::Limit("media probe header reads"))?;
        let n = self.source.read_at(offset, &mut output[..count])?;
        if n > count {
            return Err(Error::Invalid("media probe read length"));
        }
        self.left.fetch_add(count - n, Ordering::AcqRel);
        self.cancel.check().map_err(core)?;
        Ok(n)
    }
}
fn core(error: impl std::fmt::Display) -> Error {
    Error::Io(error.to_string())
}
struct Job {
    owner: ClientId,
    task: Option<Task<MediaProbeInfo>>,
    state: MediaProbeState,
}
impl MediaProbe for Job {
    fn client(&self) -> ClientId {
        self.owner
    }
    fn poll(&mut self) -> crysirror_core::Result<MediaProbeState> {
        if let Some(task) = &mut self.task {
            match task.try_take() {
                Ok(None) => (),
                Ok(Some(info)) => {
                    self.state = MediaProbeState::Ready(info);
                    self.task = None;
                }
                Err(error) => {
                    self.state = MediaProbeState::Failed(format!("{error:#}"));
                    self.task = None;
                }
            }
        }
        Ok(self.state.clone())
    }
}
/// The validated header of the media in `reader`: container, decoder,
/// size, frame duration and audio presence.
fn describe(owner: ClientId, reader: Arc<dyn AssetReader>, cancel: &Cancellation) -> anyhow::Result<MediaProbeInfo> {
    let mut input = super::AssetCursor::new(reader.clone())?;
    let mut head = [0; 8];
    input.read_exact(&mut head)?;
    input.seek(SeekFrom::Start(0))?;
    let mut result = MediaProbeInfo {
        client: owner,
        size: [0, 0],
        container: String::new(),
        video_decoder: String::new(),
        header_validated: false,
        audio_decoder: None,
        has_audio: None,
        duration_ms: None,
        frame_ms: None,
    };
    let mut handled = false;
    #[cfg(feature = "video-extra")]
    if !handled && isobmff::is_mp4(&head) {
        handled = true;
        let decoder = isobmff::Mp4Stream::new(super::AssetCursor::new(reader.clone())?)?;
        result.size = [decoder.info().width, decoder.info().height];
        result.container = "mp4".into();
        result.video_decoder = decoder.codec().into();
        result.has_audio = Some(decoder.has_audio());
        result.frame_ms = decoder.info().fps.map(|fps| 1000. / fps);
    }
    #[cfg(feature = "video-extra")]
    if !handled && flv::is_input(&mut input)? {
        handled = true;
        let stream = flv::FlvStream::new(super::AssetCursor::new(reader.clone())?, || cancel.is_cancelled())?;
        result.size = stream.metadata().size;
        result.container = "flv".into();
        result.video_decoder = "sorenson-spark".into();
        result.has_audio = Some(stream.has_audio());
    }
    #[cfg(feature = "video-extra")]
    if !handled && webm::is_input(&mut input)? {
        handled = true;
        let demux = webm::Demuxer::new(super::AssetCursor::new(reader.clone())?)?;
        let info = &demux.info;
        result.size = [info.width, info.height];
        result.container = if demux.mvt().is_some() { "mvt" } else { "webm" }.into();
        result.video_decoder = info.codec.trim_start_matches("V_").to_ascii_lowercase();
        result.has_audio = Some(info.has_audio);
        result.duration_ms = info.duration_ms;
        result.frame_ms = info.frame_ms;
    }
    #[cfg(feature = "video-theora")]
    if !handled && mgv::is_input(&mut input)? {
        handled = true;
        let layout = mgv::Layout::read(&mut input)?;
        result.size = layout.size;
        result.container = "mgv".into();
        result.video_decoder = "theora".into();
        result.duration_ms = Some(layout.duration_ms());
        result.frame_ms = Some(layout.frame_ms());
        result.has_audio = Some(layout.audio.is_some());
    }
    #[cfg(feature = "video-extra")]
    if !handled && cmv::is_input(&mut input)? {
        handled = true;
        let index = cmv::Index::read(&mut input)?;
        result.size = index.metadata.size;
        result.container = "cmv".into();
        result.video_decoder = "jbpd/jbpe".into();
        result.duration_ms = index.metadata.duration_ms;
        result.frame_ms = index.metadata.frame_ms;
        result.has_audio = Some(index.audio.is_some());
    }
    #[cfg(feature = "video-imoavi")]
    if !handled && imoavi::is_input(&mut input)? {
        handled = true;
        let movie = imoavi::Movie::open(&mut input, ||cancel.is_cancelled())?;
        let info = movie.info();
        result.size = [info.width, info.height];
        result.container = "imoavi".into();
        result.video_decoder = "imoavi/jpeg/raw".into();
        result.duration_ms = Some(info.duration_ms);
        result.frame_ms = Some(info.frame_ms);
        result.has_audio = Some(info.has_audio);
    }
    #[cfg(feature = "video-extra")]
    if !handled && avi::stream::is_input(&mut input)? {
        handled = true;
        let movie = avi::stream::Movie::open(&mut input)?;
        let info = movie.metadata();
        result.size = info.size;
        result.container = "avi".into();
        result.video_decoder = movie.codec()?.into();
        result.audio_decoder = movie.audio_codec().map(str::to_owned);
        result.duration_ms = info.duration_ms;
        result.frame_ms = info.frame_ms;
        result.has_audio = Some(movie.has_audio());
    }
    #[cfg(feature = "video-wmv")]
    if !handled && asf::is_asf(&mut input)? {
        handled = true;
        let done = Cell::new(false);
        let mut metadata = None;
        asf::decode_video_with_metadata(
            &mut input,
            || cancel.is_cancelled() || done.get(),
            |info| {
                metadata = Some(info);
                done.set(true);
                Ok(())
            },
            |_| anyhow::bail!("media probe decoded an unexpected picture"),
        )?;
        let info = metadata.context("ASF decoder metadata missing")?;
        result.size = info.size;
        result.container = "asf".into();
        result.video_decoder = "wmv/vc1".into();
        result.duration_ms = info.duration_ms;
        result.frame_ms = info.frame_ms;
    }
    #[cfg(feature = "video-theora")]
    if !handled && theora::is_input(&mut input)? {
        handled = true;
        let done = Cell::new(false);
        let mut metadata = None;
        theora::decode_video_with_metadata(
            &mut input,
            || cancel.is_cancelled() || done.get(),
            |info| {
                metadata = Some(info);
                done.set(true);
                Ok(())
            },
            |_| anyhow::bail!("media probe decoded an unexpected picture"),
        )?;
        let info = metadata.context("Theora decoder metadata missing")?;
        result.size = info.size;
        result.container = if &head[..4] == b"OggS" { "ogg" } else { "omv" }.into();
        result.video_decoder = "theora".into();
        result.duration_ms = info.duration_ms;
        result.frame_ms = info.frame_ms;
    }
    #[cfg(feature = "video-extra")]
    if !handled && amv::is_input(&mut input)? {
        // The AMV path has no header-only decoder-constructor hook yet.
        // Do not promote a signature into verified codec readiness.
        anyhow::bail!("AlphaMovie header-only decoder preparation is not implemented");
    }
    #[cfg(feature = "video-mpeg")]
    if !handled {
        handled = true;
        let info = mpeg::sequence_info(&mut input)?
            .context("unrecognized video or MPEG sequence header")?;
        // Same validated sequence/size/rate used to prepare the shared MPEG
        // pipeline. This is header readiness, not a complete-file decode.
        result.size = [info.width, info.height];
        result.frame_ms = Some(info.frame_ms);
        result.container = "mpeg".into();
        result.video_decoder = "mpeg1/mpeg2".into();
    }
    if !handled {
        anyhow::bail!("unrecognized or disabled video container");
    }
    ensure!(
        result.size.iter().all(|v| *v > 0 && *v <= 8192)
            && u64::from(result.size[0]) * u64::from(result.size[1]) <= 16 * 1024 * 1024,
        "media probe dimensions"
    );
    if let Some(ms) = result.frame_ms {
        ensure!(
            ms.is_finite() && ms > 0. && ms <= 10000.,
            "media probe frame duration"
        );
    }
    cancel.check()?;
    result.header_validated = true;
    Ok(result)
}
/// [`describe`] on the calling thread, for hosts that read the header of
/// media they will play (a page script's video element). Reads at most the
/// probe's header budget.
pub fn probe_reader(owner: ClientId, source: Arc<dyn AssetReader>) -> anyhow::Result<MediaProbeInfo> {
    let len = source.len()?;
    ensure!((8..=crysirror_video::MAX_VIDEO_BYTES as u64).contains(&len), "media probe input length");
    let cancel = Cancellation::default();
    let reader: Arc<dyn AssetReader> = Arc::new(Reader { source, len, left: AtomicUsize::new(MAX_HEADER_BYTES), cancel: cancel.clone() });
    describe(owner, reader, &cancel)
}
pub(crate) fn begin(
    owner: ClientId,
    asset: VfsPath,
    storage: Arc<dyn ClientStorage>,
    pool: TaskPool,
    memory: Arc<AtomicUsize>,
) -> crysirror_core::Result<MediaProbeJob> {
    if asset.mount() != Mount::Asset {
        return Err(Error::ReadOnly);
    }
    let permit = pool.reserve().map_err(core)?;
    // Header/index scratch and existing decoder-constructor working storage
    // share the image resource budget. The reservation is released on Ready.
    let scratch = Charge::new(memory, MAX_HEADER_BYTES + 256 * 1024 * 1024)?;
    let task = permit
        .spawn(move |cancel| {
            let _scratch = scratch;
            cancel.check()?;
            let source = storage.open_asset(&asset)?;
            let len = source.len()?;
            ensure!(
                (8..=crysirror_video::MAX_VIDEO_BYTES as u64).contains(&len),
                "media probe input length"
            );
            let reader: Arc<dyn AssetReader> = Arc::new(Reader {
                source,
                len,
                left: AtomicUsize::new(MAX_HEADER_BYTES),
                cancel: cancel.clone(),
            });
            describe(owner, reader, &cancel)
        })
        .map_err(core)?;
    Ok(Box::new(Job {
        owner,
        task: Some(task),
        state: MediaProbeState::Pending,
    }))
}

pub fn avi_audio_streams(source: Arc<dyn AssetReader>) -> anyhow::Result<usize> {
    #[cfg(feature = "video-extra")]
    {
        let len = source.len()?;
        ensure!((12..=crysirror_video::MAX_VIDEO_BYTES as u64).contains(&len), "AVI probe input length");
        let reader = Arc::new(Reader {
            source, len, left: AtomicUsize::new(MAX_HEADER_BYTES), cancel: Cancellation::default(),
        });
        Ok(avi::stream::Movie::open(super::AssetCursor::new(reader)?)?.audio_streams())
    }
    #[cfg(not(feature = "video-extra"))]
    {
        let _ = source;
        anyhow::bail!("AVI probing is disabled in this build")
    }
}
