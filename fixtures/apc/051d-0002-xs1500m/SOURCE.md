# Source

A NUT `usbhid-ups` debug log of an APC Back-UPS XS 1500M (product string `Back-UPS XS 1500M FW:947.d7 .D USB FW:d7`, a 120 V unit; USB 051d:0002, bcdDevice 0x0090).
Captured with NUT 2.8.2, usbhid-ups 0.53, debug level 6, macOS (libusb 1.0.27); read 2026-12-12. Report descriptor 1049 bytes.

- `nut-debug.log`: the log, redacted.
- `replay.dump`: what `cargo run -p rupsd-driver-hid --example import-nut`
  makes of the log (tests/nut_import.rs checks it stays equal).

Redacted, each replaced by `REDACTED` cut or padded with `X` to the same
length:

- the serial number (`REDACTEDXXXX`, 12 characters, every occurrence);
- the serial string of another USB device on the bus (`REDACT`, 6 characters).

The log is the command line, the driver's output and its closing
variable dump.
