# Source

A NUT `usbhid-ups` debug log of a KSTAR unit with product string
`UPS HI` (USB 09d6:0001, bcdDevice 0x0110, manufacturer string `KSTAR`),
a 220 V / 50 Hz unit with a 12 V battery, NUT 2.8.4 (usbhid-ups 0.67,
MGE HID 1.55 subdriver forced) on Linux. Read 2026-12-12. Report
descriptor 655 bytes: a flat Power Device layout with no vendor page.

`nut-debug.log` is the text, verbatim (CR stripped), from the shell
prompt to the driver's exit. `replay.dump` is what
`cargo run -p rupsd-driver-hid --example import-nut` makes of the log
(tests/nut_import.rs checks it stays equal). Three later 6-byte reads
of report 0x0f (`0f dc 05 00 20 1c`) came from the interrupt pipe: Input
report 0x0f, RemainingCapacity 1500 and RunTimeToEmpty 7200 s. The
importer keeps one snapshot per report id and the polled 31-byte
Feature 0x0f wins, so the replay has no runtime. Whether the device
answers GET_REPORT for Input 0x0f is unverified. The first device
listed is a USB root hub, not the UPS.

Redacted, each replaced by `REDACTED` cut or padded with `X` to the same
length:

- the serial number (`REDAC`, 5 characters, every occurrence);
- the host name in the shell prompt (`REDACTEDX`);
- the configured UPS name (`REDACTEDXX`, every occurrence);
- the driver command tracking UUID (`REDACTEDXXXXXXXXXXXXXXXXXXXXXXXXXXXX`,
  every occurrence).
