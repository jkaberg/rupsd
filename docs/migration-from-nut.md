# Migrating from NUT

## Why rupsd

NUT needs a driver, `upsd` and `upsmon`, each configured on its own, and its Home Assistant entities depend on a separate integration. rupsd is one daemon: it reads the UPS, decides when to shut the host down, and publishes to Home Assistant over MQTT. Its shutdown decision has a persistent state, a comms-loss rule and a dry-run mode, and it is tested against recorded device behaviour.

## Before you start

Do this while NUT still runs. `upsc` cannot run once NUT is stopped.

1. Save a snapshot: `upsc <ups>@localhost > nut-snapshot.txt`.
2. Save the Home Assistant entity list for the NUT device (Settings, Devices, the UPS, Entities), including ids, units and state classes.
3. Note which templates, automations, dashboards and energy settings use those entities.
4. Prepare rupsd (see [install.md](install.md)) with shutdown in dry-run, but do not start it yet.

## Keeping your entity ids

The NUT integration names entities `<platform>.<prefix>_<suffix>`, for example `sensor.ups_battery_charge`. Set `outputs.mqtt.entity_prefix` to your old prefix (`ups` above). rupsd then uses the same suffixes:

| NUT key | NUT entity name | suffix |
|---|---|---|
| `battery.charge` | Battery charge | `battery_charge` |
| `battery.runtime` | Battery runtime | `battery_runtime` |
| `input.voltage` | Input voltage | `input_voltage` |
| `output.voltage` | Output voltage | `output_voltage` |
| `ups.load` | Load | `load` |
| `ups.power.nominal` | Nominal power | `nominal_power` |
| `ups.realpower.nominal` | Nominal real power | `nominal_real_power` |
| `ups.test.result` | Self-test result | `self_test_result` |
| `battery.charge.low` | Low battery setpoint | `low_battery_setpoint` |

The integration builds ids from its English entity names, not from the NUT keys. The full table is `crates/output-mqtt/nut-aliases.txt`. A rupsd variable not in it has no NUT counterpart and gets `<prefix>_<slug of the entity name>`. So do the entities that exist only in rupsd (`on_battery`, `communication_lost` and so on).

Status needs a rewrite. The NUT integration's `sensor.<prefix>_status` (display text) and `sensor.<prefix>_status_data` (raw tokens such as `OL CHRG`) have no rupsd twin. rupsd's `sensor.<prefix>_power_source` is a different thing: `on_line` or `on_battery` on the wire, shown as "Mains" or "Battery". Templates and automations that read the NUT ones must be rewritten to use it or the binary sensors (`on_battery`, `low_battery`, `charging` and so on).

Values differ from NUT's text as well. The self-test result is a token (`passed`, `warning`, `failed`, `aborted`, `in_progress`, `not_run`, `scheduled`; Home Assistant shows "Not run" where NUT said "No test initiated"), and the beeper, battery type and UPS type are tokens too (see [MQTT payloads](reference.md#mqtt-payloads)). Numbers are rounded: volts and hertz to one decimal, watts to whole numbers. Automations that compare against NUT's text need the new values.

Remove the NUT integration, or delete its entities, before rupsd starts for the first time (cutover step 1). If both exist, Home Assistant keeps the old id for NUT and gives the new entity `_2`. If that happens, stop rupsd, delete the new entities, remove the NUT ones, and start rupsd again.

The prefix is at most 16 characters (`[a-z0-9_]`). The device named `ups` (the default for a single UPS) gets `<prefix>_<suffix>`. Any other device gets `<prefix>_<ups name>_<suffix>`, so two UPSes do not collide. Name your device `ups` to keep the old ids.

With no prefix, rupsd uses `rupsd_<node>_<ups>_<key>`.

## History and statistics

Home Assistant keeps history and long-term statistics under the entity id. They continue on the new entity when the id matches and the unit and state class are the same. Check, for each energy or statistics entity:

- the unit (`%`, `V`, `W`, `VA`, `s`) matches the old one;
- the state class (`measurement`) matches;
- Developer tools, Statistics, shows no "unit changed" fix suggestion.

If a unit differs, Home Assistant offers to fix or clear the statistic. Note that `battery.runtime` is in seconds in both.

## Templates and automations

If the ids match, anything that reads numeric NUT entities keeps working. Check these:

- the NUT `status` text and `status_data` tokens do not exist in rupsd (see above). Binary sensors are `on` or `off`;
- entities rupsd has no value for are not created; a template reading one gets `unavailable`;
- rupsd starts the nominal values, the shutdown, start and reboot delays and the boost, trim, discharging and mains flags disabled in Home Assistant; enable one in its entity settings if a template reads it;
- rupsd entities expire (3 heartbeats) and show `unavailable` when the UPS or the daemon is gone, which NUT entities may not.

Compare your NUT snapshot with `rupsd status --json` and the entity list, and fix templates one by one.

## Cutover steps

0. Record the `upsc` snapshot and entity list (above).
1. Stop NUT (the `nut` service or container) but keep it installed, so rollback is quick. NUT and rupsd cannot share the USB device, so NUT's driver must stop before rupsd can read the UPS. Remove the NUT integration from Home Assistant, or delete its entities, now, before rupsd starts. Then install rupsd with shutdown in dry-run and start it. From here until step 3 the host is not protected: NUT is stopped and rupsd in dry-run does not shut anything down. Check whether your NUT setup could shut the host down at all; many cannot. If it could, keep this window short.
2. Install the polkit rule and confirm the poweroff check passes. Run in dry-run for at least a week. Compare with Home Assistant history: values, outage events and device losses (rupsd logs them with ring-buffer dumps).
3. In a maintenance window, with notice: set `actions.poweroff.backend: logind` and `enabled: true` in the YAML, confirm the check passes, and set a short `policy.max_on_battery` in the YAML. Then, on battery:
   - time `PowerOff`: the host powers off; set `actions.poweroff.host_stop_time` from it plus a margin;
   - kill the rupsd process and confirm it resumes and still shuts down;
   - unplug the UPS USB cable and confirm the comms-lost rule shuts down after `deadtime`;
   - let the policy trigger and confirm the host powers off cleanly and comes back (with `wake_after`, or when mains returns);
   - after the reboot, confirm the commit record is logged and cleared, not run again.
4. Restore `max_on_battery` in the YAML and keep the action enabled. Remove NUT after a further quiet period.

## Rollback

1. Stop rupsd so it cannot come back: `systemctl disable --now rupsd`, or `docker compose down` (or remove the service). `docker compose stop` is not enough: `restart: always` brings it back after a reboot or a daemon restart.
2. Start NUT again.
3. Delete the rupsd device and its entities in Home Assistant, or the NUT integration will get `_2` ids. Delete the retained `homeassistant/device/rupsd_*` topics from the broker.
4. Check that NUT is the only thing talking to the UPS: both cannot open the USB device.
