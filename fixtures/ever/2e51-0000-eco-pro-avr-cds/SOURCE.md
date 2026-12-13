# Source

A NUT `usbhid-ups` debug run (debug level 3) of an EVER ECO PRO AVR CDS
(USB 2e51:0000, bcdDevice 0x0100, manufacturer string `EVER`, product
string `ECO PRO AVR CDS`), a 230 V / 50 Hz unit rated 1000 VA / 650 W
with a 24 V battery, on mains at full charge and no load. NUT 2.8.0
(usbhid-ups 0.47) on Debian. Read 2026-12-12. Report descriptor 1591
bytes, 81 Feature reports read.

`replay.dump` is what `cargo run -p rupsd-driver-hid --example import-nut`
makes of the run cut from the log at its driver output (from the banner
to the driver's exit). The log is not kept.

Redacted: the importer leaves the USB serial string out of the dump; no
report carries it. Nothing else needed redacting.
