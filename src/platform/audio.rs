use super::audio_extradata::{parse_opus_head, trim_priming_samples};
use crate::{AudioData, AudioDecoderConfig, AudioPacketDecoder, CodecError, EncodedChunk};

pub(super) fn supports_audio(config: &AudioDecoderConfig) -> bool {
    if config.codec != crate::Codec::Opus
        || !matches!(config.number_of_channels, 1 | 2)
        || !matches!(config.sample_rate, 8000 | 12000 | 16000 | 24000 | 48000)
    {
        return false;
    }
    match config.description.as_deref().filter(|d| !d.is_empty()) {
        None => true,
        Some(desc) => parse_opus_head(desc).is_ok_and(|head| {
            head.channel_mapping_family == 0
                && matches!(head.channels, 1 | 2)
                && head.channels == config.number_of_channels
        }),
    }
}

pub(super) struct Audio {
    decoder: AudioPacketDecoder,
    config: AudioDecoderConfig,
    priming_remaining: u32,
}

impl Audio {
    pub fn new(config: AudioDecoderConfig) -> Result<Self, CodecError> {
        if config.codec != crate::Codec::Opus {
            return Err(CodecError::Unsupported(config.codec.to_string()));
        }
        let pre_skip_48k = match config.description.as_deref().filter(|d| !d.is_empty()) {
            None => 0u32,
            Some(desc) => {
                let head = parse_opus_head(desc)?;
                if head.channel_mapping_family != 0
                    || !matches!(head.channels, 1 | 2)
                    || head.channels != config.number_of_channels
                {
                    return Err(CodecError::Unsupported(
                        "OpusHead multistream or mismatched channel mapping".into(),
                    ));
                }
                u32::from(head.pre_skip)
            }
        };
        if !matches!(config.number_of_channels, 1 | 2)
            || !matches!(config.sample_rate, 8000 | 12000 | 16000 | 24000 | 48000)
        {
            return Err(CodecError::Unsupported(config.codec.to_string()));
        }
        // RFC 7845 §4.2: pre-skip is expressed at 48 kHz.
        let priming_remaining =
            ((u64::from(pre_skip_48k) * u64::from(config.sample_rate)) / 48_000) as u32;
        let mut raw_cfg = config.clone();
        raw_cfg.description = None;
        let decoder = AudioPacketDecoder::new(&raw_cfg)?;
        Ok(Self {
            decoder,
            config,
            priming_remaining,
        })
    }

    pub fn decode(&mut self, chunk: EncodedChunk) -> Result<Vec<AudioData>, CodecError> {
        let mut samples = vec![0.0; self.decoder.output_capacity()];
        let count = self.decoder.decode_into(&chunk.data, &mut samples)?;
        samples.truncate(count * self.config.number_of_channels as usize);
        trim_priming_samples(
            &mut samples,
            self.config.number_of_channels,
            &mut self.priming_remaining,
        );
        if samples.is_empty() {
            return Ok(Vec::new());
        }
        Ok(vec![AudioData {
            timestamp: chunk.timestamp,
            sample_rate: self.config.sample_rate,
            number_of_channels: self.config.number_of_channels,
            samples: samples.into(),
        }])
    }

    pub fn flush(&mut self) -> Result<Vec<AudioData>, CodecError> {
        Ok(Vec::new())
    }
}
