//! Windows Media Foundation (`IMFTransform`) audio decoder.
//!
//! Supports AAC (LC/HE-AAC v1/v2/xHE-AAC/MPEG-2 LC in raw `aac` and `adts`
//! framing), MP3, FLAC, u-law, A-law (via Media Foundation Audio Decoder MFTs),
//! and Linear PCM (`pcm-u8/s16/s24/s32/f32`). Output is interleaved `f32` PCM.
use std::{
    mem::ManuallyDrop,
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::E_NOTIMPL,
        Media::MediaFoundation::*,
        System::Com::CoTaskMemFree,
    },
    core::{Error, GUID, Interface, Result},
};

use super::media_foundation::Runtime;
use crate::{
    AudioData, AudioDecoderConfig, Codec, CodecError, EncodedChunk, PcmCodec,
    platform::audio_extradata::{
        decode_pcm_to_f32, parse_aac_config, parse_flac_description,
    },
};

// Standard WAVE_FORMAT_ALAW (0x0006) and WAVE_FORMAT_MULAW (0x0007) subtypes.
const MFAUDIO_FORMAT_ALAW: GUID = GUID::from_u128(0x00000006_0000_0010_8000_00aa00389b71);
const MFAUDIO_FORMAT_MULAW: GUID = GUID::from_u128(0x00000007_0000_0010_8000_00aa00389b71);

struct Activations {
    pointer: *mut Option<IMFActivate>,
    count: u32,
}

impl Activations {
    fn enumerate(subtype: GUID) -> Result<Self> {
        let input = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Audio,
            guidSubtype: subtype,
        };
        let flags = MFT_ENUM_FLAG_SYNCMFT
            | MFT_ENUM_FLAG_ASYNCMFT
            | MFT_ENUM_FLAG_HARDWARE
            | MFT_ENUM_FLAG_LOCALMFT
            | MFT_ENUM_FLAG_SORTANDFILTER;
        let mut result = Self {
            pointer: ptr::null_mut(),
            count: 0,
        };
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_AUDIO_DECODER,
                flags,
                Some(&input),
                None,
                &mut result.pointer,
                &mut result.count,
            )?;
        }
        Ok(result)
    }

    fn entries(&self) -> &[Option<IMFActivate>] {
        if self.count == 0 || self.pointer.is_null() {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(self.pointer, self.count as usize) }
        }
    }
}

impl Drop for Activations {
    fn drop(&mut self) {
        if !self.pointer.is_null() {
            unsafe {
                ptr::drop_in_place(ptr::slice_from_raw_parts_mut(
                    self.pointer,
                    self.count as usize,
                ));
                CoTaskMemFree(Some(self.pointer.cast()));
            }
        }
    }
}

#[derive(Clone, Copy)]
enum OutputSampleFormat {
    Float32,
    Pcm16,
    Pcm24,
    Pcm32,
}

struct InputSpec {
    subtype: GUID,
    sample_rate: u32,
    channels: u16,
    bits_per_sample: Option<u32>,
    block_align: Option<u32>,
    avg_bytes_per_sec: Option<u32>,
    aac_payload_type: Option<u32>,
    user_data: Option<Vec<u8>>,
}

struct AudioMft {
    transform: IMFTransform,
    activation: IMFActivate,
    events: Option<IMFMediaEventGenerator>,
    input: u32,
    output: u32,
    input_requests: usize,
    drained: bool,
    output_rate: u32,
    output_channels: u16,
    output_format: OutputSampleFormat,
}

impl Drop for AudioMft {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.activation.ShutdownObject();
        }
    }
}

impl AudioMft {
    fn open(spec: &InputSpec) -> std::result::Result<Self, CodecError> {
        let candidates = Activations::enumerate(spec.subtype).map_err(|e| {
            CodecError::Unsupported(format!("audio MFT enumeration failed: {e}"))
        })?;
        let mut last_error = String::from("no installed Media Foundation audio decoder MFT");
        for activation in candidates.entries().iter().flatten() {
            match Self::activate(activation, spec) {
                Ok(mft) => return Ok(mft),
                Err(error) => {
                    last_error = error.to_string();
                    unsafe {
                        let _ = activation.ShutdownObject();
                    }
                }
            }
        }
        Err(CodecError::Unsupported(format!(
            "no usable Media Foundation audio decoder: {last_error}"
        )))
    }

