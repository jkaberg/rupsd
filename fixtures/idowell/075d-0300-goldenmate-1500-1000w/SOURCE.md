# Source

A NUT `usbhid-ups` debug log of a GoldenMate 1500 VA / 1000 W LiFePO4
UPS (USB 075d:0300, bcdDevice 0x0001, strings `-BMS-` /
`Smart-Battery`), NUT 2.8.4 development build (usbhid-ups 0.69, iDowell
HID 0.2 subdriver, libusb 1.0) on 64-bit Linux, debug level 6, on mains
at full charge, run in its one-loop data dump mode. Read 2026-12-12.
Report descriptor 270 bytes, the same bytes as the 1200 W unit's.

`nut-debug.log` is the text, verbatim (CR stripped), from the driver's
start to its exit, with the values it dumped. `replay.dump` is what
`cargo run -p rupsd-driver-hid --example import-nut` makes of it
(tests/nut_import.rs checks it stays equal).

Redacted:

- the serial number string (`REDACTED`), which was already masked; the
  reports carry only its string index;
- the configured UPS name (`REDA`, 4 characters, every occurrence) and
  description (`REDACTED`).
