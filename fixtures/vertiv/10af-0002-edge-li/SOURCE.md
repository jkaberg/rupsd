# Source

A NUT `usbhid-ups` debug log of a Vertiv Edge LI (1500 VA, 230 V, 48 V
lithium battery; USB 10af:0002, bcdDevice 0x0200, strings `Vertiv Co.` /
`Vertiv Edge LI`), NUT 2.8.4 development build (usbhid-ups 0.69,
Belkin/Liebert HID 0.22 subdriver, libusb 0.1) on Linux, debug level 3,
reading USB interface 1 (the power-device descriptor). Late in the run
the report reads fail with protocol errors. Read 2026-12-12. Report
descriptor 662 bytes, the same bytes as the PSI5's.

`nut-debug.log` is the driver's output only; the text around it is cut.
`replay.dump` is what
`cargo run -p rupsd-driver-hid --example import-nut` makes of the log
(tests/nut_import.rs checks it stays equal).

Redacted: the serial string is replaced by `REDACTED` and the configured
UPS name by `ups` throughout.
