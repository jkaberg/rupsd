# Source

A NUT `usbhid-ups` debug log of an Eaton 9PX 2200 with a lithium battery
(USB 0463:ffff, bcdDevice 0x0202, firmware 01.08.13399), a NUT 2.8.5
development build (usbhid-ups 0.71, MGE HID 1.58 subdriver) on Linux.
Read 2026-12-12. The driver was set to ask for HID descriptor index 0,
so it read the complete 1156-byte report descriptor, the one a request
at index 0 returns.

`nut-debug.log` is the text, verbatim (CR stripped). `replay.dump` is
what `cargo run -p rupsd-driver-hid --example import-nut` makes of the
log (tests/nut_import.rs checks it stays equal).

Redacted: the serial numbers of this unit and of a second UPS in the
same NUT configuration (`REDACTEDXX`, same length) and the driver's
process id, in the text and in a `/proc` path (`X`, same length).
