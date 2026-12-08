//! Shared parsers for WebCodecs audio registration `description` payloads,
//! framing headers, and priming-sample trimming across native backends.
#![allow(
    dead_code,
    reason = "different native audio backends consume different extradata helpers"
)]
use crate::{AacCodec, AudioDecoderConfig, CodecError, PcmCodec};

const AAC_SAMPLE_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct AacInfo {
    pub object_type: u8,
    pub sample_rate: u32,
    pub channels: u16,
    /// Raw `AudioSpecificConfig` bytes are present (raw AAC frames); otherwise ADTS frames.
    pub raw_aac: bool,
}

/// Validate AAC `AudioDecoderConfig` against `aac_codec_registration`.
/// When `description` is present, parses `AudioSpecificConfig` (ISO/IEC 14496-3).
/// When `description` is absent, validates that the profile permits ADTS.
pub(super) fn parse_aac_config(
    aac: AacCodec,
    config: &AudioDecoderConfig,
) -> Result<Option<AacInfo>, CodecError> {
    let Some(desc) = config.description.as_deref().filter(|d| !d.is_empty()) else {
        if aac.requires_description() {
            return Err(CodecError::Configuration(
                "xHE-AAC (mp4a.40.42) requires AudioSpecificConfig description".into(),
            ));
        }
        return Ok(None);
    };
    parse_audio_specific_config(desc).map(Some)
}

/// Parse minimal fields from ISO/IEC 14496-3 `AudioSpecificConfig`.
pub(super) fn parse_audio_specific_config(bytes: &[u8]) -> Result<AacInfo, CodecError> {
    if bytes.len() < 2 {
        return Err(CodecError::Configuration(
            "AudioSpecificConfig must be at least 2 bytes".into(),
        ));
    }
    let mut bits = BitReader::new(bytes);
    let mut object_type = bits.read_bits(5)? as u8;
    if object_type == 31 {
        object_type = 32 + bits.read_bits(6)? as u8;
    }
    let freq_index = bits.read_bits(4)? as usize;
    let sample_rate = if freq_index == 15 {
        bits.read_bits(24)?
    } else {
        *AAC_SAMPLE_RATES
            .get(freq_index)
            .ok_or_else(|| CodecError::Configuration("invalid AAC samplingFrequencyIndex".into()))?
    };
    let channel_cfg = bits.read_bits(4)? as u16;
    let channels = match channel_cfg {
        1..=6 => channel_cfg,
        7 => 8,
        // 0 means program_config_element or implicit (e.g., USAC/xHE-AAC); fall back later.
        0 => 0,
        _ => {
            return Err(CodecError::Configuration(
                "invalid AAC channelConfiguration".into(),
            ));
        }
    };
    if sample_rate == 0 {
        return Err(CodecError::Configuration(
            "AAC sample rate must be nonzero".into(),
        ));
    }
    Ok(AacInfo {
        object_type,
        sample_rate,
        channels,
        raw_aac: true,
    })
}

/// Parse a 7-byte (or 9-byte with CRC) ADTS header from an AAC ADTS chunk.
pub(super) fn parse_adts_header(bytes: &[u8]) -> Result<(AacInfo, usize), CodecError> {
    if bytes.len() < 7 || bytes[0] != 0xFF || (bytes[1] & 0xF6) != 0xF0 {
        return Err(CodecError::Configuration(
            "invalid ADTS syncword or truncated frame".into(),
        ));
    }
    let protection_absent = (bytes[1] & 0x01) != 0;
    let header_len = if protection_absent { 7 } else { 9 };
    if bytes.len() < header_len {
        return Err(CodecError::Configuration("truncated ADTS header".into()));
    }
    let profile_minus_1 = (bytes[2] >> 6) & 0x03;
    let freq_index = ((bytes[2] >> 2) & 0x0F) as usize;
    let sample_rate = *AAC_SAMPLE_RATES
        .get(freq_index)
        .ok_or_else(|| CodecError::Configuration("invalid ADTS sampling frequency index".into()))?;
    let channel_cfg = (((bytes[2] & 0x01) << 2) | ((bytes[3] >> 6) & 0x03)) as u16;
    let channels = match channel_cfg {
        1..=6 => channel_cfg,
        7 => 8,
        _ => {
            return Err(CodecError::Configuration(
                "unsupported ADTS channel configuration".into(),
            ));
        }
    };
    Ok((
        AacInfo {
            object_type: profile_minus_1 + 1,
            sample_rate,
            channels,
            raw_aac: false,
        },
        header_len,
    ))
}

