# Volume, mixers and DSP filters

## Volume & Mixers

Each `[[output]]` selects its volume control with `mixer_type`, like MPD:

| `mixer_type` | Behaviour |
|---|---|
| `software` (default) | rmpd's own gain stage (unchanged behaviour) |
| `hardware` | the output's native mixer — ALSA simple mixer for `cpal`/`alsa` outputs on Linux; build with `--features alsa-mixer` (reuses the `alsa` crate cpal already links, no extra native dependency). The software gain stays at 100%. |
| `none` / `null` | no volume control: `setvol`/`volume` fail with `problems setting volume`, and `status`/`getvol` omit `volume` |

Hardware mixers accept `mixer_device` (default: the card of the output's `hw:`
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
