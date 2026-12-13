# Source

Two NUT `usbhid-ups` debug logs of one Liebert PSI5 (1100 VA, 120 V,
24 V battery; USB 10af:0002, bcdDevice 0x0002, strings `Vertiv Co.` /
`Liebert PSI5`), NUT 2.8.1 development build (usbhid-ups 0.52, libusb
1.0) on Linux, debug level 4, reading USB interface 1 (the power-device
descriptor; interface 0 carries a short vendor descriptor) with polling
only. Read 2026-12-12. Report descriptor 662 bytes in both.

- `nut-debug.log` (Belkin/Liebert HID 0.19 subdriver) and
  `nut-debug-2.log` (Phoenixtec/Liebert HID 0.41 subdriver) are the
  driver's output only; the text around them is cut. The two differ in
  the subdriver and in a few readings.
- `replay.dump` and `replay-2.dump` are what
  `cargo run -p rupsd-driver-hid --example import-nut` makes of them
  (tests/nut_import.rs checks they stay equal).

Redacted: nothing; the unit's serial string reads all zeros.
