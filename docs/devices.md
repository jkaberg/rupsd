# Devices

Which USB UPS families rupsd has a profile for. One row per family: one USB vendor ID and the product IDs that share a firmware lineage. A device with no profile still runs on the generic HID mapping (`generic-pdc`), which reads whatever the unit exposes correctly. To add a unit, see [profiles/README.md](../profiles/README.md).

Status:

- `done`: the family is covered.
- `partial`: some models are covered, others are not.
- `blocked`: no profile is possible yet; the note says why.
- `skip`: not a HID power device, or out of scope.

| Family | USB VID:PID | Profiles | Status | Note |
|---|---|---|---|---|
| CyberPower consumer (CP, BR, EC, UT, LX) | 0764:0501, 0764:0005 | `cyberpower-hid` | partial | 0005 runs on the generic profile. Commands and timers are not mapped |
| CyberPower rack and PFC (OR, PR, CP1500PFCRM2U, CP1350EPFCLCD) | 0764:0601 | `cyberpower-hid` | partial | Also covers the PowerWalker VI rack units, which use this firmware. Commands and timers are not mapped |
| Cyber Energy | 0483:a430 | `cyber-energy-hid`, `innova-tbe-2000`, `ippon-smart-power-pro-ii-1200`, `salicru-sps-1000-home-plus` | partial | Other product strings on this ID run the generic profile |
| APC Back-UPS and Smart-UPS (classic) | 051d:0002 | `apc-hid`, `apc-rs-1200s` | partial | Some models show no low-battery flag, a wrong nominal output voltage or a one-poll replace-battery glitch. Vendor commands are not mapped |
| APC SmartConnect, 5G and newer Smart-UPS | 051d:0003, 051d:0004 | none needed | done | The generic profile reads charge, runtime, battery voltage and status. Voltages and load need the vendor's other protocol, which rupsd does not speak. Leave interrupt input off |
| Eaton and MGE (3S, 5S, 5SC, 5P, 5PX, 9PX, Ellipse, Evolution, Pulsar) | 0463:ffff, 0463:0001 | `eaton-hid` | partial | 0463:0001 and models such as 9SX, 5P, 5PX, Evolution and Pulsar run the generic profile. A faulted 5SC can read as on line, and some Ellipse ECO units list the beeper control twice |
| Eaton OEM (Dell, HP R/T, Powerware 9140, IBM, AEG) | 047c:ffff, 03f0:1fe5-1fe8, 0592:0004, 04b3:0001, 2b2d:ffff | `ibm-1000va-tower` | partial | Only the IBM 1000VA/750W Tower has a profile. The others run the generic profile |
| KSTAR | 09d6:0001 | `kstar-hid` | partial | Only the UPS HI model is covered. Load, output voltage and nominals are not available, and the charge scale rests on one sample |
| Tripp Lite (SMART LCD, AVR, SMX) | 09ae:1003-1010, 1330, 2005-2014, 3008-3016, 3024, 4001-4008 | `tripplite-hid`, `tripplite-3028` | partial | 0001 (older protocol), 3016 and 3024 run the generic profile. On 1003-1010 and 2005-2014 the battery voltage may read ten times too high. Commands and timers are not mapped |
| Tripp Lite OEM (HP, Delta, Minuteman) | 03f0:0001, 1fe0-1fe3, 1f06, 1f08-1f0a; 05dd:a011, a0a0 | `minuteman-hid` | partial | Only Minuteman 05dd:a011 has a profile. Delta a0a0 and the HP IDs run the generic profile |
| Phoenixtec family (PowerWalker, BlueWalker, Liebert PSI-PPC, iDowell OEM) | 06da:ffff | `phoenixtec-ppc-hid`, `ppc-offline-ups`, `powerwalker-vi-1200-shl` | partial | The offline `PPC` firmware is shared by several models, so pin a model profile with `devices.<name>.profile`. Online models read correctly on the generic profile. Outlet switching and shutdown delays on the online models are unverified. The other 06da IDs are serial devices |
| Belkin | 050d:0980, 0900, 0910, 0912, 0551, 0750, 0751, 0375, 0f51, 1100 | `belkin-hid`, `belkin-f6c550` | partial | Runtime is removed because the unit reports a fixed figure. Timers, the model string and `shutdown_imminent` are not mapped |
| Liebert (GXT3, GXT4, PSA, PST, PSI 1440) | 10af:0000, 0001, 0002, 0004, 0008 | `liebert-gxt`, `liebert-psa`, `liebert-psi5` | partial | 0004 is blocked: the descriptor is not available. Older 0001 firmware runs the generic profile |
| Vertiv GXT5 | 10af:1000 | `vertiv-gxt5` | done | Input and output voltage and the battery nominal are not in the descriptor. On-battery behaviour is unverified |
| PowerCOM | 0d9f:0001, 0004, 00a2-00a6 | `powercom-hid` | partial | Battery voltage is not mapped, and there are no beeper commands. The BNT-600AP descriptor gives bad reads and runs the generic profile. 0001 and 00a2-00a6 run the generic profile |
| Ever (SINLINE and others) | 2e51:0000, 2e51:ffff, 0483:a113 | `ever-hid` | partial | 0483:a113 is not matched (shared vendor ID). SINLINE 2e51:0001 sends tenths against a whole-volt declaration and is not matched |
| Salicru | 2e66:0101, 0201-0203, 0300, 0302 | `salicru-hid` | partial | 0101 and 0102 speak another protocol. 0201 reads correctly on the generic profile. The 0302 output voltage is off by no single factor |
| Legrand Keor (PDU, SP) | 1cb0:0032 | `legrand-keor-sp` | partial | Other SP sizes and the PDU 1cb0:0038 run the generic profile. 1cb0:0035 is another protocol and is never matched |
| Delta (RT, Amplon R) | 05dd:041b | `delta-hid` | done | Sensitivity, output source and model name are not mapped |
| iDowell and GoldenMate | 075d:0300 | `goldenmate-bms` | partial | The fixed battery voltage and runtime figures are dropped. A 291-byte descriptor variant runs the generic profile. The true pack voltage and runtime are not available |
| Microdowell | 075d:0201 | none | blocked | The unit answers with zeros unless asked for more bytes than its descriptor declares, and the profile language has no key for a longer request |
| Powervar | 4234:0002 | none | skip | Its only HID interface carries a text protocol, not a power device. Units with a separate power-device interface read through the generic profile |
| EcoFlow | 3746:ffff | `ecoflow-hid` | partial | Set `policy.charge_low` above the station's discharge limit. Low battery, replace battery, battery voltage, the Wh nominal and the beeper are removed because they are wrong or fixed on this firmware |
| Ugreen US2000 (DC UPS) | 2b89:ffff | `ugreen-us2000` | partial | Constant load, charge limit, nominal and most status flags are removed. Some reports stall the unit and are skipped. Pushed 0x71 frames are not decoded |
| OpenUPS | 04d8:d004, d005 | `wallecube-w150` | partial | Only the WalleCube W150 (d005) is covered. d004 and other d005 units have an unknown layout. Signed battery current and the thermistor table are not supported |
| Arduino HID UPS | 2341:0036, 8036; 2a03:0036, 8036, 0040, 8040 | none needed | done | The common library's layout reads correctly on the generic profile |

## Not HID power devices

These speak serial protocols (Megatec, Q1 and others) over USB and need a serial driver, which rupsd does not have. A HID power device opens a top-level collection on usage page 0x84 (Power Device) or 0x85 (Battery System) in its report descriptor, for example `05 84 09 04 a1 01`. A VID:PID alone proves nothing.

| USB VID:PID | What |
|---|---|
| 0665:5161 | Cypress bridge: many no-name OEMs, Voltronic and some Belkin and Legrand units |
| 06da:0002, 0003, 0004, 0005, 0201, 0601 | Phoenixtec Megatec (not 06da:ffff, which is HID) |
| 05b8:0000, 0001:0000, 0f03:0001 | Agiler, Ablerex no-name, Unitek |
| 0925:* | Lakeview |
| 1cb0:0035, 0483:0035, 1a86:7523 | Legrand Daker DK, TS Shara, CH340 serial bridge |
| 0590:* (OMRON), 00c9:* (GE) | vendor serial-over-USB |
