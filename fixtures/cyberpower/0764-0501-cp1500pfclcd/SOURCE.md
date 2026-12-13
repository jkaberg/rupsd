# Source

A NUT `usbhid-ups` debug log of a CyberPower CP1500PFCLCD (USB 0764:0501, bcdDevice 0x0001), NUT 2.8.2
on macOS with the CyberPower HID 0.80 subdriver. Read 2026-12-11. `nut-debug.log` is the text, verbatim (CR stripped).
Report descriptor 439 bytes.

`replay.dump` is what `cargo run -p rupsd-driver-hid --example import-nut`
makes of the log (tests/nut_import.rs checks it stays equal).

Redacted: the serial number `000000000000` (replaced by `REDACTEDXXXX`, same
length) and the driver's PID (`REDA`, same length).
