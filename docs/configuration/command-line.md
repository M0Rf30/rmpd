# Command line

```bash
rmpd -c base.toml -c ~/.config/rmpd/local.toml   # layered; later files win (also `a.toml:b.toml` or a directory)
rmpd -o network.port=6601 -o audio.replay_gain=off   # override any key (Mopidy-style `section/key` also works)
rmpd config          # print the effective config, secrets masked
rmpd deps            # version, enabled features and compiled-in plugins
rmpd --kill          # ask the running instance to shut down (MPD `--kill`)
rmpd -q | -v | -vv   # warn / debug / trace logging; --stdout / --stderr override log_file
```

Logging to `log_file` follows MPD's log-rotation convention: send `SIGHUP`
and rmpd closes and re-opens the file, so `logrotate` can rename it first. A
failed re-open keeps the previous file open and logs a warning. The `SIGHUP`
handler is only installed when rmpd actually logs to a file (not for
stdout/stderr/journald) and is a no-op on non-Unix platforms.

```
/var/log/rmpd/rmpd.log {
    weekly
    rotate 4
    compress
    missingok
    postrotate
        systemctl kill -s HUP rmpd.service   # or: kill -HUP "$(pidof rmpd)"
    endscript
}
```
