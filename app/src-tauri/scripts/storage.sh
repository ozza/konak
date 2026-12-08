# Konak's state store: a btrfs filesystem in a sparse file, mounted at /var/lib/konak/apps by a
# systemd mount unit, with one subvolume per app so its state can be snapshotted; and the owned
# drvfs mounts of each app's content and library folders.
#   ensure [--retry] set the store up once and mount it; idempotent. Exit 3 ("legacy layout") when
#                   the apps folder holds data and there is no store image (a distro an older Konak
#                   set up); exit 4 ("stray files") when the image exists but files sit in the
#                   unmounted mountpoint. Nothing is changed in either case. With --retry (the panel's
#                   Retry) the store is mounted over stray files anyway: they are hidden, not deleted,
#                   and their names are printed for Konak's log. When this run mounted the store (it
#                   failed at boot), konak-boot.service is started again: it failed with the mount.
#   app-create <id> the app's subvolume (a no-op when it is one) and its cache folder; prints
#                   `created` when it made the subvolume now, `existed` when it was there
#   app-delete <id> the app's subvolume, its snapshots (<id>@*), the copies a restore set aside
#                   (<id>.before-restore, <id>.before-restore-volumes and its half-made .new), a
#                   leftover <id>.revert-new, a restore's leftover staging folder (.staging-<id>)
#                   and its cache folder
#   (ensure, app-create, app-delete and the snapshot commands refuse a store mounted read-only with
#   exit 9 and a "storage_read_only: ..." line; app-create and app-delete refuse a store that is not
#   mounted with exit 5 and a "storage_not_ready: ..." line)
#   snapshot <id> <name>   a read-only snapshot of the app's subvolume at <id>@<name>; <name> is
#                   update-<unix> or backup-<unix>. Exit 2 on a bad id or name, 5 when the store is
#                   not mounted, 6 when the app has no subvolume or the snapshot exists.
#   revert <id> <name>     the app's subvolume replaced by a writable snapshot of <id>@<name>, which
#                   stays; made as <id>.revert-new first, so a failure leaves the live state as it
#                   was. Exit 6, nothing touched, when <id>@<name> is missing. Prints one
#                   "nested subvolume deleted with the replaced state: <path>" line per subvolume a
#                   container made inside the replaced state.
#   snapshot-delete <id> <name>  deletes <id>@<name>; a no-op when it is not there
#   snapshots <id>  the names of the app's snapshots, one per line, sorted
#   cache-delete <id> the app's cache folder only (rebuildable; a keep-data removal)
#   mounts-write <id> <spec_b64> [start|check]
#                   one oneshot unit per "VAR<TAB>owner<TAB>mode<TAB>ro|rw<TAB>C:\folder" line of the
#                   spec, mounting the folder at /mnt/konak/<id>/<var lowercased> with that owner as uid
#                   and gid and the umask the mode leaves, case-sensitive, nosuid, nodev and noexec; enabled
#                   for boot. The app's units the spec
#                   no longer names are stopped and removed. With `start`, then `mounts-start`.
#                   With `check`, nothing is written: prints "units differ" when a write would
#                   change a unit (its text, a missing one, one the spec no longer names), else
#                   "units same".
#   mounts-start <id> starts the app's mount units (restarts one still active whose folder is not
#                   mounted); exit 5 with "storage_folder_missing: <folder>"
#                   when one fails (its Windows folder is missing, or its disk is gone); once all
#                   are started, the reason konak-boot gave for skipping the app is removed
#   mounts-disable <id> stops and disables the app's mount units (the unit files stay)
#   mounts-remove <id>  stops and removes them, and their mount points when empty; never deletes
#                   anything inside a mount point. Both fail when a folder is still mounted after
#                   its unit stopped (umount failed: the folder is in use), and then remove nothing.
#   uninstall       Konak is uninstalled with its data: every app's mount units are stopped and
#                   removed, then the store is unmounted and its unit and file deleted. Windows
#                   folders are only unmounted; a unit that cannot be stopped, or whose folder is
#                   still mounted after it stopped, stops the rest with every unit file kept.
# KONAK_ROOT, KONAK_ETC and KONAK_MNT only exist so the script can be tested outside the distro.
# It runs in PID 1's mount namespace, where systemd and Podman see its mounts: Konak puts
# shell::PID1_NS_SH before every distro script.
set -euo pipefail
# [[:cntrl:]] and the ranges below in the C locale's meaning.
export LC_ALL=C
root=${KONAK_ROOT:-/var/lib/konak}
etc=${KONAK_ETC:-/etc}
mnt=${KONAK_MNT:-/mnt/konak}
apps=$root/apps img=$root/state.img
unit=var-lib-konak-apps.mount
units=$etc/systemd/system

