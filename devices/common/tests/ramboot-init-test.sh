#!/bin/sh
# The shared ramboot init's stop, start and restart with no procd (ADR-016
# decision 11, TRD-13 3.8), run for real on a copy of the init whose paths
# point into a scratch directory this test makes.
#
# The init runs under a stand-in rc.common whose restart is the suspected
# cause: it ignores TERM around its stop, and the start it runs forks with
# TERM still ignored. The wrapper is a stand-in that execs a sleep. Every
# process this test signals is one it started: its command line holds the
# scratch directory. No installed init, pidfile or process is touched, and
# no text from outside this test reaches a shell.
#
#   sh devices/common/tests/ramboot-init-test.sh
#
# Runs each case under `sh` and, where it is installed, BusyBox's ash (the
# unit's shell).

set -u

HERE=$(cd "$(dirname "$0")" && pwd)
INIT="$HERE/../sctl-ramboot.init"

T=$(mktemp -d "${TMPDIR:-/tmp}/sctl-ramboot-init.XXXXXX") || exit 1
case $T in
    *[!A-Za-z0-9/._-]*) echo "unexpected scratch path: $T" >&2; rmdir "$T"; exit 1 ;;
esac

PASS=0
FAIL=0
ok() { PASS=$((PASS + 1)); printf '  ok    %s\n' "$1"; }
bad() { FAIL=$((FAIL + 1)); printf '  FAIL  %s\n        %s\n' "$1" "$2"; }

# The pids of live processes whose command line holds $1. A zombie has an
# empty command line and is not listed.
pids_of() {
    for f in /proc/[0-9]*/cmdline; do
        line=$({ tr '\0' ' ' < "$f"; } 2>/dev/null) || continue
        case $line in
            *"$1"*)
                p=${f#/proc/}
                echo "${p%/cmdline}"
                ;;
        esac
    done
}

count_of() { pids_of "$1" | wc -l | tr -d ' '; }

# Every process of this test, ended: only those whose command line holds the
# scratch directory, which nothing but this test names.
reap() {
    for p in $(pids_of "$T/"); do
        kill -9 "$p" 2>/dev/null
    done
    [ -z "${ZOMBIE_PARENT:-}" ] || kill -9 "$ZOMBIE_PARENT" 2>/dev/null
    sleep 1
}

cleanup() {
    reap
    rm -rf "$T"
}
trap cleanup EXIT
trap 'exit 1' INT TERM

# The shipped bounds, before the copy shortens them.
if grep -qx 'SUP_STOP_SECS=5' "$INIT" && grep -qx 'DAEMON_STOP_SECS=10' "$INIT"; then
    ok "the init waits 5 s for its supervisor and 10 s for its daemon before KILL"
else
    bad "the init waits 5 s for its supervisor and 10 s for its daemon before KILL" \
        "$(grep -E '^(SUP|DAEMON)_STOP_SECS=' "$INIT" | tr '\n' ' ')"
fi

# The unit, in the scratch directory.
mkdir -p "$T/etc" "$T/run" "$T/log"
: > "$T/etc/ramboot.conf"
ln -s "$(command -v sleep)" "$T/sctl-daemon"
printf '#!/bin/sh\nexec %s/sctl-daemon 3600\n' "$T" > "$T/etc/ramboot.sh"
chmod 0755 "$T/etc/ramboot.sh"

# The init, its paths rewritten into the scratch directory and its waits
# shortened; nothing else of it changes.
sed \
    -e "s|^WRAPPER=.*|WRAPPER=$T/etc/ramboot.sh|" \
    -e "s|^CONFIG=.*|CONFIG=$T/etc/ramboot.conf|" \
    -e "s|^DISABLED=.*|DISABLED=$T/etc/disabled|" \
    -e "s|^PID_FILE=.*|PID_FILE=$T/run/sctl.pid|" \
    -e "s|^SUP_PID_FILE=.*|SUP_PID_FILE=$T/run/sctl-supervisor.pid|" \
    -e "s|^LOG_FILE=.*|LOG_FILE=$T/log/ramboot.log|" \
    -e "s|^RESPAWN_SECS=.*|RESPAWN_SECS=1|" \
    -e "s|^SUP_STOP_SECS=.*|SUP_STOP_SECS=2|" \
    -e "s|^DAEMON_STOP_SECS=.*|DAEMON_STOP_SECS=2|" \
    "$INIT" > "$T/init"
for var in WRAPPER CONFIG DISABLED PID_FILE SUP_PID_FILE LOG_FILE; do
    grep -q "^$var=$T/" "$T/init" || { echo "the copy did not move $var" >&2; exit 1; }
done

# A stand-in for /etc/rc.common with no procd. Its restart ignores TERM
# around its stop and never sets it back, so what its start forks ignores
# TERM: the suspected cause. The init, sourced after it, may define its own.
cat > "$T/rc.common" <<'EOF'
initscript=$1
action=$2
shift 2
start() { return 0; }
stop() { return 0; }
restart() {
    trap '' TERM
    stop "$@"
    start "$@"
}
. "$initscript"
"$action" "$@"
EOF

SUP_PIDS="$T/run/sctl-supervisor.pid"
DAEMON_PIDS="$T/run/sctl.pid"

