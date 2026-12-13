# Source

A NUT `usbhid-ups` debug log (`-DD`) of an Eaton 9PX (USB 0463:ffff,
bcdDevice 0x0202), NUT 2.8.5 (usbhid-ups 0.71, MGE HID 1.58 subdriver),
read 2026-12-11.

No report descriptor hex and no report bytes: at `-DD` NUT logs only
`Report Descriptor size = 1156` (after the declared 4703 bytes failed) and
185 decoded `Path:` lines. The importer drops every path (no report to
pair it with), so there is no `replay.dump`; the log is kept for the
values NUT decoded and as a test of that case (tests/nut_import.rs).

Redacted: the serial number (replaced by `REDACTEDXX`, same length), the host kernel string in the USB host controller's
manufacturer line and the process id (replaced by `REDACTED`), and the
host controller's PCI address shown as its serial (`REDACTEDXXXX`, same
length).
