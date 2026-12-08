# wcodecs

`wcodecs` is a cross-platform audio and video codec API for Rust following the
[WebCodecs working draft (27 August 2026)][webcodecs]. It runs natively on
VideoToolbox, Media Foundation, MediaCodec, VA-API, and software decoders, and
uses browser WebCodecs on WebAssembly.

This crate accepts encoded chunks and produces decoded video frames or
interleaved PCM. Container demuxing, network transport, playback clocks,
seeking, audio output, and rendering belong to consumers of this crate.

## Decoders

`VideoDecoder` and `AudioDecoder` expose:

- `is_config_supported(&config).await`: query backend support.
- `configure(config)`: enqueue configuration.
- `decode(chunk)`: enqueue a timestamped key/delta chunk.
- `decode_queue_size()` and `pending_output()`: host backpressure.
- `flush()`: enqueue a drain barrier and return its `FlushId`.
- `poll()`: receive `Output(frame)`, `Flushed(id)` or `Error(error)`.
- `reset()`: discard pending work, output and flush barriers; become unconfigured.
- `close()`: release resources and permanently close this decoder.

`flush` is nonblocking: the matching event follows all preceding output. A key
chunk is required after configure or flush. Reset preserves monotonically
increasing flush IDs, so an old barrier cannot be mistaken for a new one. Fatal
errors are delivered by polling and close the decoder. Dropping a decoder
cancels its worker without joining or blocking the calling thread.

Timestamps use signed microseconds, including negative preroll. Encoded bytes
and PCM use reference-counted storage. Callers own returned frames and release
them through ordinary Rust ownership. Synchronous Opus packet decoding is also
available through `AudioPacketDecoder`.

```rust
use wcodecs::{AudioDecoder, AudioDecoderConfig, DecoderEvent};

let mut decoder = AudioDecoder::new()?;
decoder.configure(AudioDecoderConfig::new("opus", 48_000, 2)?)?;
// Feed EncodedAudioChunk values supplied by your demuxer or network transport.
let barrier = decoder.flush()?;

// Call again on later updates when poll returns None.
while let Some(event) = decoder.poll() {
    match event {
        DecoderEvent::Output(pcm) => consume(pcm),
        DecoderEvent::Flushed(id) if id == barrier => break,
        DecoderEvent::Flushed(_) => {}
        DecoderEvent::Error(error) => return Err(error),
    }
}
```

## Encoder & image contracts

`VideoEncoder` / `AudioEncoder` provide configuration, support queries, `encode`,
`encode_queue_size`, `poll`, `flush`, `reset`, and `close`. `ImageDecoder`,
`ImageTrack`, `ImageTrackList`, and `VideoColorSpace` are also exported.

Encoders and `ImageDecoder` are currently interface-only: support queries return
`false` and creation or configuration returns `Unsupported`.

## Backend support

`Codec` covers all 13 registrations in the [W3C WebCodecs Codec Registry][registry]:

- **Video (5)**: AV1 (`av01.*`), AVC (`avc1.*` / `avc3.*`), HEVC (`hvc1.*` / `hev1.*`), VP8 (`vp8`), VP9 (`vp09.*`)
- **Audio (8)**: AAC (`mp4a.40.2` / `02` / `5` / `05` / `29` / `42`, `mp4a.67`), FLAC (`flac`), MP3 (`mp3` / `mp4a.69` / `mp4a.6B`), Opus (`opus`), Vorbis (`vorbis`), u-law (`ulaw`), A-law (`alaw`), Linear PCM (`pcm-u8` / `pcm-s16` / `pcm-s24` / `pcm-s32` / `pcm-f32`)

Constructors accept `TryInto<Codec>`: either a registry string or a `Codec`
value. Parsing uses `FromStr`/`TryFrom`, rejecting malformed or unsupported
identifiers. Parsing success does not imply adapter support.