    fn activate(activation: &IMFActivate, spec: &InputSpec) -> Result<Self> {
        unsafe {
            let transform: IMFTransform = activation.ActivateObject()?;
            let events = if let Ok(attributes) = transform.GetAttributes() {
                if attributes.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                    Some(transform.cast()?)
                } else {
                    None
                }
            } else {
                None
            };
            let mut inputs = 0;
            let mut outputs = 0;
            transform.GetStreamCount(&mut inputs, &mut outputs)?;
            if inputs != 1 || outputs != 1 {
                return Err(failure(
                    "audio decoder MFT must expose one input and one output",
                ));
            }
            let mut input = [0];
            let mut output = [0];
            if let Err(error) = transform.GetStreamIDs(&mut input, &mut output)
                && error.code() != E_NOTIMPL
            {
                return Err(error);
            }

            let media_type = build_input_media_type(spec, true)?;
            if transform.SetInputType(input[0], &media_type, 0).is_err() {
                // Some MFTs (e.g. FLAC/ADTS) prefer omitting optional user data.
                if spec.user_data.is_some() && spec.subtype != MFAudioFormat_AAC {
                    let fallback = build_input_media_type(spec, false)?;
                    transform.SetInputType(input[0], &fallback, 0)?;
                } else {
                    transform.SetInputType(input[0], &media_type, 0)?;
                }
            }

            let mut mft = Self {
                transform,
                activation: activation.clone(),
                events,
                input: input[0],
                output: output[0],
                input_requests: 0,
                drained: false,
                output_rate: spec.sample_rate,
                output_channels: spec.channels,
                output_format: OutputSampleFormat::Float32,
            };
            mft.negotiate_output()?;
            mft.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(mft)
        }
    }

    fn negotiate_output(&mut self) -> Result<()> {
        unsafe {
            // Pass 0: prefer 32-bit float PCM. Pass 1: fall back to integer PCM.
            for pass in 0..2 {
                for index in 0..256 {
                    let media_type = match self.transform.GetOutputAvailableType(self.output, index)
                    {
                        Ok(value) => value,
                        Err(e) if e.code() == MF_E_NO_MORE_TYPES => break,
                        Err(e) => return Err(e),
                    };
                    let Ok(subtype) = media_type.GetGUID(&MF_MT_SUBTYPE) else {
                        continue;
                    };
                    let bits = media_type.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE).unwrap_or(0);
                    let fmt = if pass == 0 && subtype == MFAudioFormat_Float && bits == 32 {
                        Some(OutputSampleFormat::Float32)
                    } else if pass == 1 && subtype == MFAudioFormat_PCM {
                        match bits {
                            16 => Some(OutputSampleFormat::Pcm16),
                            24 => Some(OutputSampleFormat::Pcm24),
                            32 => Some(OutputSampleFormat::Pcm32),
                            _ => None,
                        }
                    } else {
                        None
                    };
                    let Some(fmt) = fmt else {
                        continue;
                    };
                    if self
                        .transform
                        .SetOutputType(self.output, &media_type, 0)
                        .is_ok()
                    {
                        self.output_format = fmt;
                        if let Ok(sr) = media_type.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                            && sr > 0
                        {
                            self.output_rate = sr;
                        }
                        if let Ok(ch) = media_type.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
                            && ch > 0
                        {
                            self.output_channels = ch.min(u32::from(u16::MAX)) as u16;
                        }
                        return Ok(());
                    }
                }
            }
        }
        Err(failure(
            "audio MFT exposes no supported Float32 or PCM output format",
        ))
    }

    fn submit(
        &mut self,
        packet: &[u8],
        timestamp_us: i64,
        duration_us: u64,
        cancel: &AtomicBool,
    ) -> Result<Vec<AudioData>> {
        let mut out = Vec::new();
        let pts_ticks = timestamp_us.saturating_mul(10);
        let dur_ticks = duration_us.min((i64::MAX / 10) as u64) as i64 * 10;
        let sample = unsafe {
            let sample = MFCreateSample()?;
            let len =
                u32::try_from(packet.len()).map_err(|_| failure("audio packet is too large"))?;
            let buffer = MFCreateMemoryBuffer(len)?;
            let mut pointer = ptr::null_mut();
            buffer.Lock(&mut pointer, None, None)?;
            ptr::copy_nonoverlapping(packet.as_ptr(), pointer, packet.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(len)?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts_ticks)?;
            sample.SetSampleDuration(dur_ticks)?;
            sample
        };
        if self.events.is_some() {
            self.wait_events(cancel, &mut out, false, timestamp_us)?;
            unsafe {
                self.transform.ProcessInput(self.input, &sample, 0)?;
            }
            self.input_requests -= 1;
            self.poll_events(&mut out, timestamp_us)?;
        } else {
            match unsafe { self.transform.ProcessInput(self.input, &sample, 0) } {
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    self.read_available(&mut out, timestamp_us)?;
                    unsafe {
                        self.transform.ProcessInput(self.input, &sample, 0)?;
                    }
                }
                result => result?,
            }
            self.read_available(&mut out, timestamp_us)?;
        }
        Ok(out)
    }

    fn finish(&mut self, cancel: &AtomicBool) -> Result<Vec<AudioData>> {
        let mut out = Vec::new();
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, self.input as usize)?;
            self.transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
        }
        if self.events.is_some() {
            self.wait_events(cancel, &mut out, true, 0)?;
        } else {
            self.read_available(&mut out, 0)?;
        }
        self.drained = false;
        self.input_requests = 0;
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        Ok(out)
    }

    fn wait_events(
        &mut self,
        cancel: &AtomicBool,
        out: &mut Vec<AudioData>,
        draining: bool,
        fallback_ts: i64,
    ) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(failure("audio decode cancelled"));
            }
            self.poll_events(out, fallback_ts)?;
            if (draining && self.drained) || (!draining && self.input_requests > 0) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(failure("audio MFT event wait timed out"));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn poll_events(&mut self, out: &mut Vec<AudioData>, fallback_ts: i64) -> Result<()> {
        let Some(events) = self.events.clone() else {
            return Ok(());
        };
        loop {
            let event = match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => event,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(e) => return Err(e),
            };
            unsafe {
                event.GetStatus()?.ok()?;
            }
            match unsafe { event.GetType()? } as i32 {
                kind if kind == METransformNeedInput.0 => self.input_requests += 1,
                kind if kind == METransformHaveOutput.0 => {
                    if let Some(data) = self.read_output(fallback_ts)? {
                        out.push(data);
                    }
                }
                kind if kind == METransformDrainComplete.0 => self.drained = true,
                _ => {}
            }
        }
    }

    fn read_available(&mut self, out: &mut Vec<AudioData>, fallback_ts: i64) -> Result<()> {
        while let Some(data) = self.read_output(fallback_ts)? {
            out.push(data);
        }
        Ok(())
    }

    fn read_output(&mut self, fallback_ts: i64) -> Result<Option<AudioData>> {
        for _ in 0..16 {
            unsafe {
                let info = self.transform.GetOutputStreamInfo(self.output)?;
                let provides_samples = info.dwFlags
                    & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32
                    != 0;
                let sample = if provides_samples {
                    None
                } else {
                    let sample = MFCreateSample()?;
                    let size = info.cbSize.max(65_536);
                    let buffer =
                        MFCreateAlignedMemoryBuffer(size, info.cbAlignment.saturating_sub(1))?;
                    sample.AddBuffer(&buffer)?;
                    Some(sample)
                };
                let mut output = MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: self.output,
                    pSample: ManuallyDrop::new(sample),
                    ..Default::default()
                };
                let mut status = 0;
                let result =
                    self.transform
                        .ProcessOutput(0, std::slice::from_mut(&mut output), &mut status);
                let sample = ManuallyDrop::take(&mut output.pSample);
                drop(ManuallyDrop::take(&mut output.pEvents));
                match result {
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        self.negotiate_output()?;
                        continue;
                    }
                    Err(e) => return Err(e),
                    Ok(()) => {
                        if output.dwStatus & MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE.0 as u32
                            == MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE.0 as u32
                        {
                            return Ok(None);
                        }
                        return sample
                            .map(|sample| self.copy_audio(&sample, fallback_ts))
                            .transpose()
                            .map(|opt| opt.flatten());
                    }
                }
            }
        }
        Err(failure(
            "audio MFT repeatedly changed output format without producing samples",
        ))
    }

    fn copy_audio(&self, sample: &IMFSample, fallback_ts: i64) -> Result<Option<AudioData>> {
        unsafe {
            let buffer = sample.ConvertToContiguousBuffer()?;
            let mut pointer = ptr::null_mut();
            let mut length = 0;
            buffer.Lock(&mut pointer, None, Some(&mut length))?;
            let bytes = if length == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(pointer, length as usize).to_vec()
            };
            buffer.Unlock()?;
            if bytes.is_empty() {
                return Ok(None);
            }
            let pcm_codec = match self.output_format {
                OutputSampleFormat::Float32 => PcmCodec::F32,
                OutputSampleFormat::Pcm16 => PcmCodec::S16,
                OutputSampleFormat::Pcm24 => PcmCodec::S24,
                OutputSampleFormat::Pcm32 => PcmCodec::S32,
            };
            let samples = decode_pcm_to_f32(pcm_codec, self.output_channels, &bytes)
                .map_err(|e| failure(&e.to_string()))?;
            if samples.is_empty() {
                return Ok(None);
            }
            let timestamp = sample
                .GetSampleTime()
                .map(|t| t / 10)
                .unwrap_or(fallback_ts);
            Ok(Some(AudioData {
                timestamp,
                sample_rate: self.output_rate,
                number_of_channels: self.output_channels,
                samples: Arc::from(samples),
            }))
        }
    }
}

