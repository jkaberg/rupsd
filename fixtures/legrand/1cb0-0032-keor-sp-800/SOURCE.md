# Source

Two NUT `usbhid-ups` debug logs of one Legrand Keor SP 800 (230 V /
50 Hz, 800 VA, 12 V battery; USB 1cb0:0032, bcdDevice 0x0100, strings
`Legrand` / `Legrand UPS` with trailing spaces, no serial), NUT 2.8.5
development build (usbhid-ups 0.72, Legrand HID 0.2 subdriver, libusb
1.0) on 64-bit Linux, debug level 5, polling only. Read 2026-12-12.
Report descriptor 825 bytes in both.

- `nut-debug.log` is one run on mains, from the driver's start to its
  exit, verbatim (CR stripped). `replay.dump` is what
  `cargo run -p rupsd-driver-hid --example import-nut` makes of it.
- `nut-debug-powerfail.log` is one run that starts on mains and loses
  it at about 70 s (status report 0x32 goes from `00 00 19` to
  `00 00 28`); the unit then runs on battery until a full read at 190 s.
  The log is cut before the next poll at 196 s, where 0x32 reads
  `00 00 19` again and nothing else is read, so the importer, which
  keeps the last read of each report, gives one on-battery snapshot:
  `powerfail.dump`. The text after the cut, about 280 lines, holds
  only status polls back on mains (Charging set) and ends without the
  driver's exit.
- `powerfail.dump` is not purely on battery. The driver re-read only
  some reports after start-up (0x01, 0x03, 0x04, 0x06, 0x09, 0x18,
  0x1b, 0x1e, 0x20, 0x34, 0x35, 0x38, and 0x32 on every poll); every
  other report was read once, at start-up on mains, among them 0x11
  (beeper), 0x19 and 0x1c (both frequencies), 0x21, 0x22, 0x23, 0x30,
  0x31 (PowerSummary input voltage), 0x46 and 0x47 (output current and
  active power at 11 % load). Values from those are mains reads.
- tests/nut_import.rs checks both dumps stay equal to their import.

Redacted:

- the configured UPS name (`REDACTE`, 7 characters, every occurrence)
  and the driver's process id (`REDACTED`), in both logs;
- the driver command tracking UUID in `nut-debug.log`
  (`REDACTEDXXXXXXXXXXXXXXXXXXXXXXXXXXXX`, every occurrence).