/// Build a minimal 2-byte `AudioSpecificConfig` from an ADTS frame header so
/// raw-AAC decoders can be configured seamlessly when ADTS frames are stripped.
pub(super) fn synthesize_asc_from_adts(adts_header: &[u8]) -> Result<[u8; 2], CodecError> {
    let (info, _) = parse_adts_header(adts_header)?;
    let freq_index = ((adts_header[2] >> 2) & 0x0F) as u16;
    let channel_cfg = ((((adts_header[2] & 0x01) << 2) | ((adts_header[3] >> 6) & 0x03)) as u16) & 0x0F;
    let word = ((u16::from(info.object_type) & 0x1F) << 11) | (freq_index << 7) | (channel_cfg << 3);
    Ok(word.to_be_bytes())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FlacStreamInfo {
    pub min_block_size: u16,
    pub max_block_size: u16,
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u8,
}

/// Validate and parse FLAC `description` (`"fLaC"` + `STREAMINFO` metadata block)
/// per `flac_codec_registration`.
pub(super) fn parse_flac_description(desc: &[u8]) -> Result<FlacStreamInfo, CodecError> {
    // 4-byte "fLaC" + 4-byte block header + 34-byte STREAMINFO = 42 bytes minimum.
    if desc.len() < 42 || &desc[0..4] != b"fLaC" {
        return Err(CodecError::Configuration(
            "FLAC description must begin with 'fLaC' followed by a STREAMINFO block".into(),
        ));
    }
    let block_type = desc[4] & 0x7F;
    let block_len = ((desc[5] as usize) << 16) | ((desc[6] as usize) << 8) | (desc[7] as usize);
    if block_type != 0 || block_len < 34 || desc.len() < 8 + block_len {
        return Err(CodecError::Configuration(
            "invalid FLAC STREAMINFO metadata block".into(),
        ));
    }
    let si = &desc[8..8 + 34];
    let min_block_size = u16::from_be_bytes([si[0], si[1]]);
    let max_block_size = u16::from_be_bytes([si[2], si[3]]);
    let packed = u32::from_be_bytes([si[10], si[11], si[12], si[13]]);
    let sample_rate = packed >> 12;
    let channels = (((packed >> 9) & 0x07) + 1) as u16;
    let bits_per_sample = (((packed >> 4) & 0x1F) + 1) as u8;
    if sample_rate == 0 || min_block_size < 16 || max_block_size < min_block_size {
        return Err(CodecError::Configuration(
            "invalid FLAC STREAMINFO sample rate or block size".into(),
        ));
    }
    Ok(FlacStreamInfo {
        min_block_size,
        max_block_size,
        sample_rate,
        channels,
        bits_per_sample,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct VorbisHeaders<'a> {
    pub identification: &'a [u8],
    pub comments: &'a [u8],
    pub setup: &'a [u8],
    pub channels: u16,
    pub sample_rate: u32,
}

/// Parse Xiph extradata (`vorbis_codec_registration`: `page_segments` (= 2),
/// Xiph-laced lengths for packet 0 & packet 1, then identification, comments,
/// and setup Vorbis header packets).
pub(super) fn parse_vorbis_extradata(desc: &[u8]) -> Result<VorbisHeaders<'_>, CodecError> {
    if desc.is_empty() || desc[0] != 2 {
        return Err(CodecError::Configuration(
            "Vorbis description must be Xiph extradata with 3 header packets (count byte 2)".into(),
        ));
    }
    let mut pos = 1usize;
    let mut read_laced_len = || -> Result<usize, CodecError> {
        let mut total = 0usize;
        loop {
            let b = *desc.get(pos).ok_or_else(|| {
                CodecError::Configuration("truncated Vorbis Xiph segment table".into())
            })?;
            pos += 1;
            total = total
                .checked_add(usize::from(b))
                .ok_or_else(|| CodecError::Configuration("Vorbis header length overflow".into()))?;
            if b < 255 {
                return Ok(total);
            }
        }
    };
    let id_len = read_laced_len()?;
    let comment_len = read_laced_len()?;
    let id_end = pos
        .checked_add(id_len)
        .ok_or_else(|| CodecError::Configuration("Vorbis identification header overflow".into()))?;
    let comment_end = id_end
        .checked_add(comment_len)
        .ok_or_else(|| CodecError::Configuration("Vorbis comment header overflow".into()))?;
    if comment_end >= desc.len() {
        return Err(CodecError::Configuration(
            "truncated Vorbis Xiph header packets".into(),
        ));
    }
    let identification = &desc[pos..id_end];
    let comments = &desc[id_end..comment_end];
    let setup = &desc[comment_end..];
    if identification.len() < 30 || &identification[0..7] != b"\x01vorbis" {
        return Err(CodecError::Configuration(
            "invalid Vorbis identification header".into(),
        ));
    }
    if setup.len() < 7 || &setup[0..7] != b"\x05vorbis" {
        return Err(CodecError::Configuration(
            "invalid Vorbis setup header".into(),
        ));
    }
    let channels = u16::from(identification[11]);
    let sample_rate = u32::from_le_bytes([
        identification[12],
        identification[13],
        identification[14],
        identification[15],
    ]);
    if channels == 0 || sample_rate == 0 {
        return Err(CodecError::Configuration(
            "Vorbis identification header has zero channels or sample rate".into(),
        ));
    }
    Ok(VorbisHeaders {
        identification,
        comments,
        setup,
        channels,
        sample_rate,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OpusHead {
    pub channels: u16,
    pub pre_skip: u16,
    pub input_sample_rate: u32,
    pub output_gain_q8: i16,
    pub channel_mapping_family: u8,
}

/// Parse RFC 7845 Section 5.1 `OpusHead` Identification Header when `description`
/// is supplied for `opus`.
pub(super) fn parse_opus_head(desc: &[u8]) -> Result<OpusHead, CodecError> {
    if desc.len() < 19 || &desc[0..8] != b"OpusHead" {
        return Err(CodecError::Configuration(
            "Opus description must be a valid RFC 7845 OpusHead header".into(),
        ));
    }
    let version = desc[8];
    if (version & 0xF0) != 0 {
        return Err(CodecError::Configuration(format!(
            "unsupported OpusHead major version {version}"
        )));
    }
    let channels = u16::from(desc[9]);
    if channels == 0 {
        return Err(CodecError::Configuration(
            "OpusHead channel count must be nonzero".into(),
        ));
    }
    let pre_skip = u16::from_le_bytes([desc[10], desc[11]]);
    let input_sample_rate = u32::from_le_bytes([desc[12], desc[13], desc[14], desc[15]]);
    let output_gain_q8 = i16::from_le_bytes([desc[16], desc[17]]);
    let channel_mapping_family = desc[18];
    Ok(OpusHead {
        channels,
        pre_skip,
        input_sample_rate,
        output_gain_q8,
        channel_mapping_family,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Mp3FrameInfo {
    pub sample_rate: u32,
    pub channels: u16,
}

/// Parse MPEG-1/2/2.5 Layer III frame header (4 bytes).
pub(super) fn parse_mp3_frame_header(bytes: &[u8]) -> Result<Mp3FrameInfo, CodecError> {
    if bytes.len() < 4 || bytes[0] != 0xFF || (bytes[1] & 0xE0) != 0xE0 {
        return Err(CodecError::Configuration("invalid MP3 frame syncword".into()));
    }
    let version_bits = (bytes[1] >> 3) & 0x03;
    let layer_bits = (bytes[1] >> 1) & 0x03;
    if version_bits == 1 || layer_bits != 1 {
        return Err(CodecError::Configuration(
            "expected MPEG Layer III (MP3) frame".into(),
        ));
    }
    let sr_index = ((bytes[2] >> 2) & 0x03) as usize;
    let table = match version_bits {
        3 => [44_100, 48_000, 32_000], // MPEG-1
        2 => [22_050, 24_000, 16_000], // MPEG-2
        0 => [11_025, 12_000, 8_000],  // MPEG-2.5
        _ => return Err(CodecError::Configuration("invalid MPEG version".into())),
    };
    let sample_rate = *table
        .get(sr_index)
        .ok_or_else(|| CodecError::Configuration("reserved MP3 sample rate index".into()))?;
    let channel_mode = (bytes[3] >> 6) & 0x03;
    let channels = if channel_mode == 3 { 1 } else { 2 };
    Ok(Mp3FrameInfo {
        sample_rate,
        channels,
    })
}

/// Trim leading priming frames (samples per channel) from interleaved f32 PCM.
pub(super) fn trim_priming_samples(samples: &mut Vec<f32>, channels: u16, remaining_frames: &mut u32) {
    if *remaining_frames == 0 || channels == 0 || samples.is_empty() {
        return;
    }
    let ch = usize::from(channels);
    let total_frames = samples.len() / ch;
    let drop_frames = total_frames.min(*remaining_frames as usize);
    if drop_frames > 0 {
        samples.drain(..drop_frames * ch);
        *remaining_frames -= drop_frames as u32;
    }
}

/// Convert raw little-endian interleaved Linear PCM samples into normalized
/// interleaved `f32` samples per the WebCodecs Linear PCM registration.
pub(super) fn decode_pcm_to_f32(
    pcm: PcmCodec,
    channels: u16,
    bytes: &[u8],
) -> Result<Vec<f32>, CodecError> {
    let sample_bytes = match pcm {
        PcmCodec::U8 => 1usize,
        PcmCodec::S16 => 2,
        PcmCodec::S24 => 3,
        PcmCodec::S32 | PcmCodec::F32 => 4,
    };
    let frame_bytes = sample_bytes
        .checked_mul(usize::from(channels.max(1)))
        .ok_or_else(|| CodecError::Operation("PCM frame size overflow".into()))?;
    if bytes.len() % frame_bytes != 0 {
        return Err(CodecError::Operation(format!(
            "PCM chunk length {} is not a multiple of frame size {frame_bytes}",
            bytes.len()
        )));
    }
    let sample_count = bytes.len() / sample_bytes;
    let mut out = Vec::with_capacity(sample_count);
    match pcm {
        PcmCodec::U8 => {
            for &b in bytes {
                out.push((f32::from(b) - 128.0) / 128.0);
            }
        }
        PcmCodec::S16 => {
            for chunk in bytes.chunks_exact(2) {
                let s = i16::from_le_bytes([chunk[0], chunk[1]]);
                out.push(f32::from(s) / 32768.0);
            }
        }
        PcmCodec::S24 => {
            for chunk in bytes.chunks_exact(3) {
                let raw = (i32::from(chunk[0])
                    | (i32::from(chunk[1]) << 8)
                    | (i32::from(chunk[2]) << 16))
                    << 8
                    >> 8;
                out.push(raw as f32 / 8_388_608.0);
            }
        }
        PcmCodec::S32 => {
            for chunk in bytes.chunks_exact(4) {
                let s = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                out.push((s as f64 / 2_147_483_648.0) as f32);
            }
        }
        PcmCodec::F32 => {
            for chunk in bytes.chunks_exact(4) {
                out.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
            }
        }
    }
    Ok(out)
}

struct BitReader<'a> {
    bytes: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, bit_pos: 0 }
    }

    fn read_bits(&mut self, count: usize) -> Result<u32, CodecError> {
        if count > 32 || self.bit_pos + count > self.bytes.len() * 8 {
            return Err(CodecError::Configuration(
                "truncated bitstream in AudioSpecificConfig".into(),
            ));
        }
        let mut out = 0u32;
        for _ in 0..count {
            let byte = self.bytes[self.bit_pos / 8];
            let shift = 7 - (self.bit_pos % 8);
            out = (out << 1) | u32::from((byte >> shift) & 1);
            self.bit_pos += 1;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AacProfile, Codec};

    #[test]
    fn aac_asc_and_adts_parsing_matches_registration() {
        // AAC-LC (AOT=2), 48kHz (index=3), stereo (ch=2) -> 0x11 0x90
        let info = parse_audio_specific_config(&[0x11, 0x90]).expect("valid ASC");
        assert_eq!(info.object_type, 2);
        assert_eq!(info.sample_rate, 48_000);
        assert_eq!(info.channels, 2);
        assert!(info.raw_aac);

        // xHE-AAC without description must fail per spec.
        let cfg = AudioDecoderConfig::new(
            Codec::Aac(AacCodec {
                profile: AacProfile::Xhe,
            }),
            48_000,
            2,
        )
        .unwrap();
        assert!(parse_aac_config(AacCodec { profile: AacProfile::Xhe }, &cfg).is_err());

        // ADTS header for AAC-LC, 48kHz (index=3), stereo (ch=2), no CRC (7 bytes).
        let adts = [0xFF, 0xF1, 0x4C, 0x80, 0x01, 0x1F, 0xFC];
        let (adts_info, header_len) = parse_adts_header(&adts).expect("valid ADTS");
        assert_eq!(header_len, 7);
        assert_eq!(adts_info.object_type, 2);
        assert_eq!(adts_info.sample_rate, 48_000);
        assert_eq!(adts_info.channels, 2);
        assert!(!adts_info.raw_aac);
        assert_eq!(synthesize_asc_from_adts(&adts).unwrap(), [0x11, 0x90]);
    }

    #[test]
    fn flac_streaminfo_and_vorbis_xiph_and_opus_head_parse_cleanly() {
        // Minimal 42-byte fLaC + STREAMINFO: 44100 Hz, 2ch, 16-bit, block 4096..4096
        let mut flac = vec![0u8; 42];
        flac[0..4].copy_from_slice(b"fLaC");
        flac[4] = 0x80; // last metadata block, type 0 (STREAMINFO)
        flac[7] = 34;
        flac[8..10].copy_from_slice(&4096u16.to_be_bytes());
        flac[10..12].copy_from_slice(&4096u16.to_be_bytes());
        // packed = (44100 << 12) | ((2 - 1) << 9) | ((16 - 1) << 4)
        let packed: u32 = (44_100 << 12) | (1 << 9) | (15 << 4);
        flac[18..22].copy_from_slice(&packed.to_be_bytes());
        let si = parse_flac_description(&flac).expect("valid FLAC");
        assert_eq!(si.sample_rate, 44_100);
        assert_eq!(si.channels, 2);
        assert_eq!(si.bits_per_sample, 16);

        // Minimal Xiph Vorbis extradata
        let mut ident = vec![0u8; 30];
        ident[0..7].copy_from_slice(b"\x01vorbis");
        ident[11] = 2;
        ident[12..16].copy_from_slice(&48_000u32.to_le_bytes());
        let comment = b"\x03vorbis\x00\x00\x00\x00\x00\x00\x00\x00\x01";
        let setup = b"\x05vorbis\x01";
        let mut xiph = vec![2u8, ident.len() as u8, comment.len() as u8];
        xiph.extend_from_slice(&ident);
        xiph.extend_from_slice(comment);
        xiph.extend_from_slice(setup);
        let vh = parse_vorbis_extradata(&xiph).expect("valid Vorbis Xiph");
        assert_eq!(vh.channels, 2);
        assert_eq!(vh.sample_rate, 48_000);
        assert_eq!(vh.identification, ident.as_slice());
        assert_eq!(vh.setup, setup.as_slice());

        // OpusHead with 312 pre-skip
        let mut head = vec![0u8; 19];
        head[0..8].copy_from_slice(b"OpusHead");
        head[8] = 1;
        head[9] = 2;
        head[10..12].copy_from_slice(&312u16.to_le_bytes());
        head[12..16].copy_from_slice(&48_000u32.to_le_bytes());
        let parsed = parse_opus_head(&head).expect("valid OpusHead");
        assert_eq!(parsed.pre_skip, 312);
        assert_eq!(parsed.channels, 2);

        // Priming trim
        let mut pcm = vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0]; // 3 stereo frames
        let mut rem = 2;
        trim_priming_samples(&mut pcm, 2, &mut rem);
        assert_eq!(rem, 0);
        assert_eq!(pcm, vec![5.0, 6.0]);
    }
}
