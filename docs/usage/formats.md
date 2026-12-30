# Format support

Scanning and playback both use `symphonia`, but the lists differ.

| Extension(s)                 | Scan / tag / browse | Playback |
| ----------------------------- | :---: | :---: |
| `flac`                        | ✅ | ✅ |
| `mp3`                          | ✅ | ✅ |
| `ogg`, `oga`                   | ✅ | ✅ — chained streams (several links) are played through, and seeking works across links |
| `opus`                         | ✅ | ✅ — pure-Rust Opus decoder (SILK/CELT/hybrid), channel mapping families 0, 1, 2, 3 (ambisonics with a demixing matrix) and 255 |
| `wav`, `wave`                  | ✅ | ✅ — PCM, float, A-law/µ-law, ADPCM, and MPEG layer II/III in WAV |
| `rf64`, `bw64`, `w64`          | ✅ | ✅ — RF64, BW64 (ITU-R BS.2088) and Sony Wave64, for files over 4 GiB |
| `aiff`, `aif`                  | ✅ | ✅ |
| `m4a`, `mp4`, `mov`, `alac`    | ✅ | ✅ — AAC (LC, HE-AAC v1/v2, AAC-LD and AAC-ELD incl. ELD with low-delay SBR) and ALAC |
| `aac`                          | ✅ | ✅ — ADTS and ADIF; HE-AAC (explicit or implicit SBR/PS) is reported at its decoded rate and channel count |
| `latm`, `loas`                 | ✅ | ✅ — AAC in LATM/LOAS (also `.aac` files and `audio/mp4a-latm` radio streams in that framing) |
| `caf`                          | ✅ | ✅ — PCM, ALAC, A-law and µ-law |
| `ape` (Monkey's Audio)         | ✅ | ✅ — pure-Rust decoder |
| `wv` (WavPack)                 | ✅ | ✅ — pure-Rust decoder; hybrid lossless is decoded losslessly when the sibling `.wvc` correction file is next to the `.wv` (local files; `.wvc` files are never listed as songs) |
| `dsf`, `dff` (DSD)             | ✅ | ✅ — see [DSD](#dsd) |
| `mka`, `webm`                  | ✅ | ✅ — seeking is sample-accurate (including the seek pre-roll of MP3/AAC/Vorbis tracks) |
| `mpc` (Musepack SV7/SV8)       | ✅ | ✅ — pure-Rust decoder |
| `flv`, `ts`/`m2ts`/`mts`, `mpg`/`mpeg`/`vob` | ❌ | ✅ — audio track of FLV, MPEG-TS and MPEG-PS (MP1/2/3, AAC, …) for direct playback and HTTP streams. These video-ish containers are deliberately **not** picked up by the library scanner (a `.ts` is as likely TypeScript as a transport stream) |

Decode performance: the pure-Rust decoders for HE-AAC (SBR QMF banks via FFT, ~2× faster, bit-identical on the test corpus), Opus, FLAC, WavPack, APE, Musepack and DSD were substantially optimised in the Symphonia fork.

## DSD

- `.dsf`/`.dff`, DSD64 through DSD256 and higher, all scan, tag, and play.
- DoP (DSD over PCM) sends a native DSD bitstream to a bit-perfect DAC over a raw ALSA `hw:` device. Opt in with `audio.dop = "yes"` (or `"auto"` to use DoP only when `audio.device` is set) or `RMPD_DOP=1`. DSD64, DSD128 and DSD256 are all supported; DoP always needs a PCM rate of `dsd_rate / 16` (176.4kHz for DSD64, 705.6kHz for DSD256), so a DAC that cannot accept that rate falls back to PCM automatically.
- PCM fallback (the default) decodes DSD to a 44.1kHz-family rate and resamples to the output device's native rate via the configured `resampler_quality`, so a sound server such as PipeWire never resamples internally — avoiding underruns and keeping DSD's ultrasonic noise out of the audible band.
- Native DSD over PipeWire (`audio/dsd`) sends raw DSD to a PipeWire sink when the sole enabled output has `type = "pipewire"` and `dsd = "yes"`. It bypasses filters, volume and ReplayGain; see [Audio outputs](../configuration/audio.md#pipewire-and-pulseaudio).
