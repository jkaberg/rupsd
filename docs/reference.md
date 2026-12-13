# Reference

What you need to wire rupsd into Home Assistant, hooks or NUT clients: the events it raises, the MQTT payloads, what a hook receives and what a NUT client sees. Settings are in [settings.md](settings.md).

## Events

Published on `rupsd/<node>/<ups>/event` (device scope) or `rupsd/<node>/event` (host scope). Not retained. Every payload also has the envelope (`v`, `ts`), `event`, and for device scope `ups`. A field marked "(when known)" is omitted, never null, when the value is unknown.

| Event | Scope | Trigger (exact) | Payload fields |
|---|---|---|---|
| `device_added` | device | worker spawned for a new physical key | `key`, `profile` (id or null) |
| `device_removed` | device | device went away (driver remove event) | `key`, `last_state` |
| `comms_lost` | device | no good read for `policy.stale_after`, or the device needs intervention or is lost, or the reader stopped | `state`, `cause` (error class or null), `last_ok_age_s`, `last_power` |
| `comms_restored` | device | first good read after `comms_lost` | `down_for_s` |
| `needs_intervention` | device | the device needs a person (replug, permissions) | `key`, `hint` |
| `config_invalid` | host | `rupsd.yaml` failed to load and the last-good copy is in use | `error`, `line` (when known), `last_good_loaded_at` (when known) |
| `device_config_invalid` | device | a device's variable pipeline failed to load (bad `variables` or `status` spec in a profile or `rupsd.yaml`), once per distinct error. The device joins nothing: no source, no MQTT, no shutdown protection. A reload that brings in a profile that loads retries it. A bad `devices.<name>.variables` block in `rupsd.yaml` is read once, at start, so only a restart clears it. Health `device.<name>` goes degraded with the error and clears when the device loads. The Home Assistant `config_invalid` problem sensor ("Configuration") is on for any degraded `config` or `device.*` entry | `error` |
| `device_command` | device | a device command reached the gate (control socket `device_command`, or a command from an output): `ok` when it ran, `refused` with a reason code otherwise. An unknown name is refused as `unknown_command` for a device that exists; a device that does not exist raises nothing | `command`, `origin` (`control:uid=<n>` or `<output>[:<label>]`), `result` (`ok`/`refused`), `reason` (when known: set exactly when refused) |
| `self_test_started` | device | the device reports a self-test (the `test_in_progress` flag, or `ups.test.result` `in_progress`) after a reading on line, and it reports a measured runtime: its readings are a test, not an outage, and are held. While held, the device's low battery and the charge and runtime thresholds do not make the source critical, and its `on_battery`, `low_battery` and `on_line` hooks wait. Time on battery, the comms rule and the runtime floor still apply. The hold is in the policy payload (`sources[].hold`) and in `state.json` | `origin` (`control:uid=<n>` or `<output>[:<label>]` when rupsd started the test, else `device`) |
| `self_test_finished` | device | the hold ended: the device no longer reports the test, it reports mains gone (input voltage below `input.transfer.low`; with none, below half `input.voltage.nominal`; with neither, below half the last input voltage read on line; with no reference, below 50 V), or `self_test.hold_max` passed (a restart neither forgets nor extends it). What was held counts at once, and a held `on_battery` or `low_battery` hook fires now if its condition still holds. A test still reported after the hold ended starts no new hold until the device reads on line without it | `result` (when known: `ups.test.result` at the end), `duration_s`, `ended` (`flag_cleared`/`input_lost`/`cap`/`no_reference`: a hold restored after a restart on a device with no transfer point or nominal voltage, ended at once), `power` (the source's power at the end, as `last_power`), `battery_low` (bool: the device's low battery came during the hold and still holds) |
| `no_source` | host | `policy.settle` has passed with zero sources | none |
| `no_trigger` | device | a source has no active trigger (no usable charge, runtime, device low battery or `max_on_battery`); the action stays in dry-run | `source`, `detail` |
| `profile_tie` | device | two profiles tie in specificity; the device runs the driver's generic profile | `profiles` (both ids) |
| `on_battery` | device | the first raw on-battery sample, confirmed or not | `charge` (when known), `runtime` (when known) |
| `outage_confirmed` | device | on battery continuously for `policy.ob_confirm` | `on_battery_for_s`, `charge` (when known), `runtime` (when known) |
| `on_line` | device | first raw on-line sample after on battery | `on_battery_for_s`, `confirmed` (bool) |
| `low_battery` | device | the device's own LB flag held for `status.lb_debounce`. A device flag, not rupsd's policy | `charge` (when known), `ignored` (bool, true with `status.ignore_device_lb`) |
| `source_critical` | device | the policy marks the source critical | `rule` (`device_lb`/`charge`/`runtime`/`max_on_battery`/`comms_lost`/`forced`), `value`, `limit` |
| `shutdown_pending` | host | countdown starts; fires even with `grace` 0, immediately followed by `shutdown_committed` | `reason`, `sources`, `grace_s`, `commit_at`, `dry_run` (when known; bool: the mode the countdown starts in; it keeps that mode, and a countdown that started in dry-run is ended by `shutdown_cancelled` and replaced by a live one when the action check passes) |
| `shutdown_cancelled` | host | mains returned before the commit point | `reason`, `after_s` |
| `shutdown_committed` | host | commit record written, before the first action attempt | `reason`, `boot_id`, `mode` (`dry_run`/`live`) |
| `action_attempt_failed` | host | one attempt of an action failed or timed out | `action`, `stage`, `attempt`, `error`, `next` (`retry`/`fallback`/`none`) |
| `action_check_failed` | host | an action's check is not ok (for `poweroff/logind`: `CanPowerOff` is not `yes`) | `action`, `detail` |
| `action_check_passed` | host | an action's check passed (the first pass leaves dry-run) | `action`, `detail` |
| `action_done` | host | reserved: an action finished. Not raised today, because the only action is the power-off, which never finishes while the daemon lives, and a dry run is not an action | `action`, `stage` |
| `previous_boot_shutdown` | host | startup finds a commit record with another boot id; cleared, never re-executed | `reason`, `committed_at`, `prev_boot_id` |
| `state_file_corrupt` | host | `state.json` unreadable or invalid | `moved_to`, `error` |
| `state_write_failed` | host | the state dir is not writable, or a write or rename failed. The daemon keeps running | `path`, `error` |
| `state_file_newer` | host | `state.json` has a newer `v` than this build; kept, and the daemon runs without restore | `found_v`, `supported_v` |
| `hook_finished` | host | a run of a hook ended (`actions.hooks`, also by `rupsd hook test`). A hook never changes policy or the power-off. A hook with `after` runs from its timer and is told `after_s` (its delay in seconds, `RUPSD_AFTER_S`) in the event it gets; this event is unchanged | `hook`, `trigger`, `result` (`ok`/`failed`/`timeout`), `exit` (when known: absent when the process was killed or did not start), `http_status` (when known: absent when there was no answer), `unit_result` (when known: the systemd job result of a `unit` hook, `done`, `failed`, `timeout`, `canceled`, `dependency` or `skipped`), `duration_ms` |
| `host_resumed` | host | the host woke from suspend (`CLOCK_BOOTTIME` grew by more than 5 s more than `CLOCK_MONOTONIC` since the last look). Readings from before are stale: every source's comms-loss timing restarts from this event, and countdown and hook `after` deadlines that passed during the sleep wait for a fresh reading. A commit already made is never undone | `suspended_s` |

