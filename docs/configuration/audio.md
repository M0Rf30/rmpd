# Audio outputs, volume, mixers and DSP filters

## Audio outputs

Outputs are `[[output]]` blocks, as in MPD's `audio_output`. With none
configured, rmpd plays on the system default device, as with
`type = "default"`. `[audio].default_output` only names that implicit output
(in `outputs`); it does not choose a backend.

| `type` | Plays through |
|---|---|
| `default`, `cpal`, `alsa` | the platform audio API: ALSA on Linux, CoreAudio on macOS, WASAPI on Windows. On Linux this is the ALSA PCM set by `device` (or `[audio].device`), else ALSA's `default` |
| `pipewire` | a native PipeWire stream; needs a build with `--features pipewire` (the Linux release binaries have it, so they need libpipewire 0.3.33 or later installed), otherwise it plays like `default` |
| `jack`, `asio` | JACK / ASIO, in builds with those features |
| `httpd`, `shout`, `recorder`, `fifo`, `pipe`, `null` | network, file and pipe outputs (see [multi-room](../integrations/multi-room.md)) |

### PipeWire and PulseAudio

rmpd does not link libpulse, so there is no `pulse` output type. It reaches a
sound server through an ALSA plugin, like any other ALSA program:

- **PipeWire** (pipewire-pulse setups included): when PipeWire's ALSA
  plugin is ALSA's `default` (the `pipewire-alsa` package on Arch), no
  `[[output]]` is needed. Otherwise ALSA's `default` may be the sound card
  itself, which competes with PipeWire for it; set `device = "pipewire"`.
- **PulseAudio**, or PipeWire through its PulseAudio server: with ALSA's
  `pulse` plugin (`alsa-plugins`), set `device = "pulse"`.

```toml
[[output]]
name = "PipeWire"
type = "alsa"
device = "pipewire"   # or "pulse"
```

The native `type = "pipewire"` output asks PipeWire to run at the song's
sample rate (`node.rate`). This is only a request: PipeWire switches the
device clock only when the rate is listed in `default.clock.allowed-rates`
and no other stream is using the device; otherwise it resamples to the
current graph rate. The default is `allowed-rates = [ 48000 ]`, so for
bit-perfect playback list the rates your DAC supports, e.g. in
`~/.config/pipewire/pipewire.conf.d/rates.conf`:

```
context.properties = {
    default.clock.allowed-rates = [ 44100 48000 88200 96000 176400 192000 ]
}
```

`target` connects the stream to a specific sink, as in MPD: a numeric value
is a PipeWire node id, anything else is a node name (`node.name`). Without
it the stream follows PipeWire's default sink, or the sink you last moved it
to. With a `target`, rmpd sets `state.restore-target = false` on the stream,
so WirePlumber does not substitute a target remembered for the same stream
name. The stream can still be moved later through PipeWire metadata or
pavucontrol, but goes back to `target` on reconnect.

