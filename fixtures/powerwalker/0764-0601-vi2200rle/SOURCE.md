# Source

A NUT `usbhid-ups` debug log (`-DDDDD`) of a PowerWalker VI 2200 RLE
(USB 0764:0601, CyberPower's rack PID; USB manufacturer `1`, product
`2200R`, bcdDevice 0x0200), NUT 0.47 Generic HID driver in a Synology DSM
build with the CyberPower HID 0.6 subdriver and libusb 0.1. Read 2026-12-12. A
second log (NUT master, same descriptor) is not stored. `nut-debug.log`
is the captured text as is, CRLF line ends kept.
Report descriptor 739 bytes.

`replay.dump` is what `cargo run -p rupsd-driver-hid --example import-nut`
makes of the log (tests/nut_import.rs checks it stays equal).

Redacted: nothing. The serial string is the firmware's placeholder
`000000000000` (the importer drops it from the dump); the only other
serial is the PCI address of the host's USB controller.
