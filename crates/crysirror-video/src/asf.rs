//! Incremental ASF/WMV services over caller-owned readers. No VM, path or device.
pub struct AudioChunk {
    pub pts_ms: i64,
    pub sample_rate: u32,
    pub channels: u16,
    pub samples: Vec<f32>,
}

#[cfg(feature = "wmv")]
mod imp {
use super::AudioChunk;
use crate::mpeg::{DecodeStats, VideoFrame};
use anyhow::{Context, Result, ensure};
use std::io::{Read, Seek, SeekFrom};

pub fn is_asf(reader: &mut (impl Read + Seek)) -> Result<bool> {
    let at = reader.stream_position()?;
    let mut bytes = [0u8; 16];
    let result = reader.read_exact(&mut bytes);
    reader.seek(SeekFrom::Start(at))?;
    match result {
        Ok(()) => Ok(bytes == wmv_decoder::asf::GUID_ASF_HEADER.0),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn metadata(reader: &mut (impl Read + Seek)) -> Result<wmv_decoder::asf::AsfFile> {
    let at = reader.stream_position()?;
    ensure!(at == 0, "ASF capability cursor must start at zero");
    let result = wmv_decoder::asf::AsfFile::open(reader);
    reader.seek(SeekFrom::Start(at))?;
    let info = result.context("ASF metadata")?;
    for v in &info.video_streams {
        crysirror_image::rgba_len(v.width, v.height)?;
        ensure!(
            v.width % 2 == 0 && v.height % 2 == 0,
            "WMV 4:2:0 coded dimensions"
        );
    }
    for a in &info.audio_streams {
        ensure!(
            (8000..=192000).contains(&a.sample_rate) && (1..=8).contains(&a.channels),
            "ASF audio format"
        );
    }
    Ok(info)
}

fn supports_audio_tag(tag: u16) -> bool {
    matches!(tag, 0x0160..=0x0163)
}

/// Probe whether an ASF declares audio and none of its audio tracks can be
/// decoded. The caller can supply a bounded seekable header prefix.
pub fn has_unsupported_audio(reader: &mut (impl Read + Seek)) -> Result<bool> {
    if !is_asf(reader)? {
        return Ok(false);
    }
    let info = metadata(reader)?;
    Ok(!info.audio_streams.is_empty()
        && !info.audio_streams.iter().any(|stream| supports_audio_tag(stream.format_tag)))
}

pub fn decode_video<R: Read + Seek>(
    reader: R,
    cancelled: impl FnMut() -> bool,
    publish: impl FnMut(VideoFrame) -> Result<bool>,
) -> Result<DecodeStats> {
    decode_video_with_metadata(reader, cancelled, |_| Ok(()), publish)
}
/// Publish the selected decoder stream's header before decoding any picture.
pub fn decode_video_with_metadata<R: Read + Seek>(
    mut reader: R,
    mut cancelled: impl FnMut() -> bool,
    mut publish_metadata: impl FnMut(crate::VideoMetadata) -> Result<()>,
    mut publish: impl FnMut(VideoFrame) -> Result<bool>,
) -> Result<DecodeStats> {
    if cancelled() {
        return Ok(DecodeStats {
            cancelled: true,
            ..Default::default()
        });
    }
    let info = metadata(&mut reader)?;
    let mut decoder =
        wmv_decoder::AsfWmv2Decoder::open(reader).context("open engine WMV decoder")?;
    let selected = decoder.video_stream_info();
    publish_metadata(crate::VideoMetadata {
        size: [selected.width, selected.height],
        duration_ms: info.play_duration_ms,
        frame_ms: None,
    })?;
    let mut stats = DecodeStats::default();
    loop {
        if cancelled() {
            stats.cancelled = true;
            break;
        }
        let Some(f) = decoder.next_frame().context("decode engine WMV frame")? else {
            break;
        };
        let (width, height) = (f.frame.width, f.frame.height);
        crysirror_image::rgba_len(width, height)?;
        let frame = VideoFrame {
            pts_ms: i64::from(f.pts_ms),
            width,
            height,
            rgba: wmv_decoder::yuv420p_to_rgba_scaled(&f.frame, width, height),
        };
        stats.outputs += 1;
        if !publish(frame)? {
            stats.cancelled = true;
            break;
        }
    }
    Ok(stats)
}

pub fn decode_audio<R: Read + Seek>(
    mut reader: R,
    mut cancelled: impl FnMut() -> bool,
    mut publish: impl FnMut(AudioChunk) -> Result<bool>,
) -> Result<DecodeStats> {
    if cancelled() {
        return Ok(DecodeStats {
            cancelled: true,
            ..Default::default()
        });
    }
    let info = metadata(&mut reader)?;
    if info.audio_streams.is_empty() {
        return Ok(DecodeStats::default());
    }
    ensure!(
        info.audio_streams
            .iter()
            .any(|a| supports_audio_tag(a.format_tag)),
        "ASF audio codec unsupported (format tag 0x{:04x})",
        info.audio_streams[0].format_tag
    );
    let mut decoder =
        wmv_decoder::AsfWmaDecoder::open(reader).context("open engine WMA decoder")?;
    let rate = decoder.sample_rate();
    let channels = decoder.channels();
    let mut stats = DecodeStats::default();
    loop {
        if cancelled() {
            stats.cancelled = true;
            break;
        }
        let Some(f) = decoder.next_frame().context("decode engine WMA frame")? else {
            break;
        };
        ensure!(
            f.frame.samples.len() <= 1024 * 1024
                && f.frame.samples.len() % usize::from(channels) == 0,
            "WMA decoded block budget/alignment"
        );
        ensure!(
            f.frame
                .samples
                .iter()
                .all(|x| x.is_finite() && (-16.0..=16.0).contains(x)),
            "WMA invalid PCM"
        );
        stats.outputs += 1;
        if !publish(AudioChunk {
            pts_ms: i64::from(f.pts_ms),
            sample_rate: rate,
            channels,
            samples: f.frame.samples,
        })? {
            stats.cancelled = true;
            break;
        }
    }
    Ok(stats)
}

/// Incremental single-frame ASF/WMV video decoder for cooperative single-threaded hosts.
pub struct FrameDecoder<R: Read + Seek> {
    decoder: wmv_decoder::AsfWmv2Decoder<R>,
    metadata: crate::VideoMetadata,
}

impl<R: Read + Seek> FrameDecoder<R> {
    pub fn open(mut reader: R) -> Result<Self> {
        let info = metadata(&mut reader)?;
        let decoder =
            wmv_decoder::AsfWmv2Decoder::open(reader).context("open engine WMV decoder")?;
        let selected = decoder.video_stream_info();
        let metadata = crate::VideoMetadata {
            size: [selected.width, selected.height],
            duration_ms: info.play_duration_ms,
            frame_ms: None,
        };
        Ok(Self { decoder, metadata })
    }

    pub fn metadata(&self) -> crate::VideoMetadata {
        self.metadata
    }

    pub fn next_frame(&mut self) -> Result<Option<VideoFrame>> {
        let Some(f) = self
            .decoder
            .next_frame()
            .context("decode engine WMV frame")?
        else {
            return Ok(None);
        };
        let (width, height) = (f.frame.width, f.frame.height);
        crysirror_image::rgba_len(width, height)?;
        Ok(Some(VideoFrame {
            pts_ms: i64::from(f.pts_ms),
            width,
            height,
            rgba: wmv_decoder::yuv420p_to_rgba_scaled(&f.frame, width, height),
        }))
    }
}

/// Incremental ASF/WMA audio-track decoder for cooperative single-threaded hosts.
pub struct AudioDecoder<R: Read + Seek> {
    decoder: wmv_decoder::AsfWmaDecoder<R>,
    rate: u32,
    channels: u16,
}

impl<R: Read + Seek> AudioDecoder<R> {
    pub fn open(mut reader: R) -> Result<Option<Self>> {
        let info = metadata(&mut reader)?;
        if info.audio_streams.is_empty() {
            return Ok(None);
        }
        ensure!(
            info.audio_streams
                .iter()
                .any(|a| supports_audio_tag(a.format_tag)),
            "ASF audio codec unsupported (format tag 0x{:04x})",
            info.audio_streams[0].format_tag
        );
        let decoder =
            wmv_decoder::AsfWmaDecoder::open(reader).context("open engine WMA decoder")?;
        let rate = decoder.sample_rate();
        let channels = decoder.channels();
        Ok(Some(Self {
            decoder,
            rate,
            channels,
        }))
    }

    pub fn info(&self) -> (u32, u16) {
        (self.rate, self.channels)
    }

    pub fn next_chunk(&mut self) -> Result<Option<AudioChunk>> {
        let Some(f) = self
            .decoder
            .next_frame()
            .context("decode engine WMA frame")?
        else {
            return Ok(None);
        };
        ensure!(
            f.frame.samples.len() <= 1024 * 1024
                && f.frame.samples.len() % usize::from(self.channels) == 0,
            "WMA decoded block budget/alignment"
        );
        ensure!(
            f.frame
                .samples
                .iter()
                .all(|x| x.is_finite() && (-16.0..=16.0).contains(x)),
            "WMA invalid PCM"
        );
        Ok(Some(AudioChunk {
            pts_ms: i64::from(f.pts_ms),
            sample_rate: self.rate,
            channels: self.channels,
            samples: f.frame.samples,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_asf_decoders_match_bulk_decode_video_and_audio() {
        let video_only = include_bytes!("../tests/fixtures/red_blue.wmv");
        let mut expected = Vec::new();
        decode_video(std::io::Cursor::new(video_only.as_slice()), || false, |f| {
            expected.push(f);
            Ok(true)
        })
        .unwrap();
        assert!(!expected.is_empty());

        let mut vdec = FrameDecoder::open(std::io::Cursor::new(video_only.as_slice())).unwrap();
        assert_eq!(vdec.metadata().size, [expected[0].width, expected[0].height]);
        let mut actual = Vec::new();
        while let Some(frame) = vdec.next_frame().unwrap() {
            actual.push(frame);
        }
        assert_eq!(actual, expected);
        assert!(
            AudioDecoder::open(std::io::Cursor::new(video_only.as_slice()))
                .unwrap()
                .is_none()
        );

        let av_bytes = include_bytes!("../tests/fixtures/wmv_wma.asf");
        let mut adec = AudioDecoder::open(std::io::Cursor::new(av_bytes.as_slice()))
            .unwrap()
            .expect("wmv_wma.asf must expose a WMA audio track");
        let (rate, channels) = adec.info();
        assert!((8000..=192_000).contains(&rate));
        assert!((1..=8).contains(&channels));
        let mut total_samples = 0usize;
        while let Some(chunk) = adec.next_chunk().unwrap() {
            assert_eq!(chunk.sample_rate, rate);
            assert_eq!(chunk.channels, channels);
            total_samples += chunk.samples.len();
        }
        assert!(total_samples > 0, "wmv_wma.asf must yield audio samples");
    }
}
}
#[cfg(feature = "wmv")]
pub use imp::*;