unsafe fn build_input_media_type(spec: &InputSpec, include_user_data: bool) -> Result<IMFMediaType> {
    unsafe {
        let media_type = MFCreateMediaType()?;
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        media_type.SetGUID(&MF_MT_SUBTYPE, &spec.subtype)?;
        media_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, spec.sample_rate)?;
        media_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(spec.channels))?;
        if let Some(bits) = spec.bits_per_sample {
            media_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, bits)?;
        }
        if let Some(align) = spec.block_align {
            media_type.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, align)?;
        }
        if let Some(avg) = spec.avg_bytes_per_sec {
            media_type.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg)?;
        }
        if let Some(payload_type) = spec.aac_payload_type {
            media_type.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, payload_type)?;
        }
        if include_user_data && let Some(data) = &spec.user_data {
            media_type.SetBlob(&MF_MT_USER_DATA, data)?;
        }
        Ok(media_type)
    }
}

fn failure(message: &str) -> Error {
    Error::new(windows::Win32::Foundation::E_FAIL, message)
}

enum Backend {
    Pcm {
        pcm: PcmCodec,
        sample_rate: u32,
        channels: u16,
    },
    Mft {
        mft: AudioMft,
        _runtime: Runtime,
    },
}

pub(in crate::platform) struct WindowsAudioDecoder {
    backend: Backend,
}

