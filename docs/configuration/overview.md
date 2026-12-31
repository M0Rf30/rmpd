# Configuration

rmpd does not require you to create a config file. On first start, if no
config file is found, rmpd writes a commented starter config to
`~/.config/rmpd/rmpd.toml` and logs the path it chose. You can also manage
this explicitly:

- `--generate-config` writes the starter config on demand and refuses to
  overwrite an existing file.
- `--print-config-path` prints the path that would be used, without writing
  anything.
- `--no-config` skips file discovery entirely and runs on built-in defaults.

## Search order

When `--config` is not given, rmpd searches these locations in order and
uses the first one that exists:

1. the path given to `--config`
2. `$XDG_CONFIG_HOME/rmpd/rmpd.toml` (usually `~/.config/rmpd/rmpd.toml`)
3. `~/.rmpd.toml`
4. `~/.rmpd/rmpd.toml`
5. `/etc/rmpd/rmpd.toml`

This mirrors MPD's own search order (`$XDG_CONFIG_HOME/mpd/mpd.conf`,
`~/.mpdconf`, `~/.mpd/mpd.conf`, `/etc/mpd.conf`).

Every section and key is optional — anything omitted uses a built-in
default, so a partial config is valid. Path values expand a leading `~`,
`$HOME`, and MPD's `$XDG_CONFIG_HOME`, `$XDG_MUSIC_DIR`, `$XDG_CACHE_HOME`,
`$XDG_DATA_HOME`, `$XDG_STATE_HOME` and `$XDG_RUNTIME_DIR`.

The state file defaults to `$XDG_STATE_HOME/rmpd/state` (usually
`~/.local/state/rmpd/state`; `$STATE_DIRECTORY` wins under systemd). An
existing state file at the old default, `~/.config/rmpd/state`, keeps being
used until the new one exists.

A minimal config:

```toml
[general]
music_directory = "~/Music"
log_level = "info"

[network]
bind_address = "127.0.0.1"
port = 6600
# A UNIX socket for local clients, in addition to TCP:
# unix_socket = "/run/user/1000/rmpd.sock"   # mpc -h /run/user/1000/rmpd.sock status
# Socket-only daemon. Either name the socket as the address, the way MPD's
# `bind_to_address` accepts a path...
# bind_address = "/run/user/1000/rmpd.sock"
# ...or empty the address and keep the separate key:
# bind_address = ""
# unix_socket = "/run/user/1000/rmpd.sock"

[audio]
replay_gain = "auto"

# Optional: without [[output]] blocks rmpd plays on the system default device.
[[output]]
name = "PipeWire"
type = "alsa"
device = "pipewire"
```

[Audio outputs](audio.md#audio-outputs) covers the output types and
PipeWire/PulseAudio. See [rmpd.toml](../../rmpd.toml) for a complete, annotated configuration example.

Additional `[general]`/`[network]` keys (see [rmpd.toml](../../rmpd.toml) for full examples):

- `state_file_interval` — seconds between periodic state-file saves; `0` disables periodic saving (default 120)
- `log_file` — write logs to this file instead of stdout (default: stdout)
- `max_playlist_length` — maximum number of songs in the queue (default 16384)
- `history_length` — number of recently played songs remembered for the HTTP API's `core.history.get_history`, kept across restarts in the state file; `0` disables it (default 1000)
- `save_absolute_paths_in_playlists` — store absolute paths in saved `.m3u` playlists (default false)
- `metadata_to_use` — restrict which tags are read/stored during scans (default: all tags)
- `max_probe_depth` — bytes scanned for an audio marker before a file is rejected (scans and playback); raise it if updates log `reached probe limit of N bytes`; minimum 1 MiB (default 16 MiB)
- `network.passwords` — array of `password`/`permissions` pairs granting scoped access (default: none)
- `network.default_permissions` / `network.local_permissions` / `network.host_permissions` — permission sets for unauthenticated, local-socket, and per-host clients, mirroring MPD's access control (default: unrestricted)
- `network.max_command_list_size` / `network.max_output_buffer_size` — per-client buffer caps in bytes (defaults 16 MiB / 8 MiB)
- `network.zeroconf_name` — mDNS/Zeroconf service name, `%h` expands to the hostname (default `rmpd@%h`)

## Using another server's database

If a home server already runs MPD or rmpd, another machine can use its
database instead of scanning the same music over the network. Each machine
keeps its own queue and plays on its own outputs.

```toml
[general]
music_directory = "/mnt/music"   # the server's music, mounted over NFS, SMB, ...

[database]
mode = "proxy"

[database.proxy]
host = "homeserver.local"
# port = 6600
# password = "secret"            # needs "read", plus "control" for `update`
```

This does the job of MPD's `proxy` database plugin with one difference: rmpd
keeps a local copy, so browsing and searching still work while the server is
away. The copy follows the server's changes, and `update`/`rescan` are passed
on to it.

- `music_directory` must hold the same tree as the server's. rmpd reads it as a
  normal folder, so mount it first; `nfs://` and `smb://` URLs are not accepted.
- Songs the server gets from its own Subsonic or Jellyfin sources are listed
  but have no file to play. Its radio and podcasts are left out.
- An rmpd server in `filesystem` mode has no database to share.

## Diagnostics

Unrecognized keys are reported at startup instead of being silently
ignored, with a suggestion when a typo is likely, for example:

```
unknown config key `general.msic_directory` (did you mean `music_directory`?)
```

Keys carried over from `mpd.conf` produce a migration hint pointing at the
rmpd equivalent. Unknown keys only warn — they never stop the daemon.
An explicitly passed `--config` file that cannot be read or parsed is
fatal, since a config you asked for by name should never be silently
substituted with defaults.

A missing or nonexistent `music_directory` is **not** fatal: rmpd warns,
starts anyway, and skips library scanning, matching MPD's
degrade-don't-die behaviour.

`log_level` under `[general]` controls logging (`trace`/`debug`/`info`/
`warn`/`error`). `--verbose` forces `debug`, and the `RUST_LOG` environment
variable overrides both.

The following keys were parsed in older versions but never did anything
and have been removed; a config that still sets them gets a startup
warning naming each one:

- `audio.gapless` — gapless playback is always on
- the entire `[decoder]` section, including `decoder.enabled` — decoders
  come from a compile-time registry
- `database.cache_size`
- `database.fts_enabled`
