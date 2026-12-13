# Source

A NUT `usbhid-ups` debug log of a CyberPower "ST Series" (USB 0764:0501, bcdDevice 0x0001), NUT 2.7.4
with the CyberPower HID 0.4 subdriver. NUT never read the status
report 0x22 in this log. Read 2026-12-11. `nut-debug.log` is the text, verbatim (CR stripped).
Report descriptor 599 bytes.

`replay.dump` is what `cargo run -p rupsd-driver-hid --example import-nut`
makes of the log (tests/nut_import.rs checks it stays equal).

Redacted: nothing; the log has no serial (`unknown`), host or user name.
