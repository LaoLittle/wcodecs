//! Native Apple AudioToolbox (`AudioConverter`) audio decoder.
//!
//! Supports AAC (LC, HE-AAC v1/v2, xHE-AAC, MPEG-2 LC in raw `aac` and `adts`
//! framing), MP3, FLAC, u-law, A-law, and Linear PCM (`pcm-u8/s16/s24/s32/f32`).
//! Output is always interleaved `f32` PCM.
use crate::{
    AacCodec, AacProfile, AudioData, AudioDecoderConfig, Codec, CodecError, EncodedChunk,
};
use crate::platform::audio_extradata::{
    parse_aac_config, parse_adts_header, parse_flac_description, parse_mp3_frame_header,
    synthesize_asc_from_adts,
};
use std::{ffi::c_void, ptr, sync::atomic::AtomicBool};

type OSStatus = i32;
type AudioConverterRef = *mut c_void;

const K_AUDIO_FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
const K_AUDIO_FORMAT_MPEG4_AAC: u32 = u32::from_be_bytes(*b"aac ");
const K_AUDIO_FORMAT_MPEG4_AAC_HE: u32 = u32::from_be_bytes(*b"aach");
const K_AUDIO_FORMAT_MPEG4_AAC_HE_V2: u32 = u32::from_be_bytes(*b"aacp");
const K_AUDIO_FORMAT_USAC: u32 = u32::from_be_bytes(*b"usac");
const K_AUDIO_FORMAT_MPEG_LAYER3: u32 = u32::from_be_bytes(*b".mp3");
const K_AUDIO_FORMAT_FLAC: u32 = u32::from_be_bytes(*b"flac");
const K_AUDIO_FORMAT_ULAW: u32 = u32::from_be_bytes(*b"ulaw");
const K_AUDIO_FORMAT_ALAW: u32 = u32::from_be_bytes(*b"alaw");

const K_AUDIO_FORMAT_FLAG_IS_FLOAT: u32 = 1 << 0;
const K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER: u32 = 1 << 2;
const K_AUDIO_FORMAT_FLAG_IS_PACKED: u32 = 1 << 3;

const K_AUDIO_CONVERTER_DECOMPRESSION_MAGIC_COOKIE: u32 = u32::from_be_bytes(*b"dmgc");
const K_AUDIO_CONVERTER_CURRENT_OUTPUT_STREAM_DESCRIPTION: u32 = u32::from_be_bytes(*b"acod");

/// Private sentinel status returned from our input callback when the single
/// submitted packet has already been consumed.
const NO_MORE_INPUT_DATA: OSStatus = 0x6E6D_6474; // 'nmdt'

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct AudioStreamBasicDescription {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct AudioStreamPacketDescription {
    start_offset: i64,
    variable_frames_in_packet: u32,
    data_byte_size: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct AudioBuffer {
    number_channels: u32,
    data_byte_size: u32,
    data: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct AudioBufferList {
    number_buffers: u32,
    buffers: [AudioBuffer; 1],
}

type AudioConverterComplexInputDataProc = unsafe extern "C" fn(
    in_audio_converter: AudioConverterRef,
    io_number_data_packets: *mut u32,
    io_data: *mut AudioBufferList,
    out_data_packet_description: *mut *mut AudioStreamPacketDescription,
    in_user_data: *mut c_void,
) -> OSStatus;

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioConverterNew(
        in_source_format: *const AudioStreamBasicDescription,
        in_destination_format: *const AudioStreamBasicDescription,
        out_audio_converter: *mut AudioConverterRef,
    ) -> OSStatus;
    fn AudioConverterDispose(in_audio_converter: AudioConverterRef) -> OSStatus;
    fn AudioConverterSetProperty(
        in_audio_converter: AudioConverterRef,
        in_property_id: u32,
        in_property_data_size: u32,
        in_property_data: *const c_void,
    ) -> OSStatus;
    fn AudioConverterGetProperty(
        in_audio_converter: AudioConverterRef,
        in_property_id: u32,
        io_property_data_size: *mut u32,
        out_property_data: *mut c_void,
    ) -> OSStatus;
    fn AudioConverterFillComplexBuffer(
        in_audio_converter: AudioConverterRef,
        in_input_data_proc: AudioConverterComplexInputDataProc,
        in_input_data_proc_user_data: *mut c_void,
        io_output_data_packet_size: *mut u32,
        out_output_data: *mut AudioBufferList,
        out_packet_description: *mut AudioStreamPacketDescription,
    ) -> OSStatus;
    fn AudioConverterReset(in_audio_converter: AudioConverterRef) -> OSStatus;
}

struct Converter {
    raw: AudioConverterRef,
    sample_rate: u32,
    channels: u16,
    /// Fixed input bytes per packet for CBR PCM/G.711, or `0` for VBR packets.
    input_bytes_per_packet: u32,
    /// Suggested output frames per call to `AudioConverterFillComplexBuffer`.
    output_chunk_frames: u32,
}

// SAFETY: `Converter` is owned exclusively by the dedicated codec worker thread.
unsafe impl Send for Converter {}

impl Drop for Converter {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { AudioConverterDispose(self.raw) };
        }
    }
}

