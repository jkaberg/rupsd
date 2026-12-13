# Source

Two NUT `usbhid-ups` debug logs (`-DDDD`, debug level 4) of a PowerWalker
VI 3000 RT HID, an online unit with a 72 V battery and two switchable
outlet groups, LS1 and LS2 (USB 06da:ffff, bcdDevice 0x0014,
manufacturer `PPC`, product `HID UPS`), NUT 2.8.0.1 (Generic HID driver
0.49, libusb 1.0). Read 2026-12-12. Report descriptor 1365 bytes. The
same capture holds four driver runs, one per output state; two are kept.

- `nut-debug.log`: all output on, both outlet groups on. The unit
  dropped off the bus at 0.318 s ("No such device") and the driver
  reconnected at 2.319 s; the log is cut there, at 2.3 s, so the dump
  holds the reads before the drop. After the reconnect (not kept) the
  first reads gave 0 for input, output and battery voltage, frequencies
  and runtime while the status still read on line.
- `nut-debug-standby.log`: the UPS in standby, all output off (both
  outlet groups' `PresentStatus.SwitchOnOff` read 0,
  `PowerSummary.PresentStatus.Good` reads 0); the whole run, stopped by
  hand. Output voltage and frequency read 0.
- `replay.dump` and `replay-standby.dump`: what
  `cargo run -p rupsd-driver-hid --example import-nut` makes of the two
  logs (tests/nut_import.rs checks they stay equal).

CRLF line ends kept. Redacted: the UPS serial number and another USB
device's serial (each replaced by `REDACTEDXXXX`, same length; the
importer drops the serial from the dumps). The shell prompt lines around
the runs (user and host name) are cut.