`dsd_target` sets a separate sink for native DSD. Without it, native DSD uses
`target`. For example, point the PCM stream at a filter sink (such as
EasyEffects' `easyeffects_sink`) with `target`, and native DSD at the DAC
itself with `dsd_target`: PCM is equalized while DSD stays bit-exact. Native
DSD through a filter sink is rejected and falls back to DSD-to-PCM.

Set `dsd = "yes"` on a `type = "pipewire"` output to offer native DSD
(`audio/dsd`) to the sink. Native DSD is used only when that output is the
sole enabled output. With other enabled outputs, rmpd logs a warning and
skips native DSD; DSD tracks play through the existing path (DoP when
enabled, otherwise DSD-to-PCM, which feeds every enabled output). For
the sole output, DSD tracks try native DSD first, before DoP; if the sink
rejects or does not accept the DSD format, they fall through to DoP or
DSD-to-PCM. `dsd` is independent of `[audio].dop`, which still controls DoP.
Native DSD is a separate bit-exact stream per DSD track:

- It bypasses DSP filters (global or per-output). The output is still
  selected when filters are configured; the filters are simply not applied.
- Volume and ReplayGain are not applied to the native DSD stream. Set the
  volume to 100% and ReplayGain to `off` for bit-exact output; rmpd logs a
  warning when native DSD starts with a non-unity gain (volume not at 100% or
  a ReplayGain gain scale other than 1.0).
- It supports seeks, ranges, and CUE track offsets. It does not use crossfade
  or gapless look-ahead. `target` applies the same way, unless `dsd_target`
  overrides it.
- A sink that rejects DSD is skipped for the same target and output name,
  rate, and channel count for 10 minutes, so subsequent DSD tracks fall back
  without retrying the negotiation probe.

`aplay -L` lists the ALSA device names. Starting rmpd with
`RMPD_LIST_DEVICES=1` logs the devices it sees when playback starts; a
`device` that matches none of them logs a warning and falls back to the
default.

When the device stops taking audio while playing, or the stream reports an
error, rmpd reopens it and plays on, dropping up to `buffer_time` of audio.
If the reopened stream fails before it has played anything, playback stops
with an error.

## Volume & Mixers

Each `[[output]]` selects its volume control with `mixer_type`, like MPD:

| `mixer_type` | Behaviour |
|---|---|
| `software` (default) | rmpd's own gain stage (unchanged behaviour) |
| `hardware` | the output's native mixer — ALSA simple mixer for `cpal`/`alsa` outputs on Linux; build with `--features alsa-mixer` (reuses the `alsa` crate cpal already links, no extra native dependency). For `pipewire` outputs it is the volume of PipeWire's default sink; build with `--features pipewire`. The software gain stays at 100%. |
| `none` / `null` | no volume control: `setvol`/`volume` fail with `problems setting volume`, and `status`/`getvol` omit `volume` |

The ALSA mixer accepts `mixer_device` (default: the card of the output's `hw:`
device, else `default`), `mixer_control` (default: `PCM`, then `Master`) and
`mixer_index` (default `0`). By default the volume is spread linearly over the
control's steps.

With `mixer_range_db` set (a positive number of dB), volumes 1–100 cover the
top `mixer_range_db` dB of the control evenly in dB, each on the nearest step.
Each volume step changes the level by the same number of dB as long as the
range spans at least 100 control steps (50 dB on a control with 0.5 dB steps);
with fewer steps, neighbouring volumes share a step. Volume 0 sets the
control's lowest step, which is silent only when that step mutes. A range wider
than the control stops at its lowest step that does not mute. The control must
report dB values: if it does not, `setvol` fails and logs a warning naming the
control.

The PipeWire mixer has no settings. It sets the volume of the default sink, the
same volume `wpctl` and desktop volume controls show. That volume applies to
every program playing there. With `software`, only rmpd's own sound changes.
50% here is 50% in `wpctl`, because both use PipeWire's cubic scale. rmpd also
picks up volume changes made by other programs, and follows the default sink
when you switch to another one. Setting the volume gives every channel the same
level, so a left/right balance set on the sink is lost.

The reported volume comes from the active mixer; an unavailable mixer type logs
a warning and falls back to `software`. With
several outputs, `setvol` is applied to every mixer and `status` reports the
average; the software gain is shared by all outputs, so mixing software and
hardware outputs attenuates the hardware ones twice.

## DSP Filters

Mopidy/MPD-style [filter plugins](../PLUGIN_ARCHITECTURE.md), pure Rust and
off by default. Define named `[[filter]]` blocks (`name`, `type`, settings) and
pick the chain globally with `[audio].filters = ["a", "b"]` or per output with
`filters = [...]` (an empty list disables filtering for that output). Filters
run in order on the decoded stream, per output, before the software volume, and
keep the channel count.

| `type` | Purpose | Settings |
|---|---|---|
| `normalize` | AGC / volume normalization with smoothing and a limiter | `target_db` (-3), `max_gain_db` (30), `attack_ms` (10), `release_ms` (1500), `window_ms` (400), `ceiling_db` (-0.3) |
| `equalizer` | N-band parametric EQ (peaking biquads, recomputed per sample rate) | `bands = [{ freq, gain_db, q }, ...]`, `preamp_db` |
| `route` (alias `channels`) | stereo→mono downmix, L/R swap, channel remap | `mode` = `mono` \| `swap` \| `left` \| `right` \| `map`, `map = [...]` |

```toml
[audio]
filters = ["eq"]

[[filter]]
name = "eq"
type = "equalizer"
preamp_db = -3.0
bands = [{ freq = 60, gain_db = 4.0, q = 0.7 }, { freq = 8000, gain_db = 3.0 }]
```

Unknown filter types/settings and undefined filter names are reported at
startup as warnings; a filter that cannot be built is skipped. This is separate
from `audio.volume_normalization`, which only limits ReplayGain-boosted peaks.
