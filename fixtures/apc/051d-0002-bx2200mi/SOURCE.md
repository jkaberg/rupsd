# Source

Two NUT `usbhid-ups` debug logs (debug level 4) of an APC Back-UPS
BX2200MI (USB 051d:0002, bcdDevice 0x0001), read 2026-12-11.

- `nut-debug.log`: NUT 2.8.4 (usbhid-ups 0.67) on Linux, libusb. Report
  descriptor 745 bytes.
- `nut-debug-windows.log`: NUT 2.8.5 (usbhid-ups 0.71) on Windows with the
  WinHID backend, same unit. NUT builds the descriptor from the Windows
  HID caps here (2390 bytes, "synthesized descriptor"), so it is a
  different view of the same device, not the bytes the firmware sends.
- `replay.dump` and `replay-windows.dump`: what
  `cargo run -p rupsd-driver-hid --example import-nut` makes of the two
  logs (tests/nut_import.rs checks they stay equal; `replay-windows.dump`
  adds three header comments after the importer's, which that test
  allows).

**`replay-windows.dump` is not a source of truth for status.** The
synthesized descriptor puts the PresentStatus bits of reports 0x16 and
0x7a in another order than the firmware's. Replayed, the same byte reads
on battery, charging and discharging while the unit was on line at
100 %. The fixture walk may select a profile for it, but no test takes a
status from it; its other values equal the Linux dump's.

Redacted: the serial numbers (replaced by `REDACTEDXXXX`, same length), the
Windows install path and process id (replaced by `REDACTED`) and the
Windows HID instance segment of the device path (`REDACTEDXXXXXXXX`, same
length).

The Linux log shows short reads of reports 16, 7a and e3 (`Report[err]`
after `expected 5 bytes, but got 3`); the dump keeps the bytes the device
sent, not NUT's zero-padded copies. Nothing else was changed; the
Windows log keeps its CRLF line ends and the cp850 mojibake of the original.
