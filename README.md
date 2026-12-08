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

`Codec` is a parsed enum with AV1/VP9/AVC/HEVC profile and color metadata.
Constructors accept `TryInto<Codec>`: either a registry string or a `Codec`
value. Parsing uses `FromStr`/`TryFrom`, rejecting malformed or unsupported
identifiers. Parsing success does not imply adapter support.

| Backend | Current support |
| --- | --- |
| Software (`software`) | AV1 profiles 0/1/2, 8/10/12-bit planar output via `rav1d`; mono/stereo Opus via `hiraku-opus` |
| macOS / iOS (`video-toolbox`) | AV1, VP9, AVC and HEVC VideoToolbox, subject to device capability (including P010 10-bit output) |
| Windows (`media-foundation`) | AV1, VP8, VP9, AVC and HEVC hardware Media Foundation transforms (8-bit NV12) |
| Android (`media-codec`) | AV1, VP8, VP9, AVC and HEVC MediaCodec byte-buffer output (8-bit) |
| Linux (`vaapi`) | AV1 and VP9 VA-API through `cros-codecs` / `cros-libva` (8-bit NV12) |
| Web (`wasm32`) | Configuration and chunks forwarded to browser WebCodecs; support depends on the browser |

Frames support `Planar16` (8/10/12-bit), `P010`, `I420Strided`, `I420Planar`,
`Nv12Strided`, and `Rgba`, along with `YuvColorTransform` (including BT.2020
primaries) and `TransferFunction` (`Linear`, `Bt1886`, `Srgb`, `Gamma22`,
`Gamma28`, `Pq`, `Hlg`).

### Cargo features

Default features are `["software", "hardware"]`:

- `software`: enables the `rav1d` AV1 software decoder.
- `hardware`: umbrella enabling `video-toolbox`, `media-foundation`, `media-codec`, and `vaapi` (target-gated).
- `--no-default-features --features software`: software-only video decoding.
- `--no-default-features`: video decoding reports `Unsupported`; Opus audio decoding remains available.

### AVC / HEVC input

AVC uses `avc1.PPCCLL` / `avc3.PPCCLL`; HEVC uses `hvc1` / `hev1` registry
identifiers (`AvcCodec` / `HevcCodec`). Names such as `h264` and `h265` are
rejected. A present `description` means an `avcC`/`hvcC` record with
length-prefixed access units; absent `description` means Annex B.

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
