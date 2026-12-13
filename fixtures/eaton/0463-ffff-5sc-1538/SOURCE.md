# Source

A NUT `usbhid-ups` debug log of an Eaton 5SC 750 (USB 0463:ffff,
bcdDevice 0x0100, firmware 01.10.0018), NUT 2.7.4 (usbhid-ups 0.41,
MGE HID 1.40 subdriver). Read 2026-12-12. Report descriptor
1538 bytes.

`nut-debug.log` is the driver's output only (CR stripped); the text
around it is cut. `replay.dump` is what
`cargo run -p rupsd-driver-hid --example import-nut` makes of the log
(tests/nut_import.rs checks it stays equal).

Redacted: the serial number (replaced by `REDACTEDXX`, same length).
