# Contributing to rupsd

Thanks for helping. The most useful contribution is a profile for a UPS rupsd does not read well yet, together with a dump of the device.

## Reporting a device

Open a [device support issue](https://github.com/jkaberg/rupsd/issues/new?template=02-device-support.yml) and attach the output of `rupsd dump --out ups.dump`, taken with the UPS plugged in, along with what the UPS display or vendor software shows at the same time. Serial numbers are redacted by default; check the file before you post it.

## Adding a profile

See [profiles/README.md](../profiles/README.md) for the layout, the rules and the style. In short: put the dump under `fixtures/<brand>/<vid>-<pid>-<model>/`, write `profiles/<brand>/<id>.yaml` with only what differs from the generic mapping, and run the tests. No code change is needed; the profiles are embedded at build time.

## Workspace layout

```
crates/
  types/        shared types and the seam traits (Driver, Connection,
                Action, Output)
  model/        canonical variables, profiles, settings resolution,
                status derivation; no driver specifics
  policy/       sources, policy engine, guards, shutdown commit
                (pure: no I/O, time injected)
  driver-hid/   USB HID driver: descriptor parser, patches, report
                codec, transports (USB, replay, simulator), discovery
  action-host/  host power-off (logind, command) and hooks
  output-mqtt/  MQTT topics and Home Assistant discovery
  output-nut/   read-only NUT protocol server
  rupsd/        the binary: daemon, control socket, CLI
profiles/       YAML device database
fixtures/       device dumps replayed in tests
packaging/      systemd, Docker, udev, modprobe and polkit files
fuzz/           cargo-fuzz targets for the parser and codec
```

Each crate's package name is its directory with a `rupsd-` prefix (`crates/driver-hid` is `rupsd-driver-hid`), so `cargo test -p rupsd-driver-hid` runs one crate.

Dependency rules:

- The core (`rupsd-types`, `rupsd-model`, `rupsd-policy`) depends on no I/O crate and on no driver, action or output crate.
- Each driver, action and output crate depends on the core only, never on another implementation crate, and owns its I/O crate (`nusb` only in `rupsd-driver-hid`, `zbus` only in `rupsd-action-host`, `rumqttc` and `rustls` only in `rupsd-output-mqtt`).
- Only `rupsd` wires implementations together.

## Checks

CI runs these on every push and pull request; run them before you open one:

```sh
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
python3 scripts/ci/checks.py all
```

`checks.py` enforces what cargo cannot:

- **agnostic**: non-test code in `crates/*/src` names no vendor ID or vendor name from the profile database. Device knowledge belongs in profiles.
- **protocol**: the core crates mention no protocol or integration (`hid`, `usb`, `mqtt`, `logind`, `nut`, ...).
- **deps**: the dependency rules above.
- **contracts**: every event emitted in code is listed in [docs/reference.md](reference.md#events), and every listed event is emitted or marked reserved. Add a row to the table there when you add an event.

Exceptions go in `scripts/ci/exemptions.txt`, one per line, each with a comment saying why.

A scheduled CI job also runs the fuzz targets and Miri on the HID parser.

## Commits

[Conventional Commits](https://www.conventionalcommits.org/) (`feat:`, `fix:`, `docs:`, ...), a subject of at most 50 characters, and a body that says why. Tests first where it makes sense.

## Pull requests

Fill in the pull request template. Changes to the driver, a profile or shutdown need redacted debug logs from a real UPS showing the change working. If AI tools helped write the change, say so, and make sure you understand and have tested every line.

## Releases

Bump `version` in the root `Cargo.toml`, commit, and push a tag `v<version>`. The release workflow checks the tag matches, builds the binaries for x86_64 and aarch64 (glibc and static musl), publishes them with checksums on the GitHub release and pushes the multi-arch image to `ghcr.io/jkaberg/rupsd`.
