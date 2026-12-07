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
if grep -qx 'SUP_STOP_SECS=5' "$INIT" && grep -qx 'DAEMON_STOP_SECS=10' "$INIT" &&
    grep -qx 'KILL_WAIT_SECS=5' "$INIT"; then
    ok "the init waits 5 s for its supervisor and 10 s for its daemon before KILL, and 5 s after it"
else
    bad "the init waits 5 s for its supervisor and 10 s for its daemon before KILL, and 5 s after it" \
        "$(grep -E '^(SUP_STOP|DAEMON_STOP|KILL_WAIT)_SECS=' "$INIT" | tr '\n' ' ')"
fi

# The unit, in the scratch directory.
mkdir -p "$T/etc" "$T/run" "$T/log"
: > "$T/etc/ramboot.conf"
# Stand-ins named by their paths, so that pids_of tells them apart: the
# daemon, a loop that ends on TERM, and the parent of a process that
# outlives KILL. Each sleeps its first argument, keeps a TERM it was started
# ignoring, and never reaps a child it did not wait for (a shell would). Perl,
# not `sleep` under another name: a multicall coreutils (uutils, on the
# runner since its image moved) refuses a name that is not its own.
PERL=$(command -v perl) || { echo "perl is required for the stand-ins" >&2; exit 1; }
for name in sctl-daemon old-loop stuck-parent; do
    printf '#!%s\nsleep $ARGV[0];\n' "$PERL" > "$T/$name"
    chmod 0755 "$T/$name"
done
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
    -e "s|^KILL_WAIT_SECS=.*|KILL_WAIT_SECS=1|" \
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

# A stand-in for OpenWrt's /etc/rc.common with procd, the shape the
# RUT241's shared init runs under: its restart is defined before it sources
# the init, and its procd block, after, defines procd's functions and its own
# start and stop. Only those two are redefined, so the init's restart is the
# one that runs. Each writes a line to $PROCD_DIR/calls and the traps in
# force to $PROCD_DIR/<name>.trap.
cat > "$T/procd-rc" <<'EOF'
initscript=$1
action=$2
shift 2
start() { return 0; }
stop() { return 0; }
restart() {
    trap '' TERM
    stop "$@"
    trap - TERM
    start "$@"
}
. "$initscript"
procd_open_instance() { :; }
start() {
    echo start >> "$PROCD_DIR/calls"
    trap > "$PROCD_DIR/start.trap"
}
stop() {
    echo stop >> "$PROCD_DIR/calls"
    trap > "$PROCD_DIR/stop.trap"
}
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