struct InputState<'a> {
    bytes: &'a [u8],
    consumed: bool,
    bytes_per_packet: u32,
    packet_desc: AudioStreamPacketDescription,
}

unsafe extern "C" fn feed_input(
    _converter: AudioConverterRef,
    io_number_data_packets: *mut u32,
    io_data: *mut AudioBufferList,
    out_packet_desc: *mut *mut AudioStreamPacketDescription,
    user_data: *mut c_void,
) -> OSStatus {
    let state = unsafe { &mut *user_data.cast::<InputState<'_>>() };
    if state.consumed || state.bytes.is_empty() {
        unsafe {
            *io_number_data_packets = 0;
            (*io_data).buffers[0].data = ptr::null_mut();
            (*io_data).buffers[0].data_byte_size = 0;
        }
        return NO_MORE_INPUT_DATA;
    }
    state.consumed = true;
    unsafe {
        if state.bytes_per_packet > 0 {
            let available = (state.bytes.len() as u32) / state.bytes_per_packet;
            let requested = (*io_number_data_packets).min(available);
            let byte_len = requested * state.bytes_per_packet;
            *io_number_data_packets = requested;
            (*io_data).number_buffers = 1;
            (*io_data).buffers[0].data = state.bytes.as_ptr() as *mut c_void;
            (*io_data).buffers[0].data_byte_size = byte_len;
        } else {
            *io_number_data_packets = 1;
            (*io_data).number_buffers = 1;
            (*io_data).buffers[0].data = state.bytes.as_ptr() as *mut c_void;
            (*io_data).buffers[0].data_byte_size = state.bytes.len() as u32;
            if !out_packet_desc.is_null() {
                state.packet_desc = AudioStreamPacketDescription {
                    start_offset: 0,
                    variable_frames_in_packet: 0,
                    data_byte_size: state.bytes.len() as u32,
                };
                *out_packet_desc = &mut state.packet_desc;
            }
        }
    }
    0
}

impl Converter {
    fn open(
        input: AudioStreamBasicDescription,
        cookie: Option<&[u8]>,
        output_chunk_frames: u32,
    ) -> Result<Self, CodecError> {
        let out_sr = input.sample_rate.max(1.0);
        let out_ch = input.channels_per_frame.max(1);
        let output = AudioStreamBasicDescription {
            sample_rate: out_sr,
            format_id: K_AUDIO_FORMAT_LINEAR_PCM,
            format_flags: K_AUDIO_FORMAT_FLAG_IS_FLOAT | K_AUDIO_FORMAT_FLAG_IS_PACKED,
            bytes_per_packet: 4 * out_ch,
            frames_per_packet: 1,
            bytes_per_frame: 4 * out_ch,
            channels_per_frame: out_ch,
            bits_per_channel: 32,
            reserved: 0,
        };
        let mut raw: AudioConverterRef = ptr::null_mut();
        let status = unsafe { AudioConverterNew(&input, &output, &mut raw) };
        if status != 0 || raw.is_null() {
            return Err(CodecError::Unsupported(format!(
                "AudioToolbox AudioConverterNew failed (OSStatus {status})"
            )));
        }
        if let Some(cookie) = cookie.filter(|c| !c.is_empty()) {
            let status = unsafe {
                AudioConverterSetProperty(
                    raw,
                    K_AUDIO_CONVERTER_DECOMPRESSION_MAGIC_COOKIE,
                    cookie.len() as u32,
                    cookie.as_ptr().cast(),
                )
            };
            if status != 0 {
                unsafe { AudioConverterDispose(raw) };
                return Err(CodecError::Configuration(format!(
                    "AudioToolbox magic cookie rejected (OSStatus {status})"
                )));
            }
        }
        // Query actual negotiated output ASBD (HE-AAC SBR doubles sample rate, PS doubles channels).
        let mut actual_out = output;
        let mut size = std::mem::size_of::<AudioStreamBasicDescription>() as u32;
        let _ = unsafe {
            AudioConverterGetProperty(
                raw,
                K_AUDIO_CONVERTER_CURRENT_OUTPUT_STREAM_DESCRIPTION,
                &mut size,
                (&mut actual_out as *mut AudioStreamBasicDescription).cast(),
            )
        };
        Ok(Self {
            raw,
            sample_rate: actual_out.sample_rate.round().max(1.0) as u32,
            channels: actual_out.channels_per_frame.clamp(1, u32::from(u16::MAX)) as u16,
            input_bytes_per_packet: input.bytes_per_packet,
            output_chunk_frames: output_chunk_frames.max(256),
        })
    }

    fn decode_packet(&mut self, bytes: &[u8]) -> Result<Vec<f32>, CodecError> {
        if self.input_bytes_per_packet > 0 && !bytes.len().is_multiple_of(self.input_bytes_per_packet as usize) {
            return Err(CodecError::Operation(
                "audio chunk length is not a multiple of frame byte size".into(),
            ));
        }
        let mut state = InputState {
            bytes,
            consumed: false,
            bytes_per_packet: self.input_bytes_per_packet,
            packet_desc: AudioStreamPacketDescription::default(),
        };
        let ch = usize::from(self.channels);
        let mut all_samples = Vec::new();
        let target_frames = if self.input_bytes_per_packet > 0 {
            (bytes.len() as u32 / self.input_bytes_per_packet).max(1)
        } else {
            self.output_chunk_frames
        };
        let mut scratch = vec![0.0f32; target_frames as usize * ch];
        loop {
            let mut out_packets = target_frames;
            let mut buffer_list = AudioBufferList {
                number_buffers: 1,
                buffers: [AudioBuffer {
                    number_channels: u32::from(self.channels),
                    data_byte_size: (scratch.len() * 4) as u32,
                    data: scratch.as_mut_ptr().cast(),
                }],
            };
            let status = unsafe {
                AudioConverterFillComplexBuffer(
                    self.raw,
                    feed_input,
                    (&mut state as *mut InputState<'_>).cast(),
                    &mut out_packets,
                    &mut buffer_list,
                    ptr::null_mut(),
                )
            };
            let produced = out_packets as usize * ch;
            if produced > 0 {
                all_samples.extend_from_slice(&scratch[..produced.min(scratch.len())]);
            }
            if status == NO_MORE_INPUT_DATA {
                break;
            }
            if status != 0 {
                return Err(CodecError::Operation(format!(
                    "AudioToolbox decode failed (OSStatus {status})"
                )));
            }
            if state.consumed && (produced == 0 || self.input_bytes_per_packet > 0) {
                break;
            }
        }
        Ok(all_samples)
    }

    fn reset(&mut self) {
        unsafe { AudioConverterReset(self.raw) };
    }
}

/// Build an ISO/IEC 14496-1 ES_Descriptor wrapping raw `AudioSpecificConfig`
/// for `kAudioConverterDecompressionMagicCookie` on Apple AudioToolbox.
fn wrap_esds(asc: &[u8]) -> Vec<u8> {
    let dec_spec_len = asc.len();
    let dec_cfg_len = 13 + 2 + dec_spec_len;
    let es_desc_len = 3 + 2 + dec_cfg_len + 3;
    let mut out = Vec::with_capacity(2 + es_desc_len);
    // ES_DescrTag (0x03)
    out.push(0x03);
    out.push(es_desc_len as u8);
    out.extend_from_slice(&[0x00, 0x00, 0x00]); // ES_ID = 0, flags = 0
    // DecoderConfigDescrTag (0x04)
    out.push(0x04);
    out.push(dec_cfg_len as u8);
    out.push(0x40); // objectTypeIndication = MPEG-4 Audio
    out.push(0x15); // streamType = audio (5 << 2 | 1)
    out.extend_from_slice(&[0x00, 0x00, 0x00]); // bufferSizeDB
    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // maxBitrate
    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // avgBitrate
    // DecSpecificInfoTag (0x05)
    out.push(0x05);
    out.push(dec_spec_len as u8);
    out.extend_from_slice(asc);
    // SLConfigDescrTag (0x06)
    out.extend_from_slice(&[0x06, 0x01, 0x02]);
    out
}

fn aac_format_id(profile: AacProfile) -> u32 {
    match profile {
        AacProfile::Lc | AacProfile::Mpeg2Lc => K_AUDIO_FORMAT_MPEG4_AAC,
        AacProfile::HeV1 => K_AUDIO_FORMAT_MPEG4_AAC_HE,
        AacProfile::HeV2 => K_AUDIO_FORMAT_MPEG4_AAC_HE_V2,
        AacProfile::Xhe => K_AUDIO_FORMAT_USAC,
    }
}

fn open_aac_converter(
    aac: AacCodec,
    sample_rate: u32,
    channels: u16,
    asc: &[u8],
) -> Result<Converter, CodecError> {
    let input = AudioStreamBasicDescription {
        sample_rate: f64::from(sample_rate),
        format_id: aac_format_id(aac.profile),
        format_flags: 0,
        bytes_per_packet: 0,
        frames_per_packet: match aac.profile {
            AacProfile::HeV1 | AacProfile::HeV2 => 2048,
            _ => 1024,
        },
        bytes_per_frame: 0,
        channels_per_frame: u32::from(channels.max(1)),
        bits_per_channel: 0,
        reserved: 0,
    };
    let esds = wrap_esds(asc);
    // Try ESDS cookie first (required by Apple AudioToolbox for AAC-LC/HE-AAC);
    // fall back to raw AudioSpecificConfig if the format expects raw cookie.
    Converter::open(input, Some(&esds), 4096).or_else(|_| Converter::open(input, Some(asc), 4096))
}

enum Mode {
    Ready(Converter),
    /// AAC ADTS (`description` absent): wait for first frame to parse ADTS header.
    DeferredAdts { aac: AacCodec, converter: Option<Converter> },
    /// MP3 (`sampleRate`/`numberOfChannels` ignored per spec): wait for first frame header.
    DeferredMp3 { converter: Option<Converter> },
}

pub(in crate::platform) struct AudioToolboxDecoder {
    mode: Mode,
}

impl AudioToolboxDecoder {
    pub fn new(config: &AudioDecoderConfig) -> Result<Self, CodecError> {
        match &config.codec {
            Codec::Aac(aac) => {
                let info = parse_aac_config(*aac, config)?;
                if let Some(info) = info {
                    let channels = if info.channels == 0 {
                        config.number_of_channels
                    } else {
                        info.channels
                    };
                    let desc = config.description.as_deref().unwrap_or(&[]);
                    let converter = open_aac_converter(*aac, info.sample_rate, channels, desc)?;
                    Ok(Self {
                        mode: Mode::Ready(converter),
                    })
                } else {
                    // Probe that Apple AudioToolbox supports the AAC format before claiming support.
                    let probe_asc = [0x11, 0x90]; // 48 kHz stereo AAC-LC
                    let _ = open_aac_converter(*aac, 48_000, 2, &probe_asc)?;
                    Ok(Self {
                        mode: Mode::DeferredAdts {
                            aac: *aac,
                            converter: None,
                        },
                    })
                }
            }
            Codec::Mp3 => {
                // Probe MP3 converter creation so `is_config_supported` is accurate.
                let probe = AudioStreamBasicDescription {
                    sample_rate: f64::from(config.sample_rate),
                    format_id: K_AUDIO_FORMAT_MPEG_LAYER3,
                    format_flags: 0,
                    bytes_per_packet: 0,
                    frames_per_packet: 1152,
                    bytes_per_frame: 0,
                    channels_per_frame: u32::from(config.number_of_channels),
                    bits_per_channel: 0,
                    reserved: 0,
                };
                let _ = Converter::open(probe, None, 2304)?;
                Ok(Self {
                    mode: Mode::DeferredMp3 { converter: None },
                })
            }
            Codec::Flac => {
                let desc = config
                    .description
                    .as_deref()
                    .filter(|d| !d.is_empty())
                    .ok_or_else(|| {
                        CodecError::Configuration("FLAC requires fLaC + STREAMINFO description".into())
                    })?;
                let si = parse_flac_description(desc)?;
                // AudioToolbox `kAudioFormatFLAC` expects the ISO BMFF `dfLa`
                // atom (`[size: u32be, "dfLa", version/flags: 4B, metadata_blocks...]`),
                // or in some versions the raw `dfLa` payload / `fLaC` streaminfo.
                let blocks = &desc[4..];
                let mut dfla_box = Vec::with_capacity(12 + blocks.len());
                dfla_box.extend_from_slice(&((12 + blocks.len()) as u32).to_be_bytes());
                dfla_box.extend_from_slice(b"dfLa");
                dfla_box.extend_from_slice(&[0, 0, 0, 0]);
                dfla_box.extend_from_slice(blocks);
                let input = AudioStreamBasicDescription {
                    sample_rate: f64::from(si.sample_rate),
                    format_id: K_AUDIO_FORMAT_FLAC,
                    format_flags: match si.bits_per_sample {
                        16 => 1,
                        20 => 2,
                        24 => 3,
                        32 => 4,
                        _ => 0,
                    },
                    bytes_per_packet: 0,
                    frames_per_packet: if si.min_block_size == si.max_block_size {
                        u32::from(si.max_block_size)
                    } else {
                        0
                    },
                    bytes_per_frame: 0,
                    channels_per_frame: u32::from(si.channels),
                    bits_per_channel: 0,
                    reserved: 0,
                };
                let max_frames = u32::from(si.max_block_size).max(4096);
                let converter = Converter::open(input, Some(&dfla_box), max_frames)
                    .or_else(|_| Converter::open(input, Some(&dfla_box[8..]), max_frames))
                    .or_else(|_| Converter::open(input, Some(desc), max_frames))
                    .or_else(|_| Converter::open(input, None, max_frames))?;
                Ok(Self {
                    mode: Mode::Ready(converter),
                })
            }
            Codec::Ulaw | Codec::Alaw => {
                if config.description.as_deref().is_some_and(|d| !d.is_empty()) {
                    return Err(CodecError::Configuration(
                        "u-law/A-law description must be omitted".into(),
                    ));
                }
                let ch = u32::from(config.number_of_channels);
                let input = AudioStreamBasicDescription {
                    sample_rate: f64::from(config.sample_rate),
                    format_id: if config.codec == Codec::Ulaw {
                        K_AUDIO_FORMAT_ULAW
                    } else {
                        K_AUDIO_FORMAT_ALAW
                    },
                    format_flags: 0,
                    bytes_per_packet: ch,
                    frames_per_packet: 1,
                    bytes_per_frame: ch,
                    channels_per_frame: ch,
                    bits_per_channel: 8,
                    reserved: 0,
                };
                let converter = Converter::open(input, None, 4096)?;
                Ok(Self {
                    mode: Mode::Ready(converter),
                })
            }
            Codec::Pcm(pcm) => {
                if config.description.as_deref().is_some_and(|d| !d.is_empty()) {
                    return Err(CodecError::Configuration(
                        "linear PCM description must be omitted".into(),
                    ));
                }
                let ch = u32::from(config.number_of_channels);
                let bps = pcm.bytes_per_sample() as u32;
                let mut flags = K_AUDIO_FORMAT_FLAG_IS_PACKED;
                if pcm.is_float() {
                    flags |= K_AUDIO_FORMAT_FLAG_IS_FLOAT;
                } else if pcm.is_signed() {
                    flags |= K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER;
                }
                let input = AudioStreamBasicDescription {
                    sample_rate: f64::from(config.sample_rate),
                    format_id: K_AUDIO_FORMAT_LINEAR_PCM,
                    format_flags: flags,
                    bytes_per_packet: bps * ch,
                    frames_per_packet: 1,
                    bytes_per_frame: bps * ch,
                    channels_per_frame: ch,
                    bits_per_channel: pcm.bits_per_sample(),
                    reserved: 0,
                };
                let converter = Converter::open(input, None, 4096)?;
                Ok(Self {
                    mode: Mode::Ready(converter),
                })
            }
            other => Err(CodecError::Unsupported(format!(
                "AudioToolbox does not support {other}"
            ))),
        }
    }

    pub fn decode(
        &mut self,
        chunk: EncodedChunk,
        _: &AtomicBool,
    ) -> Result<Vec<AudioData>, CodecError> {
        let (converter, payload): (&mut Converter, &[u8]) = match &mut self.mode {
            Mode::Ready(converter) => (converter, chunk.data.as_ref()),
            Mode::DeferredAdts { aac, converter } => {
                let (info, header_len) = parse_adts_header(&chunk.data)?;
                let payload = &chunk.data[header_len..];
                if payload.is_empty() {
                    return Err(CodecError::Operation("empty ADTS payload".into()));
                }
                if converter.is_none() {
                    let asc = synthesize_asc_from_adts(&chunk.data)?;
                    *converter = Some(open_aac_converter(*aac, info.sample_rate, info.channels, &asc)?);
                }
                (converter.as_mut().expect("ADTS converter initialized"), payload)
            }
            Mode::DeferredMp3 { converter } => {
                if converter.is_none() {
                    let info = parse_mp3_frame_header(&chunk.data)?;
                    let input = AudioStreamBasicDescription {
                        sample_rate: f64::from(info.sample_rate),
                        format_id: K_AUDIO_FORMAT_MPEG_LAYER3,
                        format_flags: 0,
                        bytes_per_packet: 0,
                        frames_per_packet: if info.sample_rate >= 32_000 { 1152 } else { 576 },
                        bytes_per_frame: 0,
                        channels_per_frame: u32::from(info.channels),
                        bits_per_channel: 0,
                        reserved: 0,
                    };
                    *converter = Some(Converter::open(input, None, 2304)?);
                }
                (
                    converter.as_mut().expect("MP3 converter initialized"),
                    chunk.data.as_ref(),
                )
            }
        };
        let samples = converter.decode_packet(payload)?;
        if samples.is_empty() {
            return Ok(Vec::new());
        }
        Ok(vec![AudioData {
            timestamp: chunk.timestamp,
            sample_rate: converter.sample_rate,
            number_of_channels: converter.channels,
            samples: samples.into(),
        }])
    }

    pub fn flush(&mut self, _: &AtomicBool) -> Result<Vec<AudioData>, CodecError> {
        match &mut self.mode {
            Mode::Ready(c) => c.reset(),
            Mode::DeferredAdts { converter: Some(c), .. }
            | Mode::DeferredMp3 { converter: Some(c) } => c.reset(),
            _ => {}
        }
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ChunkType;
    use std::sync::Arc;

    #[test]
    fn audio_toolbox_decodes_pcm_ulaw_alaw_and_supports_aac_mp3_flac() {
        let cancel = AtomicBool::new(false);

        // Linear PCM s16 stereo -> f32
        let cfg = AudioDecoderConfig::new("pcm-s16", 48_000, 2).unwrap();
        let mut dec = AudioToolboxDecoder::new(&cfg).expect("pcm-s16");
        let mut raw = Vec::new();
        for s in [0i16, 16384, -16384, 32767] {
            raw.extend_from_slice(&s.to_le_bytes());
        }
        let out = dec
            .decode(
                EncodedChunk {
                    kind: ChunkType::Key,
                    timestamp: 1234,
                    duration: None,
                    data: Arc::from(raw),
                },
                &cancel,
            )
            .expect("decode pcm-s16");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].timestamp, 1234);
        assert_eq!(out[0].sample_rate, 48_000);
        assert_eq!(out[0].number_of_channels, 2);
        assert_eq!(out[0].samples.len(), 4);
        assert!((out[0].samples[1] - 0.5).abs() < 0.001);
        assert!((out[0].samples[2] + 0.5).abs() < 0.001);

        // Linear PCM u8, s24, s32, f32
        for codec in ["pcm-u8", "pcm-s24", "pcm-s32", "pcm-f32"] {
            let cfg = AudioDecoderConfig::new(codec, 44_100, 1).unwrap();
            AudioToolboxDecoder::new(&cfg).unwrap_or_else(|e| panic!("{codec}: {e}"));
        }

        // u-law & A-law decode silence byte (0xFF in u-law, 0xD5 in A-law)
        for (codec, byte) in [("ulaw", 0xFFu8), ("alaw", 0xD5u8)] {
            let cfg = AudioDecoderConfig::new(codec, 8_000, 1).unwrap();
            let mut dec = AudioToolboxDecoder::new(&cfg).unwrap_or_else(|e| panic!("{codec}: {e}"));
            let out = dec
                .decode(
                    EncodedChunk {
                        kind: ChunkType::Key,
                        timestamp: 0,
                        duration: None,
                        data: Arc::from(vec![byte; 8]),
                    },
                    &cancel,
                )
                .expect("decode g711");
            assert_eq!(out.len(), 1);
            assert_eq!(out[0].samples.len(), 8);
            assert!(out[0].samples.iter().all(|s| s.abs() < 0.01));
        }

        // AAC-LC (with AudioSpecificConfig & ADTS) and MP3 probe support
        let mut aac_raw = AudioDecoderConfig::new("mp4a.40.2", 48_000, 2).unwrap();
        aac_raw.description = Some(Arc::from([0x11u8, 0x90]));
        AudioToolboxDecoder::new(&aac_raw).expect("AAC-LC raw");

        let aac_adts = AudioDecoderConfig::new("mp4a.40.2", 48_000, 2).unwrap();
        AudioToolboxDecoder::new(&aac_adts).expect("AAC-LC ADTS");

        let mp3 = AudioDecoderConfig::new("mp3", 44_100, 2).unwrap();
        AudioToolboxDecoder::new(&mp3).expect("MP3");

        // FLAC probe with valid 42-byte fLaC + STREAMINFO
        let mut flac_desc = vec![0u8; 42];
        flac_desc[0..4].copy_from_slice(b"fLaC");
        flac_desc[4] = 0x80;
        flac_desc[7] = 34;
        flac_desc[8..10].copy_from_slice(&4096u16.to_be_bytes());
        flac_desc[10..12].copy_from_slice(&4096u16.to_be_bytes());
        let packed: u32 = (44_100 << 12) | (1 << 9) | (15 << 4);
        flac_desc[18..22].copy_from_slice(&packed.to_be_bytes());
        let mut flac = AudioDecoderConfig::new("flac", 44_100, 2).unwrap();
        flac.description = Some(flac_desc.into());
        AudioToolboxDecoder::new(&flac).expect("FLAC");
    }
}
