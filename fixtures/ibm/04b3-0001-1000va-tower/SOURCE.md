# Source

A NUT `usbhid-ups` debug log of an IBM 1000VA/750W Tower UPS (USB
04b3:0001, bcdDevice 0x0100, manufacturer string `IBM`), a 120 V / 60 Hz
unit, NUT 2.8.2-119 (usbhid-ups 0.53, MGE HID 1.46 subdriver), run under
a debugger. Read 2026-12-12. Report descriptor 1633 bytes, the Eaton/MGE
layout but not byte-identical to any `fixtures/eaton/` descriptor.

The log is partial: the driver crashed on its first update after the
start-up reads. `nut-debug.log` keeps the text up to that point (the
first line is the debugger's run command); the crash report and
backtrace after it are cut. Every report read comes from the start-up
walk before the crash. `replay.dump` is what
`cargo run -p rupsd-driver-hid --example import-nut` makes of the log
(tests/nut_import.rs checks it stays equal). Report 0xff holds a short
read (4 bytes for 33 expected); 0xfe was never read.

Redacted, each replaced by `REDACTED` cut or padded with `X` to the same
length:

- the serial number (`REDACTE`, 7 characters, every occurrence);
- the host name in the configured description (`REDACTE`);
- the configured UPS name (`REDACT`, every occurrence);
- the service user name (`REDACTE`).
