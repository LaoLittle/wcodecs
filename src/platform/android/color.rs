//! MediaFormat uses 0 for unspecified, not BT.709 or SDR. Resolve absent
//! metadata against the AV1 codec string before using explicit SDR defaults.
use crate::{CodecError, TransferFunction, YuvColorTransform};

pub(super) fn resolve(
    standard: Option<i32>,
    transfer: Option<i32>,
    range: Option<i32>,
    codec: &str,
    bit_depth: u8,
) -> Result<(YuvColorTransform, TransferFunction), CodecError> {
    let fields: Vec<_> = codec.split('.').collect();
    let av1 = fields.len() == 10 && fields[0] == "av01";
    let vp9 = fields.len() == 9 && fields[0] == "vp09";
    let extended = av1 || vp9;
    let primaries_field = if av1 {
        fields[6]
    } else if vp9 {
        fields[5]
    } else {
        "01"
    };
    let matrix = if av1 {
        fields[8]
    } else if vp9 {
        fields[7]
    } else {
        "01"
    };
    let (kr, kb, bt2020) = match standard.filter(|value| *value != 0) {
        Some(1) => (0.2126, 0.0722, false),
        Some(2 | 4) => (0.299, 0.114, false),
        Some(6) => (0.2627, 0.0593, true),
        None => {
            let (kr, kb) = match matrix {
                "01" | "02" => (0.2126, 0.0722),
                "05" | "06" => (0.299, 0.114),
                "09" => (0.2627, 0.0593),
                _ => {
                    return Err(CodecError::Unsupported(format!(
                        "AV1 matrix coefficients {matrix}"
                    )));
                }
            };
            (kr, kb, primaries_field == "09")
        }
        Some(value) => {
            return Err(CodecError::Unsupported(format!(
                "MediaCodec color standard {value}"
            )));
        }
    };
    let transfer = match transfer.filter(|value| *value != 0) {
        Some(1) => TransferFunction::Linear,
        // Android's native ColorAspects / Media3 use 2 for sRGB. It is not
        // the CICP value 2 (unspecified), and is not an HDR transfer.
        Some(2) => TransferFunction::Srgb,
        Some(3) => TransferFunction::Bt1886,
        Some(6) => TransferFunction::Pq,
        Some(7) => TransferFunction::Hlg,
        None => match if av1 {
            fields[7]
        } else if vp9 {
            fields[6]
        } else {
            "01"
        } {
            "01" | "02" | "06" | "14" | "15" => TransferFunction::Bt1886,
            "04" => TransferFunction::Gamma22,
            "05" => TransferFunction::Gamma28,
            "08" => TransferFunction::Linear,
            "13" => TransferFunction::Srgb,
            "16" => TransferFunction::Pq,
            "18" => TransferFunction::Hlg,
            value => {
                return Err(CodecError::Unsupported(format!(
                    "unsupported codec transfer {value}"
                )));
            }
        },
        Some(value) => {
            return Err(CodecError::Unsupported(format!(
                "unknown MediaCodec transfer {value}"
            )));
        }
    };
    let limited = match range.filter(|value| *value != 0) {
        Some(1) => false,
        Some(2) => true,
        None if extended => match if av1 { fields[9] } else { fields[8] } {
            "0" | "00" => true,
            "1" | "01" => false,
            value => return Err(CodecError::Unsupported(format!("AV1 range {value}"))),
        },
        None => true,
        Some(value) => return Err(CodecError::Unsupported(format!("MediaCodec range {value}"))),
    };
    Ok((
        YuvColorTransform::from_luma_coefficients_depth(kr, kb, limited, bit_depth)
            .with_bt2020_primaries(bt2020),
        transfer,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_srgb_output_preserves_full_range_and_overrides_stream_transfer() {
        for codec in ["av01.0.04M.08", "av01.0.04M.08.0.110.01.01.01.0"] {
            let (matrix, transfer) = resolve(Some(1), Some(2), Some(1), codec, 8)
                .expect("MediaCodec sRGB full-range output");
            assert_eq!(transfer, TransferFunction::Srgb);
            assert_eq!(matrix.luma, [1.0, 0.0]);
        }
    }

    #[test]
    fn hdr_transfers_and_unknown_transfers_are_handled_correctly() {
        let (pq_m, pq_t) = resolve(Some(6), Some(6), Some(2), "av01.0.04M.10", 10)
            .expect("PQ HDR should be supported");
        assert_eq!(pq_t, TransferFunction::Pq);
        assert_ne!(pq_m.gamut[0], [1.0, 0.0, 0.0, 0.0]);

        let (_, hlg_t) = resolve(Some(6), Some(7), Some(2), "av01.0.04M.10", 10)
            .expect("HLG HDR should be supported");
        assert_eq!(hlg_t, TransferFunction::Hlg);

        let error = resolve(None, Some(99), None, "av01.0.04M.08", 8)
            .expect_err("unknown transfer remains unsupported");
        assert!(error.to_string().contains("unknown MediaCodec transfer 99"));
    }
    #[test]
    fn decoded_full_range_overrides_limited_stream_metadata() {
        let codec = "av01.0.04M.08.0.110.01.13.01.0";
        let (full, _) = resolve(Some(1), None, Some(1), codec, 8).expect("full output");
        assert_eq!(full.luma, [1.0, 0.0]);
        let (limited, _) = resolve(Some(1), None, Some(2), codec, 8).expect("limited output");
        for (sample, expected) in [(16.0 / 255.0, 0.0), (235.0 / 255.0, 1.0)] {
            assert!((sample * limited.luma[0] + limited.luma[1] - expected).abs() < 1e-6);
        }
    }
    #[test]
    fn unspecified_uses_stream_metadata_and_explicit_values_override_it() {
        let codec = "av01.0.04M.08.0.110.01.13.06.1";
        let (matrix, transfer) =
            resolve(Some(0), Some(0), Some(0), codec, 8).expect("stream fallback");
        assert_eq!(transfer, TransferFunction::Srgb);
        assert_eq!(
            matrix.row_r,
            YuvColorTransform::from_luma_coefficients(0.299, 0.114, false).row_r
        );
        let (explicit, transfer) =
            resolve(Some(1), Some(3), Some(2), codec, 8).expect("explicit format");
        assert_eq!(transfer, TransferFunction::Bt1886);
        assert_eq!(
            explicit.row_r,
            YuvColorTransform::from_luma_coefficients(0.2126, 0.0722, true).row_r
        );
        let (hdr_m, hdr_t) = resolve(None, None, None, "av01.0.04M.10.0.110.09.16.09.0", 10)
            .expect("AV1 BT.2020 PQ stream fallback");
        assert_eq!(hdr_t, TransferFunction::Pq);
        assert_ne!(hdr_m.gamut[0], [1.0, 0.0, 0.0, 0.0]);
        assert!(resolve(Some(99), None, None, codec, 8).is_err());
        assert!(resolve(None, None, None, "av01.0.04M.08", 8).is_ok());
    }
}
