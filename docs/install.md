# Installing rupsd

rupsd runs under systemd or in Docker. Both read `/etc/rupsd/rupsd.yaml`. Both start with shutdown in dry-run: rupsd monitors and logs what it would do, but never powers the host off until you turn that on.

The files named below are in [`packaging/`](../packaging/README.md). rupsd never installs host files itself. Copy them yourself.

## Prerequisites

- Linux with a USB UPS. Supported devices have a profile (see the udev file for the list, or `profiles/<brand>/` in the repository). A newer or local profile can go in `/etc/rupsd/profiles.d/`, flat or copied with its brand folder (`profiles.d/<brand>/<id>.yaml`).
- An MQTT broker you control, and Home Assistant with MQTT discovery, if you want the entities. MQTT is optional for monitoring and shutdown.
- For host shutdown through logind: systemd and polkit.
- A `rupsd` binary for your architecture (static musl build), or the container image.

## Install with systemd

```sh
install -m 0755 rupsd /usr/bin/rupsd
install -m 0644 packaging/systemd/sysusers.d/rupsd.conf /usr/lib/sysusers.d/
install -m 0644 packaging/systemd/rupsd.service /etc/systemd/system/
install -m 0644 packaging/udev/70-rupsd.rules /etc/udev/rules.d/
install -m 0644 packaging/modprobe/rupsd.conf /etc/modprobe.d/
install -m 0644 packaging/polkit/50-rupsd.rules /etc/polkit-1/rules.d/
systemd-sysusers
install -d -m 0755 /etc/rupsd
```

Then:

1. Write `/etc/rupsd/rupsd.yaml` (see "Minimal config").
2. Reload udev and replug the UPS USB cable: `udevadm control --reload && udevadm trigger`.
3. The modprobe file keeps the kernel `usbhid` driver off devices whose profile says so. Reload `usbhid` or reboot. If `usbhid` is built into the kernel, use the kernel command line entry described in the file.
4. `systemctl daemon-reload && systemctl enable --now rupsd`.

The unit runs as `rupsd`, with state in `/var/lib/rupsd` and the control socket in `/run/rupsd`.

## Install with Docker

The image holds only the binary and a CA bundle. It has no shell. The compose file runs it as the host's `rupsd` user.

The host still needs these files, because a container cannot install them:

- the udev rule (`packaging/udev/70-rupsd.rules`), so group `rupsd` can open the USB device;
- the modprobe file, if your UPS profile needs it;
- the `rupsd` user and group (the sysusers file), whose IDs the container runs as;
- the tmpfiles file, which creates `/var/lib/rupsd` owned by `rupsd` for the container's state;
- the polkit rule, if you want the `logind` backend.

```sh
install -m 0644 packaging/systemd/sysusers.d/rupsd.conf /usr/lib/sysusers.d/
install -m 0644 packaging/systemd/tmpfiles.d/rupsd.conf /usr/lib/tmpfiles.d/
systemd-sysusers
systemd-tmpfiles --create rupsd.conf
```

