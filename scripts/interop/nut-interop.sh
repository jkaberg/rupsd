#!/usr/bin/env bash
# NUT interop: the real upsc and upsmon (NUT 2.8.x, in a container image)
# against the rupsd NUT server, driven through the nut-fixture example.
# Run by a person, never by CI.
#
#   cargo build -p rupsd-output-nut --examples
#   scripts/interop/nut-interop.sh target/debug/examples/nut-fixture <image> [port]
#
# <image> must have `upsc`, `upsmon` and `sh` on PATH, NUT 2.8.5 (for example
# a Debian or Alpine image with the NUT client packages). The port defaults
# to 13493 and is never 3493. The script exits non-zero if any step failed.
#
# By hand, the fixture takes a password file, an optional port and `--two`
# (adds `ups2`, always on line); type a state word on stdin:
#   echo secret > /tmp/pw
#   target/debug/examples/nut-fixture /tmp/pw 13493 --two
#   upsc ups@localhost:13493
#
# Each container runs with --network host and no other privilege. The
# only mounts are a config directory (read-only) and a flag directory
# (read-write); SHUTDOWNCMD only touches a file in the latter.
set -u

FIXTURE=${1:-}
IMAGE=${2:-}
PORT=${3:-13493}
DOCKER=${DOCKER:-docker}
PASSWORD=${NUT_PASSWORD:-interop-secret}

if [ -z "$FIXTURE" ] || [ -z "$IMAGE" ] || [ ! -x "$FIXTURE" ]; then
    echo "usage: $0 <path-to-nut-fixture> <image> [port]" >&2
    exit 2
fi
if [ "$PORT" = 3493 ]; then
    echo "refusing port 3493" >&2
    exit 2
fi

TMP=$(mktemp -d "${TMPDIR:-/tmp}/nut-interop.XXXXXX") || exit 2
RUN_ID="nutif-$$"
NAMES=()
SEQ=0
FIXTURE_PID=
FAILED=0
PASSED=0