# The store is mounted when the apps folder is a btrfs mount whose source is the loop device of
# Konak's image (not just any btrfs).
is_store() {
  [ "$(findmnt -n -o FSTYPE --mountpoint "$apps" 2>/dev/null)" = btrfs ] || return 1
  local src loops
  src=$(findmnt -n -o SOURCE --mountpoint "$apps" 2>/dev/null) || return 1
  src=${src%%\[*}
  # Captured first: `grep -q` quitting early could fail losetup with SIGPIPE under pipefail.
  loops=$(losetup -n -O NAME -j "$img" 2>/dev/null) || return 1
  [ -n "$src" ] && grep -qxF -- "$src" <<< "$loops"
}
# A mounted store that btrfs turned read-only (it stops writing after an error, such as its file's
# disk running full) is refused with exit 9 and a coded line: nothing could be written to it, and
# every app's state stays read-only until the distro restarts.
need_writable() {
  if findmnt -n -o OPTIONS --mountpoint "$apps" 2>/dev/null | tr , '\n' | grep -qxF ro; then
    echo "storage_read_only: the state store at $apps is read-only" >&2
    exit 9
  fi
}
app_id() {
  [[ "${1:-}" =~ ^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$ ]] || { echo "bad app id: ${1:-}" >&2; exit 2; }
  echo "$1"
}
# The app's mount unit names, one per line. A variable name has no hyphen, so app `a` never takes
# the units of app `a-b`.
app_units() {
  local f n rest
  for f in "$units/konak-mount-$1-"*.service; do
    [ -f "$f" ] || continue
    n=${f##*/} rest=${f##*/konak-mount-"$1"-}
    rest=${rest%.service}
    if [[ "$rest" =~ ^[a-z][a-z0-9_]*$ ]]; then echo "$n"; fi
  done
}
# Whether app $1 has no running container. A failed `podman ps` counts as running.
app_stopped() {
  local running
  running=$(podman ps -q --filter "label=com.docker.compose.project=$1") || return 1
  [ -z "$running" ]
}
# A snapshot name is update-<unix> or backup-<unix>: no slash or dot can reach a path.
snap_name() {
  [[ "${1:-}" =~ ^(update|backup)-[0-9]+$ ]] || { echo "bad snapshot name: ${1:-}" >&2; exit 2; }
  echo "$1"
}
# The store is mounted and the storage lock is held (taken once per run).
snap_lock() {
  is_store || { echo "the state store is not mounted at $apps" >&2; exit 5; }
  need_writable
  exec 9> "$root/.storage.lock"
  flock 9
}
# Deletes the snapshot or subvolume $1 (a path in the store) and the subvolumes a container made
# inside it (subvol.sh); a link at that name is removed itself, never followed.
delete_subvol() {
  delete_tree "$apps" "${1#"$apps"/}"
}
# Deletes a restore's staging folder $1 (app-restore.sh extract) and the subvolume $2 in it.
drop_staging() {
  if [ ! -L "$1" ] && [ -d "$1" ]; then delete_subvol "$1/$2" || return; fi
  delete_subvol "$1"
}
# A unit rewritten (new owner or mode) while its app ran: mounted again once the app is stopped.
pending=$root/mounts-pending
remount_pending() {
  local n
  for n in "$@"; do
    if app_stopped "$id"; then
      systemctl try-restart "$n" || true
      rm -f -- "$pending/$n"
    else
      mkdir -p "$pending"
      : > "$pending/$n"
      echo "changed while $id runs, applies at its next start: $n" >&2
    fi
  done
}
# Starts the app's mount units; the first that fails names its Windows folder, with exit 5.
start_units() {
  local n win act point
  for n in $(app_units "$1"); do
    if [ -e "$pending/$n" ]; then remount_pending "$n"; fi
    # A oneshot unit stays active when its folder was unmounted underneath it (a drvfs mount that
    # went away): `start` would do nothing, so it is restarted.
    act=start
    point=$(sed -n 's|^ExecStop=/bin/umount ||p' "$units/$n" | head -n 1)
    if [ -n "$point" ] && systemctl is-active --quiet "$n" && ! mountpoint -q "$point"; then
      echo "$n was active, but $point is not mounted; restarted" >&2
      act=restart
    fi
    systemctl "$act" "$n" && continue
    win=$(sed -n 's/^# Windows folder: //p' "$units/$n" | head -n 1)
    # The comment drops a trailing backslash; a drive root gets it back.
    if [[ "$win" =~ ^[A-Za-z]:$ ]]; then win+='\'; fi
    echo "storage_folder_missing: $win" >&2
    exit 5
  done
  # Every mount is up: the reason konak-boot gave for skipping the app is void.
  rm -f -- "$root/boot-skipped/$1"
}
# Stops and disables units $@. A oneshot unit whose umount failed still stops (systemctl says
# success), so each unit's folder is checked as well: one still mounted is named, with status 1.
stop_units() {
  local n point
  systemctl disable --now "$@" || return 1
  for n in "$@"; do
    point=$(sed -n 's|^ExecStop=/bin/umount ||p' "$units/$n" | head -n 1)
    if [ -n "$point" ] && mountpoint -q "$point"; then
      echo "$point is still mounted after $n stopped" >&2
      return 1
    fi
  done
}

case "${1:-}" in
  ensure)
    retry=""
    if [ "${2:-}" = --retry ]; then retry=1; fi
    mkdir -p "$root"
    # One ensure at a time (Konak's start and an install step could overlap).
    exec 9> "$root/.storage.lock"
    flock 9
    was_mounted=1
    if ! is_store; then
      was_mounted=""
      entries=""
      if [ -e "$apps" ]; then entries=$(ls -A -- "$apps") || { echo "cannot read $apps" >&2; exit 1; }; fi
      if [ -n "$entries" ]; then
        if [ ! -e "$img" ]; then
          echo "legacy layout: $apps holds app folders but Konak's btrfs state store does not exist" >&2
          exit 3
        fi
        if [ -z "$retry" ]; then
          echo "stray files: $apps holds files but Konak's state store is not mounted there" >&2
          exit 4
        fi
        echo "stray files hidden under the state store: ${entries//$'\n'/ }"
      fi
    fi
    mkdir -p "$etc/modules-load.d" "$etc/systemd/system" "$root/cache"
    echo btrfs > "$etc/modules-load.d/konak-btrfs.conf"
    modprobe btrfs
    # Made under a temp name, so a cut-short run never leaves an unformatted store behind, and
    # renamed without replacing: an existing image is never overwritten.
    if [ ! -e "$img" ]; then
      rm -f -- "$img.new"
      truncate -s 1T "$img.new"
      mkfs.btrfs -q "$img.new"
      mv -n -T -- "$img.new" "$img" || true
      [ ! -e "$img.new" ] || { rm -f -- "$img.new"; echo "$img appeared while the store was made; nothing replaced" >&2; exit 1; }
    fi
    rm -f -- "$img.new"
    cat > "$etc/systemd/system/$unit.tmp" <<EOF
[Unit]
Description=Konak: btrfs state store for app folders
Before=konak-boot.service podman.service
[Mount]
What=$img
Where=$apps
Type=btrfs
Options=loop,noatime,nosuid,nodev,discard=async
[Install]
WantedBy=multi-user.target
EOF
    mv -fT "$etc/systemd/system/$unit.tmp" "$etc/systemd/system/$unit"
    mkdir -p "$apps"
    systemctl daemon-reload
    # A failed start is reported below, with the one exit code that means "not mounted".
    systemctl enable --now "$unit" || echo "systemctl could not start $unit" >&2
    is_store || { echo "the state store did not mount at $apps" >&2; exit 1; }
    need_writable
    # The store did not mount at boot, so konak-boot.service failed with it and no app started.
    # Queued, not waited for: it runs beside Konak's start, as at a normal boot (a slow or stuck
    # container start never holds the storage lock or Konak's start).
    if [ -z "$was_mounted" ] && [ -f "$units/konak-boot.service" ]; then
      systemctl start --no-block konak-boot.service || echo "konak-boot.service could not be queued" >&2
    fi
    # Housekeeping only: a leftover that cannot be deleted is named and tried again at the next
    # start, never fails the store.
    # A backup snapshot is only kept while its run lives: one left here died mid-run.
    for s in "$apps"/*.revert-new; do
      [ -e "$s" ] || [ -L "$s" ] || continue
      if delete_subvol "$s"; then echo "removed stale revert copy: ${s##*/}"; else echo "could not remove stale revert copy: ${s##*/}"; fi
    done
    for s in "$apps"/*@backup-*; do
      [ -e "$s" ] || [ -L "$s" ] || continue
      if delete_subvol "$s"; then echo "removed stale backup snapshot: ${s##*/}"; else echo "could not remove stale backup snapshot: ${s##*/}"; fi
    done
    # A restore's staging folder only lives while its extract runs. One whose extract still runs
    # (it outlived a killed Konak and holds the app's lock, app-lock.sh) is left to it.
    for s in "$apps"/.staging-*; do
      [ -e "$s" ] || [ -L "$s" ] || continue
      id=${s##*/.staging-}
      lock_files
      exec 7>"$lockf"
      if ! flock -n 7; then
        echo "kept restore staging, its restore still runs: ${s##*/}"
      elif drop_staging "$s" "$id"; then echo "removed stale restore staging: ${s##*/}"; else echo "could not remove stale restore staging: ${s##*/}"; fi
      exec 7>&-
    done
    # An earlier Konak staged restores here, outside the store.
    if [ -e "$root/restore-staging" ] || [ -L "$root/restore-staging" ]; then
      if rm -rf --one-file-system -- "$root/restore-staging"; then echo "removed the restore staging folder of an earlier Konak"; else echo "could not remove the restore staging folder of an earlier Konak"; fi
    fi
    ;;
  app-create)
    id=$(app_id "${2:-}")
    is_store || { echo "storage_not_ready: the state store is not mounted at $apps" >&2; exit 5; }
    need_writable
    made=existed
    if ! btrfs subvolume show "$apps/$id" >/dev/null 2>&1; then
      [ ! -e "$apps/$id" ] || { echo "$apps/$id exists and is not a subvolume" >&2; exit 1; }
      btrfs subvolume create "$apps/$id" >/dev/null
      made=created
    fi
    mkdir -p "$root/cache/$id"
    echo "$made"
    ;;
  cache-delete)
    id=$(app_id "${2:-}")
    rm -rf -- "${root:?}/cache/$id"
    ;;
  app-delete)
    id=$(app_id "${2:-}")
    is_store || { echo "storage_not_ready: the state store is not mounted at $apps" >&2; exit 5; }
    need_writable
    for s in "$apps/$id" "$apps/$id"@* "$apps/$id.before-restore" "$apps/$id.before-restore-volumes" "$apps/$id.before-restore-volumes.new" "$apps/$id.revert-new"; do
      delete_subvol "$s"
    done
    drop_staging "$apps/.staging-$id" "$id"
    rm -rf -- "${root:?}/cache/$id"
    ;;
  snapshot)
    id=$(app_id "${2:-}")
    name=$(snap_name "${3:-}")
    snap_lock
    btrfs subvolume show "$apps/$id" >/dev/null 2>&1 || { echo "$id has no subvolume" >&2; exit 6; }
    { [ ! -e "$apps/$id@$name" ] && [ ! -L "$apps/$id@$name" ]; } || { echo "snapshot $id@$name exists" >&2; exit 6; }
    btrfs subvolume snapshot -r "$apps/$id" "$apps/$id@$name" >/dev/null
    ;;
  revert)
    id=$(app_id "${2:-}")
    name=$(snap_name "${3:-}")
    snap_lock
    { [ ! -L "$apps/$id@$name" ] && btrfs subvolume show "$apps/$id@$name" >/dev/null 2>&1; } || { echo "snapshot $id@$name is missing" >&2; exit 6; }
    # The copy is made beside the live subvolume first: a failure before the swap leaves the app's
    # state untouched, and a leftover copy of an earlier failed revert goes first.
    delete_subvol "$apps/$id.revert-new"
    btrfs subvolume snapshot "$apps/$id@$name" "$apps/$id.revert-new" >/dev/null
    # The subvolumes a container made inside the live state go with it: each is named for Konak's
    # log (shell-quoted, one line each), so their loss is never silent.
    while IFS= read -r -d '' p; do
      printf 'nested subvolume deleted with the replaced state: %q\n' "${p#"$id"/}"
    done < <(nested_subvols "$apps" "$id")
    delete_subvol "$apps/$id"
    mv -T -- "$apps/$id.revert-new" "$apps/$id"
    ;;
  snapshot-delete)
    id=$(app_id "${2:-}")
    name=$(snap_name "${3:-}")
    snap_lock
    delete_subvol "$apps/$id@$name"
    ;;
  snapshots)
    id=$(app_id "${2:-}")
    snap_lock
    for s in "$apps/$id"@*; do
      [ -e "$s" ] || continue
      n=${s##*@}
      if [[ "$n" =~ ^(update|backup)-[0-9]+$ ]]; then echo "$n"; fi
    done
    ;;
  mounts-write)
    id=$(app_id "${2:-}")
    spec=""
    if [ "${3:--}" != - ]; then spec=$(printf '%s' "$3" | base64 -d) || { echo "bad mount spec" >&2; exit 2; }; fi
    # Every line is checked before any unit is written. Only the Windows path is user text: an
    # absolute drive path without double quotes, /, control characters or . and .. steps, escaped for
    # systemd below.
    names=() texts=()
    while IFS= read -r line; do
      [ -n "$line" ] || continue
      IFS=$'\t' read -r var owner mode access win extra <<< "$line"
      [[ "$var" =~ ^[A-Z][A-Z0-9_]*$ ]] || { echo "bad variable: $var" >&2; exit 2; }
      [[ "$owner" =~ ^(0|[1-9][0-9]{0,8})$ ]] || { echo "bad owner for $var" >&2; exit 2; }
      [[ "$mode" =~ ^07[0-7][0-7]$ ]] || { echo "bad mode for $var" >&2; exit 2; }
      [[ "$access" = ro || "$access" = rw ]] || { echo "bad access for $var" >&2; exit 2; }
      [ -z "$extra" ] || { echo "bad mount spec line for $var" >&2; exit 2; }
      [[ "$win" =~ ^[A-Za-z]:\\ && "$win" != *[\"/[:cntrl:]]* && "$win\\" != *'\.\'* && "$win\\" != *'\..\'* ]] || { echo "bad Windows folder for $var" >&2; exit 2; }
      # A trailing backslash would continue the comment line onto the next.
      note=$win
      while [[ "$note" == *\\ ]]; do note=${note%\\}; done
      lc=${var,,}
      point=$mnt/$id/$lc
      esc=${win//\\/\\\\}
      esc=${esc//%/%%}
      esc=${esc//\$/\$\$}
      # case=dir: folders Linux makes are case-sensitive, so `A` and `a` stay two files.
      opts=uid=$owner,gid=$owner,metadata,case=dir,nosuid,nodev,noexec,umask=$(printf '%03o' $((8#777 & ~8#$mode)))
      if [ "$access" = ro ]; then opts=$opts,ro; fi
      names+=("konak-mount-$id-$lc.service")
      texts+=("[Unit]
Description=Konak: $id folder $var
# Windows folder: $note
Before=konak-boot.service
[Service]
Type=oneshot
RemainAfterExit=yes
ExecStartPre=/bin/mkdir -p $point
ExecStart=/bin/mount -t drvfs \"$esc\" $point -o $opts
ExecStop=/bin/umount $point
[Install]
WantedBy=multi-user.target")
    done <<< "$spec"
    if [ "${4:-}" = check ]; then
      for i in "${!names[@]}"; do
        f=$units/${names[$i]}
        if ! [ -f "$f" ] || [ "$(cat -- "$f")" != "${texts[$i]}" ]; then echo "units differ"; exit 0; fi
      done
      for n in $(app_units "$id"); do
        if [[ " ${names[*]} " != *" $n "* ]]; then echo "units differ"; exit 0; fi
      done
      echo "units same"
      exit 0
    fi
    mkdir -p "$units"
    changed=()
    for i in "${!names[@]}"; do
      f=$units/${names[$i]}
      if [ -f "$f" ] && [ "$(cat -- "$f")" = "${texts[$i]}" ]; then continue; fi
      if [ -f "$f" ]; then changed+=("${names[$i]}"); fi
      printf '%s\n' "${texts[$i]}" > "$f.tmp"
      mv -fT "$f.tmp" "$f"
    done
    # A unit the spec no longer names (an update dropped the entry) goes, once it is stopped; one
    # that cannot be stopped (its folder is still in use) stays, and is named.
    for n in $(app_units "$id"); do
      if [[ " ${names[*]} " != *" $n "* ]]; then
        if stop_units "$n"; then
          rm -f -- "${units:?}/$n"
        else
          echo "kept $n: it could not be stopped" >&2
        fi
      fi
    done
    systemctl daemon-reload
    if [ "${#names[@]}" -gt 0 ]; then systemctl enable "${names[@]}"; fi
    # A changed unit (new owner or mode) is mounted again while the app has no running container;
    # otherwise at the app's next start (mounts-start) or the distro's next boot.
    if [ "${#changed[@]}" -gt 0 ]; then remount_pending "${changed[@]}"; fi
    if [ "${4:-}" = start ]; then start_units "$id"; fi
    ;;
  mounts-start)
    id=$(app_id "${2:-}")
    # remount_pending reads $id.
    start_units "$id"
    ;;
  mounts-disable)
    id=$(app_id "${2:-}")
    mapfile -t names < <(app_units "$id")
    if [ "${#names[@]}" -gt 0 ]; then stop_units "${names[@]}"; fi
    ;;
  mounts-remove)
    id=$(app_id "${2:-}")
    mapfile -t names < <(app_units "$id")
    if [ "${#names[@]}" -gt 0 ]; then
      # Stopped first (unmounted); a unit that cannot be stopped stops the removal.
      stop_units "${names[@]}"
      for n in "${names[@]}"; do rm -f -- "${units:?}/$n"; done
      systemctl daemon-reload
      # Only empty folders: rmdir never deletes what a still-mounted folder holds.
      for n in "${names[@]}"; do
        lc=${n#konak-mount-"$id"-}
        rmdir -- "$mnt/$id/${lc%.service}" 2>/dev/null || true
      done
      rmdir -- "${mnt:?}/$id" 2>/dev/null || true
    fi
    ;;
  uninstall)
    names=()
    for f in "$units"/konak-mount-*.service; do
      if [ -f "$f" ]; then names+=("${f##*/}"); fi
    done
    if [ "${#names[@]}" -gt 0 ]; then
      # Unmounted first; one that cannot be stopped, or whose folder is still mounted after it
      # stopped, keeps every unit file, and the store.
      stop_units "${names[@]}" || { echo "nothing removed" >&2; exit 1; }
      for n in "${names[@]}"; do rm -f -- "${units:?}/$n"; done
    fi
    if [ -f "$units/$unit" ]; then systemctl disable --now "$unit"; fi
    ! is_store || { echo "the state store is still mounted at $apps" >&2; exit 1; }
    rm -f -- "$units/$unit" "$img" "$img.new" "$etc/modules-load.d/konak-btrfs.conf"
    systemctl daemon-reload
    echo "app storage removed"
    ;;
  *)
    echo "usage: storage.sh ensure [--retry] | app-create <id> | app-delete <id> | snapshot|revert|snapshot-delete <id> <name> | snapshots <id> | mounts-write <id> <spec_b64> [start|check] | mounts-start|mounts-disable|mounts-remove|cache-delete <id> | uninstall" >&2
    exit 64
    ;;
esac
