# Source

A NUT `usbhid-ups` debug log of an APC Back-UPS XS 1400U (product string `Back-UPS XS 1400U  FW:926.T1 .I USB FW:T1`, a 230 V unit; USB 051d:0002, bcdDevice 0x0106).
Captured with NUT 2.7.4, usbhid-ups 0.41, debug level 3, Linux; read 2026-12-12. Report descriptor 1028 bytes.

- `nut-debug.log`: the log, redacted.
- `replay.dump`: what `cargo run -p rupsd-driver-hid --example import-nut`
  makes of the log (tests/nut_import.rs checks it stays equal).

Redacted, each replaced by `REDACTED` cut or padded with `X` to the same
length:

- the serial number (`REDACTEDXXXX`, 12 characters);
- the user and host name of the shell prompt on line 1 (`REDAC`, 5 characters).

NUT 2.7.4 logs 98 and 102 for Input.Voltage (0x31) and
Input.ConfigVoltage (0x30), the low 7 bits of the 226 and 230 the unit
sent; the dump keeps the bytes.