cleanup() {
    # Ask the fixture to stop, then make sure of it.
    if [ -n "$FIXTURE_PID" ]; then
        echo quit >&9 2>/dev/null
        sleep 0.2
        kill "$FIXTURE_PID" 2>/dev/null
    fi
    exec 9>&- 2>/dev/null
    local n
    for n in "${NAMES[@]:-}"; do
        [ -n "$n" ] && "$DOCKER" rm -f "$n" >/dev/null 2>&1
    done
    # upsc containers are named in subshells: find them by the run id.
    for n in $("$DOCKER" ps -aq --filter "name=^$RUN_ID-c" 2>/dev/null); do
        "$DOCKER" rm -f "$n" >/dev/null 2>&1
    done
    case "$TMP" in
        /*/nut-interop.*) rm -rf "$TMP" ;;
    esac
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# ---- reporting -----------------------------------------------------------

# pass_fail <name> <0|1 ok> <raw output shown on failure>
report() {
    if [ "$2" = 0 ]; then
        echo "PASS  $1"
        PASSED=$((PASSED + 1))
    else
        echo "FAIL  $1"
        printf '%s\n' "$3" | sed 's/^/      | /'
        FAILED=$((FAILED + 1))
    fi
}

# ---- containers ----------------------------------------------------------

# Sets NEW_NAME. Call it directly, never in $(...): the counter must
# advance in this shell or every upsmon would share one flag directory.
new_name() {
    SEQ=$((SEQ + 1))
    NEW_NAME="$RUN_ID-$SEQ"
    NAMES+=("$NEW_NAME")
}

# Run one NUT client program to completion: client <program> <args...>
client() {
    local name="$RUN_ID-c$RANDOM$RANDOM"
    timeout 40 "$DOCKER" run --rm --network host --name "$name" \
        --entrypoint "$1" "$IMAGE" "${@:2}" 2>&1
}

# ---- the fixture ---------------------------------------------------------

mkfifo "$TMP/cmd" || exit 2
printf '%s\n' "$PASSWORD" >"$TMP/pw"
chmod 600 "$TMP/pw"
# Held open read-write so the fixture never sees EOF before cleanup.
exec 9<>"$TMP/cmd"
"$FIXTURE" "$TMP/pw" "$PORT" --two --hostsync 30 <"$TMP/cmd" >"$TMP/fixture.out" 2>"$TMP/fixture.err" &
FIXTURE_PID=$!

wait_until() { # <seconds> <command...>
    local limit=$(($1 * 2)) i=0
    shift
    while [ "$i" -lt "$limit" ]; do
        "$@" && return 0
        sleep 0.5
        i=$((i + 1))
    done
    return 1
}

fixture_up() { grep -q '^listening ' "$TMP/fixture.out" 2>/dev/null; }
if ! wait_until 10 fixture_up; then
    echo "the fixture did not start:" >&2
    cat "$TMP/fixture.out" "$TMP/fixture.err" >&2
    exit 2
fi

# scene <word>: put the fixture in a state and wait until it said so.
scene() {
    local before after
    before=$(wc -l <"$TMP/fixture.out")
    echo "$1" >&9
    after_ok() { [ "$(wc -l <"$TMP/fixture.out")" -gt "$before" ]; }
    wait_until 5 after_ok
    sleep 0.3
}

# A raw NUT query from the host, to look at what the server counts.
nut_query() {
    timeout 5 bash -c \
        'exec 3<>/dev/tcp/127.0.0.1/"$1"; printf "%s\nLOGOUT\n" "$2" >&3; cat <&3' \
        _ "$PORT" "$1" 2>&1
}

numlogins() { nut_query "GET NUMLOGINS ups" | sed -n 's/^NUMLOGINS ups \([0-9]*\).*/\1/p'; }

# ---- upsc ----------------------------------------------------------------

has_word() { # <text> <word>
    printf '%s\n' "$1" | tr ' ' '\n' | grep -qx -- "$2"
}

# upsc_state <scene> <expected ups.status | "stale"> <exact|word>
upsc_state() {
    local sc=$1 want=$2 mode=$3 out rc
    scene "$sc"

    out=$(client upsc -l "localhost:$PORT")
    if has_word "$out" ups && has_word "$out" ups2; then
        report "upsc -l [$sc]" 0 ""
    else
        report "upsc -l [$sc]" 1 "$out"
    fi

    out=$(client upsc "ups@localhost:$PORT" ups.status)
    rc=$?
    if [ "$want" = stale ]; then
        if [ "$rc" != 0 ] && printf '%s' "$out" | grep -qi 'data stale'; then
            report "upsc ups.status [$sc] gives Data stale" 0 ""
        else
            report "upsc ups.status [$sc] gives Data stale (exit $rc)" 1 "$out"
        fi
    elif [ "$mode" = exact ] && [ "$out" = "$want" ]; then
        report "upsc ups.status [$sc] = $want" 0 ""
    elif [ "$mode" = word ] && has_word "$out" "$want"; then
        report "upsc ups.status [$sc] has $want" 0 ""
    else
        report "upsc ups.status [$sc] = $want (exit $rc)" 1 "$out"
    fi

    out=$(client upsc "ups@localhost:$PORT")
    rc=$?
    if [ "$want" = stale ]; then
        if [ "$rc" != 0 ] && printf '%s' "$out" | grep -qi 'data stale'; then
            report "upsc (all) [$sc] gives Data stale" 0 ""
        else
            report "upsc (all) [$sc] gives Data stale (exit $rc)" 1 "$out"
        fi
    elif [ "$rc" = 0 ] &&
        printf '%s\n' "$out" | grep -q '^battery.charge: ' &&
        printf '%s\n' "$out" | grep -q '^ups.mfr: Fixture Power$' &&
        printf '%s\n' "$out" | grep -q '^device.model: Fixture 1500$' &&
        printf '%s\n' "$out" | grep -q '^ups.status: '; then
        report "upsc (all) [$sc]" 0 ""
    else
        report "upsc (all) [$sc] (exit $rc)" 1 "$out"
    fi
}

echo "== upsc ($IMAGE, port $PORT)"
upsc_state online "OL" exact
upsc_state onbatt "OB DISCHRG" exact
upsc_state lowbatt "OB DISCHRG LB" exact
upsc_state critical "OB DISCHRG LB" exact
upsc_state critical-dryrun "OB DISCHRG" exact
upsc_state fsd "FSD" word
upsc_state stale stale exact

scene online
out=$(client upsc "ups2@localhost:$PORT" ups.status)
if [ "$out" = OL ]; then
    report "upsc second ups (ups2) = OL" 0 ""
else
    report "upsc second ups (ups2) = OL" 1 "$out"
fi

# ---- upsmon --------------------------------------------------------------

# make_conf <dir> <password>: upsmon.conf and the notify script in <dir>.
make_conf() {
    local f
    mkdir -p "$1"
    cat >"$1/notify.sh" <<'EOF'
#!/bin/sh
# NOTIFYCMD: append the type and the message to the notify log.
echo "${NOTIFYTYPE:-unknown} $*" >> /flag/notify
EOF
    chmod 755 "$1/notify.sh"
    {
        echo "MONITOR ups@localhost:$PORT 1 monuser $2 secondary"
        echo "MINSUPPLIES 1"
        echo 'SHUTDOWNCMD "touch /flag/shutdown"'
        echo "NOTIFYCMD /conf/notify.sh"
        echo "POLLFREQ 2"
        echo "POLLFREQALERT 1"
        echo "HOSTSYNC 5"
        echo "DEADTIME 10"
        echo "FINALDELAY 0"
        echo "POWERDOWNFLAG /flag/killpower"
        echo "RUN_AS_USER root"
        for f in ONLINE ONBATT LOWBATT FSD COMMOK COMMBAD SHUTDOWN REPLBATT NOCOMM NOPARENT; do
            echo "NOTIFYFLAG $f SYSLOG+EXEC"
        done
    } >"$1/upsmon.conf"
    chmod 644 "$1/upsmon.conf"
}

# start_upsmon <password>: sets UM_NAME, UM_FLAG (flag dir on the host).
start_upsmon() {
    local conf
    new_name
    UM_NAME=$NEW_NAME
    UM_FLAG="$TMP/flag-$SEQ"
    conf="$TMP/conf-$SEQ"
    mkdir -p "$UM_FLAG"
    chmod 777 "$UM_FLAG"
    make_conf "$conf" "$1"
    "$DOCKER" run -d --rm --network host --name "$UM_NAME" \
        -v "$UM_FLAG:/flag" -v "$conf:/conf:ro" \
        --entrypoint /bin/sh "$IMAGE" \
        -c 'mkdir -p /run/nut /var/run/nut; exec upsmon -F -f /conf/upsmon.conf' \
        >/dev/null 2>&1
}

stop_upsmon() { "$DOCKER" rm -f "$UM_NAME" >/dev/null 2>&1; }
um_logs() { "$DOCKER" logs "$UM_NAME" 2>&1; }
um_detail() {
    echo "-- upsmon log"
    um_logs
    echo "-- notify"
    cat "$UM_FLAG/notify" 2>/dev/null
    echo "-- fixture"
    cat "$TMP/fixture.out" "$TMP/fixture.err"
}
shutdown_flag() { [ -e "$UM_FLAG/shutdown" ]; }
notified() { grep -qE "$1" "$UM_FLAG/notify" 2>/dev/null; }
logged_in() { [ "$(numlogins)" = 1 ]; }

echo "== upsmon (secondary)"

# 1. Login, and no shutdown while all is well.
scene online
start_upsmon "$PASSWORD"
if wait_until 20 logged_in; then
    report "upsmon logs in (GET NUMLOGINS ups is 1)" 0 ""
    clients=$(nut_query "LIST CLIENT ups")
    if printf '%s\n' "$clients" | grep -q 'ERR ACCESS-DENIED'; then
        report "LIST CLIENT without login is refused" 0 ""
    else
        report "LIST CLIENT without login is refused" 1 "$clients"
    fi
else
    report "upsmon logs in (NUMLOGINS 1)" 1 "NUMLOGINS: $(numlogins)
$(um_detail)"
fi
sleep 5
if shutdown_flag; then
    report "no shutdown while online" 1 "$(um_detail)"
else
    report "no shutdown while online" 0 ""
fi

# 2. On battery: a notification and no shutdown.
scene onbatt
if wait_until 15 notified 'ONBATT'; then
    sleep 3
    if shutdown_flag; then
        report "onbatt gives ONBATT notify, no shutdown" 1 "$(um_detail)"
    else
        report "onbatt gives ONBATT notify, no shutdown" 0 ""
    fi
else
    report "onbatt gives ONBATT notify, no shutdown" 1 "$(um_detail)"
fi

# 3. A rehearsal (critical, not armed) must not shut the client down.
scene critical-dryrun
sleep 15
if shutdown_flag; then
    report "critical-dryrun gives no shutdown within 15 s" 1 "$(um_detail)"
else
    report "critical-dryrun gives no shutdown within 15 s" 0 ""
fi

# 4. Critical and armed: LB while on battery, upsmon shuts down.
scene critical
if wait_until 20 shutdown_flag; then
    report "critical gives the shutdown flag" 0 ""
else
    report "critical gives the shutdown flag" 1 "$(um_detail)"
fi
stop_upsmon

# 5. FSD while the ups is on line: a fresh upsmon shuts down.
scene fsd
start_upsmon "$PASSWORD"
if wait_until 25 shutdown_flag; then
    report "fsd while online gives the shutdown flag (fresh upsmon)" 0 ""
else
    report "fsd while online gives the shutdown flag (fresh upsmon)" 1 "$(um_detail)"
fi
stop_upsmon

# 6. Comms lost after being seen on line: a comms notify, no shutdown.
scene online
start_upsmon "$PASSWORD"
if wait_until 20 logged_in; then
    sleep 3
    scene stale
    if wait_until 30 notified 'COMMBAD|NOCOMM'; then
        sleep 12
        if shutdown_flag; then
            report "stale gives COMMBAD/NOCOMM and no shutdown" 1 "$(um_detail)"
        else
            report "stale gives COMMBAD/NOCOMM and no shutdown" 0 ""
        fi
    else
        report "stale gives COMMBAD/NOCOMM and no shutdown" 1 "$(um_detail)"
    fi
else
    report "stale (upsmon did not log in first)" 1 "$(um_detail)"
fi
stop_upsmon

# 7. A wrong password is refused and upsmon says so.
scene online
start_upsmon "not-the-password"
sleep 8
logs=$(um_logs)
if [ "$(numlogins)" = 0 ] && printf '%s\n' "$logs" | grep -Eqi 'denied|authentic|fail|invalid|refus'; then
    report "wrong password is refused and reported" 0 ""
else
    report "wrong password is refused and reported (NUMLOGINS $(numlogins))" 1 "$(um_detail)"
fi
stop_upsmon

# 8. Recorded, not judged: what real upsc does with -c (client list).
echo "== recorded (PASS either way)"
scene online
out=$(client upsc -c "ups@localhost:$PORT")
report "upsc -c (client list), recorded" 0 ""
printf '%s\n' "$out" | sed 's/^/      | /'

# 9. Recorded, not judged: a brief battery excursion that ends before
# HOSTSYNC (5 s) is over. Does upsmon still shut down?
scene online
start_upsmon "$PASSWORD"
if wait_until 20 logged_in; then
    sleep 3
    scene onbatt
    scene critical
    scene online
    sleep 12
    if shutdown_flag; then
        echo "      | upsmon DID shut down after onbatt, critical, online"
    else
        echo "      | upsmon did NOT shut down after onbatt, critical, online"
    fi
    echo "      | notify log:"
    sed 's/^/      |   /' "$UM_FLAG/notify" 2>/dev/null
    report "short critical excursion, recorded" 0 ""
else
    report "short critical excursion (upsmon did not log in)" 1 "$(um_detail)"
fi
stop_upsmon

# 10. Recorded, not judged: host sync. The fixture runs with --hostsync
# 30, so it reports on stderr when the clients logged in at a live commit
# have read FSD. How long does a real upsmon secondary take?
scene online
start_upsmon "$PASSWORD"
if wait_until 20 logged_in; then
    sleep 3
    hs_before=$(grep -c '^hostsync done\|^hostsync timeout' "$TMP/fixture.err" 2>/dev/null)
    hs_more() { [ "$(grep -c '^hostsync done\|^hostsync timeout' "$TMP/fixture.err")" -gt "$hs_before" ]; }
    scene fsd
    if wait_until 35 hs_more; then
        echo "      | fixture host sync lines:"
        grep '^hostsync ' "$TMP/fixture.err" | sed 's/^/      |   /'
        report "host sync with upsmon as secondary, recorded" 0 ""
    else
        report "host sync with upsmon (the fixture said nothing)" 1 "$(um_detail)"
    fi
else
    report "host sync (upsmon did not log in)" 1 "$(um_detail)"
fi
stop_upsmon

echo
echo "$PASSED passed, $FAILED failed"
[ "$FAILED" = 0 ]
