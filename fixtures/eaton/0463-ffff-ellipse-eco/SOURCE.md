# Source

A NUT `usbhid-ups` debug log of an Eaton Ellipse ECO 650 (USB 0463:ffff,
bcdDevice 0x0100), a NUT 2.8.0 development build (usbhid-ups 0.50,
MGE HID 1.46 subdriver) on Linux. Read 2026-12-12. Report descriptor
909 bytes.

`nut-debug.log` is the driver's output and the command that started it
(CR stripped); the text around it is cut. `replay.dump` is what
`cargo run -p rupsd-driver-hid --example import-nut` makes of the log
(tests/nut_import.rs checks it stays equal).

Redacted: the serial number (replaced by `REDACTEDX`, same length).
