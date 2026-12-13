# Source

A NUT `usbhid-ups` debug log of an APC Back-UPS ES 650Y-IND (product string `Back-UPS ES 650Y-IND FW:895.m2.I USB FW:m2`, 230 V; USB 051d:0002, bcdDevice 0x0006).
Captured with NUT 2.8.1, usbhid-ups 0.52, debug level 4, Linux; read 2026-12-12. Report descriptor 1149 bytes.

- `nut-debug.log`: the log, redacted.
- `replay.dump`: what `cargo run -p rupsd-driver-hid --example import-nut`
  makes of the log (tests/nut_import.rs checks it stays equal).

Redacted, each replaced by `REDACTED` cut or padded with `X` to the same
length:

- the serial number (`REDACTEDXXXX`, 12 characters).

The driver stops after report 0x0c overflows (`Can't retrieve Report
0c`). Input.Voltage (0x20) is declared 32 bit and arrives as 3 bytes;
the dump keeps the 3 bytes the device sent.
