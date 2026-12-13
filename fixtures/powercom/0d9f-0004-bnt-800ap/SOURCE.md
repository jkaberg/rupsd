# Source

Four NUT `usbhid-ups` debug runs (debug level 3 to 6) of a PowerCOM
BNT-800AP (USB 0d9f:0004, bcdDevice 0x0002, manufacturer string
`POWERCOM Co.,LTD`, product string `HID UPS Battery`), a 220 V / 50 Hz
unit with a 12 V battery, on mains at full charge. Read 2026-12-12.
Report descriptor 996 bytes, the same bytes as the RPT-800AP and
SPT-1000-II fixtures.

- `replay.dump`: NUT 2.8 development build (usbhid-ups 0.47) on an
  OpenWrt router, a shutdown run (`-k`) that reads every report at
  start; 232 V, 19 % load.
- `run2.dump`: the same build, a normal run; 228 V, 20 % load. The beeper
  control reads 3 (silenced) in this run and 2 in the others.
- `run3.dump`: NUT 2.8.0 (usbhid-ups 0.47) on a PC, a shutdown run;
  228 V, 17 %.
- `run4.dump`: NUT 2.8.0 on the PC, a normal run; 230 V, 17 %.

Each dump is what `cargo run -p rupsd-driver-hid --example import-nut`
makes of one run cut from the log at its driver output (from the banner
to the driver's exit). The logs are not kept: besides the serial they
carry host memory in NUT's over-long read buffers.

Redacted: the importer leaves the USB serial string out of every dump;
no report carries it. Nothing else needed redacting.
