# Profiles

Device profiles: YAML data, embedded in the binary at build time and also read from `/etc/rupsd/profiles.d/`. The keys are listed under [Reference](#reference).

## Layout

```
profiles/<brand>/<id>.yaml                 one profile per file
profiles/generic/generic-pdc.yaml          the HID driver's generic profile
fixtures/<brand>/<vid>-<pid>-<model-slug>/ dumps from real units
```

- `<brand>` is a lowercase slug of the retail brand (`apc`, `cyberpower`, `eaton`, `powerwalker`), `[a-z0-9-]+`.
- A family shared by several brands (one OEM board sold under many names) lives under the OEM's slug (`phoenixtec`); the brand models `extends` it from their own folders.
- The file name is the profile `id`, always. Ids are unique across the tree and never change once shipped: users pin them (`devices.<name>.profile`).
- Fixture folders use lowercase hex VID and PID.
- Every fixture under `fixtures/` parses and selects exactly one profile without a tie (the generic one counts).

The build script of `rupsd-driver-hid` embeds every `*.yaml` under this folder, so a new file needs no code change. `cargo test -p rupsd-driver-hid --test profiles` enforces the rules above and the style below.

## What a profile holds

Only what rupsd uses: no trust level, no per-entry `reason` or `evidence`, no command `capability`. Those keys were removed and fail the load with a message saying so. A command the profile maps runs on a device whose descriptor carries it; `commands.<name>: { remove: true }` drops one the profile would inherit, for a control the device does not take. Where a value came from goes in the commit message, not the profile.

`hid.input_reports` lists ids whose Input report the driver reads beside the Feature report of the same id. Without it an id declared both ways is read as Feature only. List an id only when a value the profile needs is on the Input report alone and a fixture shows the unit sends it, and say in a comment what the read gives if the firmware answers with the Feature bytes instead (it may ignore the report type). Merged through `extends` like `hid.skip_reports`: a union, `{ report, remove: true }` drops an inherited id.

## Adding a profile

1. On the device, `rupsd dump` writes a fixture. Put it in `fixtures/<brand>/<vid>-<pid>-<model-slug>/` with a `SOURCE.md` if it came from elsewhere.
2. Write `profiles/<brand>/<id>.yaml`: `match` on what tells the model apart (VID:PID, strings, `descriptor_sha256`), `extends` a family if there is one, and only the values that differ from the generic mapping. A fixed value that is not self-explanatory gets a short comment saying why.
3. Run the profile and packaging tests. If the profile changes host setup (`hid.host.*`), regenerate the packaging files with `RUPSD_BLESS=1`.

## Style

Profiles are read by people first, so they are block style:

- No flow mappings (`{ ... }`) anywhere outside comments and quoted strings.
- Flow sequences only for short lists of plain scalars (PIDs, read-back codes). Lists of usage paths (`from:`, `write:`) or of dotted names (`derive: product:`) and lists of mappings (transform steps, `from` entries with `path`, `transform`, `invalid`) are block sequences.
- Lines of at most 100 characters.
- A short comment where a value is not self-explanatory (raw codes, units, why a value is fixed).
- Comments say what the device does, never where that was learned: no issue numbers, URLs, other projects or vendor software, and no pointers to docs or fixtures. The style test rejects such words.

Before:

```yaml
commands:
  beeper.mute: { write: [UPS.PowerSummary.AudibleAlarmControl, UPS.AudibleAlarmControl], value: 3 }
```

After:

```yaml
commands:
  # AudibleAlarmControl: 1 disabled, 2 enabled, 3 muted.
  beeper.mute:
    write:
      - UPS.PowerSummary.AudibleAlarmControl
      - UPS.AudibleAlarmControl
    value: 3
```

## Reference

Profile files carry `schema: 1` and `profile_version` (an integer). A profile in `profiles.d` with the id of an embedded one wins only with a higher version. The daemon reads `profiles.d/*.yaml` and `profiles.d/*/*.yaml`; deeper files are ignored, and an unreadable or bad file is logged and skipped. Settings keys are in [settings.md](../docs/settings.md).

### Profile keys

| Key | Meaning |
|---|---|
| `id` | the profile's name; unique, used by `extends` and `devices.<name>.profile` pins |
| `extends` | id of the parent profile; its variables, status and `pre_match:` are inherited, `match` is not |
| `abstract: true` | only usable through `extends`, never matched |
| `driver` | the driver the profile belongs to (`hid`); `match` and driver-only data sit under that key |
| `match` | `vid`, `pid` (a value or a list), `bcd_device`, `descriptor_sha256` (of the raw descriptor as read) and strings. A model does not inherit `match` from its parent |
| `identity` | static device identity (`model_name`, `serial_is_garbage`, ...) for what the device reports wrongly or not at all |
| `variables.<name>` | a read-only value: `from`, `transform`, `value`, `derive`, `fallback`, `refresh`, `remove`, `policy: use\|ignore`, `host_only` |
| `status.<flag>` | the same spec as a variable, with a boolean result. A missing input makes the flag unknown, not false |
| `status.online_discharging_means` | a set, default `[calibrating]`: what a unit that reads on line and discharging is doing |
| `commands.<name>` | a device write, see below |

Removed keys (`profile_status`, top-level `evidence`, `reason` and `evidence` on any entry, `commands.<name>.capability`) are load errors that name the removal. Where a value is not self-explanatory, put a short YAML comment on the entry.

### HID driver keys

These sit under the `hid:` key of a profile. Each is inherited through `extends`.

| Key | Meaning |
|---|---|
| `hid.host` | host setup the device needs, rendered into the shipped udev and modprobe files: `kernel_driver: ignore` keeps the kernel HID driver off, `autosuspend: off` disables USB autosuspend. Each is written as `{ value }` |
| `hid.descriptor_patches` | descriptor fixes: a list of `{ path, report, set }`, with `set` holding any of `logical_min`, `logical_max`, `physical_min`, `physical_max`, `unit_exponent`, `unit`. A child entry replaces the parent's with the same `path` and `report`; `remove: true` drops it. The patches apply once per parse of the descriptor, before every read, mapping and command range check. A patch that matches no field, or does not fit a field's size, changes nothing and is not an error. A malformed entry is a load error. `descriptor_sha256` stays the hash of the raw bytes |
| `hid.skip_reports` | report ids (1 to 255, a number or `"0xfe"`) the driver never requests: vendor bulk channels rather than values. A union through `extends`; a child drops an inherited id with `{ report, remove: true }`. Values mapped from a skipped report have no value, and a command that writes there is not offered. A skip that would drop every report with a status usage keeps those reports, with a warning |
| `hid.input_reports` | report ids whose Input report is read beside the Feature report of the same id. Without it an id declared both ways is read as Feature only (an Input-only id is always read). A path on both keeps the Feature value. Merged like `hid.skip_reports` |
| `pre_match:` | `hid.claim_deadline` and `hid.transport.*`, needed before profile matching. Inherited through `extends`, contributed by every non-abstract profile matching the VID:PID, with conflicts resolved to the most conservative value |

### Commands

`commands.<name>` is `{ write: [paths], value: <integer> }`. `<name>` is one of `beeper.enable`, `beeper.disable`, `beeper.mute`, `test.battery.start.quick` and `test.battery.stop`; any other name is a load error. `write` lists usage paths, and the first one the descriptor has wins. A constant, input-only or non-variable field is refused. `value` is the raw logical value written, and it must be inside the field's logical range.

`readback` is optional: `none`, or a list of accepted values. The default is the written value, and for the two test commands the Test usage's result codes. The driver reads the report, changes only the target field's bits, writes the whole report with SET_REPORT and reads it back. A report it cannot read back is refused.

A command the profile offers for the device's descriptor may run, from a built-in profile or one in `profiles.d`. User config has no `commands` key. A child overrides a command by name, or drops an inherited one with `commands.<name>: { remove: true }`, so a device whose control does not take writes offers no such command.

### Variable pipeline

| Item | Rule |
|---|---|
| `from` | a list of paths or `{path, transform, decode, invalid}` entries. The first listed path present wins. An invalid or out-of-range read there is "no value", with no fall-through to the next path. `from: []` means no device source |
| `invalid` | `{ raw: [...] }` or `{ scaled: [...] }`, raw by default |
| transform steps | `scale`, `offset`, `clamp`, `invert`, `bits`, `enum`, `round: n` |
| `bits` | applies `shift`, then `mask`, then `bit` (counted after the shift) |
| `invert` | on numbers, zero is false: `invert` of 0 is true, of any other number false |
| `enum` | a transform step: a flat map of integer keys (decimal or `0x`) to values, plus an optional `default:` |
| layering | `stage: ~` clears an inherited stage, `transform+: [...]` appends, `transform: [...]` replaces, and `remove: true` cannot be combined with other keys |
| load errors | removing a variable another one derives from, or a status flag the policy needs; a status `derive` cycle (a profile falls back to the generic one; user YAML that causes one is ignored for that device's status entries) |

