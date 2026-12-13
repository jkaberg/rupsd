# Source

A NUT `usbhid-ups` debug log (`-DDD`, debug level 3) of a Salicru SPS
SOHO+ 500 VA (USB 06da:ffff, bcdDevice 0x0003, manufacturer `PPC`,
product `Offline UPS`, no serial string), NUT 2.7.4 (Generic HID driver
0.41, Phoenixtec/Liebert HID 0.3 subdriver, libusb 0.1). Read 2026-12-12.
Report descriptor 495 bytes, byte-identical to the PowerWalker VI 1200
SHL's (`fixtures/powerwalker/06da-ffff-vi-1200-shl/`).

- `nut-debug.log`: the driver's output as captured, from its banner to
  the last poll (about 60 s); the text around it is cut. CRLF line ends
  kept.
- `replay.dump`: what `cargo run -p rupsd-driver-hid --example import-nut`
  makes of the log (tests/nut_import.rs checks it stays equal).

`UPS.Flow.[4].ConfigApparentPower` reads 2 here (5 on the VI 1200 SHL);
it is not the rating in VA.

Redacted: nothing; the log holds no serial, host or user name.
