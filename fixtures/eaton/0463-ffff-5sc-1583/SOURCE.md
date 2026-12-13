# Source

A NUT `usbhid-ups` debug log of an Eaton 5SC 1500 (USB 0463:ffff,
bcdDevice 0x0100, firmware 04.02.0001), NUT 2.8.0 (usbhid-ups 0.47,
MGE HID 1.46 subdriver). Read 2026-12-12. Report descriptor
1583 bytes. The unit was faulted when the log was taken: output off and
a vendor alarm set.

`nut-debug.log` is the first 4109 lines of the log (CR stripped): the
start-up, the first full read and two quick updates; the rest repeats
the polling. `replay.dump` is what
`cargo run -p rupsd-driver-hid --example import-nut` makes of it
(tests/nut_import.rs checks it stays equal).

Redacted: the serial number (replaced by `REDACTEDXX`, same length).
