mod audio_toolbox;
mod video_toolbox;
pub(super) use audio_toolbox::AudioToolboxDecoder as AudioDecoder;
use crate::{CodecError, EncodedChunk, VideoDecoderConfig, VideoFrame};
use std::sync::atomic::AtomicBool;

enum Deferred {
    None,
    /// Annex B AVC (`hevc = false`) or HEVC (`hevc = true`).
    AnnexB { hevc: bool, parameter_sets: Vec<Vec<u8>> },
    /// WebCodecs AV1 without `av1C` `description`: synthesize `av1C` from the
    /// first key chunk's `OBU_SEQUENCE_HEADER` OBU.
    Av1 { width: u32, height: u32 },
}

pub(super) struct VideoDecoder {
    decoder: Option<video_toolbox::VideoToolboxDecoder>,
    deferred: Deferred,
    depth: u8,
}

/// Build an ISO/IEC `av1C` record from the first `OBU_SEQUENCE_HEADER` inside
/// a WebCodecs AV1 low-overhead OBU temporal unit.
fn synthesize_av1c_from_chunk(bytes: &[u8]) -> Result<Vec<u8>, CodecError> {
    use scuffle_av1::{ObuHeader, ObuType, seq::SequenceHeaderObu};

    let mut cursor = bytes;
    while !cursor.is_empty() {
        let obu_start = cursor;
        let header = ObuHeader::parse(&mut cursor)
            .map_err(|_| CodecError::Configuration("invalid AV1 OBU header".into()))?;
        let payload_len = match header.size {
            Some(size) => usize::try_from(size)
                .map_err(|_| CodecError::Configuration("AV1 OBU size overflow".into()))?,
            None => cursor.len(),
        };
        let payload = cursor
            .get(..payload_len)
            .ok_or_else(|| CodecError::Configuration("truncated AV1 OBU payload".into()))?;
        let header_len = obu_start.len() - cursor.len();
        let raw_obu = &obu_start[..header_len + payload_len];
        cursor = &cursor[payload_len..];

        if header.obu_type == ObuType::SequenceHeader {
            let mut slice = payload;
            let seq = SequenceHeaderObu::parse(header, &mut slice)
                .map_err(|_| CodecError::Configuration("invalid AV1 sequence header OBU".into()))?;
            let op = seq.operating_points.first();
            let level = op.map_or(0, |o| o.seq_level_idx) & 0x1F;
            let tier = u8::from(op.is_some_and(|o| o.seq_tier));
            let cc = &seq.color_config;
            let high_bitdepth = cc.bit_depth >= 10;
            let twelve_bit = cc.bit_depth == 12;
            let b1 = ((seq.seq_profile & 0x07) << 5) | level;
            let b2 = (tier << 7)
                | (u8::from(high_bitdepth) << 6)
                | (u8::from(twelve_bit) << 5)
                | (u8::from(cc.mono_chrome) << 4)
                | (u8::from(cc.subsampling_x) << 3)
                | (u8::from(cc.subsampling_y) << 2)
                | (u8::from(cc.chroma_sample_position) & 0x03);
            let mut av1c = Vec::with_capacity(4 + raw_obu.len());
            av1c.extend_from_slice(&[0x81, b1, b2, 0x00]);
            av1c.extend_from_slice(raw_obu);
            return Ok(av1c);
        }
    }
    Err(CodecError::Configuration(
        "AV1 key chunk must contain an OBU_SEQUENCE_HEADER when description is omitted".into(),
    ))
}

