# Packaging

Host and container files for rupsd. rupsd never installs host files itself: copy them yourself (or let your package do it). Nothing here is read at runtime.

| File | Goes to | Notes |
|---|---|---|
| `systemd/rupsd.service` | `/etc/systemd/system/` | `Type=notify`, hardened |
| `systemd/sysusers.d/rupsd.conf` | `/usr/lib/sysusers.d/` | user and group `rupsd`; systemd picks free IDs |
| `systemd/tmpfiles.d/rupsd.conf` | `/usr/lib/tmpfiles.d/` | `/var/lib/rupsd` owned by `rupsd`, for the container's bind mount (the unit creates its own) |
| `udev/70-rupsd.rules` | `/etc/udev/rules.d/` | generated: group `rupsd` on known USB UPSes, autosuspend off where `hid.host.autosuspend: off`, RTC wakealarm |
| `modprobe/rupsd.conf` | `/etc/modprobe.d/` | generated: `usbhid` quirk for profiles with `hid.host.kernel_driver: ignore` |
| `polkit/50-rupsd.rules` | `/etc/polkit-1/rules.d/` | lets user `rupsd` power off, nothing else |
| `docker/Dockerfile` | CI | `FROM scratch`, the binary, a CA bundle and an empty state dir, runs as 970:970 unless told otherwise |
| `docker/compose.yaml` | anywhere | the daemon mounts; runs as the host `rupsd` user from `.env`; needs the sysusers, tmpfiles and udev files on the host |

The udev and modprobe files are rendered from the embedded profiles by `cargo test -p rupsd-driver-hid --test packaging`; run it with `RUPSD_BLESS=1` to rewrite them after a profile changes.

The container runs as the host's `rupsd` user: compose reads its IDs from `RUPSD_UID` and `RUPSD_GID` in a `.env` file next to `compose.yaml` and refuses to start without them. polkit and udev then see the same user and group as on a systemd install.

If polkit does not match (rule missing, wrong user), the poweroff action check fails loudly and the daemon stays in dry-run: it monitors but never shuts the host down.
