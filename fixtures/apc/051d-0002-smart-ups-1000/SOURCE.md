# Source

A NUT `usbhid-ups` debug log of an APC Smart-UPS 1000 (product string `Smart-UPS 1000 FW:600.3.I USB FW:1.5`; USB 051d:0002, bcdDevice 0x0006).
Captured with NUT 2.7.4, debug level 6, Linux; read 2026-12-12. Report descriptor 1040 bytes.

- `nut-debug.log`: the log, redacted.
- `replay.dump`: what `cargo run -p rupsd-driver-hid --example import-nut`
  makes of the log (tests/nut_import.rs checks it stays equal).

Redacted, each replaced by `REDACTED` cut or padded with `X` to the same
length:

- the serial number (`REDACTEDXXXX`, 12 characters).

The capture is cut (`--skip--`): it holds the full descriptor but only
nine report reads, so charge and runtime are missing (the fixture walk
lists them in `LOG_GAPS`). Use it for selection only.