Order guarantees: `on_battery` before `outage_confirmed`; `source_critical` before `shutdown_pending`; `shutdown_pending` before `shutdown_committed` before any `action_attempt_failed` or `action_done`. The `shutdown_*` events are policy decisions; the `action_*` events report what an action did.

## MQTT payloads

All JSON carries the envelope `{"v":1,"ts":"RFC3339"}`. Absent device values are omitted, never `null`. Fixed fields of a structured object (`countdown`, `commit`, `last_error`) are always present and `null` when empty. `availability` payloads are the plain strings `online` and `offline`, not JSON. Topics sit under `rupsd/<node>/` (the node name is `rack1` in the examples) and `rupsd/<node>/<ups>/`.

`rupsd/rack1/server/state` (retained):

```json
{"v":1,"ts":"2026-12-09T10:15:00Z",
 "battery.charge":100,"battery.runtime":1260,"input.voltage":231.0,
 "input.frequency":50.0,"ups.load":18,"ups.power.nominal":1200,
 "ups.realpower":130.0,"ups.status":"OL CHRG","ups.test.result":"not_run",
 "status":{"power":"on_line","on_line":true,"on_battery":false,"low_battery":false,
  "charging":true,"discharging":false,"overload":false,
  "replace_battery":false,"bypass":false,"boost":false,"buck":false,
  "test_in_progress":false,"calibrating":false,"shutdown_imminent":false,
  "internal_failure":false}}
```

