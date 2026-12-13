# Source

Two NUT `usbhid-ups` debug runs of a PowerCOM RPT-800AP (USB 0d9f:0004,
bcdDevice 0x0002, manufacturer string `POWERCOM Co.,LTD`, product
string `HID UPS Battery`), a 220 V / 50 Hz unit with a 12 V battery, on
mains at full charge. NUT 2.8.1 (usbhid-ups 0.55) on an OpenWrt router.
Read 2026-12-12. Report descriptor 996 bytes, the same bytes as the
BNT-800AP and SPT-1000-II fixtures.

- `replay.dump`: a run at debug level 4; 234 V, 5 % load.
- `run2.dump`: a later run at debug level 6; 238 V, 3 % load. A run
  between the two logged at level 2 and holds no report bytes, so it is
  not a fixture.

NUT prints `OB` once at the start of the second run, before it has read
any status; both status reports (0x0a and 0x26) read AC present in
that run, at start and in the interrupt report nine seconds later, and
the unit's text report (0xa0 to 0xa6) shows mains too. The unit was on
mains.

Each dump is what `cargo run -p rupsd-driver-hid --example import-nut`
makes of one run cut from the log at its driver output (from the banner
to the driver's exit). The logs are not kept: besides the serial they
carry host memory in NUT's over-long read buffers.

Redacted: the importer leaves the USB serial string out of every dump;
no report carries it. Nothing else needed redacting.
