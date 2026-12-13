# Source

A NUT `usbhid-ups` debug log (`-DDDDDD`) of a CyberPower OR2200LCDRT2U
(USB 0764:0601, bcdDevice 0x0200, 120 V), NUT 2.8.0 (Generic HID 0.47)
with the CyberPower HID 0.6 subdriver. Read 2026-12-12. `nut-debug.log`
is the captured text: some notes on how it was run, the driver output,
then the `upsc` dump.
Report descriptor 656 bytes.

`replay.dump` is what `cargo run -p rupsd-driver-hid --example import-nut`
makes of the log (tests/nut_import.rs checks it stays equal).

Redacted: nothing. The unit reports serial `unknown`.
