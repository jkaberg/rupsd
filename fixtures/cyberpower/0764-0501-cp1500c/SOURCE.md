# Source

A NUT `usbhid-ups` debug log of a CyberPower " CP 1500C" (USB 0764:0501,
bcdDevice 0x0001), NUT 2.8.3.523 with the CyberPower HID 0.84 subdriver.
The log holds the descriptor and identity but no value reads. Read
2026-12-11. `nut-debug.log` is the driver's output only (CR stripped); the text
around it is cut.
Report descriptor 387 bytes.

`replay.dump` is what `cargo run -p rupsd-driver-hid --example import-nut`
makes of the log (tests/nut_import.rs checks it stays equal).

Redacted: the NUT command tracking UUID (two lines,
`REDACTEDXXXXXXXXXXXXXXXXXXXXXXXXXXXX`, same length). The log has no
serial (`unknown`), host or user name.
