# MPRIS & mDNS

rmpd exposes a native [MPRIS](https://specifications.freedesktop.org/mpris-spec/latest/) interface on the session D-Bus as `org.mpris.MediaPlayer2.rmpd`. This lets desktops with a session bus (GNOME Shell, KDE Plasma), `playerctl`, lock screens, and multimedia keys discover and control rmpd directly — no external bridge such as `mpDris2` required. It is enabled by default and can be toggled with `media_controls` under `[network]` (the previous name, `mpris`, is still accepted).

On **macOS** the same setting enables the native Now Playing integration: rmpd appears in Control Center and on the lock screen, and hardware remote commands (play/pause, next and previous) control playback directly. `--daemonize` disables it there, since a detached daemon has no AppKit session.


On macOS, playback also auto-pauses when the default output device disappears while playing (for example a Bluetooth headset powering off), matching the platform convention of other media players. Disable it with `pause_on_device_loss = false` under `[audio]`.

```bash
playerctl -p rmpd metadata
busctl --user introspect org.mpris.MediaPlayer2.rmpd /org/mpris/MediaPlayer2
```

To keep the computer from suspending automatically while music plays, set `inhibit_idle = true` under `[audio]`. rmpd then holds a systemd-logind [idle inhibitor lock](https://systemd.io/INHIBITOR_LOCKS/) during playback, like MPD's option of the same name. It is off by default, works on Linux only, and is part of the `mpris` feature. `systemd-inhibit --list` shows the lock.

rmpd also advertises itself over **mDNS/Zeroconf** for client auto-discovery.

Both are implemented as built-in [integration plugins](../PLUGIN_ARCHITECTURE.md) (`mpris`, `mdns`; Cargo features of `rmpd-integrations`, on by default). The `[network]` switches `media_controls`, `zeroconf_enabled` and `zeroconf_name` keep working and implicitly enable them; you can also configure them explicitly with `[[integration]] type = "mpris"` / `type = "mdns"` (explicit blocks replace the implicit ones).