`rupsd/rack1/server/meta` (retained) says where each value came from. It may also carry the physical key (`key`), for diagnosis.

```json
{"v":1,"ts":"2026-12-09T10:15:00Z","profile":"powerwalker-vi-1200-shl",
 "profile_version":3,"key":"hid:06da:ffff@1-5","lifecycle":"online",
 "values":{"ups.realpower":{"unit":"W","provenance":"derived",
   "source":"derive product(ups.load, ups.realpower.nominal)*0.01",
   "inputs":{"ups.load":"measured","ups.realpower.nominal":"configured"},
   "ts":"2026-12-09T10:15:00Z"}},
 "explain":{"inactive_thresholds":[]}}
```

`rupsd/rack1/policy` (retained) is the shutdown policy state: sources, countdown, commit, actions and hooks. The policy payload carries at most 32 hooks, by name, and adds `hooks_truncated: true` when it cuts the list (`rupsd status` keeps the full list). It holds no URL path or query, no header and no secret. `armed` says an outage would power this host off: the power-off action is enabled and its check passed, the state dir can hold a commit, and no source lacks a trigger. Absent reads as off.

```json
{"v":1,"ts":"2026-12-09T10:15:00Z","min_supplies":1,
 "sources":[{"name":"server","power_value":1,"critical":false,
  "last_power":"on_line","comms":"ok","inactive_thresholds":[]}],
 "countdown":null,"commit":null,"armed":true,
 "health":{"mqtt":{"state":"ok","detail":""},"hid":{"state":"ok","detail":""}},
 "actions":[{"name":"poweroff","stage":"power_off","enabled":true,
  "check":{"ok":true,"detail":"CanPowerOff=yes","checked_at":"2026-12-09T09:00:00Z"}}],
 "hooks":[{"name":"tell-me","trigger":"on_battery","backend":"http",
  "target":"https://ntfy.example/...","enabled":true,"check":"ok",
  "last_run":{"result":"ok","at":"2026-12-09T09:30:00Z","duration_ms":412,"http_status":200}}]}
```

Enum variables carry these tokens in `state`: `ups.beeper.status` (`enabled`, `disabled`, `muted`), `ups.test.result` (`passed`, `warning`, `failed`, `aborted`, `in_progress`, `not_run`, `scheduled`), `battery.type` (`lead_acid`, `lithium_ion`, `lithium_iron_phosphate`, `nickel_cadmium`, `nickel_metal_hydride`) and `ups.type` (`offline`, `line_interactive`, `online`). `ups.status` stays the NUT-compatible token string.

