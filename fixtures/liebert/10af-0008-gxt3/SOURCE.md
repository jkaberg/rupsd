# Source

A NUT `usbhid-ups` debug log of a Liebert GXT3 with a 72 V battery
(USB 10af:0008, strings `Emerson Network Power` / `Liebert GXT3`), NUT
2.7.2.5 (usbhid-ups 0.38, Belkin HID 0.17 subdriver), debug level 3.
Read 2026-12-12. Report descriptor 260 bytes.

`nut-debug.log` is the driver's output only; the text around it is cut.
`replay.dump` is what
`cargo run -p rupsd-driver-hid --example import-nut` makes of the log
(tests/nut_import.rs checks it stays equal).

Redacted: nothing inside the driver's output; the unit's serial string
appears only in the cut text around it.
