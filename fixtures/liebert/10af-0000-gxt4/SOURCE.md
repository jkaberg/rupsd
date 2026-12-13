# Source

A NUT `usbhid-ups` debug log of a Liebert GXT4 with a 48 V battery
(USB 10af:0000, bcdDevice 0x0000, strings `Vertiv Co.` / `Liebert GXT4`),
NUT 2.7.4 (usbhid-ups 0.41, Belkin/Liebert HID 0.17 subdriver) on Linux,
debug level 5, run with `-k` (the shutdown request, which the unit
refused). Read 2026-12-12. Report descriptor 505 bytes.

`nut-debug.log` is the driver's output only; the text around it is cut.
`replay.dump` is what
`cargo run -p rupsd-driver-hid --example import-nut` makes of the log
(tests/nut_import.rs checks it stays equal).

Redacted: the serial string is replaced by `REDACTED`, and a line of
commentary typed into the middle of the output is cut.
