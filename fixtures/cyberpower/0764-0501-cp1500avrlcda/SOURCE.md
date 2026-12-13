# Source

A NUT `usbhid-ups` debug log (debug level 3) of a CyberPower
CP1500AVRLCDa (USB 0764:0501, bcdDevice 0x0200), NUT 2.7.4 with the
CyberPower HID 0.4 subdriver, read 2026-12-11. `nut-debug.log` is the log
part of the text, as received; it keeps the stray first line, the CRLF line
ends, the Markdown bold markers and the scan of a USB hub before the UPS.
Report descriptor 510 bytes.

`replay.dump` is what `cargo run -p rupsd-driver-hid --example import-nut`
makes of the log (tests/nut_import.rs checks it stays equal).

Redacted: the serial number (replaced by `REDACTEDXXXX`, same length).
