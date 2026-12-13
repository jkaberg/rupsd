# Source

A NUT `usbhid-ups` debug log (`-k -DDD`, debug level 3) of a PowerWalker
VFI 2000 RT HID, an online unit rated 2000 VA / 1800 W (USB 06da:ffff,
bcdDevice 0x0106, manufacturer `PPC`, product `HID UPS`), NUT 2.7.4
(Generic HID driver 0.41, libusb 0.1). Read 2026-12-12. Report
descriptor 1662 bytes.

- `nut-debug.log`: the driver's output as captured, from its banner to
  `upsdrv_cleanup`; the text around it is cut. The run is a `-k`
  (power-off) request: after the reads it sends the start and shutdown
  delays; the log does not show whether the unit acted on them. CRLF
  line ends kept.
- `replay.dump`: what `cargo run -p rupsd-driver-hid --example import-nut`
  makes of the log (tests/nut_import.rs checks it stays equal).

Redacted: the UPS serial number (replaced by `REDACTEDXXXXXXX`, same
length; the importer drops it from the dump anyway).
