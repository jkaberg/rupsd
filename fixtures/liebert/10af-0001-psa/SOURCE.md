# Source

A NUT `usbhid-ups` debug log of a Liebert PowerSure PSA with a 24 V
battery (USB 10af:0001, bcdDevice 0x0014, strings
`Emerson Network Power` / `LiebertPSA`), NUT 2.8.5-rc8 development build
(usbhid-ups 0.71, Belkin/Liebert HID 0.23 subdriver, libusb 1.0) on
Linux, debug level 5. Read 2026-12-12. Report descriptor 388 bytes.

`nut-debug.log` is the driver's output only. `replay.dump` is what
`cargo run -p rupsd-driver-hid --example import-nut` makes of the log
(tests/nut_import.rs checks it stays equal).

Redacted: the process ids are replaced by `REDACTED`. The unit's serial
string is blank (spaces).
