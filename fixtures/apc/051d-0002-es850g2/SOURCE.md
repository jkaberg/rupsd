# Source

A NUT `usbhid-ups` debug log of an APC Back-UPS ES 850G2 (product string `Back-UPS ES 850G2 FW:938.a2 .I USB FW:a2`; USB 051d:0002, bcdDevice 0x0090).
Captured with NUT 2.7.4, usbhid-ups 0.41, debug level 10, Linux; read 2026-12-12. Report descriptor 1049 bytes.

- `nut-debug.log`: the log, redacted.
- `replay.dump`: what `cargo run -p rupsd-driver-hid --example import-nut`
  makes of the log (tests/nut_import.rs checks it stays equal).

Redacted, each replaced by `REDACTED` cut or padded with `X` to the same
length:

- the serial number (`REDACTEDXXXX`, 12 characters, also in the `ups.serial` SETINFO line).

The log ends where the capture was cut (`/// ... ///`).
