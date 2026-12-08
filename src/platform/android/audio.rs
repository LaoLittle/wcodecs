//! NDK MediaCodec audio decoder.
//!
//! Supports all non-Opus WebCodecs audio registrations via Android's OS
//! `AMediaCodec` audio decoders: AAC (raw `AudioSpecificConfig` & ADTS), FLAC,
//! MP3, Vorbis (Xiph 3-packet extradata -> `csd-0` ident + `csd-1` setup),
//! u-law, A-law, and Linear PCM (`pcm-u8/s16/s24/s32/f32`).
use crate::{
    AudioData, AudioDecoderConfig, Codec, CodecError, EncodedChunk, PcmCodec,
    platform::audio_extradata::{
        decode_pcm_to_f32, parse_aac_config, parse_flac_description, parse_vorbis_extradata,
    },
};
use ndk::media::{
    media_codec::{
        DequeuedInputBufferResult as Input, DequeuedOutputBufferInfoResult as Output, MediaCodec,
        MediaCodecDirection,
    },
    media_format::MediaFormat,
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

fn error(value: impl std::fmt::Display) -> CodecError {
    CodecError::Operation(format!("MediaCodec audio: {value}"))
}

fn continuing(cancel: &AtomicBool, start: Instant) -> Result<(), CodecError> {
    if cancel.load(Ordering::Acquire) {
        return Err(error("decode cancelled"));
    }
    if start.elapsed() > Duration::from_secs(5) {
        return Err(error("decoder made no progress within 5 seconds"));
    }
    Ok(())
}

struct MediaCodecStream {
    codec: MediaCodec,
    origin: Option<i64>,
    sample_rate: u32,
    channels: u16,
}

impl Drop for MediaCodecStream {
    fn drop(&mut self) {
        let _ = self.codec.stop();
    }
}

impl MediaCodecStream {
    fn open(
        mime: &str,
        sample_rate: u32,
        channels: u16,
        format_setup: impl FnOnce(&mut MediaFormat),
    ) -> Result<Self, CodecError> {
        let codec = MediaCodec::from_decoder_type(mime).ok_or_else(|| {
            CodecError::Unsupported(format!("no Android MediaCodec audio decoder for {mime}"))
        })?;
        let mut format = MediaFormat::new();
        format.set_str("mime", mime);
        format.set_i32(
            "sample-rate",
            i32::try_from(sample_rate).map_err(|_| CodecError::Configuration("sample-rate overflow".into()))?,
        );
        format.set_i32("channel-count", i32::from(channels));
        format_setup(&mut format);
        codec
            .configure(&format, None, MediaCodecDirection::Decoder)
            .map_err(|e| CodecError::Unsupported(format!("MediaCodec audio configure ({mime}): {e}")))?;
        codec.start().map_err(error)?;
        Ok(Self {
            codec,
            origin: None,
            sample_rate,
            channels,
        })
    }

    fn decode(
        &mut self,
        chunk: EncodedChunk,
        cancelled: &AtomicBool,
    ) -> Result<Vec<AudioData>, CodecError> {
        let origin = *self.origin.get_or_insert(chunk.timestamp.min(0));
        let timestamp = chunk
            .timestamp
            .checked_sub(origin)
            .and_then(|v| u64::try_from(v).ok())
            .ok_or_else(|| error("timestamp is outside the configured MediaCodec timeline"))?;
        let mut out = Vec::new();
        self.submit(&chunk.data, timestamp, 0, cancelled, &mut out)?;
        self.drain(false, cancelled, &mut out)?;
        Ok(out)
    }

    fn flush(&mut self, cancelled: &AtomicBool) -> Result<Vec<AudioData>, CodecError> {
        let mut out = Vec::new();
        self.submit(&[], 0, 4, cancelled, &mut out)?;
        self.drain(true, cancelled, &mut out)?;
        self.codec.flush().map_err(error)?;
        Ok(out)
    }

    fn submit(
        &mut self,
        bytes: &[u8],
        timestamp: u64,
        flags: u32,
        cancel: &AtomicBool,
        out: &mut Vec<AudioData>,
    ) -> Result<(), CodecError> {
        let start = Instant::now();
        loop {
            continuing(cancel, start)?;
            match self
                .codec
                .dequeue_input_buffer(Duration::from_millis(5))
                .map_err(error)?
            {
                Input::Buffer(mut input) => {
                    let dst = input.buffer_mut();
                    if bytes.len() > dst.len() {
                        return Err(error("audio chunk exceeds MediaCodec input capacity"));
                    }
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            bytes.as_ptr(),
                            dst.as_mut_ptr().cast(),
                            bytes.len(),
                        );
                    }
                    self.codec
                        .queue_input_buffer(input, 0, bytes.len(), timestamp, flags)
                        .map_err(error)?;
                    return Ok(());
                }
                Input::TryAgainLater => {
                    self.drain(false, cancel, out)?;
                }
            }
        }
    }

    fn drain(
        &mut self,
        until_eos: bool,
        cancel: &AtomicBool,
        out: &mut Vec<AudioData>,
    ) -> Result<(), CodecError> {
        let mut progress = Instant::now();
        loop {
            continuing(cancel, progress)?;
            match self
                .codec
                .dequeue_output_buffer(if until_eos {
                    Duration::from_millis(5)
                } else {
                    Duration::ZERO
                })
                .map_err(error)?
            {
                Output::TryAgainLater if !until_eos => return Ok(()),
                Output::TryAgainLater => {}
                Output::OutputFormatChanged | Output::OutputBuffersChanged => {}
                Output::Buffer(buffer) => {
                    let info = *buffer.info();
                    let eos = info.flags() & 4 != 0;
                    let result = if info.size() > 0 && info.flags() & 2 == 0 {
                        (|| {
                            let start = usize::try_from(info.offset()).map_err(error)?;
                            let end = start
                                .checked_add(usize::try_from(info.size()).map_err(error)?)
                                .ok_or_else(|| error("output range overflow"))?;
                            let bytes = buffer
                                .buffer()
                                .get(start..end)
                                .ok_or_else(|| error("output range exceeds buffer"))?;
                            let fmt = buffer.format();
                            if let Some(sr) = fmt.i32("sample-rate").and_then(|v| u32::try_from(v).ok())
                                && sr > 0
                            {
                                self.sample_rate = sr;
                            }
                            if let Some(ch) = fmt.i32("channel-count").and_then(|v| u16::try_from(v).ok())
                                && ch > 0
                            {
                                self.channels = ch;
                            }
                            let pcm = match fmt.i32("pcm-encoding").unwrap_or(2) {
                                2 => PcmCodec::S16,  // ENCODING_PCM_16BIT
                                3 => PcmCodec::U8,   // ENCODING_PCM_8BIT
                                4 => PcmCodec::F32,  // ENCODING_PCM_FLOAT
                                21 => PcmCodec::S24, // ENCODING_PCM_24BIT_PACKED
                                22 => PcmCodec::S32, // ENCODING_PCM_32BIT
                                other => {
                                    return Err(error(format!(
                                        "unsupported MediaCodec output pcm-encoding {other}"
                                    )));
                                }
                            };
                            let samples = decode_pcm_to_f32(pcm, self.channels, bytes)?;
                            if samples.is_empty() {
                                return Ok(None);
                            }
                            let timestamp = info
                                .presentation_time_us()
                                .checked_add(self.origin.unwrap_or(0))
                                .ok_or_else(|| error("timestamp overflow"))?;
                            Ok(Some(AudioData {
                                timestamp,
                                sample_rate: self.sample_rate,
                                number_of_channels: self.channels,
                                samples: Arc::from(samples),
                            }))
                        })()
                    } else {
                        Ok(None)
                    };
                    let released = self
                        .codec
                        .release_output_buffer(buffer, false)
                        .map_err(error);
                    let data = result?;
                    released?;
                    if let Some(data) = data {
                        out.push(data);
                    }
                    progress = Instant::now();
                    if eos {
                        return Ok(());
                    }
                }
            }
        }
    }
}