`rupsd/rack1/server/event` (device scope; host scope uses `rupsd/rack1/event` and has no `ups`). The fields are in [Events](#events).

```json
{"v":1,"ts":"2026-12-09T10:20:03Z","event":"outage_confirmed",
 "ups":"server","on_battery_for_s":5,"charge":98,"runtime":1180}
```

`availability`: `rupsd/rack1/availability` and `rupsd/rack1/server/availability`, retained, `online` or `offline`. `offline` on the node topic is the last will.

### Home Assistant

- An enum sensor shows the token with `_` as spaces and the first letter upper: `not_run` is "Not run", `lead_acid` "Lead acid". The sensor is unknown when the token is absent.
- The Power source sensor shows `on_line` as "Mains" and `on_battery` as "Battery". The node's Shutdown state sensor shows "Idle", "Countdown" or "Committed". The payloads keep their tokens.
- `ups.power` is "Apparent power", the temperatures use the `temperature` device class and the currents `current`. `battery.runtime` and `battery.runtime.low` suggest minutes; the state stays seconds.
- The nominal variables, `ups.delay.shutdown`, `ups.delay.start`, `ups.delay.reboot` and the flags boost, buck, discharging and on_line start disabled in Home Assistant.
- An action's check sensor is on only when the action is enabled and its check fails. When an action goes away (a hook removed from `rupsd.yaml`), its entity is retracted. If Home Assistant is offline for the whole run that first omits the action and rupsd restarts again, the entity stays until you delete it.
- The node's "Shutdown armed" sensor reads `armed`. Its "Shutdown state" sensor carries the policy `hooks` as an attribute.
- Each UPS has a "Power event" `event` entity (`on_battery`, `on_line`, `low_battery`, `comms_lost`, `comms_restored`) and the node a "Shutdown event" (`shutdown_pending`, `shutdown_cancelled`, `shutdown_committed`). Other payload keys, such as `mode`, are attributes of the Home Assistant event.
- The UPS device name is `ups.model`, with the configured name in parentheses when it is not `ups` (`PowerWalker VI 1200 SHL (rack2)`). Ids and topics keep the configured name.

### Device commands over MQTT

Off unless `outputs.mqtt.commands` names them (see [settings.md](settings.md)). Topics, QoS 1, none retained:

| Topic | Direction | Content |
|---|---|---|
| `rupsd/<node>/<device>/cmd` | in | the JSON request below |
| `rupsd/<node>/<device>/press/<command>` | in | any payload: Home Assistant's button press |
| `rupsd/<node>/<device>/result` | out | the outcome of one command |

The daemon subscribes to `rupsd/<node>/+/cmd` and `rupsd/<node>/+/press/+` only when the list is not empty. `<command>` is one of `beeper.enable`, `beeper.disable`, `beeper.mute`, `test.battery.start.quick` and `test.battery.stop`. A forced shutdown is never available over MQTT. Request:

```json
{"command":"beeper.mute","id":"3f9c1e","ts":"2026-12-09T10:20:59Z"}
```

`id` is a fresh nonce (1 to 64 characters), `ts` is RFC 3339. The nonce is replay protection, not authentication: whoever may publish to `cmd` may run the opted-in commands, so the broker ACL ([install.md](install.md)) is what authenticates. A request is rejected, with a result, for:

- a retained message (`retained`);
- a payload over 1024 bytes (`too_large`);
- malformed JSON or a missing field (`malformed`);
- a name rupsd does not know (`unknown_command`);
- a command not in the opt-in list (`not_enabled`);
- `ts` more than 30 s from the daemon's clock (`expired`; the result also carries `now`, the daemon's own time);
- a wall clock seen to step back by more than the window since the last command (`clock_changed`; commands wait one window);
- an `id` already seen for that device in the last 60 s (`replayed`);
- a second command while one is in flight on that device, or more than 5 in a minute (`busy`).

The daemon's own refusals pass through: `no_such_device`, `not_offered`, `device_offline`, `on_battery`, `no_runtime`, `in_progress`, `daily_limit`, `shutdown_in_progress`, `not_sent`, `outcome_unknown`, `busy`. `timeout` means no answer within 30 s: the outcome is unknown, see the `device_command` event. The request reaches the daemon with origin `mqtt` and the MQTT client id as label.

Result:

```json
{"id":"3f9c1e","command":"beeper.mute","ok":true,"reason":null,
 "at":"2026-12-09T10:21:00Z"}
```

`id` and `command` are `null` when the request did not parse far enough. A message for a device name rupsd does not know gets no result. Each device answers at most 5 rejections a minute; the rest are dropped and counted.

