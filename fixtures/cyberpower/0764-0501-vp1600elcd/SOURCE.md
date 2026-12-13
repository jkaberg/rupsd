# Source

A NUT `usbhid-ups` debug log of a CyberPower VP1600ELCD (USB 0764:0501, bcdDevice 0x0001), NUT 2.8.4
with the CyberPower HID 0.84 subdriver; the start with a good
descriptor (without the 8 garbage bytes that some captures prepend). Read
2026-12-11. `nut-debug.log` is the log, verbatim.
Report descriptor 560 bytes.

`replay.dump` is what `cargo run -p rupsd-driver-hid --example import-nut`
makes of the log (tests/nut_import.rs checks it stays equal).

Redacted: nothing; the log has no serial (`unknown`), host or user name.
