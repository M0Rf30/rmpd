# systemd

rmpd speaks systemd's protocols natively, without linking libsystemd:

- **Readiness** — the units use `Type=notify`; rmpd sends `READY=1` once every
  listener is bound and `STOPPING=1` on shutdown. Don't pass `--daemonize`
  under systemd (rmpd ignores it there).
- **Socket activation** — with `rmpd.socket` enabled, systemd owns the TCP
  and Unix sockets and starts rmpd on the first connection. Like MPD, rmpd
  then serves the passed sockets and ignores `bind_address`, `port` and
  `unix_socket`.

Units live in [`contrib/systemd`](../../contrib/systemd): `rmpd.service` and
`rmpd.socket` for the user instance, and `system/` for a system-wide
instance running as the `rmpd` user.

```bash
install -Dm644 contrib/systemd/rmpd.{service,socket} -t ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now rmpd.service   # or: rmpd.socket for on-demand start
```
