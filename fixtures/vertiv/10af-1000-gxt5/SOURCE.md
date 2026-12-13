# Source

Two NUT `usbhid-ups` debug logs of one Vertiv GXT5 (230 V mains, a
string of three 12 V batteries; USB 10af:1000, bcdDevice 0x0000,
strings `Vertiv` / `GXT5`), NUT 2.8.5 (usbhid-ups 0.71, Belkin/Liebert
HID 0.23 subdriver, libusb 1.0) on 32-bit ARM Linux. Read 2026-12-12.
Report descriptor 504 bytes in both.

- `nut-debug.log` (debug level 4) and `nut-debug-2.log` (debug level 6,
  a build with a local match entry for the PID) are the driver's output
  only.
- `replay.dump` and `replay-2.dump` are what
  `cargo run -p rupsd-driver-hid --example import-nut` makes of them
  (tests/nut_import.rs checks they stay equal).

Redacted: the serial string was already replaced by
`<REDACTED-SERIAL>`; its hex bytes in the string dump of the second log
are replaced by `REDACTED`, and the process ids by `REDACTED`.
