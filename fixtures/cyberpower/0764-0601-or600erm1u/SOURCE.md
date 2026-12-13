# Source

A NUT `usbhid-ups` debug log (`-DDDDD`) of a CyberPower OR600ERM1U
(USB 0764:0601, bcdDevice 0x0200), NUT 2.8.0 (Generic HID 0.47) with the
CyberPower HID 0.6 subdriver. Read 2026-12-12. `nut-debug.log` is the
captured text: the driver output, then the `upsc` dump.
Report descriptor 752 bytes.

`replay.dump` is what `cargo run -p rupsd-driver-hid --example import-nut`
makes of the log (tests/nut_import.rs checks it stays equal).

Redacted, each replaced by `REDACTED` padded with `X` to the same
length: the UPS serial number (`REDACTEDXXXX`, 8 lines).
