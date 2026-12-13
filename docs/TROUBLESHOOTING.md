# Troubleshooting

## Enable debug logging

rupsd logs at `info` by default. Set `RUST_LOG` to see more.

systemd:

```sh
systemctl edit rupsd
```

```ini
[Service]
Environment=RUST_LOG=debug
```

```sh
systemctl restart rupsd
journalctl -u rupsd -b
```

Docker, in `compose.yaml`:

```yaml
services:
  rupsd:
    environment:
      RUST_LOG: debug
```

```sh
docker compose up -d
docker compose logs rupsd
```

To keep the rest quiet and see only the USB driver, use `RUST_LOG=info,rupsd_driver_hid=debug`. Turn debug back off when you are done; it is chatty.

> [!NOTE]
> rupsd never logs MQTT or NUT passwords, hook URLs or bearer tokens. UPS serial numbers and your host and device names can appear: redact them before you post a log.

## Useful commands

| Command | What it tells you |
|---|---|
| `rupsd status` | Each UPS, its lifecycle state and values, the policy state, output health. Add `--json` for everything. |
| `rupsd explain --config /etc/rupsd/rupsd.yaml --fixture ups.dump` | Which profile matched and where each effective setting comes from. |
| `rupsd dump --out ups.dump` | A full read of the UPS: descriptor, every report, the values rupsd decodes. Serial numbers are redacted. |
| `rupsd command <device> --list` | The commands the profile and the UPS offer. |
| `rupsd hook test <name>` | Runs one hook with a synthetic event. |

In Docker, prefix them with `docker compose exec rupsd /rupsd`. The image has no shell.

## Common problems

### The UPS is not found

- `lsusb` should list it. If it does not, check the cable and the port.
- Is the udev rule installed and reloaded (`udevadm control --reload && udevadm trigger`, then replug)? The rule gives group `rupsd` access only to UPSes that have a profile. A `permission denied` in the log means the rule did not match.
- If the kernel `usbhid` driver holds the device and the profile says it should not, install the modprobe file and reload `usbhid` or reboot.
- In Docker, `/dev/bus/usb` and `/run/udev` must be mounted and the `device_cgroup_rules` line kept, as in the shipped compose file.

### Values are missing or wrong

Every UPS firmware has its own mistakes. Run `rupsd explain` to see which profile matched. If it is the generic one, or values are off, open a [device support issue](https://github.com/jkaberg/rupsd/issues/new?template=02-device-support.yml) with a `rupsd dump` and what the UPS display shows.

### rupsd stays in dry-run

rupsd leaves dry-run only when `actions.poweroff.enabled` is `true`, the power-off check passes and the state directory is persistent. Look for `action check failed` in the log; it names the cause. The usual ones:

- The polkit rule is missing, or the user is not called `rupsd`.
- In Docker, the D-Bus socket is not mounted, or `RUPSD_UID` in `.env` is not the host `rupsd` user's UID (`id -u rupsd`).
- In Docker, `/var/lib/rupsd` is not a volume or bind mount.

See [Leaving dry-run](install.md#leaving-dry-run).

### No entities in Home Assistant

- `rupsd status` shows MQTT health. A broker refusing the login or an ACL denying a topic shows up there and in the log.
- The broker ACL must let the `rupsd` user write `homeassistant/device/+/config`, read `homeassistant/status` and use `rupsd/<node>/#`. See [MQTT broker](install.md#mqtt-broker).
- Home Assistant needs the MQTT integration with discovery on.

### A UPS says `needs_intervention`

The driver tried its resets and the UPS still does not answer. rupsd probes it once a minute and recovers on its own if it comes back. Replugging the USB cable usually helps; some units need a power cycle. The state's hint says what was tried. Please report it with the log from just before it happened.