enum Backend {
    Pcm {
        pcm: PcmCodec,
        sample_rate: u32,
        channels: u16,
    },
    MediaCodec(MediaCodecStream),
}

pub(in crate::platform) struct MediaCodecAudioDecoder {
    backend: Backend,
}

impl MediaCodecAudioDecoder {
    pub fn new(config: &AudioDecoderConfig) -> Result<Self, CodecError> {
        match &config.codec {
            Codec::Pcm(pcm) => {
                if config.description.as_deref().is_some_and(|d| !d.is_empty()) {
                    return Err(CodecError::Configuration(
                        "Linear PCM description must be omitted".into(),
                    ));
                }
                Ok(Self {
                    backend: Backend::Pcm {
                        pcm: *pcm,
                        sample_rate: config.sample_rate,
                        channels: config.number_of_channels,
                    },
                })
            }
            Codec::Aac(aac) => {
                let info = parse_aac_config(*aac, config)?;
                let (sample_rate, channels, desc_opt) = if let Some(info) = info {
                    let ch = if info.channels == 0 {
                        config.number_of_channels
                    } else {
                        info.channels
                    };
                    (info.sample_rate, ch, config.description.as_deref())
                } else {
                    (config.sample_rate, config.number_of_channels, None)
                };
                let stream = MediaCodecStream::open(
                    "audio/mp4a-latm",
                    sample_rate,
                    channels,
                    |format| {
                        if let Some(desc) = desc_opt {
                            format.set_buffer("csd-0", desc);
                        } else {
                            format.set_i32("is-adts", 1);
                        }
                    },
                )?;
                Ok(Self {
                    backend: Backend::MediaCodec(stream),
                })
            }
            Codec::Flac => {
                let desc = config
                    .description
                    .as_deref()
                    .filter(|d| !d.is_empty())
                    .ok_or_else(|| {
                        CodecError::Configuration(
                            "FLAC requires fLaC + STREAMINFO description".into(),
                        )
                    })?;
                let si = parse_flac_description(desc)?;
                let stream = MediaCodecStream::open(
                    "audio/flac",
                    si.sample_rate,
                    si.channels,
                    |format| {
                        format.set_buffer("csd-0", desc);
                    },
                )?;
                Ok(Self {
                    backend: Backend::MediaCodec(stream),
                })
            }
            Codec::Mp3 => {
                let stream = MediaCodecStream::open(
                    "audio/mpeg",
                    config.sample_rate,
                    config.number_of_channels,
                    |_| {},
                )?;
                Ok(Self {
                    backend: Backend::MediaCodec(stream),
                })
            }
            Codec::Vorbis => {
                let desc = config
                    .description
                    .as_deref()
                    .filter(|d| !d.is_empty())
                    .ok_or_else(|| {
                        CodecError::Configuration(
                            "Vorbis requires Xiph extradata description".into(),
                        )
                    })?;
                let vh = parse_vorbis_extradata(desc)?;
                let stream = MediaCodecStream::open(
                    "audio/vorbis",
                    vh.sample_rate,
                    vh.channels,
                    |format| {
                        format.set_buffer("csd-0", vh.identification);
                        format.set_buffer("csd-1", vh.setup);
                    },
                )?;
                Ok(Self {
                    backend: Backend::MediaCodec(stream),
                })
            }
            Codec::Ulaw | Codec::Alaw => {
                if config.description.as_deref().is_some_and(|d| !d.is_empty()) {
                    return Err(CodecError::Configuration(
                        "u-law/A-law description must be omitted".into(),
                    ));
                }
                let mime = if config.codec == Codec::Ulaw {
                    "audio/g711-mlaw"
                } else {
                    "audio/g711-alaw"
                };
                let stream = MediaCodecStream::open(
                    mime,
                    config.sample_rate,
                    config.number_of_channels,
                    |_| {},
                )?;
                Ok(Self {
                    backend: Backend::MediaCodec(stream),
                })
            }
            other => Err(CodecError::Unsupported(format!(
                "Android MediaCodec does not support audio codec {other}"
            ))),
        }
    }

    pub fn decode(
        &mut self,
        chunk: EncodedChunk,
        cancelled: &AtomicBool,
    ) -> Result<Vec<AudioData>, CodecError> {
        if cancelled.load(Ordering::Acquire) {
            return Err(error("decode cancelled"));
        }
        match &mut self.backend {
            Backend::Pcm {
                pcm,
                sample_rate,
                channels,
            } => {
                let samples = decode_pcm_to_f32(*pcm, *channels, &chunk.data)?;
                if samples.is_empty() {
                    return Ok(Vec::new());
                }
                Ok(vec![AudioData {
                    timestamp: chunk.timestamp,
                    sample_rate: *sample_rate,
                    number_of_channels: *channels,
                    samples: Arc::from(samples),
                }])
            }
            Backend::MediaCodec(stream) => stream.decode(chunk, cancelled),
        }
    }

    pub fn flush(&mut self, cancelled: &AtomicBool) -> Result<Vec<AudioData>, CodecError> {
        match &mut self.backend {
            Backend::Pcm { .. } => Ok(Vec::new()),
            Backend::MediaCodec(stream) => stream.flush(cancelled),
        }
    }
}
