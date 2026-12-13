# Source

A NUT `usbhid-ups` debug log of a CyberPower EC850LCD (USB 0764:0501, bcdDevice 0x0001), NUT 2.8.3
with the CyberPower HID 0.83 subdriver; the UPS is device 4 of 8
NUT scanned. The log is a syslog capture dated 2025-04-26, read
2026-12-11. `nut-debug.log` is the unmodified log (rsyslog writes the tab after
NUT's timestamp as `#011`); `host` in its
first 1200 lines is a placeholder, not the real name.
Report descriptor 496 bytes.

`replay.dump` is what `cargo run -p rupsd-driver-hid --example import-nut`
makes of the log (tests/nut_import.rs checks it stays equal).

Redacted, each replaced by `REDACTED` cut or padded with `X` to the same
length:

- the serial of another USB device on the bus (`REDACTEDXXXXXXXX`);
- the host name (`REDAC`, 538 lines);
- the PIDs of the two usbhid-ups processes, of upsd (two) and of upsmon
  (`REDACT`);
- the user name upsmon logged in with (`REDAC@127.0.0.1`).
