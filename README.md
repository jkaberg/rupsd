# rupsd

Rust UPS daemon for Linux. It watches your USB UPSes, shuts the host down safely when the battery is about to run out and publishes everything to Home Assistant over MQTT.

[![GitHub Release](https://img.shields.io/github/v/release/jkaberg/rupsd)](https://github.com/jkaberg/rupsd/releases) [![CI](https://github.com/jkaberg/rupsd/actions/workflows/ci.yaml/badge.svg)](https://github.com/jkaberg/rupsd/actions/workflows/ci.yaml) [![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](#license) [![Buy Me a Coffee](https://img.shields.io/badge/Buy%20Me%20a%20Coffee-ffdd00?logo=buymeacoffee&logoColor=black)](https://buymeacoffee.com/jkaberg)

> [!NOTE]
> rupsd is still early. Device profiles are built from dumps of real units and tested in CI, but some haven't been run on the actual hardware yet. If your UPS acts up, open a [device support issue](https://github.com/jkaberg/rupsd/issues/new?template=02-device-support.yml) with a `rupsd dump`.

## Features

- Reads USB HID UPSes, several per host. Handles hotplug and UPSes that hang or drop off the bus.
- Shutdown policy: low battery, charge, runtime, time on battery and lost comms while on battery, with guards and a countdown.
- Powers the host off through logind. Starts in dry-run, so nothing happens until you turn it on.
- Home Assistant via MQTT discovery: sensors, policy state, events and buttons for beeper and self-test.
- Hooks: run a command, call a URL or start a systemd unit on power and shutdown events.
- Read-only NUT server for NAS boxes and other clients that only speak NUT.
- UPS support lives in YAML [profiles](profiles/README.md), not in code. Adding a UPS is a profile and a dump.

See [device coverage](docs/devices.md) for which UPS families have a profile.

## Installation

### Option 1: Docker

1. Copy the host files from [`packaging/`](packaging/README.md): the sysusers, tmpfiles and udev files always, the modprobe file if your UPS needs it, and the polkit rule if rupsd should power off the host through logind. Run `systemd-sysusers` and `systemd-tmpfiles --create`.
2. Write `/etc/rupsd/rupsd.yaml` (see [Initial setup](#initial-setup)).
3. Copy [`packaging/docker/compose.yaml`](packaging/docker/compose.yaml), it pulls `ghcr.io/jkaberg/rupsd:latest`. Next to it, write the host user's IDs to `.env`: `echo "RUPSD_UID=$(id -u rupsd)" > .env; echo "RUPSD_GID=$(getent group rupsd | cut -d: -f3)" >> .env`.
4. `docker compose up -d`

### Option 2: systemd

1. Grab the static binary for your architecture from [releases](https://github.com/jkaberg/rupsd/releases) and install it as `/usr/bin/rupsd`.
2. Install the unit, sysusers, udev, modprobe and polkit files from [`packaging/`](packaging/README.md).
3. Write `/etc/rupsd/rupsd.yaml` (see [Initial setup](#initial-setup)).
4. `systemctl enable --now rupsd`

All the steps, the MQTT broker ACL, the NUT server, hooks and upgrades are in [docs/install.md](docs/install.md). Coming from NUT, see [docs/migration-from-nut.md](docs/migration-from-nut.md).

## Initial setup

Configuration is one YAML file, `/etc/rupsd/rupsd.yaml`:

```yaml
schema: 1
node: rack1

outputs:
  mqtt:
    host: 192.168.1.10
    port: 8883
    tls: true
    username: rupsd
    password_file: /etc/rupsd/mqtt.pass

actions:
  poweroff:
    enabled: false
    backend: logind

devices:
  server:
    power_value: 1
```

| Key | Required | Default | Description |
|---|---|---|---|
| `schema` | Yes | none | Config format version, `1`. |
| `node` | In Docker | hostname | Name of this host in MQTT topics and Home Assistant. |
| `outputs.mqtt.*` | No | off | Broker address, TLS and login. Without it rupsd still monitors and shuts down. |
| `actions.poweroff.enabled` | No | `false` | `false` is dry-run: rupsd logs what it would do and never powers off. |
| `actions.poweroff.backend` | No | `logind` | `logind`, or `command` with your own power-off command. |
| `devices.<name>` | No | none | Name for a UPS. With more than one, add `match: { hid: { port: "1-5" } }` or `vid`/`pid`. |
| `devices.<name>.power_value` | No | 1 | How many of the host's power supplies this UPS feeds. |

Every key, with bounds and whether it reloads live, is in the [settings reference](docs/settings.md).

> [!IMPORTANT]
> rupsd starts in dry-run and only leaves it when `actions.poweroff.enabled` is `true`, the power-off check passes and the state directory is persistent. Follow [Leaving dry-run](docs/install.md#leaving-dry-run) and test it in a maintenance window.

> [!TIP]
> `rupsd explain --config /etc/rupsd/rupsd.yaml --fixture ups.dump` shows every effective setting and where it came from: your file, a profile or the default.

## After setup

- `rupsd status` shows each UPS and the policy state. In Docker: `docker compose exec rupsd /rupsd status`.
- Home Assistant finds a device per UPS and one for the host, with sensors, the power-off check and the shutdown countdown.
- `rupsd command <device> --list` shows the commands your UPS offers (beeper, battery self-test). They're also buttons in Home Assistant.

## Documentation

- Install: [docs/install.md](docs/install.md)
- Settings: [docs/settings.md](docs/settings.md)
- Troubleshooting: [docs/TROUBLESHOOTING.md](docs/TROUBLESHOOTING.md)
- Contributing and adding a UPS: [docs/CONTRIBUTING.md](docs/CONTRIBUTING.md)
- Device coverage: [docs/devices.md](docs/devices.md)
- Migrating from NUT: [docs/migration-from-nut.md](docs/migration-from-nut.md)
- Reference (events, MQTT, hooks, NUT server): [docs/reference.md](docs/reference.md)

## License

MIT or Apache 2.0, at your option. See [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE).
