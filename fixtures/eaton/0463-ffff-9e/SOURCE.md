# Source

A NUT `usbhid-ups` debug log of an Eaton 9E 2000 (USB 0463:ffff,
bcdDevice 0x0202; this unit reports its product string as `unknown`,
the 2000 VA rating comes from its descriptor), NUT 2.8.0 (usbhid-ups
0.47, MGE HID 1.46 subdriver). Read 2026-12-12. Report
descriptor 2053 bytes.

`nut-debug.log` is the text, verbatim (CR stripped). `replay.dump` is
what `cargo run -p rupsd-driver-hid --example import-nut` makes of the
log (tests/nut_import.rs checks it stays equal).

Redacted: the host kernel string in the USB host controllers'
manufacturer lines (`REDACTEDXXXXXXXXXXXX`), the host controllers' PCI
addresses shown as their serials (`REDACTEDXXXX`) and the serial of
another USB device on the bus (`REDACTEDXXXXXXXXXXXX`), all same length.