Copy `packaging/docker/compose.yaml` (it pulls `ghcr.io/jkaberg/rupsd:latest`; pin a version tag if you prefer) and put your config in `/etc/rupsd` on the host, or set host keys as `RUPSD_*` variables under `environment:` (see [Environment variables](settings.md#environment-variables)). In Docker, `node` is required: `node:` in `rupsd.yaml` or `RUPSD_NODE`. With no `rupsd.yaml` at all, rupsd runs on the defaults, and `RUPSD_NODE` alone is enough to start monitoring in dry-run. Next to `compose.yaml`, write the host user's IDs to `.env` (compose refuses to start without them):

```sh
echo "RUPSD_UID=$(id -u rupsd)" > .env
echo "RUPSD_GID=$(getent group rupsd | cut -d: -f3)" >> .env
```

Then `docker compose up -d`.

The compose file sets `init: true`: hooks run commands in the container, and the daemon is not written to reap orphans, so Docker's init process (as PID 1) does it and no zombie stays behind. Keep it when you copy the file.

The compose file mounts `/etc/rupsd` read-only, `/dev/bus/usb`, `/run/udev` and the host's `/var/lib/rupsd`. The state directory must be persistent. Leaving dry-run is refused when `/var/lib/rupsd` is the container root or a tmpfs.

### Shutdown from a container

logind accepts `PowerOff` from the container over the host's D-Bus socket when polkit allows it. To use it, uncomment the `/run/dbus/system_bus_socket` mount in the compose file. The polkit rule matches the user name `rupsd`, and the container runs as that user's UID. The poweroff check (below) tells you the true answer.

If the check fails, use the `command` backend. The scratch image has no shell or shutdown tool, so the command must exist inside the container or be reachable some other way. If you cannot provide one, stay in dry-run and shut the host down by other means.

```yaml
actions:
  poweroff:
    backend: command
    command: [/usr/local/sbin/poweroff-host]
```

`argv[0]` must be absolute and executable where rupsd runs.

## Minimal config

```yaml
schema: 1
node: rack1                 # required in Docker; defaults to the hostname

outputs:
  mqtt:
    host: 192.168.1.10
    port: 8883
    tls: true
    username: rupsd
    password_file: /etc/rupsd/mqtt.pass   # mode 0600 or 0640

actions:
  poweroff:
    enabled: false          # dry-run
    backend: logind

devices:
  server:                   # the name used in topics and entity ids
    power_value: 1
```

Keep the password in its own file, readable by the `rupsd` user:

```sh
install -m 0640 -o root -g rupsd /dev/stdin /etc/rupsd/mqtt.pass
```

Type the password, then Ctrl-D. See [settings.md](settings.md) for every key. Add `match: { hid: { port: "1-5" } }` (or `vid` and `pid`) to a device entry to say which USB device it is, which you need with more than one UPS.

## MQTT broker

Use authentication and an ACL. rupsd writes state under `rupsd/<node>/` and discovery configs to `homeassistant/device/<id>/config`. It reads `homeassistant/status` (Home Assistant's birth message) and its own retained topics under `rupsd/<node>/#`, which it cleans up at startup. Give its user nothing else. For Mosquitto, with node `rack1`:

```
# /etc/mosquitto/acl
user rupsd
topic readwrite rupsd/rack1/#
topic write homeassistant/device/+/config
topic read homeassistant/status
```

```
# mosquitto.conf
allow_anonymous false
password_file /etc/mosquitto/passwd
acl_file /etc/mosquitto/acl
```

Create the user with `mosquitto_passwd -c /etc/mosquitto/passwd rupsd`. Home Assistant needs its own broker user with its own ACL.

Use TLS (`tls: true`) whenever the broker is not on localhost. The port then defaults to 8883. rupsd verifies the broker certificate and its host name; there is no switch to skip that. By default it trusts the system CA bundle (`SSL_CERT_FILE`, else `/etc/ssl/certs/ca-certificates.crt` or `/etc/pki/tls/certs/ca-bundle.crt`); the container image carries one for public CAs. For a broker with a private CA, point at its PEM:

```yaml
outputs:
  mqtt:
    host: broker.lan
    tls: true
    ca_file: /etc/rupsd/broker-ca.pem
```

In Docker, mount the file into the container. The certificate must name the host you set. If the CA file or bundle is missing or empty, only the MQTT output goes down (see `rupsd status`); the daemon keeps running. Client certificates (mTLS) are not supported yet.

### Device commands over MQTT

Off by default. `outputs.mqtt.commands: [beeper.mute, ...]` turns on the named commands, and rupsd then also listens on `rupsd/<node>/<device>/cmd` and `rupsd/<node>/<device>/press/<command>` and answers on `rupsd/<node>/<device>/result`. The `id` in a request is a nonce: it is replay protection, not authentication. Anyone who can publish to those topics can run the opted-in commands, and a button press carries no nonce or id at all (a redelivery by the broker can run it twice), so the broker ACL is the only authentication. Let only Home Assistant's user publish to them (replace `homeassistant` with your Home Assistant broker user). The rupsd user already reads and writes everything under `rupsd/rack1/` in the ACL above; add these lines for Home Assistant and give no other user write access to `rupsd/rack1/+/cmd` or `rupsd/rack1/+/press/+`:

```
# /etc/mosquitto/acl, in addition
user homeassistant
topic write rupsd/rack1/+/cmd
topic write rupsd/rack1/+/press/+
topic read rupsd/rack1/+/result
```

## NUT clients (read-only)

Not yet verified against real clients (`upsc`, `upsmon`, Synology DSM).

The `nut` output serves the devices to NUT clients on the network, read only. It is off by default:

```yaml
outputs:
  nut:
    enabled: true
    listen: 0.0.0.0:3493        # default 127.0.0.1:3493 reaches no other host
    allow: [192.168.1.0/24]     # recommended whenever listen is not loopback
    users:
      upsmon:
        password_file: /etc/rupsd/nut.pass   # mode 0600 or 0640
```

Each device is one ups named by its config name (Synology DSM wants a device named `ups`). `upsc ups@host` lists the variables; a monitor logs in with the user and password. The protocol is plain text: use it on a trusted network only. In Docker, publish the port (see the commented `ports` lines in `packaging/docker/compose.yaml`) and set `listen` to an address inside the container, not loopback. Start logs a warning when users are set and the listener is loopback only. If the port cannot be bound or a password file has the wrong mode, `rupsd status` shows health `nut` degraded and the daemon keeps running. The packaged systemd unit does not restrict binds, so it needs no change.

In live mode a client that shuts down on `OB LB` follows rupsd's own thresholds: `LB` is added for a device the policy holds critical (charge, runtime, time on battery), not only when the device reports it. That is when the source turns critical, which is before the rupsd host's own grace ends, and a cancelled countdown does not bring `LB` back. A source that went critical for lost comms while on battery stays critical, so `LB` stays, until mains returns (the policy latch). In dry-run (not armed) rupsd adds no `LB`: the rupsd host stays up, so no client is told to go down; the device's own low-battery flag always passes through. After a live commit every ups reads `FSD` (also when its device has gone silent, and right after a restart in the same boot), so `upsmon` shuts the client down. A dry-run commit changes nothing on the wire, so a rehearsal does not shut down your NAS. When a device loses comms the variables become `ERR DATA-STALE` and the client applies its own dead-time rule; rupsd does not invent `LB` for that.

Clients must be configured as `secondary` (`MONITOR ups@host 1 user pass secondary` in `upsmon.conf`): `PRIMARY` and `MASTER` are refused, so a `primary` client cannot start.

Anyone who can reach the port can read, without a login, every variable of every device (serial number included), the device names, the login counts and the server version. Limit it with `allow` and a firewall. A failed bind (port taken) is retried with a growing delay up to 60 s while health `nut` stays degraded.

## First-run checks

Run these after the first start.

```sh
rupsd status          # devices, policy state, output health
rupsd status --json
```

On systemd the control socket is `/run/rupsd` (mode 0750), so run it as root or as a member of group `rupsd`.

In Docker: `docker compose exec rupsd /rupsd status`. The image has no shell, so call the binary directly.

- `rupsd status` lists your UPS and the policy state.
- Offline, `rupsd explain --config /etc/rupsd/rupsd.yaml --fixture <dump>` prints the effective settings and where each value comes from. Make a dump with `rupsd dump --out ups.dump`: with rupsd running it goes through the daemon, otherwise it reads the USB device directly. Add `--key <k>` for one key.
- In the logs (`journalctl -u rupsd`, or `docker compose logs rupsd`), look for `dry-run: would power off the host` during a test, and for `action check passed` or `action check failed`.
- The poweroff check: with `backend: logind` it asks logind `CanPowerOff`. It must pass, and the logs must say so. A failure is logged with the cause, such as a missing polkit rule.
- Home Assistant shows a device named after your node and UPS, with entities.

Until the check passes, rupsd stays in dry-run, so this is safe to leave running.

## Leaving dry-run

Dry-run ends only when all three hold: `actions.poweroff.enabled: true`, the poweroff check passes, and the state dir is persistent and writable. Do this in a maintenance window.

1. Confirm the poweroff check passes in the logs.
2. Confirm the state dir is persistent and writable. In Docker it must be a volume or bind mount.
3. Set a short `policy.max_on_battery` in the YAML for the test.
4. Set `actions.poweroff.enabled: true` in the YAML and restart (`systemctl restart rupsd` or `docker compose restart rupsd`). `docker compose up -d` does not restart a container when only the mounted config file changed, so use `restart`.
5. The logs say `the action check passed: leaving dry-run`. If the state dir is not writable, or a source has no active trigger, rupsd refuses and says why.
6. Test on battery: unplug mains, and confirm the host powers off cleanly. Time it and set `actions.poweroff.host_stop_time` to that plus a margin.
7. Restore `policy.max_on_battery` in the YAML and restart again.

## Commands

`rupsd command <device> <name>` sends one command to the UPS through the daemon, and `rupsd command <device> --list` shows what the device offers. Five commands exist: `beeper.enable`, `beeper.disable`, `beeper.mute`, `test.battery.start.quick` and `test.battery.stop`. A profile can map them but never add others.

A command runs when the device's profile offers it for that device; there is nothing to allow in `rupsd.yaml`. An old `devices.<name>.commands` allow-list is a load error naming its removal: delete it.

A refused command says why: `not_offered`, `device_offline`, `on_battery` (a self-test never starts on battery), `busy` (queue full) or `not_sent` (it failed before it went out, exit code 7, safe to retry). `outcome_unknown` and `timeout` (exit code 9) mean the write may have been applied: check the device before retrying, do not retry blindly. Every attempt raises a `device_command` event with the real result.

A self-test briefly runs the load on battery. Use it on a UPS that is on mains, with the host not at risk from a short dip in runtime.

## Hooks

A hook runs a command, calls a URL or starts a systemd unit when something happens. `actions.hooks.<name>` in `rupsd.yaml`:

```yaml
actions:
  hooks:
    tell-me:
      on: on_battery
      command: [/etc/rupsd/hooks/notify]
      timeout: 20s
```

`/etc/rupsd/hooks/notify` is a script you write, owned by root, mode 0755, in a directory root owns that nobody else can write to. rupsd refuses a command whose file or any directory above it is writable by group or others, or owned by someone other than root or the `rupsd` user. The trigger tells what happened in `RUPSD_TRIGGER`, the device in `RUPSD_DEVICE`; settings.md lists the variables. A notify hook never changes what rupsd does and never delays the power-off; hooks must be idempotent, safe to run twice. `rupsd hook test tell-me` runs it once with `RUPSD_TEST=1` and shows its exit status and output. Reload (`rupsd reload`) applies changes.

To act only on an outage that lasts, add `after`. This is upssched's START-TIMER and CANCEL-TIMER in one line:

```yaml
actions:
  hooks:
    tell-me-if-it-lasts:
      on: on_battery
      after: 5m
      command: [/etc/rupsd/hooks/notify]
```

The command runs five minutes after the UPS went on battery, but only if it is still on battery then: when power returns first, the timer is dropped and nothing runs. `after` works on `on_battery`, `low_battery` and `comms_lost` (`comms_restored` drops the last). It runs once per outage, `RUPSD_AFTER_S` tells the delay, and a daemon restart does not run it twice or lose it. `rupsd hook test` runs the hook at once, ignoring `after`.

### Stop the VMs before the power-off

Three triggers run around the shutdown itself: `shutdown_pending` (the countdown starts), `shutdown_cancelled` (it ended without a power-off) and `shutdown` (the commit; power-off waits for these hooks). `after` is not allowed on them.

```yaml
actions:
  hooks:
    stop-vms:
      on: shutdown
      command: [/etc/rupsd/hooks/stop-vms]
      timeout: 90s
      rehearse: true
```

Power-off starts when every `shutdown` hook has finished or when the budget runs out, whichever is first. The budget is the largest `timeout` among the enabled `shutdown` hooks (90 s here); a hook still running then is killed. The budget counts from the commit, so a restart of the daemon does not grant a new one. The budget costs battery: raise `policy.runtime_low` and `policy.deadtime` by it. rupsd warns at load when they are too low. When the UPS itself reports a low battery, or the runtime is already below `host_stop_time` plus the budget, the hooks start but power-off does not wait for them.

In dry-run mode a staged hook is only logged and not run, so a test outage never stops your VMs. `rehearse: true` changes that: the hook RUNS in dry-run, with `RUPSD_DRY_RUN=1` set. A script that does not look at `RUPSD_DRY_RUN` will really stop the VMs in a test outage. Look at it first, as the script for the hook above does:

```sh
#!/bin/sh
# /etc/rupsd/hooks/stop-vms (root, mode 0755)
if [ "$RUPSD_DRY_RUN" = 1 ]; then
    echo "dry-run: would stop: $(virsh list --name)"
    exit 0
fi
virsh list --name | while read -r vm; do
    [ -n "$vm" ] && virsh shutdown "$vm"
done
```

A staged hook can really stop things, so `rupsd hook test stop-vms` asks for `--yes`. Hooks must be idempotent: a restart can run one again, and `shutdown_pending` then `shutdown_cancelled` can repeat during a flapping outage.

A hook must not daemonise or leave a process in the background: when the command exits, rupsd kills what is left of its process group.

A command that is missing, not executable or in an unsafe place never stops the daemon or a reload. The hook does not run, and health `hook.<name>` goes degraded with the reason until the check passes (it is repeated every 30 s and at every start).

The command runs as the daemon user inside the daemon's sandbox, so it can do only what the daemon can. In the packaged unit that is `rupsd.service` (`NoNewPrivileges`, `ProtectSystem=strict`, `ProtectHome`, no capabilities, Unix, IP and netlink sockets only); in Docker it is the scratch image as the host `rupsd` user:

| A `command` hook | Packaged systemd unit | Docker | The way round |
|---|---|---|---|
| runs a shell script | yes | no: the image has no shell, only a mounted static binary runs | an `http` hook, or a `unit` hook on the host |
| sends mail with `sendmail` or `mail` | no: they are setgid, which `NoNewPrivileges` blocks, and the spool is read-only | no: there is no mailer | `msmtp` from a script (it is not setgid and talks SMTP itself; give it a config the `rupsd` user can read and no log file outside the state dir); an `http` hook to a mail or push service; a `unit` hook that mails |
| writes files | only under `/var/lib/rupsd`, `/run/rupsd`, its private `/tmp` and `/var/tmp`, and `/dev/shm` | only the state directory (`/var/lib/rupsd`) and the `/run/rupsd` tmpfs | a `unit` hook, which writes as its own user |
| reads or writes under `/home` (`ssh` writing `known_hosts`, a user's key) | no: `ProtectHome` hides it | no: not mounted | a `unit` hook with `User=` |
| uses privileges (`wall`, `sudo`, `virsh` as root) | no: no capabilities, no setuid | no: the `rupsd` uid, no setuid | a `unit` hook |
| talks D-Bus | the system bus as user `rupsd`: the unprivileged calls any user may make (reading properties, `systemctl status`), and of the privileged ones only what the installed polkit rules allow (the logind power-off, the start of each hook unit); `systemctl start` of any other unit is refused | nothing, unless the compose file's `/run/dbus/system_bus_socket` mount is on; then the same as the packaged unit: polkit sees the host's `rupsd` user | a `unit` hook: one polkit rule per unit |
| uses the network | yes: IPv4, IPv6, Unix and netlink sockets (`curl` to the LAN or the internet, the control socket) | yes: the container's network (`localhost` is the container, not the host) | - |

A failed check names the sandbox when the path is under `/home` or the daemon cannot see it.

`rupsd status` lists every hook on one line: its trigger, backend and target, the check (`ok`, or the same reason health `hook.<name>` gives), and the last run since the daemon started (result, time, duration, and the exit status, HTTP status or unit result), or `not run yet`. A run of `rupsd hook test` is the last run too, as a real run would be. `rupsd status --json` and the policy payload carry the same list as `hooks`, and Home Assistant shows it as the `hooks` attribute of the node's Shutdown state sensor. An `http` hook shows only the scheme and host of its URL; a `command` hook only its `argv[0]`; no token, header or argument appears.

### Calling a URL

A hook with `http` instead of `command` makes one `POST` to a URL, with no shell and no script. It is the way to notify from the Docker image, which has no shell. The body is JSON with the fields a command gets as `RUPSD_*` (the [Hooks](reference.md#hooks) section of the reference lists them). Any `2xx` answer is `ok`; anything else, a redirect included, is `failed`, and `rupsd hook test` shows the status. There is one attempt per trigger, and `timeout` covers the whole call.

ntfy, with a token (`secret_file` is sent as `Authorization: Bearer`):

```yaml
actions:
  hooks:
    tell-me:
      on: on_battery
      http:
        url: https://ntfy.example.net/ups
        secret_file: /etc/rupsd/ntfy.token
        timeout: 15s
```

ntfy shows the body as the message text, so for a readable push run a small relay, or use a topic and read the JSON on the receiving side. Home Assistant webhook (the webhook id in the URL is the secret, so the URL stays out of every log; use https if it leaves the LAN):

```yaml
    ha-power:
      on: on_line
      http: {url: "http://homeassistant.local:8123/api/webhook/ups-power"}
```

Any other URL that takes a JSON `POST` works the same way: Gotify, a health-check service, your own receiver. Create the token file with `install -m 0600 -o rupsd /dev/null /etc/rupsd/ntfy.token` and write the token into it; rupsd refuses a file that others can read, and health `hook.<name>` says so. The file is read at each call, so a new token needs no reload. HTTPS is verified against the system roots; it does not use the MQTT CA file. For a private CA, such as a local Gotify or Home Assistant with its own certificate, add `ca_file: /etc/rupsd/lan-ca.pem` to that hook's `http`: those certificates are trusted for that hook in addition to the system roots. There is no way to skip verification. A URL may not carry `user:password@`.

### Starting a systemd unit

A hook with `unit` starts a systemd unit you wrote. The unit runs outside the daemon's sandbox, as the user its unit file names (root when it names none), so it can do what a command hook cannot: stop the VMs with `virsh`, send mail, write under `/home`. rupsd can start that one unit and nothing else, and it can never stop it.

`rupsd hook scaffold <name>` prints the three files such a hook needs and where each goes; it writes nothing. A worked example, stopping the VMs through a root unit:

```sh
rupsd hook scaffold stop-vms --unit stop-vms.service --timeout 90s
```

It prints a unit file for `/etc/systemd/system/stop-vms.service` (`Type=oneshot`, `TimeoutStartSec=88s` and `TimeoutStopSec=88s`, a commented `User=`, and `LoadCredential=context:/run/rupsd/hooks/stop-vms.json`), a polkit rule for `/etc/polkit-1/rules.d/50-rupsd-stop-vms.rules` that lets the user `rupsd` start `stop-vms.service` and nothing else (pass `--user` when the daemon runs as another user), and the config:

```yaml
actions:
  hooks:
    stop-vms:
      on: shutdown
      unit:
        name: stop-vms.service
      timeout: 90s
```

Write the script the unit's `ExecStart=` names. It gets the path of the context (the same JSON an `http` hook sends: `trigger`, `reason`, `dry_run`, the battery) as its argument:

```sh
#!/bin/sh
# /usr/local/sbin/stop-vms (root, mode 0755)
if grep -q '"dry_run":true' "$1"; then
    echo "dry-run: would stop: $(virsh list --name)"
    exit 0
fi
virsh list --name | while read -r vm; do
    [ -n "$vm" ] && virsh shutdown "$vm"
done
```

Then `systemctl daemon-reload`, `rupsd reload`, and `rupsd hook test stop-vms --yes`. A hook in `rupsd.yaml` is read from there: `rupsd hook scaffold stop-vms` alone prints the same files once it is configured.

The daemon checks the hook without starting anything, at start, on reload, every 30 s and before each run: the unit must load, and its `TimeoutStartSec` and `TimeoutStopSec` must not be above the hook `timeout` (the daemon cannot stop the unit, so systemd must end it in time; `infinity` fails). A hook that fails the check does not run, and health `hook.<name>` says why. The check cannot ask polkit (polkit only answers that question for root), so the polkit rule is proven by the first start: after installing the rule, run `rupsd hook test <name> --yes` once. A start polkit refuses is a failed run that names the rule and the scaffold, and health `hook.<name>` stays degraded with that reason until a run succeeds. The job's result is the hook's: `done` is `ok`, anything else (`failed`, `canceled`, `dependency`, ...) is `failed`, shown as `unit_result`. A job still running at the hook `timeout` is `timeout`, and the unit is left to systemd. Because systemd may still be stopping a hook unit at power-off, its stop timeout costs battery too: rupsd adds twice the largest hook `timeout` to the load-time floors (systemd waits `TimeoutStopSec` after SIGTERM and again after SIGKILL).

Security. The unit runs with the rights its file gives, often root. The context file is written by the daemon's user, so the unit must treat it as untrusted data: read it as a credential (`LoadCredential=`, as the scaffold does) and parse it, never source it. `LoadCredential=` follows symlinks, so the unit must not forward its context file anywhere (mail, logs): a compromised `rupsd` user could point it at another file. Never point `EnvironmentFile=` at it: a root unit that takes its environment from a file the `rupsd` user can write hands that user root. Give the unit `User=` when the work does not need root. polkit reads rules only from `/etc/polkit-1/rules.d`; a rule in `/run/polkit-1/rules.d` is ignored.

Docker: a `unit` hook works from the container through the `/run/dbus/system_bus_socket` mount the compose file already has for logind. The unit file and the polkit rule go on the host; polkit sees the container's user as the host's `rupsd`; the context file is written to the container's `/run/rupsd/hooks`, so mount the host's `/run/rupsd` into the container instead of the tmpfs when a unit reads it. The container can then start the configured hook units at any time.

### Coming from NUT `upssched`

upssched's timers are `after`. A START-TIMER on `ONBATT`, `LOWBATT` or `COMMBAD` whose CANCEL-TIMER sits on the opposite event becomes one hook with `after`; rupsd drops the timer on the opposite transition itself (`on_line`, the low-battery flag clearing, `comms_restored`), so there is no cancel line. For example:

```
# upssched.conf
AT ONBATT * START-TIMER onbatt 300
AT ONLINE * CANCEL-TIMER onbatt
AT COMMBAD * START-TIMER commbad 60
AT COMMOK * CANCEL-TIMER commbad
AT LOWBATT * EXECUTE lowbatt
```

```yaml
actions:
  hooks:
    onbatt:
      on: on_battery
      after: 5m
      command: [/etc/rupsd/hooks/upssched-cmd, onbatt]
    commbad:
      on: comms_lost
      after: 60s
      command: [/etc/rupsd/hooks/upssched-cmd, commbad]
    lowbatt:
      on: low_battery
      command: [/etc/rupsd/hooks/upssched-cmd, lowbatt]
```

The argument stands in for the timer name upssched passed to its `CMDSCRIPT`. A timer fires once per outage, and only if the condition still holds. `after` exists only on `on_battery`, `low_battery` and `comms_lost`; a timer on any other event has no counterpart. upssched's timers that shut the host down (`EXECUTE` of `upsmon -c fsd`) are not hooks at all: the policy does that (`policy.max_on_battery`, `policy.charge_low`, `policy.runtime_low`).

The `NOTIFYCMD` script of `upsmon` becomes one hook per event it acts on, all with the same command if you like. The script reads `RUPSD_TRIGGER` and `RUPSD_DEVICE` instead of `NOTIFYTYPE` and `UPSNAME`:

| upsmon `NOTIFY` | rupsd trigger |
|---|---|
| `ONBATT` | `on_battery` |
| `ONLINE` | `on_line` |
| `LOWBATT` | `low_battery` |
| `COMMBAD`, `NOCOMM` | `comms_lost` |
| `COMMOK` | `comms_restored` |
| `REPLBATT` | `replace_battery` |
| `FSD`, `SHUTDOWN` | `shutdown` (with `shutdown_pending` for the countdown before it, which NUT does not have) |
| `NOPARENT` | none |

A `NOTIFYCMD` that mails needs `msmtp`, an `http` hook or a `unit` hook (the sandbox table above). NAS clients and other `upsmon` secondaries keep working through the NUT server (`outputs.nut`), not through hooks.

### Coming from apcupsd `apccontrol`

Each `apccontrol` event that reports something maps to a trigger:

| apccontrol event | rupsd trigger |
|---|---|
| `powerout`, `onbattery` | `on_battery` (`after:` in place of `ONBATTERYDELAY`) |
| `offbattery`, `mainsback` | `on_line` |
| `commfailure` | `comms_lost` |
| `commok` | `comms_restored` |
| `changeme` | `replace_battery` |
| `failing`, `loadlimit`, `runlimit`, `timeout` | `shutdown_pending`: the countdown starts when a source turns critical (`policy.charge_low`, `policy.runtime_low`, `policy.max_on_battery`, the device's low battery) |
| `doshutdown` | `shutdown` |
| `annoyme`, `emergency`, `startselftest`, `endselftest`, `battattach`, `battdetach`, `remotedown` | none |

rupsd also has `low_battery` and `overload`, which apccontrol does not. apccontrol mails through `mail`, which the sandbox blocks: send through an `http` hook (a mail relay with a webhook, ntfy, Gotify, a Home Assistant webhook) or a `unit` hook whose script mails as its own user.

An apccontrol script can exit 99 to stop apcupsd's own action, and with it a shutdown. No hook can cancel a shutdown in rupsd, by design: a hook's result is logged and published (`hook_finished`) and changes neither the policy nor the power-off. A countdown is cancelled only when supply returns, or, for a dry-run countdown, when the action check passes: it is then replaced by a live one. Keep a host from powering off with `actions.poweroff.enabled: false` (dry-run) or the `policy` thresholds, not with a hook.

## Suspend and resume

A host that suspends is not protected while it sleeps: rupsd does not run, reads nothing and cannot shut the host down. If it suspends on battery and the battery runs out, it dies uncleanly. Turn suspend off on a host rupsd guards (`systemctl mask sleep.target suspend.target`) or make sure it only sleeps on mains.

When the host wakes, rupsd notices that the clock jumped, logs a `host_resumed` event with `suspended_s` and treats every reading as old:

- A sleep longer than `policy.deadtime` is not read as a lost UPS. The comms-loss clock starts again from the wake.
- A shutdown countdown, or a hook with `after`, whose time ran out during the sleep waits for the first fresh reading. Still on battery: it goes ahead at once, counted from the original start. Mains back: it is cancelled.
- A shutdown that was already committed is never undone.
- If the UPS gives no reading after the wake, the normal comms-loss rule runs out `policy.deadtime` after the wake.

After a wake, and after a daemon restart, an `after` timer for a device that cannot be reached does not fire: it waits for a reading, and with none it stays waiting. Use the `comms_lost` trigger to be told about an unreachable device. A host that wakes for only a few seconds at a time may not commit an overdue countdown during such a wake: the commit waits for a fresh reading or for `policy.deadtime` after the wake, and the host may be asleep again before either.

The first reading comes within one poll interval of the wake. A USB device that was reset by the sleep can take a few seconds more.

## Upgrade

Replace the binary and restart:

```sh
install -m 0755 rupsd /usr/bin/rupsd && systemctl restart rupsd
```

For Docker, pull the new image and run `docker compose up -d`. Copy the `packaging/` files again if they changed (udev and modprobe files change when profiles do). State is kept. A newer state file version is kept and the daemon runs without restoring it.

## Uninstall

```sh
systemctl disable --now rupsd
rm /usr/bin/rupsd /etc/systemd/system/rupsd.service \
   /etc/udev/rules.d/70-rupsd.rules /etc/modprobe.d/rupsd.conf \
   /etc/polkit-1/rules.d/50-rupsd.rules /usr/lib/sysusers.d/rupsd.conf
systemctl daemon-reload && udevadm control --reload
```

Remove `/etc/rupsd` and `/var/lib/rupsd` if you do not want the config and state. For Docker: `docker compose down` removes the container; the state is in the host's `/var/lib/rupsd`. In Home Assistant, delete the device and the retained `homeassistant/device/rupsd_*` discovery topics if you no longer want them.
