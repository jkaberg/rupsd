# Source

A NUT `usbhid-ups` debug log of a Minuteman ED2000RM2U (USB 05dd:a011,
bcdDevice 0x0000, strings `Minuteman` / `MINUTEMAN UPS`), NUT 2.8.4
development build (usbhid-ups 0.70, Delta UPS HID 0.6 subdriver, libusb
0.1) on Linux. Read 2026-12-12. Report descriptor 1028 bytes.

`nut-debug.log` is the driver's output only; the text around it is cut.
`replay.dump` is what
`cargo run -p rupsd-driver-hid --example import-nut` makes of the log
(tests/nut_import.rs checks it stays equal). Its `INPUT 32` line and
the `NUT Input 32` lines come from one spurious interrupt packet
(`32 64 00 00`), not from the unit's status.

Redacted: the shell prompt line before the driver's output (host and
user name) is cut, and the configured UPS name is replaced by `ups`
throughout. The unit sends no serial string; nothing else needed
redacting.