A press carries no nonce and no time (Home Assistant's button sends a fixed payload), so it has no replay protection beyond the broker ACL and the rate limit, and no `ts` check. A broker redelivery can run it twice: harmless for a mute, a second quick test for the self-test. It is accepted only for a command in the opt-in list, and its result goes to the same `result` topic with the id `press-<n>`.

Home Assistant gets one `button` per command that is in the opt-in list and that the device would accept now. The button leaves discovery when that stops being true. While a device is offline its buttons stay, greyed out. Names: "Mute beeper", "Enable beeper", "Disable beeper", "Start battery test", "Stop battery test". Other MQTT writes (`set/<key>`) are not implemented.

## Hooks

A hook (`actions.hooks.<name>`) runs a command, sends an HTTP request or starts a systemd unit. It never changes policy or the power-off. See [settings.md](settings.md) for the keys.

The `command` backend gets `RUPSD_*` environment variables. The `http` backend sends one `POST` with `Content-Type: application/json` and a flat JSON object of the same fields, with the names in lower case and without the prefix:

| Field | Meaning |
|---|---|
| `hook` | the hook's name |
| `trigger` | what fired it |
| `node` | the node name |
| `device` | the device name (null when the event is not about one device) |
| `reason` | why it fired |
| `dry_run` | bool: the power-off is a rehearsal |
| `deadline_secs` | the time the hook has |
| `after_s` | the hook's `after` in seconds (null without one) |
| `timestamp` | RFC 3339 |
| `power` | `on_line` or `on_battery` (null when unknown) |
| `battery_charge`, `battery_runtime`, `on_battery_secs` | numbers (null when unknown) |
| `test` | `true`, present only under `rupsd hook test` |

New fields may be added, so a receiver ignores what it does not know. With `secret_file` the request also has `Authorization: Bearer <token>`.

The `unit` backend writes the same JSON object to `/run/rupsd/hooks/<hook>.json` (mode 0640, in a directory of mode 0750 owned by the daemon user) through a temporary file and a rename, before each start of the unit. The next run replaces it. The daemon's user writes the file, so a unit treats it as untrusted data: read it with `LoadCredential=` (the scaffold does), never with `EnvironmentFile=`, and never forward it anywhere (mail, logs). The result of a `unit` hook is the systemd job result: `done` is `ok`; `failed`, `timeout`, `canceled`, `dependency` and `skipped` are `failed`. No job result within the hook `timeout` is `timeout`, and the unit is left running for systemd to end. A start that polkit refuses is `failed`, with a reason that names the polkit rule.

## NUT server

`outputs.nut` is a listening, read-only output, off by default. It speaks NUT network protocol 1.3 in plain text, with no TLS, so what a client sees can be spoofed, as with any plain NUT. It never blocks the policy loop.

Commands: `VER`, `NETVER`, `PROTVER`, `HELP`, `LIST UPS`, `LIST VAR`, `GET VAR`, `GET TYPE`, `GET DESC`, `GET UPSDESC`, `GET NUMLOGINS`, `LIST CLIENT` (after a login), `LIST CMD` and `LIST RW` (always empty), `USERNAME`, `PASSWORD`, `LOGIN` and `LOGOUT`. Commands are case-insensitive. Reading needs no login. `LOGIN` needs the configured user and password, and a wrong user and a wrong password look alike. `SET`, `INSTCMD`, `FSD`, `PRIMARY` and `MASTER` answer `ERR ACCESS-DENIED`, `STARTTLS` answers `ERR FEATURE-NOT-CONFIGURED`.

What a client sees:

- Each configured device is one ups, named by its config name and described by `ups.model` (else the name).
- The variables are the device's current canonical variables under their names, as text (booleans as `1` and `0`). Values are quoted, with at most 255 characters.
- `ups.status` is `OL` or `OB` from the computed power state, never the raw flags, then `DISCHRG`, `CHRG`, `LB`, `RB`, `OVER`, `BYPASS`, `BOOST`, `TRIM`, `CAL`, in that order, for example `FSD OB DISCHRG LB`.
- A device that is not online or degraded, or has no snapshot yet, answers `ERR DATA-STALE` to `LIST VAR` and `GET VAR`. It stays in `LIST UPS`.

`LB` and `FSD` come from the policy as well as the device:

| Situation | `ups.status` |
|---|---|
| the device says low battery | `LB` |
| the policy holds the source critical and the daemon is armed | `LB`, for that ups only |
| the same, but not armed (dry-run) | no policy `LB`; the device's own `LB` passes unchanged |
| no policy state yet (startup) | no `LB`, no `FSD` |
| a source in a comms-lost countdown, not yet critical | `ERR DATA-STALE` for every variable; no `LB` is invented, clients apply their own dead-time rule |
| live commit | `FSD` first on every ups, from the commit until the daemon exits |
| live commit, device stale or lost | `ups.status` still answers with `FSD` plus what is known; `LIST VAR` lists `ups.status` only |
| dry-run commit | nothing extra: a rehearsal does not shut down the NAS |

In live mode `LB` appears when the source turns critical, before the rupsd host's own grace ends, and a cancelled countdown does not take it back. A source that went critical for lost comms while on battery stays critical until mains returns.

Host sync (`outputs.nut.hostsync`, default 15 s, 0 turns it off): at the first live commit the daemon notes the clients logged in then. The power-off waits until each of them has read a status with `FSD`, logged out or dropped, for at most `hostsync`, alongside the `shutdown` hooks (the wait is the larger of the two). Clients that log in later are not waited for. There is no wait on a commit for a device low battery or comms loss, when the runtime is below `host_stop_time` plus the wait, or in dry-run (no `FSD` is sent). While a live commit is held, the policy payload has an action entry `hostsync` (stage `pre_shutdown`) whose `check.detail` reads like `waiting for 2 NUT clients to read FSD; 1 has read it or left`.
