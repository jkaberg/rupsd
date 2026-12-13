# Source

A NUT `usbhid-ups` debug log (debug level 3, started by `upsdrvctl`) of a
CyberPower PR3000ELCDSL (USB 0764:0601, bcdDevice 0x0200, 230 V, 48 V
battery), NUT 2.8.4 (Generic HID 0.67) with the CyberPower HID 0.84
subdriver on Debian 12. Read 2026-12-12. `nut-debug.log` is the
captured text, terminal broadcast messages included.
Report descriptor 692 bytes.

`replay.dump` is what `cargo run -p rupsd-driver-hid --example import-nut`
makes of the log (tests/nut_import.rs checks it stays equal).

Redacted, each replaced by `REDACTED` cut or padded with `X` to the same
length:

- the UPS serial number (`REDACTEDXXXX`, 5 lines);
- the host name (`REDACTE`, 2 lines: a shell prompt and a broadcast
  message).
