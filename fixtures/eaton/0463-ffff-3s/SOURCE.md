# Source

A NUT `usbhid-ups` debug log of an Eaton 3S 700 (USB 0463:ffff,
bcdDevice 0x0100), NUT 2.8.4 (usbhid-ups 0.67, MGE HID 1.55 subdriver)
on Linux. Read 2026-12-12. Report descriptor 926 bytes.

`nut-debug.log` is the driver's output only (CR stripped); the text
around it is cut. `replay.dump` is what
`cargo run -p rupsd-driver-hid --example import-nut` makes of the log
(tests/nut_import.rs checks it stays equal).

Redacted: nothing; the unit's serial string reads `Blank`.