# Run the init's `$2` under the shell `$1`; its stderr in $T/err.
run_init() {
    $1 "$T/rc.common" "$T/init" "$2" > "$T/out" 2> "$T/err"
}

# Run the init's `$2` under the shell `$1` started with TERM ignored, as
# from a parent that ignores it: no trap in the init can set it back.
run_init_deaf() {
    $1 -c "trap '' TERM; exec $1 $T/rc.common $T/init $2" > "$T/out" 2> "$T/err"
}

# Wait up to 5 s for one daemon to be up.
daemon_up() {
    n=0
    while [ "$(count_of "$T/sctl-daemon")" -lt 1 ] && [ "$n" -lt 50 ]; do
        sleep 0.1
        n=$((n + 1))
    done
}

# One supervisor and one daemon, each named by its pidfile.
one_of_each() {
    sups=$(pids_of "$T/rc.common")
    daemons=$(pids_of "$T/sctl-daemon")
    [ "$(echo "$sups" | grep -c .)" = 1 ] &&
        [ "$(echo "$daemons" | grep -c .)" = 1 ] &&
        [ "$(cat "$SUP_PIDS" 2>/dev/null)" = "$sups" ] &&
        [ "$(cat "$DAEMON_PIDS" 2>/dev/null)" = "$daemons" ]
}

state() {
    printf 'supervisors: %s; daemons: %s; supervisor pidfile: %s; daemon pidfile: %s; stderr: %s' \
        "$(pids_of "$T/rc.common" | tr '\n' ' ')" \
        "$(pids_of "$T/sctl-daemon" | tr '\n' ' ')" \
        "$(cat "$SUP_PIDS" 2>/dev/null)" "$(cat "$DAEMON_PIDS" 2>/dev/null)" \
        "$(tr '\n' ' ' < "$T/err" 2>/dev/null)"
}

suite() {
    SH=$1
    printf '\n%s\n' "$SH"

    # Three restarts through rc.common: one supervisor and one daemon.
    run_init "$SH" start
    daemon_up
    for i in 1 2 3; do
        run_init "$SH" restart
        daemon_up
    done
    if one_of_each; then
        ok "three restarts leave one supervisor and one daemon, named by their pidfiles"
    else
        bad "three restarts leave one supervisor and one daemon, named by their pidfiles" "$(state)"
    fi

    # A stop ends them both, proven, and removes both pidfiles.
    run_init "$SH" stop
    rc=$?
    if [ "$rc" = 0 ] && [ "$(count_of "$T/rc.common")" = 0 ] &&
        [ "$(count_of "$T/sctl-daemon")" = 0 ] && [ ! -e "$SUP_PIDS" ] && [ ! -e "$DAEMON_PIDS" ]; then
        ok "stop ends the supervisor and the daemon and then removes their pidfiles"
    else
        bad "stop ends the supervisor and the daemon and then removes their pidfiles" "rc=$rc $(state)"
    fi
    reap

    # Started where TERM is ignored, as by an agent that inherited it: a
    # supervisor and a daemon deaf to TERM, each ended by KILL.
    run_init_deaf "$SH" start
    daemon_up
    run_init_deaf "$SH" restart
    rc=$?
    daemon_up
    if [ "$rc" = 0 ] && one_of_each; then
        ok "a supervisor and a daemon deaf to TERM are ended by KILL, and one of each runs after"
    else
        bad "a supervisor and a daemon deaf to TERM are ended by KILL, and one of each runs after" "rc=$rc $(state)"
    fi
    run_init "$SH" stop
    reap

    # A supervisor that cannot be ended, not even by KILL: a zombie no one
    # reaps, whose parent this test started. Its pidfile is kept, stop and
    # restart return 1 and say so, and nothing is started beside it.
    $SH -c "sleep 0 & echo \$! > $SUP_PIDS; exec $T/sctl-daemon 30" &
    ZOMBIE_PARENT=$!
    sleep 1
    zombie=$(cat "$SUP_PIDS" 2>/dev/null)
    run_init "$SH" restart
    rc=$?
    if [ "$rc" = 1 ] && [ "$(cat "$SUP_PIDS" 2>/dev/null)" = "$zombie" ] &&
        grep -q "supervisor (pid $zombie) is still running" "$T/err" &&
        [ "$(count_of "$T/rc.common")" = 0 ]; then
        ok "a supervisor stop cannot end keeps its pidfile, and restart starts nothing"
    else
        bad "a supervisor stop cannot end keeps its pidfile, and restart starts nothing" "rc=$rc zombie=$zombie $(state)"
    fi
    if run_init "$SH" start && grep -q "already running as pid $zombie" "$T/out" &&
        [ "$(count_of "$T/rc.common")" = 0 ]; then
        ok "start refuses while that pidfile names it"
    else
        bad "start refuses while that pidfile names it" "$(state) out: $(tr '\n' ' ' < "$T/out")"
    fi
    kill -9 "$ZOMBIE_PARENT" 2>/dev/null
    wait "$ZOMBIE_PARENT" 2>/dev/null
    ZOMBIE_PARENT=
    rm -f "$SUP_PIDS" "$DAEMON_PIDS"
    reap
}

suite sh
if command -v busybox >/dev/null 2>&1; then
    suite "busybox sh"
fi

printf '\n  %d passed, %d failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
