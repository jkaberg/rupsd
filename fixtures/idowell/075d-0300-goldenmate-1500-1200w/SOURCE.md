# Source

A NUT `usbhid-ups` debug log of a GoldenMate 1500 VA / 1200 W LiFePO4
UPS (USB 075d:0300, bcdDevice 0x0001, strings `-BMS-` /
`Smart-Battery`), NUT 2.8.5 development build (usbhid-ups 0.73, iDowell
HID 0.21 subdriver, libusb 1.0) on 64-bit Linux, debug level 4, on mains
at full charge with the interrupt pipe in use. Read 2026-12-12. Report
descriptor 270 bytes, the same bytes as the 1000 W unit's.

`nut-debug.log` is the text, verbatim (CR stripped), from the command
line to the driver's exit on Ctrl-C after about 32 s. `replay.dump` is
what `cargo run -p rupsd-driver-hid --example import-nut` makes of it
(tests/nut_import.rs checks it stays equal). Input report 0x02 came
from the interrupt pipe every 2 s; its first data byte (declared
constant padding) changes on every read, the rest stays
`64 00 00 00 00`.

Redacted:

- the serial number string (`REDACTED`), which was already partly
  masked; the reports carry only its string index;
- the configured UPS name (`REDACTEDXXXXXXX`, 15 characters, every
  occurrence) and description (`REDACTED`);
- the driver's process id (`REDACTED`).