| Backend | Video support | Audio support |
| --- | --- | --- |
| Software (`software`) | AV1 profiles 0/1/2, 8/10/12-bit planar output via `rav1d` | Opus (mono/stereo, optional RFC 7845 `OpusHead` + `pre-skip` trimming) via `hiraku-opus` |
| macOS / iOS (`video-toolbox`) | AV1 (with or without `av1C`), VP9, AVC, HEVC via VideoToolbox (8-bit NV12 & 10-bit P010 HDR) | AAC (raw `AudioSpecificConfig` & ADTS, LC/HE-AAC v1/v2/xHE-AAC/MPEG-2 LC), MP3, FLAC, u-law, A-law, Linear PCM via AudioToolbox |
| Windows (`media-foundation`) | AV1, VP8, VP9, AVC, HEVC hardware MFTs (8-bit NV12 & 10-bit P010 HDR) | AAC (raw & ADTS), MP3, FLAC, u-law, A-law via Media Foundation MFTs; Linear PCM |
| Android (`media-codec`) | AV1, VP8, VP9, AVC, HEVC hardware MediaCodec (8-bit I420/NV12 & 10-bit P010 HDR) | AAC (raw & ADTS), FLAC, MP3, Vorbis (Xiph extradata), u-law, A-law via MediaCodec; Linear PCM |
| Linux (`vaapi`) | AV1, VP9, VP8, AVC, HEVC via VA-API (`cros-codecs` / `cros-libva`, 8-bit NV12) | Opus via software `hiraku-opus` |
| Web (`wasm32`) | All 5 video registrations forwarded to browser WebCodecs | All 8 audio registrations forwarded to browser WebCodecs |

Frames support `Planar16` (8/10/12-bit), `P010`, `I420Strided`, `I420Planar`,
`Nv12Strided`, and `Rgba`, along with `YuvColorTransform` (including BT.2020
primaries) and `TransferFunction` (`Linear`, `Bt1886`, `Srgb`, `Gamma22`,
`Gamma28`, `Pq`, `Hlg`).

### Cargo features

Default features are `["software", "hardware"]`:

- `software`: enables the `rav1d` AV1 software decoder.
- `hardware`: umbrella enabling `video-toolbox`, `media-foundation`, `media-codec`, and `vaapi` (target-gated).
- `--no-default-features --features software`: software-only decoding (AV1 + Opus).
- `--no-default-features`: video decoding reports `Unsupported`; Opus audio decoding remains available.

### Bitstream & `description` conventions

- **AVC / HEVC**: `avc1.PPCCLL` / `avc3.PPCCLL` and `hvc1` / `hev1` (`AvcCodec` / `HevcCodec`). Names such as `h264` and `h265` are rejected. Present `description` means `avcC`/`hvcC` + length-prefixed access units; absent `description` means Annex B.
- **AV1**: low-overhead OBU temporal units; `description` (`av1C`) is optional per the WebCodecs AV1 registration (VideoToolbox synthesizes `av1C` from the first key chunk's `OBU_SEQUENCE_HEADER` when omitted).
- **AAC**: present `description` means raw `AudioSpecificConfig` (`aac` framing, required for xHE-AAC `mp4a.40.42`); absent `description` means ADTS framing.
- **FLAC**: requires `fLaC` + `STREAMINFO` metadata block in `description`.
- **Vorbis**: requires Xiph 3-packet extradata (`identification` + `comments` + `setup`) in `description`.
- **Opus**: optional RFC 7845 `OpusHead` in `description` (`pre-skip` priming samples are trimmed automatically).
- **u-law / A-law / Linear PCM**: `description` must be omitted.

## Building and validation

Linux VA-API requires `libva`, `libgbm`, and `libdrm` development libraries,
`pkg-config`, and Clang/`libclang`. Native x86 `rav1d` assembly builds require
NASM. Android needs a configured NDK with API 28+ bindings.

```sh
# Software-only path.
cargo test -p wcodecs --no-default-features --features software --lib

# Default platform backends.
cargo test -p wcodecs --lib
```

## License

Licensed under either [Apache License 2.0](LICENSE-APACHE) or
[MIT License](LICENSE-MIT), at your option.

Native decoding uses the `rav1d`/`opus-rs` forks and `cros-codecs`/`cros-libva`
dependencies listed in [`Cargo.toml`](Cargo.toml). No FFmpeg/`libavcodec`
backend is included.

[webcodecs]: https://www.w3.org/TR/2026/WD-webcodecs-20260827/
[registry]: https://www.w3.org/TR/webcodecs-codec-registry/