# A process no one reaps: $SH starts `sleep 1` in the background, writes its
# pid to $1, then becomes $2 (sleep under another name), which never reaps it.
# The child outlives the exec, so it is that parent's child and turns zombie
# when it ends. (A `sleep 0` child was sometimes reaped by BusyBox ash before
# the exec, about 1 run in 30, which left no zombie and failed the case.)
# Sets ZOMBIE_PARENT; returns 1 when no zombie formed within 5 s.
make_zombie() {
    $SH -c "sleep 1 & echo \$! > $1; exec $2" &
    ZOMBIE_PARENT=$!
    tries=0
    while [ "$tries" -lt 25 ]; do
        z=$(cat "$1" 2>/dev/null)
        if [ -n "$z" ] && [ "$(awk '{print $3}' "/proc/$z/stat" 2>/dev/null)" = Z ]; then
            return 0
        fi
        sleep 0.2
        tries=$((tries + 1))
    done
    return 1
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
    make_zombie "$SUP_PIDS" "$T/sctl-daemon 30" || bad "the fixture's zombie supervisor formed" "$(state)"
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

    # A daemon that outlives even KILL (a zombie no one reaps, whose parent
    # this test started), named by the daemon's pidfile, beside a loop that
    # ends on TERM. restart says so and returns 1, and still leaves one
    # supervisor, which starts the agent once that process is gone, never
    # beside it. A stop that ended the loop and not its daemon used to leave
    # the unit with no loop at all, and start refused while the daemon ran.
    $SH -c "$T/old-loop 60 </dev/null >/dev/null 2>&1 & echo \$! > $SUP_PIDS"
    make_zombie "$DAEMON_PIDS" "$T/stuck-parent 60" || bad "the fixture's zombie daemon formed" "$(state)"
    stuck=$(cat "$DAEMON_PIDS" 2>/dev/null)
    run_init "$SH" restart
    rc=$?
    if [ "$rc" = 1 ] && grep -q "daemon (pid $stuck) is still running" "$T/err" &&
        [ "$(count_of "$T/old-loop")" = 0 ] && [ "$(count_of "$T/rc.common")" = 1 ] &&
        [ "$(cat "$SUP_PIDS" 2>/dev/null)" = "$(pids_of "$T/rc.common")" ] &&
        [ "$(count_of "$T/sctl-daemon")" = 0 ] && [ "$(cat "$DAEMON_PIDS" 2>/dev/null)" = "$stuck" ]; then
        ok "a daemon stop cannot end: restart returns 1 and leaves one supervisor, waiting, and no second daemon"
    else
        bad "a daemon stop cannot end: restart returns 1 and leaves one supervisor, waiting, and no second daemon" \
            "rc=$rc stuck=$stuck $(state)"
    fi
    if run_init "$SH" start && grep -q "supervisor already running" "$T/out" &&
        [ "$(count_of "$T/rc.common")" = 1 ] && [ "$(count_of "$T/sctl-daemon")" = 0 ]; then
        ok "start while that supervisor waits starts nothing beside it"
    else
        bad "start while that supervisor waits starts nothing beside it" "$(state) out: $(tr '\n' ' ' < "$T/out")"
    fi
    kill -9 "$ZOMBIE_PARENT" 2>/dev/null
    wait "$ZOMBIE_PARENT" 2>/dev/null
    ZOMBIE_PARENT=
    daemon_up
    if one_of_each; then
        ok "once that process is gone, the supervisor starts the daemon: one of each"
    else
        bad "once that process is gone, the supervisor starts the daemon: one of each" "$(state)"
    fi
    run_init "$SH" stop
    reap

    # The same process with no loop at all, as a stop leaves it: start
    # starts one supervisor, which waits for it.
    make_zombie "$DAEMON_PIDS" "$T/stuck-parent 60" || bad "the fixture's zombie daemon formed" "$(state)"
    stuck=$(cat "$DAEMON_PIDS" 2>/dev/null)
    run_init "$SH" start
    rc=$?
    sleep 1
    if [ "$rc" = 0 ] && [ "$(count_of "$T/rc.common")" = 1 ] && [ "$(count_of "$T/sctl-daemon")" = 0 ] &&
        [ "$(cat "$SUP_PIDS" 2>/dev/null)" = "$(pids_of "$T/rc.common")" ]; then
        ok "start beside a daemon with no supervisor starts one supervisor, which waits for it"
    else
        bad "start beside a daemon with no supervisor starts one supervisor, which waits for it" \
            "rc=$rc stuck=$stuck $(state) out: $(tr '\n' ' ' < "$T/out")"
    fi
    kill -9 "$ZOMBIE_PARENT" 2>/dev/null
    wait "$ZOMBIE_PARENT" 2>/dev/null
    ZOMBIE_PARENT=
    daemon_up
    if one_of_each; then
        ok "and starts the daemon once it is gone"
    else
        bad "and starts the daemon once it is gone" "$(state)"
    fi
    run_init "$SH" stop
    reap

    # Under procd, the init's restart runs procd's stop, then its start,
    # with TERM ignored around the stop only, as rc.common's restart does,
    # and nothing of its own.
    P=$(mktemp -d "$T/procd.XXXXXX")
    PROCD_DIR=$P $SH "$T/procd-rc" "$T/init" restart > "$T/out" 2> "$T/err"
    rc=$?
    if [ "$rc" = 0 ] && [ "$(tr '\n' ' ' < "$P/calls")" = "stop start " ] &&
        grep -q TERM "$P/stop.trap" && ! grep -q TERM "$P/start.trap" &&
        [ "$(count_of "$T/rc.common")" = 0 ] && [ ! -e "$SUP_PIDS" ] && [ ! -e "$DAEMON_PIDS" ]; then
        ok "under procd, restart runs procd's stop with TERM ignored, then its start with TERM back"
    else
        bad "under procd, restart runs procd's stop with TERM ignored, then its start with TERM back" \
            "rc=$rc calls: $(tr '\n' ' ' < "$P/calls" 2>/dev/null) stop traps: $(tr '\n' ' ' < "$P/stop.trap" 2>/dev/null) start traps: $(tr '\n' ' ' < "$P/start.trap" 2>/dev/null) $(state)"
    fi
}

suite sh
if command -v busybox >/dev/null 2>&1; then
    suite "busybox sh"
fi

printf '\n  %d passed, %d failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
