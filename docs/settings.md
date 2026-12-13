# Settings reference

This file lists every key with its default, bounds and load checks.

Legend. Layers: **B** built-in, **P** profile, **U** user YAML (`/etc/rupsd/rupsd.yaml`) and, for host keys, `RUPSD_*` [environment variables](#environment-variables). Nothing writes settings at runtime.

Built-in bounds apply to every layer, including U. YAML can only narrow them. A value outside bounds is a load error that names the bound. Durations are written `2s`, `50ms`, `15m`, `24h`, `7d`. Booleans accept only `true` and `false`.

Load checks that span keys (a failure is a load error naming both keys):

| Check | Why |
|---|---|
| `poll.interval` and `poll.on_battery_interval` at most `stale_after` / 3 | stale detection needs three polls |
| `policy.deadtime` at least `policy.stale_after` | comms are lost before deadtime can start counting |
| `policy.runtime_low` at least the action chain + `actions.poweroff.host_stop_time` | the host must finish stopping before the battery is empty (the real floor; the static 60 s bound stays). With `shutdown` hooks the floor adds their budget (the largest `timeout`), and with `unit` hooks twice the largest `timeout` among them (the bound on the stop timeouts systemd may spend on a hook unit at power-off); a value below it loads with a warning naming the hook |
| `poll.cycle_budget` at most `min(poll.interval, poll.on_battery_interval)` | one cycle must fit in the shortest period |
| `3 x (poll.on_battery_interval + poll.cycle_budget) + poll.cycle_budget` at most `stale_after` | a fast value is read within `stale_after`: the status report is read first in every poll, the other quick reports in turn (at least one per poll), and the check allows for three of them besides status. A device command on battery stretches one poll by its whole length, so its time budget is at most `stale_after` minus this worst case (with none left it is `not_sent`); on line it is not limited this way |
| `devices.<name>` keys are declared by the device's driver | see [Device scope](#device-scope) |
| a `commands` value is invertible through its target's transforms | see [Full example](#full-example) |
| removing a variable another one derives from, or a status flag the policy needs | profile or user YAML load error |
| a status `derive` cycle after merging user YAML | that device runs on its profile without the user's status entries, plus an error. A cycle inside a profile is a profile load error (generic profile fallback) |

## Device scope

Resolved per device through all layers. In `rupsd.yaml` they sit under `devices.<name>.` (overrides for one device) or in profiles under `settings:`. A host-wide default for a device key goes under `device_defaults:` in `rupsd.yaml` .

Keys are generic or driver-scoped. Driver-scoped keys sit under the driver's name (`hid.`) and exist only for devices of that driver. A device-scope key that the device's driver does not declare is a load error that names the driver.

### Lifecycle, poll, driver keys

Generic keys:

| Key | Type | Default | Bounds | Layers | Meaning |
|---|---|---|---|---|---|
| `lifecycle.reopen_after_failures` | int | 4 | 1-20 | B P U | failed reads in one cycle before the handle is reopened |
| `poll.interval` | duration | 5 s | 1 s-`stale_after`/3 | B P U | poll period on line |
| `poll.on_battery_interval` | duration | 2 s | 1 s-`stale_after`/3 | B P U | poll period on battery |
| `poll.full_every` | duration | 60 s | 5 s-1 h | B P U | period of `refresh: slow` variables (every policy input is read on every poll instead) |
| `poll.cycle_budget` | duration | `min(2 s, poll.interval, poll.on_battery_interval)` | 200 ms to `min(poll.interval, poll.on_battery_interval)` | B P U | most time one poll cycle may take. The status report is read first; the other quick reports the budget does not reach are read in the next poll, in turn, never queued. With `hid.transport.pacing` above half the budget only the status report fits in a poll: the other quick reports then time out alone and are left to the full read. A quick report other than status that fails does not fail the read: its values keep their stamps and age out through `stale_after`; after three failures in a row it is left to the full read (every `poll.full_every`) |

Keys of the `hid` driver (a device whose driver does not declare a key gets a load error for it). `hid.claim_deadline` and `hid.transport.*` are needed before profile matching. They come only from `pre_match:` blocks (inherited through `extends`, conflicts resolved to the most conservative value; see [profiles/README.md](../profiles/README.md#reference)).

| Key | Type | Default | Bounds | Layers | Meaning |
|---|---|---|---|---|---|
| `hid.claim_deadline` | duration | 2 s | 1 s-10 s | B P U | add event to first good read |
| `hid.rescan` | duration | 1 s | 200 ms-5 s | B U | hotplug fallback period: each rescan compares the `/dev/bus/usb` stamps and lists the bus only when they moved (and once a minute regardless); must stay inside 13.7 s. Driver-wide: set under `drivers.hid.rescan` |
| `hid.reset` | enum `auto`/`never` | `auto` | - | B P U | `never` forbids USB resets. |
| `hid.reset_backoff` | duration | 30 s, doubling | 5 s-1 h | B P U | wait before the first reset, doubled per attempt |
| `hid.reset_max_per_hour` | int | 3 | 0-12 | B P U | cap per sliding hour; 0 = no resets |
| `hid.transport.pacing` | duration | 0 ms (profile for first device: 50 ms) | 0-1 s | B P U | minimum gap between requests |
| `hid.transport.timeout` | duration | 3 s | 200 ms-30 s | B P U | per request |
| `hid.transport.retries` | int | 1 | 0-5 | B P U | retries per request |
| `hid.transport.interrupt` | enum `off`/`events`/`primary` | `off` | - | B P U | interrupt-in use |
| `hid.keep_constant_fields` | bool | true | - | B P | keep Constant fields with data |

`stale_after` is a host key (see [Host scope](#host-scope)). The `/3` bound is checked at load against the effective value.

### Status and identity

| Key | Type | Default | Bounds | Layers | Meaning |
|---|---|---|---|---|---|
| `status.<flag>` | variable spec, boolean result | generic profile | acyclic | P U | derive or remap one flag; the flags are the ones in the `status` object of the [state payload](reference.md#mqtt-payloads) |
| `status.online_discharging_means` | set of `on_battery`/`test_in_progress`/`calibrating` | `[calibrating]` | - | P U | meaning of on line + discharging (the guard against reading a discharging unit as on line). Mapping to `on_battery` is the only way a profile overrides the guard; `explain` flags it |
| `status.lb_debounce` | duration | 3 s | 0-60 s | B P U | device LB must hold this long before it counts |
| `self_test.hold_max` | duration | 60 s | 10-300 s | B P U | the longest a battery self-test holds the device's low battery and the charge and runtime thresholds back; the hold also ends at once when the test is no longer reported or mains is gone (input voltage below `input.transfer.low`; with none, below half `input.voltage.nominal`; with neither, below half the input voltage of the last reading on line; with no reference, below 50 V). A device that reports no runtime gets no hold. A hold restored after a restart on a device with neither `input.transfer.low` nor `input.voltage.nominal` ends at once (`ended: no_reference`): the last reading on line went with the old process. Time on battery, the comms rule and the runtime floor (the action chain, `actions.poweroff.host_stop_time`, the larger of the `shutdown` hook budget and `outputs.nut.hostsync`, `policy.grace` and `policy.threshold_hold`; never above `policy.runtime_low`) apply throughout |
| `status.ignore_device_lb` | bool | false | - | P U | ignore the device's low-battery flag |
| `identity.serial_is_garbage` | bool | false | - | P U | exclude the serial from the physical key and from `ups.serial` |
| `identity.model_name` | string | from device strings | 1-64 chars | P U | the name shown in Home Assistant, becomes `ups.model` (the device's product string when unset) |

### Per-source policy and structured keys

| Key | Type | Default | Bounds | Layers | Meaning |
|---|---|---|---|---|---|
| `policy.charge_low` | int % | 30 | 10-90 | B P U | critical at or below this charge, on battery. Per device may differ from the host value |
| `policy.runtime_low` | duration | 300 s | 60 s-1800 s, and the load check in the table above | B P U | critical at or below this runtime, on battery. `explain` warns if it is below the action chain + `host_stop_time` + the `shutdown` hook budget |
| `power_value` | int | 1 | 0-16 | B U | supplies this UPS feeds (0 = monitored only). Source setting, never in a profile |
| `variables.<name>` | variable spec | generic profile | - | P U | per-value pipeline |
| `hid.descriptor_patches[]` | list | none | - | P U | HID descriptor fixes, keyed `path`+`report`. HID-only data |
| `commands.<name>` | command spec | none | see [Full example](#full-example) | P | device write: one of five compiled-in names (`beeper.enable`, `beeper.disable`, `beeper.mute`, `test.battery.start.quick`, `test.battery.stop`) with explicit `write` target paths and a raw `value`. Variables are read-only. A command the profile offers for the device's descriptor may run. The profile format is in [profiles/README.md](../profiles/README.md#reference). `rupsd command` runs them |
| `devices.<name>.commands` | removed | - | - | - | the per-device allow-list is gone: any `commands` key under `devices.<name>` (list, mapping or dotted) is a load error naming the removal. Drop it; a command the profile offers runs without it |
| `variables.<name>.policy` | enum `use`/`ignore` | `use` | - | P U | `ignore` keeps the variable visible but out of thresholds |
| `variables.<name>.host_only` | bool | false | - | P U | host-side parameter, never read from or written to the device by the pipeline |

`policy.charge_low` and `policy.runtime_low` are the two policy keys that exist at both scopes. Thresholds use `measured`, `overridden` and `configured` values only. A `derived` value feeds a threshold only if listed in `policy.accept_derived` (see [Host scope](#host-scope)); otherwise that threshold is inactive and `explain` shows it as such. A source with no active trigger at all (no usable charge, runtime, device LB or `max_on_battery`) gets a warning and cannot leave dry-run. A threshold input older than `stale_after` while on battery counts as comms lost for that source. A device value (layers P/U/R for that device) replaces the host value for that source only. Resolution order for them: device R, device U, device P, host U, built-in.

### Device identification (user YAML only)

| Key | Type | Default | Bounds | Layers | Meaning |
|---|---|---|---|---|---|
| `devices.<name>.driver` | driver id | `hid` | a built-in driver | U | which driver handles this device |
| `devices.<name>.match` | map keyed by driver | none | see [Full example](#full-example) | U | which device this entry is, e.g. `match: { hid: { port: "1-5" } }`. Keys flatten to `<driver>.<k>` and all must equal. The `hid` driver offers `vid`, `pid`, `bcd_device` (compared as decimal, so `vid: 0x06da` equals `1754`), `port`, `serial`, `manufacturer`, `product` (strings) and `descriptor_sha256` (lowercase hex) |
| `devices.<name>.connection` | map | none | driver-defined | U | reserved for configured (non-hotplug) drivers; no driver reads it today |
| `devices.<name>.profile` | profile id | auto-match | must exist | U | pin a profile, bypass matching |
| `devices.<name>.*` | any key in the device-scope tables above | - | as the key | U | per-device override |

## Host scope

Resolved once per host through B and U. Not part of any profile: profiles carry device knowledge, not host wiring. Driver-wide settings sit under `drivers.<name>.`, outputs under `outputs.<name>.`, actions under `actions.<name>.`.

| Key | Type | Default | Bounds | Layers | Meaning |
|---|---|---|---|---|---|
| `node` | string | hostname (systemd); none in Docker, required (`node:` or `RUPSD_NODE`) | `[a-z0-9_-]`, 1-32 | B U | host id in topics and HA ids |
| `runtime` | enum `auto`/`systemd`/`docker`/`plain` | `auto` | - | B U | `HostEnv` choice. It supplies capabilities (D-Bus socket path, boot ID, state dir), not the shutdown path |
| `policy.min_supplies` | int | sum of `power_value` while nothing is configured (1 for one UPS) | 1-16 | B U | summed `power_value` that must stay non-critical. When nothing is configured every source has `power_value: 1` and the sum is recomputed on join and on `rupsd source forget`. If only `power_value`s are configured, it defaults to their sum at load. A configured value is never recomputed. A derived sum of 0 (every `power_value` 0, or no sources) means no source feeds this host: no supply-loss shutdown, and a warning. A configured value above the sum of configured `power_value`s is a load error (it could never be met) |
| `policy.stale_after` | duration | 15 s | 3 s-300 s, at least 3 x poll interval | B U | last good read to comms lost |
| `policy.deadtime` | duration | 30 s | 5 s-5 min, at least `stale_after` | B U | comms lost on battery to critical, from `last_ok` |
| `policy.ob_confirm` | duration | 5 s | 0-60 s | B U | on-battery sample to confirmed outage |
| `policy.grace` | duration | 0 s | 0-1 h | B U | critical to commit; mains return cancels |
| `policy.settle` | duration | 10 s | 0-5 min | B U | wait after first fresh snapshot on a new boot |
| `policy.threshold_hold` | duration | 5 s | 0-60 s | B U | a charge or runtime threshold must hold this long before the source is critical. Device LB keeps `status.lb_debounce` |
| `policy.accept_derived` | list of variable names | empty | canonical names | B U | derived values allowed to feed a threshold |
| `policy.max_on_battery` | duration | unset | 60 s-24 h | B U | critical after this long on battery |
| `policy.blind_on_line_after` | duration | unset | 10 min-7 d | B U | comms lost on line this long counts as critical (opt-in) |
| `policy.charge_low` / `policy.runtime_low` | as per device | as per device | as per device | B U | host defaults for the per-device keys |
| `actions.poweroff.enabled` | bool | false | - | B U | the one safety switch. false = dry-run, whatever the backend. Leaves dry-run only when the action check passes (see below) |
| `actions.poweroff.backend` | enum `logind`/`command` | `logind` | - | B U | how to power off. Dry-run is a runner mode, not a backend |
| `actions.poweroff.command` | argv list | none | `argv[0]` absolute, executable | B U | for `command`; also the fallback after 3 failed `PowerOff`. In Docker the default fallback (`systemctl poweroff --no-block`) is absent: the fallback is this command or none (`explain` states which) |
| `actions.poweroff.attempt_timeout` | duration | 15 s | 2 s-120 s | B U | per attempt |
| `actions.poweroff.wake_after` | duration | unset | 60 s-24 h | B U | set RTC alarm before `PowerOff` (opt-in). Persists `wake.json` ; never re-armed while it exists |
| `actions.poweroff.host_stop_time` | duration | 60 s | 10 s-10 min | B U | time the host needs to stop; An attempt that reported success counts as failed if the process is still alive after this + 30 s |
| `actions.hooks.<name>.on` | enum | required | `on_battery`, `on_line`, `low_battery`, `comms_lost`, `comms_restored`, `replace_battery`, `overload`, `shutdown_pending`, `shutdown_cancelled`, `shutdown` | U | what fires the hook. `on_line` fires after the outage was confirmed, `low_battery` after `status.lb_debounce` (not when the device flag is ignored), `replace_battery` and `overload` when the flag turns on (not before `policy.settle`, not from a stale read). The staged triggers run inside the shutdown path: `shutdown_pending` when the countdown starts, `shutdown_cancelled` when a countdown ends because supply returned, `shutdown` at the commit, before power-off (see `rehearse` and the budget below). `after` and `device` are load errors on them. A hook cannot be named like a built-in action (`poweroff`), and two names that are the same identifier (`stop-vms`, `stop_vms`) are a load error; its entry in the policy payload is `hook:<name>`. A hook has exactly one backend: `command`, `http` or `unit` |
| `actions.hooks.<name>.command` | argv list | required | `argv[0]` absolute, exists, executable; it and every directory above owned by root or the daemon user and not writable by group or others. A group or world writable directory is accepted only when it is sticky and the entry below it is a real file or directory (not a link) owned by root or the daemon user. Links are followed only after the link itself is checked | U | no shell, no templating. The check runs off the runtime at start, on reload, every 30 s and before each run. A command that fails it never stops the daemon or a reload: the hook does not run, and health `hook.<name>` is degraded with the reason (the sandbox is named when the path is under `/home` or not visible) until it passes. When the command exits, its whole process group is killed: a notify hook must not daemonise. The environment is `PATH` plus `RUPSD_HOOK`, `RUPSD_TRIGGER`, `RUPSD_NODE`, `RUPSD_DEVICE`, `RUPSD_REASON`, `RUPSD_DRY_RUN`, `RUPSD_DEADLINE_SECS`, `RUPSD_TIMESTAMP` (RFC 3339), `RUPSD_POWER`, `RUPSD_BATTERY_CHARGE`, `RUPSD_BATTERY_RUNTIME`, `RUPSD_ON_BATTERY_SECS` (empty when unknown), `RUPSD_AFTER_S` (empty without `after`), and `RUPSD_TEST=1` under `rupsd hook test` |
| `actions.hooks.<name>.unit.name` | string | required with `unit` | `[A-Za-z0-9:_.-]+\.service`, matched exactly: no template instance (`@`), no other unit type (a load error) | U | the `unit` backend: the daemon writes the hook's fields as one JSON object to `<runtime dir>/hooks/<hook>.json` (`/run/rupsd/hooks`, beside the control socket; directory 0750, file 0640, written through a temporary file and a rename; see [Hooks](reference.md#hooks)), then calls `StartUnit(<name>, "fail")` on the system bus and waits for the job up to the hook `timeout`. Job result `done` is `ok`; `failed`, `timeout`, `canceled`, `dependency`, `skipped` are `failed`, with the job result as `unit_result` in `hook_finished` and `rupsd hook test`. At the timeout the result is `timeout` and the unit is left to systemd: the daemon cannot stop it. The check (at start, on reload, every 30 s and before each run; it never starts anything): the unit loads (`LoadState` `loaded`) and its `TimeoutStartSec` and `TimeoutStopSec` are not above the hook `timeout` (`infinity` is above). A failed check never stops the daemon or a reload: health `hook.<name>` is degraded with the reason and the hook does not run. polkit is not asked (only root may pass it the `unit` detail): the first start proves the rule, so run `rupsd hook test <name> --yes` after installing it. A start polkit refuses (systemd answers `InteractiveAuthorizationRequired`; `AccessDenied` and the polkit errors count too) is a failed run whose reason names the rule and the scaffold, and health `hook.<name>` stays degraded with it until a run succeeds. `rupsd hook scaffold <name>` prints the unit file, the polkit rule and the config. The unit's stop timeout is added twice to the static floors (systemd waits `TimeoutStopSec` after SIGTERM and again after SIGKILL when it stops a hook unit still running at power-off; the check holds it to the hook `timeout`, so twice that is the bound used). The name may not start with `-` or hold `..` |
| `actions.hooks.<name>.http.url` | string | required with `http` | `http://` or `https://` with a host, no `user:password@` (a load error that does not echo the URL) | U | the `http` backend: one `POST` with `Content-Type: application/json` and the hook's fields as one flat JSON object (see [Hooks](reference.md#hooks)). One attempt, no redirect followed (a 3xx is a failure), the answer is read only as far as its status line and never logged; `2xx` is `ok`, anything else `failed`, with the status as `http_status` in `hook_finished` and in `rupsd hook test`. HTTPS is verified against the system roots (`SSL_CERT_FILE` or the distro bundle); there is no switch to skip verification. Nothing about it follows `outputs.mqtt.ca_file`. The `Debug` form of a hook, `rupsd status` and the policy payload (and with it HA) show the scheme and host only (`https://ntfy.example/...`), never user information, the path or the query. The URL may hold a secret (a webhook id) and is never logged |
| `actions.hooks.<name>.http.secret_file` | absolute path | none | a regular file, not readable by others (`chmod 600` or `640`), one token of visible ASCII | U | sent as `Authorization: Bearer <contents, trimmed>`. Read at every call, so a rotated token needs no reload. A file that is missing, readable by others or not a token never stops the daemon or a reload: health `hook.<name>` goes degraded with the reason (checked like a command: at start, on reload, every 30 s and before each run) and the hook does not call out. The token appears in no log, event, error or debug output |
| `actions.hooks.<name>.http.ca_file` | absolute path | none | readable PEM with at least one certificate | U | certificates trusted for this hook in addition to the system roots, for a private CA (a local Gotify or Home Assistant). It adds, never replaces; without a system bundle it is trusted alone. A file that is missing or has no certificate never stops the daemon or a reload: health `hook.<name>` goes degraded with the reason and the hook does not call out. The TLS configuration is built once per hook definition (at the first check after a start or reload), so the bundle is read and any skipped certificate is logged once |
| `actions.hooks.<name>.http.timeout` | duration | 10 s | 1 s-60 s | U | same as the hook's `timeout` (set one of them, not both); covers name resolution, connect, TLS and the answer. At the deadline the request is dropped and the connection closed; the result is `timeout` |
| `actions.hooks.<name>.timeout` | duration | 10 s | 1 s-60 s | U | SIGTERM to the process group at the timeout, SIGKILL 2 s later (a `unit` hook's job is left to systemd). For a `shutdown` hook it also sets the budget: power-off waits for the `shutdown` hooks for at most the largest `timeout` among the enabled ones (zero without any, and then nothing changes), and a hook still running then is killed (`command`) or abandoned (`http`, `unit`). There is no separate budget key. The budget costs battery: raise `policy.runtime_low` and `policy.deadtime` by it. The budget is fixed once, at the commit, and counts from it, so a daemon restart or a reload grants no fresh budget; the early stage (hooks) is rerun once after a restart at most |
| `actions.hooks.<name>.rehearse` | bool | false | only on `shutdown_pending`, `shutdown_cancelled`, `shutdown` (a load error elsewhere) | U | in dry-run a staged hook is logged with what would run and not run. With `rehearse: true` it runs in dry-run too, told `RUPSD_DRY_RUN=1` (and `dry_run: true` in an `http` body), so "stop the VMs" can be rehearsed before the first real outage. A rehearsal is not recorded in `state.json`. The mode is the one the countdown started in: if the action check passes during a dry-run countdown, that countdown ends (`shutdown_cancelled`) and a fresh live one starts (`shutdown_pending`) |
| `actions.hooks.<name>.enabled` | bool | true | - | U | turns the hook off without removing it |
| `actions.hooks.<name>.device` | string | any device | - (a load error on a staged trigger: they are about the host) | U | only events of this device fire the hook |
| `actions.hooks.<name>.after` | duration | none | longer than 0; only with `on: on_battery`, `low_battery` or `comms_lost` (any other trigger is a load error) | U | the hook runs when this long has passed since the trigger fired, if the condition still holds, and not at the trigger itself (upssched's START-TIMER and CANCEL-TIMER). The timer is per hook and device and counts from when the condition began, by the boot clock. It is dropped when the opposite transition comes first: any `on_line` for `on_battery` (also the unconfirmed one that ends a blip shorter than `ob_confirm`), the device's low-battery or shutdown-imminent flag clearing for `low_battery`, `comms_restored` for `comms_lost`; a removed device drops its timers. It fires once per outage. A restart in the same boot keeps the timers (a fired one does not fire again, a pending one fires at its original time, at once if that has passed, but only after the device's first fresh reading confirms the condition still holds, and it is dropped if it does not; timers of a device no longer in `devices` are dropped at restart and reload); a new boot starts clean. A reload counts a changed `after` from the same start, and a hook added during the condition counts from its start when that is known. The hook gets `RUPSD_AFTER_S` (this value in seconds; empty for a hook without `after`). `rupsd hook test` ignores it |
| `drivers.<name>.*` | driver-wide keys | per driver | per key | B U | driver-wide settings, e.g. `drivers.hid.rescan` (see [Lifecycle, poll, driver keys](#lifecycle-poll-driver-keys)) |
| `outputs.mqtt.host` | string | unset (MQTT off) | hostname or IP | B U | broker |
| `outputs.mqtt.port` | int | 1883, 8883 when `tls` | 1-65535 | B U | broker port |
| `outputs.mqtt.tls` | bool | false | - | B U | TLS to the broker, verified (certificate and host name; no insecure switch). Client certificates (mTLS) are not supported |
| `outputs.mqtt.ca_file` | path | unset (system bundle) | readable PEM with at least one certificate | B U | CA to trust for `tls`, for a private CA; unset uses `SSL_CERT_FILE`, else the distro bundle |
| `outputs.mqtt.username` | string | unset | - | B U | broker user name |
| `outputs.mqtt.password_file` | path | unset | readable, mode 0600 or 0640 | B U | password is never inline |
| `outputs.mqtt.client_id` | string | `rupsd-<node>` | 1-64 chars | B U | MQTT client id |
| `outputs.mqtt.heartbeat` | duration | 30 s | 5 s-10 min | B U | state republish; `expire_after` is 3 x this |
| `outputs.mqtt.entity_prefix` | string | unset | `[a-z0-9_]`, 0-16 | B U | keep old HA entity names: entity ids become `<prefix>_<alias>` for the device named `ups` and `<prefix>_<name>_<alias>` for any other, where `<alias>` is the HA NUT integration's name for the key when it has one, else the slug of the entity name |
| `outputs.mqtt.commands` | list of command names | empty (off) | `beeper.enable`, `beeper.disable`, `beeper.mute`, `test.battery.start.quick`, `test.battery.stop`; an unknown name is a load error | B U | device commands taken over MQTT, per command, on `rupsd/<node>/<device>/cmd` and from Home Assistant's buttons (`press/<command>`). Empty means rupsd does not subscribe to either. Forced shutdown is never available over MQTT. The nonce on `cmd` is replay protection, not authentication, and a button press has none: both need a broker ACL (see [install.md](install.md)). The gate still applies (the profile must offer the command for the device's descriptor, and the self-test rules hold) |
| `outputs.mqtt.allow` | list of `settings`/`device_writes`/`commands` | empty | - | B U | reserved: classes of MQTT writes. Only commands exist today, and they are set with `outputs.mqtt.commands` |
| `outputs.nut.enabled` | bool | false | - | B U | the read-only NUT-protocol server (see [NUT server](reference.md#nut-server)). Off unless set. A password-file or bind failure degrades health `nut` and leaves the output off; the daemon keeps running |
| `outputs.nut.listen` | string | `127.0.0.1:3493` | `address:port` | B U | explicit address. Loopback is useless for another host (a NAS, a container peer); use `0.0.0.0:3493` or a LAN address with `allow`. Start warns when `users` is set and this is loopback |
| `outputs.nut.allow` | list of CIDR | empty (every address) | `10.0.0.0/8`, `192.168.1.5`, `fd00::/8`; a bad entry is a load error | B U | peers outside the list are closed at once |
| `outputs.nut.users.<name>.password_file` | path | none | name 1-64 chars without spaces or quotes; file mode 0600 or 0640, first line is the password | U | a user that may `LOGIN` (upsmon needs it). The password is never inline and never logged. A map of user-named entries like `actions.hooks`; changing it needs a restart |
| `outputs.nut.limits.connections` | int | 64 | 1-4096 | B U | connections in total; more are closed at once |
| `outputs.nut.limits.per_address` | int | 8 | 1-4096 | B U | connections from one address |
| `outputs.nut.limits.reserved` | int | 4 | 0-4096 | B U | of `connections`, the last places are for logging in only: a connection that takes one may only send `USERNAME`, `PASSWORD`, `LOGIN`, `LOGOUT`, `VER`, `NETVER`, `PROTVER`, `HELP`; any other command gets `ERR ACCESS-DENIED` and the connection closes, so readers cannot lock the users out. Must be below `connections` (a load error otherwise) |
| `outputs.nut.limits.pre_login_timeout` | duration | 10 s | 1 s-5 min | B U | the first line must be complete within this; a connection on a reserved place must have logged in within it of its accept (one deadline, not per line) |
| `outputs.nut.limits.idle_timeout` | duration | 120 s | 5 s-1 h | B U | each later line must be complete within this (a line trickled in byte by byte does not extend it). A reply the peer does not take within 5 s ends the connection |
| `outputs.nut.limits.max_line` | int | 1024 | 64-65536 | B U | longest line in bytes; a longer one gets `ERR INVALID-ARGUMENT` and the connection closes |
| `outputs.nut.hostsync` | duration | 15 s | 0-120 s | B U | host sync: after a live commit the power-off waits until every client logged in at the commit has read `FSD` or left, at most this long, alongside the `shutdown` hooks (see [NUT server](reference.md#nut-server)). 0 turns it off. It joins the hook budget (the larger counts), so it is added to `host_stop_time` in the `runtime_low` and `deadtime` floors; the warning names `outputs.nut.hostsync`. Not waited for on a device low battery or comms-loss commit or in dry-run. Turning the NUT output on raises the no-wait threshold (runtime below `host_stop_time` plus the budget) by however much `hostsync` exceeds the hooks' own budget, so `shutdown` hooks that were awaited before may now be started and not awaited. After a daemon restart in the middle of a commit the wait ends at once: no client has logged in again to be counted |
| `diagnostics.ring_size` | int | 256 | 16-4096 | B U | driver transactions kept in the ring buffer |

The action stage is fixed for each action: `poweroff` runs at stage `power_off`. Not a key.

Action check gate (fixed behaviour, not keys). The check runs at startup with retry and backoff (1 s doubling to 60 s) until it passes, then every 6 h. The action leaves dry-run on the first pass. The fallback is checked too. After the fallback fails, the chain keeps cycling with backoff until the process dies.

State dir. Persistence failures never end the daemon (not writable, write failure, corrupt file, failed rename): it logs, publishes an event, keeps monitoring, and refuses to leave dry-run (at startup) or raises an alert (later). In a container the action also stays in dry-run unless `/var/lib/rupsd` lives on a persistent mount (a volume or bind mount on it or a parent), not the container root or a tmpfs.

Multi-UPS sources. If any device sets `power_value` or `policy.min_supplies` is set, an unconfigured joiner gets `power_value: 0` and a warning ("monitored only; set power_value if it feeds this host").

Health. Adapters and outputs report `health: {name: ok|degraded|down, detail}` in the `policy` payload and the `status` socket op. Not keys.

Notes on hooks. The daemon's umask is 077 only while a hook is forked, set process-wide: a file the daemon writes at that moment can end up 0600 (tighter, harmless). Descriptors above 2 are not closed in the child (that needs `unsafe`); every descriptor the daemon opens is close-on-exec, so only one inherited from outside the daemon could leak. `replace_battery` and `overload` hooks fire again after a daemon restart while the flag is still on, and a hook added by a reload while the flag is on does not fire until the flag next turns on.

Every hook is in `rupsd status` (and `--json`) and in the policy payload, which HA shows as the `hooks` attribute of the node's Shutdown state sensor (see [MQTT payloads](reference.md#mqtt-payloads)): its name, trigger, backend, target (the command's `argv[0]` only, the unit name, or the URL's scheme and host), `enabled`, the check (`ok`, `disabled`, `not checked yet`, or the reason health `hook.<name>` gives) and the last run since the daemon started (result, time, duration, and the exit status, HTTP status or unit result when known), taken from its `hook_finished` event; a run of `rupsd hook test` counts as one. A reload that gives a name another trigger, backend or target drops its last run. HA gets at most 32 hooks. Arguments, the URL's path and query, and the secret file appear in none of them. Each hook also has a check sensor on the node device in HA; removing the hook retracts it, at a reload or at the next start (it stays only if HA is offline for the whole run that first leaves the hook out and rupsd then restarts again).

## User YAML

The file is `/etc/rupsd/rupsd.yaml`. Changes under `actions.hooks` apply on a reload.

### Schema versioning

- `schema: 1` is required in `rupsd.yaml` and in every profile.
- An unknown major version is a load error. Minor additions arrive as optional keys and do not bump `schema`.
- Profiles also carry `profile_version` (integer). A `profiles.d` profile with the same id as an embedded one is a load warning and wins only if its `profile_version` is higher.
- `state.json` has its own `v`; a newer `v` is kept, logged, and the daemon runs without restore.
- Canonical names are stable; a rename needs an alias for one major. Deprecation: one minor release with a warning before removal.
- Unknown keys are a load error (`deny_unknown_fields`), except keys starting with `x-`, which are stripped before typed parsing and ignored (comments for tools).
- A load error in `rupsd.yaml` never triggers a shutdown. After every successful load rupsd keeps a copy as `/var/lib/rupsd/rupsd.yaml.last-good`. If the current file fails to load and that copy exists, rupsd runs on it, raises `config_invalid` (event, HA problem entity, error log naming the line, or the key path for type and bound errors), and `explain` shows that the last-good copy is in use. Only with no last-good copy does the daemon exit, before any device is claimed. Without this, one bad edit plus a restart or reboot leaves the host unmonitored in a restart loop. A bad profile only disables that profile.

### Environment variables

Every host key can also be set as an environment variable, for containers that would rather not mount a file. The name is `RUPSD_` plus the key in upper case, with `__` between levels:

| Variable | Key |
|---|---|
| `RUPSD_NODE=rack1` | `node` |
| `RUPSD_POLICY__CHARGE_LOW=30` | `policy.charge_low` |
| `RUPSD_OUTPUTS__MQTT__HOST=192.168.1.10` | `outputs.mqtt.host` |
| `RUPSD_OUTPUTS__MQTT__PASSWORD_FILE=/run/secrets/mqtt` | `outputs.mqtt.password_file` |
| `RUPSD_ACTIONS__POWEROFF__ENABLED=true` | `actions.poweroff.enabled` |
| `RUPSD_ACTIONS__POWEROFF__COMMAND=[/usr/local/sbin/off, -f]` | `actions.poweroff.command` |

- The value is read as one YAML value, so `30` is a number, `true` a boolean and `[a, b]` a list. An empty value counts as unset.
- A variable wins over the same key in `rupsd.yaml` (and in the last-good copy), and goes through the same type, bound and cross-key checks. Errors name the variable, and `explain` gives `env RUPSD_...` as the origin.
- Host keys only. `devices`, `device_defaults`, `actions.hooks` and `outputs.<name>.users` are named entries and stay in YAML; a variable for one of them is a load error, as is a name under no host key (`RUPSD_POLCY__...`).
- Secrets are still files: point `outputs.mqtt.password_file` at a mounted secret.
- Names rupsd sets for hooks (`RUPSD_HOOK`, `RUPSD_DEVICE`, ...) and the compose ids `RUPSD_UID` and `RUPSD_GID` are not config and are ignored. Hooks never see the daemon's variables.
- The variables are read at start. A reload rereads `rupsd.yaml` but not the environment; change a variable with a restart.

### Full example

```yaml
schema: 1
node: rack1            # required in Docker; default hostname on systemd
runtime: auto

drivers:               # driver-wide settings, per driver
  hid:
    rescan: 1s

outputs:
  mqtt:
    host: 192.168.1.10
    port: 8883
    tls: true
    username: rupsd
    password_file: /etc/rupsd/mqtt.pass
    client_id: rupsd-rack1
    heartbeat: 30s

actions:
  poweroff:            # stage power_off, fixed for this action
    enabled: true        # false = dry-run
    backend: logind      # logind | command
    command: [/usr/local/sbin/poweroff-host]   # fallback / `command` backend
    attempt_timeout: 15s
    host_stop_time: 60s

policy:
  min_supplies: 1
  stale_after: 15s
  deadtime: 30s
  threshold_hold: 5s
  max_on_battery: 20m
  charge_low: 30         # host default for every UPS

devices:
  server:                # the name: topics and HA ids use it
    driver: hid          # default hid
    match:
      hid:
        port: "1-5"      # or vid, pid and serial
    # connection: ...    # reserved: driver-defined, for configured (non-hotplug) drivers
    profile: powerwalker-vi-1200-shl     # optional pin
    power_value: 1
    policy.runtime_low: 240s             # per-device threshold
    poll.interval: 5s
    hid:                 # driver-scoped keys
      transport:
        pacing: 50ms
    variables:
      ups.delay.shutdown:  # host-side parameter
        host_only: true
        value: 20
  bench:                 # unprofiled device: the 720 W case
    match:
      hid:               # example ids
        vid: 0x0001
        pid: 0x0001
    power_value: 0
    variables:
      ups.realpower.nominal:  # configured, enables the derived ups.realpower
        value: 720
  switch:
    match:
      hid:
        vid: 0x051d
        pid: 0x0002
    power_value: 0                       # feeds a switch only
```

Rules:

- `match` is keyed by driver. Under `hid`: `port` (USB port path), or any of `vid`, `pid`, `serial`. All present keys must match. Serial is honoured only if the profile does not mark serials garbage.
- Device keys may be written flat (`policy.runtime_low: 240s`) or nested (`policy: { runtime_low: 240s }`); both are the same key.
- A device-scope key the device's driver does not declare is a load error (see [Device scope](#device-scope)).
- Enum variables (`ups.beeper.status`, `ups.test.result`, `battery.type`, `ups.type`) accept only their registry tokens as literals (`value`, `fallback`, `enum` outputs). Spellings are normalised (`PbAc` becomes `lead_acid`, `Line-Interactive` becomes `line_interactive`); anything else, including `unknown`, is a config error. Drop an `enum` `default`: an unmapped value is simply absent.
- `variables` entries use the profile variable spec. Stage edits across layers: `stage: ~` clears an inherited stage, `transform+: [...]` appends, `transform: [...]` replaces, `remove: true` stands alone in its entry (else load error).
- Device writes happen only through a profile's `commands`; variables are read-only. The names are the five compiled-in ones; another name in a profile is an error. A command the profile offers for the device's descriptor may run; user config has no `commands` key (`devices.<name>.commands` is a load error naming its removal). Host-side parameters such as `ups.delay.shutdown` are variables with `host_only: true`.
- `match` accepts `pid` as a list. The key for the device release is `bcd_device`.

### Unnamed devices and names

A device with no `devices.<name>` entry is named automatically: one UPS gets the name `ups`; several get a slug the driver supplies from the physical key (for `hid`, the port path: `ups_1_5`) and a startup warning. Names assigned this way are persisted by physical key (opaque `DeviceKey`, e.g. `hid:06da:ffff@1-5`) in `/var/lib/rupsd/names.json` and are never auto-renamed: a later UPS or a port change cannot take another device's name. A name in `rupsd.yaml` always wins and updates the file. `rupsd source forget <name>` (local CLI) removes a device from the running policy, the persisted source list and `names.json` in one step.

### Runtime writes

Nothing writes settings at runtime. rupsd does not load a runtime settings file and does not accept settings over MQTT. Forced shutdown goes through the CLI (local socket, root or group `rupsd` only), and `rupsd source forget <name>` retires a source.
