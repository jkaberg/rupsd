# Source

Two NUT `usbhid-ups` debug runs (debug level 3) of a PowerCOM SMART KING
PRO+ SPT-1000-II LCD (USB 0d9f:0004, bcdDevice 0x0002, manufacturer
string `POWERCOM Co.,LTD`, product string `HID UPS Battery`), a 220 V /
50 Hz unit with a 24 V battery. NUT 2.7.4 (usbhid-ups 0.41) on Linux.
Read 2026-12-12. Report descriptor 996 bytes, the same bytes as the
BNT-800AP and RPT-800AP fixtures.

- `replay.dump`: on mains at full charge; 228 V, 6 % load, runtime
  2100 s.
- `run2.dump`: on battery, as the log notes; input 0 V, output 216 V,
  charge 78 %, runtime 1500 s, AC present 0 and discharging 1 in both
  status reports, utility fail set in the text report.

Both runs are shutdown runs (`-k`) that read every report at start.
Each dump is what `cargo run -p rupsd-driver-hid --example import-nut`
makes of one run cut from the log at its driver output (from the banner
to the driver's exit). The logs are not kept.

Redacted: the importer leaves the USB serial string out of every dump;
no report carries it. Nothing else needed redacting.