impl VideoDecoder {
    pub fn new(config: &VideoDecoderConfig) -> Result<Self, CodecError> {
        let nal = super::nal::NalInput::new(config)?;
        let depth = nal
            .as_ref()
            .and_then(|n| n.bit_depth)
            .or(config.codec.bit_depth())
            .unwrap_or(8);
        if depth > 10 {
            return Err(CodecError::Unsupported(
                "VideoToolbox bridge supports up to 10-bit output".into(),
            ));
        }
        if nal.as_ref().is_some_and(|n| n.length_size.is_none()) {
            let hevc = matches!(config.codec, crate::Codec::Hevc(_));
            let codec = u32::from_be_bytes(if hevc { *b"hvc1" } else { *b"avc1" });
            if !video_toolbox::hardware_decode_supported(codec) {
                return Err(CodecError::Unsupported(config.codec.to_string()));
            }
            // In-band parameter sets only arrive with the first key access unit.
            // HEVC uses 10-bit output to avoid truncating Main10 input.
            return Ok(Self {
                decoder: None,
                deferred: Deferred::AnnexB {
                    hevc,
                    parameter_sets: Vec::new(),
                },
                depth: if hevc { 10 } else { 8 },
            });
        }
        if matches!(config.codec, crate::Codec::Av1(_))
            && config.description.as_deref().is_none_or(|d| d.is_empty())
        {
            let codec = u32::from_be_bytes(*b"av01");
            if !video_toolbox::hardware_decode_supported(codec) {
                return Err(CodecError::Unsupported(format!(
                    "hardware decoding is unavailable for {}",
                    config.codec
                )));
            }
            return Ok(Self {
                decoder: None,
                deferred: Deferred::Av1 {
                    width: config.coded_width,
                    height: config.coded_height,
                },
                depth,
            });
        }
        let (codec_type, atom, description) = match Some(config.codec.family()) {
            Some("avc1" | "avc3" | "hvc1" | "hev1") => {
                let hevc = matches!(config.codec, crate::Codec::Hevc(_));
                (
                    u32::from_be_bytes(if hevc { *b"hvc1" } else { *b"avc1" }),
                    if hevc { "hvcC" } else { "avcC" },
                    config
                        .description
                        .as_deref()
                        .ok_or_else(|| {
                            CodecError::Unsupported(
                                "VideoToolbox NAL input requires an avcC/hvcC description".into(),
                            )
                        })?
                        .to_vec(),
                )
            }
            Some("av01") => (
                u32::from_be_bytes(*b"av01"),
                "av1C",
                config.description.as_deref().unwrap_or(&[]).to_vec(),
            ),
            Some("vp09") => (
                u32::from_be_bytes(*b"vp09"),
                "vpcC",
                super::vp9::configuration(config)?.to_vec(),
            ),
            _ => return Err(CodecError::Unsupported(config.codec.to_string())),
        };
        if !video_toolbox::hardware_decode_supported(codec_type) {
            return Err(CodecError::Unsupported(format!(
                "hardware decoding is unavailable for {}",
                config.codec
            )));
        }
        video_toolbox::VideoToolboxDecoder::new(
            config.coded_width,
            config.coded_height,
            codec_type,
            atom,
            &description,
            depth,
        )
        .map(|decoder| Self {
            decoder: Some(decoder),
            deferred: Deferred::None,
            depth,
        })
        .map_err(CodecError::Operation)
    }

    pub fn decode(
        &mut self,
        chunk: EncodedChunk,
        _: &AtomicBool,
    ) -> Result<Vec<VideoFrame>, CodecError> {
        let mut frames = Vec::new();
        let mut converted = Vec::new();
        let bytes = match &mut self.deferred {
            Deferred::AnnexB {
                hevc,
                parameter_sets,
            } => {
                let hevc = *hevc;
                let units = super::nal::annex_b_units(&chunk.data)?;
                let sets: Vec<_> = units
                    .iter()
                    .filter(|unit| {
                        if hevc {
                            matches!((unit[0] >> 1) & 63, 32..=34)
                        } else {
                            matches!(unit[0] & 31, 7 | 8)
                        }
                    })
                    .map(|v| v.to_vec())
                    .collect();
                if !sets.is_empty() && sets != *parameter_sets {
                    // Drain delayed pictures before replacing an in-band format.
                    if let Some(old) = self.decoder.as_mut() {
                        frames.extend(old.finish().map_err(CodecError::Operation)?);
                    }
                    self.decoder = Some(
                        video_toolbox::VideoToolboxDecoder::from_parameter_sets(
                            hevc, &sets, self.depth,
                        )
                        .map_err(CodecError::Operation)?,
                    );
                    *parameter_sets = sets;
                }
                for unit in units {
                    let length = u32::try_from(unit.len())
                        .map_err(|_| CodecError::Configuration("NAL is too large".into()))?;
                    converted.extend_from_slice(&length.to_be_bytes());
                    converted.extend_from_slice(unit);
                }
                converted.as_slice()
            }
            Deferred::Av1 { width, height } => {
                if self.decoder.is_none() {
                    let av1c = synthesize_av1c_from_chunk(&chunk.data)?;
                    self.decoder = Some(
                        video_toolbox::VideoToolboxDecoder::new(
                            *width,
                            *height,
                            u32::from_be_bytes(*b"av01"),
                            "av1C",
                            &av1c,
                            self.depth,
                        )
                        .map_err(CodecError::Operation)?,
                    );
                }
                chunk.data.as_ref()
            }
            Deferred::None => chunk.data.as_ref(),
        };
        let decoded = self
            .decoder
            .as_mut()
            .ok_or_else(|| {
                CodecError::Configuration("key chunk must contain decoder configuration".into())
            })?
            .decode(
                bytes,
                chunk.timestamp,
                chunk.duration.unwrap_or(0).min(i64::MAX as u64) as i64,
                1,
                1_000_000,
            )
            .map_err(CodecError::Operation)?;
        frames.extend(decoded);
        Ok(frames)
    }

    pub fn flush(&mut self, _: &AtomicBool) -> Result<Vec<VideoFrame>, CodecError> {
        match &mut self.decoder {
            Some(d) => d.finish().map_err(CodecError::Operation),
            None => Ok(Vec::new()),
        }
    }
}
