# Source

A NUT `usbhid-ups` debug log of an APC Smart-UPS 3000 (product string `Smart-UPS_3000 FW:UPS 06.0 / ID=1027`; USB 051d:0003, bcdDevice 0x0001).
Captured with NUT 2.8.1.1, usbhid-ups 0.52, debug level 3, FreeBSD (libusb 1.0); read 2026-12-12. Report descriptor 452 bytes.

- `nut-debug.log`: the log, redacted.
- `replay.dump`: what `cargo run -p rupsd-driver-hid --example import-nut`
  makes of the log (tests/nut_import.rs checks it stays equal).

Redacted, replaced by `REDACTED` padded with `X` to the same length:

- the serial number (`REDACTEDXXXX`, 12 characters).

The log holds no host names, paths or UUIDs, and no prose besides the
driver's own output. The only user name is the driver's service account.
