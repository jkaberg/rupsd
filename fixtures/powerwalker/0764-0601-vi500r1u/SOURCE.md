# Source

A NUT `usbhid-ups` debug log (`-DDDDDD`) of a PowerWalker VI 500 R1U
(USB 0764:0601, CyberPower's rack PID; USB manufacturer `1`, product
`500R`, bcdDevice 0x0200), NUT 2.7.4.11002.11-11013-gb249c99d1
(development iteration after 2.7.4, Generic HID 0.60, CyberPower HID 0.82)
on Raspbian. Read 2026-12-12. `nut-debug.log` is the captured text as
is: the command line, the
driver output, then the `upsc`-style dump, CRLF line ends kept.
Report descriptor 739 bytes (not the same bytes as the VI 2200 RLE's).

`replay.dump` is what `cargo run -p rupsd-driver-hid --example import-nut`
makes of the log (tests/nut_import.rs checks it stays equal).

Redacted: nothing. The serial string is the firmware's placeholder
`000000000000` (the importer drops it from the dump).
