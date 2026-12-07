# One lock per app, put before the scripts that use it (app-install.sh, app-restore.sh, the update's
# rewind DOWN_SH, and storage.sh, whose ensure leaves a staging folder an extract still holds). A
# step whose wsl.exe was killed with Konak can still run in the distro: every step that writes
# into the app's folder or starts its containers (app-install.sh, app-restore.sh extract and
# import) holds the lock until it ends (hold_lock), and a step that swaps or rolls back the app's
# state ends such a leftover first (stop_running). Needs $id, checked by the script.
# KONAK_RUN_DIR only exists so the scripts can be tested outside the distro.
lock_files() {
  lockf=${KONAK_RUN_DIR:-/run}/konak-app-$id.lock pidf=${KONAK_RUN_DIR:-/run}/konak-app-$id.pid
}

# Holds the app's lock (fd 9) until this script, and whatever it started, ends.
hold_lock() {
  lock_files
  exec 9>"$lockf"
  flock -w 600 9 || { echo "another step of $id (an install or a restore) is still running" >&2; exit 6; }
  echo $$ > "$pidf"
}

# TERM to a process and all its descendants (procps may not be installed: /proc is read directly).
kill_tree() {
  local p=$1 s line rest ppid k kids=()
  for s in /proc/[0-9]*/stat; do
    { read -r line < "$s"; } 2>/dev/null || continue
    rest=${line##*) }
    read -r _ ppid _ <<< "$rest"
    if [ "$ppid" = "$p" ]; then k=${s#/proc/}; kids+=("${k%/stat}"); fi
  done
  kill -TERM "$p" 2>/dev/null || true
  for k in "${kids[@]}"; do kill_tree "$k"; done
}

# Ends a running step that holds the app's lock and waits for the lock, then keeps it (fd 8) for
# the rest of this script. The pid in the pid file is signalled only while the lock is taken and
# only if that process holds the lock file open as its fd 9 (a stale pid may belong to another).
stop_running() {
  lock_files
  exec 8>"$lockf"
  flock -n 8 && return 0
  local p
  p=$(cat "$pidf" 2>/dev/null || true)
  if [[ "$p" =~ ^[0-9]+$ ]] && [ "$(readlink "/proc/$p/fd/9" 2>/dev/null)" = "$lockf" ]; then kill_tree "$p"; fi
  flock -w 120 8 || { echo "the running step of $id did not end" >&2; exit 6; }
}