impl WindowsAudioDecoder {
    pub fn new(config: &AudioDecoderConfig) -> std::result::Result<Self, CodecError> {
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
                let (sample_rate, channels, payload_type, user_data) = if let Some(info) = info {
                    let desc = config.description.as_deref().unwrap_or(&[]);
                    // Microsoft AAC Audio Decoder MFT expects a 12-byte HEAACWAVEINFO
                    // prefix followed by raw AudioSpecificConfig bytes in MF_MT_USER_DATA.
                    let mut blob = Vec::with_capacity(12 + desc.len());
                    blob.extend_from_slice(&0u16.to_le_bytes()); // wPayloadType = 0 (raw)
                    blob.extend_from_slice(&0xFEu16.to_le_bytes()); // wAudioProfileLevelIndication
                    blob.extend_from_slice(&0u16.to_le_bytes()); // wStructType
                    blob.extend_from_slice(&0u16.to_le_bytes()); // wReserved1
                    blob.extend_from_slice(&0u32.to_le_bytes()); // dwReserved2
                    blob.extend_from_slice(desc);
                    let ch = if info.channels == 0 {
                        config.number_of_channels
                    } else {
                        info.channels
                    };
                    (info.sample_rate, ch, 0u32, Some(blob))
                } else {
                    (config.sample_rate, config.number_of_channels, 1u32, None)
                };
                let runtime = Runtime::new()
                    .map_err(|e| CodecError::Operation(format!("Media Foundation startup failed: {e}")))?;
                let spec = InputSpec {
                    subtype: MFAudioFormat_AAC,
                    sample_rate,
                    channels,
                    bits_per_sample: Some(16),
                    block_align: None,
                    avg_bytes_per_sec: None,
                    aac_payload_type: Some(payload_type),
                    user_data,
                };
                let mft = AudioMft::open(&spec)?;
                Ok(Self {
                    backend: Backend::Mft {
                        mft,
                        _runtime: runtime,
                    },
                })
            }
            Codec::Mp3 => {
                let runtime = Runtime::new()
                    .map_err(|e| CodecError::Operation(format!("Media Foundation startup failed: {e}")))?;
                let spec = InputSpec {
                    subtype: MFAudioFormat_MP3,
                    sample_rate: config.sample_rate,
                    channels: config.number_of_channels,
                    bits_per_sample: None,
                    block_align: None,
                    avg_bytes_per_sec: None,
                    aac_payload_type: None,
                    user_data: None,
                };
                let mft = AudioMft::open(&spec)?;
                Ok(Self {
                    backend: Backend::Mft {
                        mft,
                        _runtime: runtime,
                    },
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
                let runtime = Runtime::new()
                    .map_err(|e| CodecError::Operation(format!("Media Foundation startup failed: {e}")))?;
                let spec = InputSpec {
                    subtype: MFAudioFormat_FLAC,
                    sample_rate: si.sample_rate,
                    channels: si.channels,
                    bits_per_sample: Some(u32::from(si.bits_per_sample)),
                    block_align: None,
                    avg_bytes_per_sec: None,
                    aac_payload_type: None,
                    user_data: Some(desc.to_vec()),
                };
                let mft = AudioMft::open(&spec)?;
                Ok(Self {
                    backend: Backend::Mft {
                        mft,
                        _runtime: runtime,
                    },
                })
            }
            Codec::Ulaw | Codec::Alaw => {
                if config.description.as_deref().is_some_and(|d| !d.is_empty()) {
                    return Err(CodecError::Configuration(
                        "u-law/A-law description must be omitted".into(),
                    ));
                }
                let subtype = if config.codec == Codec::Ulaw {
                    MFAUDIO_FORMAT_MULAW
                } else {
                    MFAUDIO_FORMAT_ALAW
                };
                let runtime = Runtime::new()
                    .map_err(|e| CodecError::Operation(format!("Media Foundation startup failed: {e}")))?;
                let ch = u32::from(config.number_of_channels);
                let spec = InputSpec {
                    subtype,
                    sample_rate: config.sample_rate,
                    channels: config.number_of_channels,
                    bits_per_sample: Some(8),
                    block_align: Some(ch),
                    avg_bytes_per_sec: Some(config.sample_rate.saturating_mul(ch)),
                    aac_payload_type: None,
                    user_data: None,
                };
                let mft = AudioMft::open(&spec)?;
                Ok(Self {
                    backend: Backend::Mft {
                        mft,
                        _runtime: runtime,
                    },
                })
            }
            other => Err(CodecError::Unsupported(format!(
                "Media Foundation does not support audio codec {other}"
            ))),
        }
    }

    pub fn decode(
        &mut self,
        chunk: EncodedChunk,
        cancelled: &AtomicBool,
    ) -> std::result::Result<Vec<AudioData>, CodecError> {
        if cancelled.load(Ordering::Relaxed) {
            return Err(CodecError::Operation("decode cancelled".into()));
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
            Backend::Mft { mft, .. } => mft
                .submit(
                    &chunk.data,
                    chunk.timestamp,
                    chunk.duration.unwrap_or(0),
                    cancelled,
                )
                .map_err(|e| CodecError::Operation(format!("Media Foundation audio decode failed: {e}"))),
        }
    }

    pub fn flush(&mut self, cancelled: &AtomicBool) -> std::result::Result<Vec<AudioData>, CodecError> {
        match &mut self.backend {
            Backend::Pcm { .. } => Ok(Vec::new()),
            Backend::Mft { mft, .. } => mft
                .finish(cancelled)
                .map_err(|e| CodecError::Operation(format!("Media Foundation audio flush failed: {e}"))),
        }
    }
}
