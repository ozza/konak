# Restore helpers for one app (see restore.rs). Args: command id [more]
#   probe id [podman volume names]   what exists: the folder (an empty one is no data: the
#                                    subvolume storage.sh app-create makes, or one a failed removal
#                                    left), set-aside copies, the app's volumes
#   aside id [kept podman names]     removes the containers, records the app's volumes in
#                                    <id>.before-restore-volumes/.volumes, then moves the folder to
#                                    <id>.before-restore and every volume's content, but the kept
#                                    ones' (the backup has no data for them), to
#                                    <id>.before-restore-volumes/<vol>
#   extract id [state folders]       stdin: GNU tar of the app folder (members <id>/...), unpacked in
#                                    a staging subvolume inside the store (.staging-<id>/<id>),
#                                    checked (entry-rule.sh: files, folders and
#                                    links that stay inside the folder; at the top
#                                    only .env and the folders the definition's state entries use,
#                                    which must be folders)
#                                    and renamed into place over the app's empty subvolume, which
#                                    storage.sh app-create made before. The archive's compose.yml is dropped:
#                                    app-install.sh renders it from the restore definition (the
#                                    backup's record when trusted, else the catalog's entry).
#   import id compose_name podman_name   stdin: `podman volume export` output for that volume
#   rollback id had_old              removes what the restore made; with had_old=1 moves the set-aside
#                                    folder and volume content back (refused when the set-aside
#                                    folder has no record of the volumes)
#   commit id                        deletes the set-aside copies
#   stop id                          ends a still running extract or import of the app (Konak cut
#                                    its stream) and waits until it has ended
# aside, extract, rollback and commit refuse (exit 8) while Konak's state store is not mounted at
# the apps folder: they would move, write or delete app data on the bare mountpoint, where the
# store hides it.
# Every command but extract and import keeps stdin closed; those two read the data from it, holding
# the app's lock meanwhile. rollback and stop end such a step and wait for the lock first, so a
# step whose wsl.exe was killed can never move a folder into place after a rollback.
set -euo pipefail
shopt -s nullglob
cmd="$1" id="$2"
[[ "$id" =~ ^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$ ]] || { echo "bad app id: $id" >&2; exit 2; }
# KONAK_ROOT only exists so the script can be tested outside the distro.
root=${KONAK_ROOT:-/var/lib/konak}
apps=$root/apps
dir=$apps/$id aside=$apps/$id.before-restore vaside=$apps/$id.before-restore-volumes
# Inside the store, so the staged folder is renamed into place, never copied: files moved between
# two subvolumes are copied, a subvolume renamed is not.
staging=$apps/.staging-$id
run=${KONAK_RUN_DIR:-/run}
lockf=$run/konak-restore-$id.lock pidf=$run/konak-restore-$id.pid
export DOCKER_HOST=unix:///run/podman/podman.sock
# docker-compose reads only the compose.yml Konak rendered (`-f`), never a file the environment names.
unset COMPOSE_FILE COMPOSE_PATH_SEPARATOR
label="label=com.docker.compose.project=$id"

project_volumes() { podman volume ls -q --filter "$label" </dev/null; }
mountpoint_of() { podman volume inspect "$1" --format '{{.Mountpoint}}' </dev/null; }
empty() { find "$1" -mindepth 1 -delete </dev/null; }
# Moves everything inside $1 (dotfiles too) into $2.
move_content() { find "$1" -mindepth 1 -maxdepth 1 -exec mv -t "$2" {} + </dev/null; }

# Deletes the staging folder and the subvolume in it (rm never deletes into another subvolume).
drop_staging() {
  if [ ! -L "$staging" ] && [ ! -L "$staging/$id" ] && btrfs subvolume show "$staging/$id" >/dev/null 2>&1 </dev/null; then
    btrfs subvolume delete "$staging/$id" >/dev/null </dev/null
  fi
  rm -rf --one-file-system -- "$staging"
}

# The app's lock, held by extract and import (and by whatever they start) until they end.
hold_lock() {
  exec 9>"$lockf"
  flock -w 600 9 || { echo "another restore step of $id is still running" >&2; exit 6; }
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

# Ends a running extract or import of this app and waits for its lock, then keeps it (fd 8) for
# the rest of this command. The pid in the pid file is signalled only while the lock is taken and
# only if that process holds the lock file open as its fd 9 (a stale pid may belong to another).
stop_running() {
  exec 8>"$lockf"
  flock -n 8 && return 0
  local p
  p=$(cat "$pidf" 2>/dev/null || true)
  if [[ "$p" =~ ^[0-9]+$ ]] && [ "$(readlink "/proc/$p/fd/9" 2>/dev/null)" = "$lockf" ]; then kill_tree "$p"; fi
  flock -w 120 8 || { echo "the running restore step of $id did not end" >&2; exit 6; }
}

# Konak's state store (storage.sh) is the btrfs filesystem mounted at the apps folder.
store_mounted() {
  [ "$(findmnt -n -o FSTYPE --mountpoint "$apps" 2>/dev/null </dev/null)" = btrfs ] || { echo "the state store is not mounted at $apps" >&2; exit 8; }
}

remove_containers() {
  if [ -f "$dir/compose.yml" ]; then
    # Up to a minute per container for a clean database shutdown, as a backup stops them.
    (cd "$dir" && docker-compose -f compose.yml -p "$id" down --remove-orphans -t 60 </dev/null)
  fi
  # Whatever is left without a compose file (an extract that failed before it was in place).
  local c n
  for c in $(podman ps -aq --filter "$label" </dev/null); do podman rm -f -t 60 "$c" </dev/null >/dev/null; done
  for n in $(podman network ls -q --filter "$label" </dev/null); do podman network rm -f "$n" </dev/null >/dev/null; done
}

case "$cmd" in
  probe)
    shift 2
    # A folder that cannot be listed fails the probe: it is never taken for an empty one.
    held=0
    if [ -L "$dir" ] || { [ -e "$dir" ] && [ ! -d "$dir" ]; }; then
      held=1
    elif [ -d "$dir" ]; then
      entries=$(ls -A -- "$dir") || { echo "cannot read $dir" >&2; exit 1; }
      [ -z "$entries" ] || held=1
    fi
    echo "folder $held"
    echo "aside $([ -e "$aside" ] || [ -e "$vaside" ] && echo 1 || echo 0)"
    echo "volumes $(project_volumes | grep -c . || true)"
    for v in "$@"; do
      [[ "$v" =~ ^[A-Za-z0-9][A-Za-z0-9_.-]*$ ]] || { echo "bad volume name: $v" >&2; exit 2; }
      if podman volume exists "$v" </dev/null; then echo "named $v"; fi
    done
    echo end
    ;;
  aside)
    # The volumes named after the id are kept in place: the backup has no data for them.
    shift 2
    for k in "$@"; do [[ "$k" =~ ^[A-Za-z0-9][A-Za-z0-9_.-]*$ ]] || { echo "bad volume name: $k" >&2; exit 2; }; done
    store_mounted
    [ ! -e "$aside" ] && [ ! -e "$vaside" ] || { echo "an earlier restore left $aside" >&2; exit 3; }
    remove_containers
    # The app's volumes are recorded before anything moves, in a folder renamed into place whole:
    # $vaside never exists without the record. A rollback removes only volumes not in it.
    rm -rf --one-file-system "$vaside.new"
    mkdir -p "$vaside.new"
    project_volumes > "$vaside.new/.volumes"
    [ -e "$dir" ] || touch "$vaside.new/.no-folder"
    mv -T "$vaside.new" "$vaside"
    if [ -e "$dir" ]; then mv "$dir" "$aside"; fi
    while IFS= read -r v; do
      for k in "$@"; do [ "$k" != "$v" ] || continue 2; done
      mp=$(mountpoint_of "$v")
      mkdir "$vaside/$v"
      move_content "$mp" "$vaside/$v"
    done < "$vaside/.volumes"
    # Everything is moved: from here a volume's content may be the restore's.
    touch "$vaside/.complete"
    echo aside
    ;;
  extract)
    shift 2
    for b in "$@"; do [[ "$b" =~ ^[A-Za-z0-9][A-Za-z0-9_.-]*$ ]] || { echo "bad state folder: $b" >&2; exit 2; }; done
    store_mounted
    hold_lock
    # The app's subvolume (storage.sh app-create), empty: never a plain folder made here, and never
    # a folder that holds anything.
    [ -d "$dir" ] && [ ! -L "$dir" ] && [ -z "$(ls -A -- "$dir")" ] || { echo "$dir is not the empty app folder storage.sh app-create makes" >&2; exit 3; }
    drop_staging
    mkdir -p "$staging"
    # A refused or failed extract leaves no staging folder behind.
    trap drop_staging EXIT
    btrfs subvolume create "$staging/$id" >/dev/null </dev/null
    # GNU tar refuses members with "..", strips leading "/", and makes a link that is absolute or
    # holds ".." only at the end (a placeholder file until then, so nothing is written through
    # one): nothing is written outside the staging folder. A relative link without ".." is made at
    # once, and a later member through it lands in the folder it names, inside as well. Only user.* xattrs (and POSIX ACLs) come back:
    # trusted.* and security.* (file capabilities) are not taken from a backup file. The top folder
    # (the staging subvolume) keeps its own owner, mode and ACLs, as the app's subvolume had them.
    tar -C "$staging" --no-overwrite-dir --numeric-owner --xattrs --xattrs-include='user.*' --acls -xpf -
    top=("$staging"/* "$staging"/.[!.]* "$staging"/..?*)
    if [ "${#top[@]}" != 1 ] || [ "${top[0]}" != "$staging/$id" ] || [ -L "${top[0]}" ] || [ ! -d "${top[0]}" ]; then
      echo "the archive does not hold just the folder $id/" >&2
      exit 4
    fi
    # The rule of entry-rule.sh, the backup's own: files, folders, and links below the top whose
    # target stays inside the folder. Any other link could turn a state bind mount
    # (${FORGEJO_DATA}:/data) into a mount of anything in the distro, /mnt/c included, or send
    # app-install.sh's root writes to its target; device nodes, fifos and sockets have no place in an
    # app folder either. (A member written through an inside link, see above, is inside too.)
    bad=$(not_app_entries "$staging/$id" | tr '\0' '\n')
    [ -z "$bad" ] || { echo "the archive holds a link that leaves the folder, or something other than files, folders and links: $id/${bad%%$'\n'*}" >&2; exit 4; }
    # Hard links only between files of the folder itself: every link of a multiply linked file is in it.
    bad=$(find "$staging/$id" -type f -links +1 -printf '%i %n\n' </dev/null | sort | uniq -c | awk '$1 != $3 { print $2; exit }')
    [ -z "$bad" ] || { echo "the archive holds a hard link to a file outside the folder" >&2; exit 4; }
    # No setuid or setgid programs from a backup file.
    find "$staging/$id" -type f -perm /6000 -exec chmod ug-s {} + </dev/null
    for f in compose.yml .env .env.new; do
      p="$staging/$id/$f"
      [ ! -e "$p" ] || [ -f "$p" ] || { echo "$f is not a regular file" >&2; exit 4; }
    done
    for b in "$@"; do
      p="$staging/$id/$b"
      [ ! -e "$p" ] || [ -d "$p" ] || { echo "$b is not a folder" >&2; exit 4; }
    done
    # app-install.sh renders compose.yml and .env from the restore definition (the backup's record
    # when trusted, else the catalog's entry), keeping .env's secrets. The
    # archive's compose.yml, and what an interrupted install left, never reach a compose call.
    rm -f -- "$staging/$id/compose.yml" "$staging/$id/.env.new" "$staging/$id"/.compose.yml.?????? "$staging/$id"/.env.??????
    # Nothing else at the top: docker-compose would take a compose.yaml or compose.override.yml
    # there over or on top of the catalog's file, and a Konak app folder holds nothing else.
    for p in "$staging/$id"/* "$staging/$id"/.[!.]* "$staging/$id"/..?*; do
      n=${p##*/}
      [ "$n" != .env ] || continue
      for b in "$@"; do [ "$n" != "$b" ] || continue 2; done
      echo "the archive holds $n, which is not part of a Konak app folder" >&2
      exit 4
    done
    # The app's empty subvolume makes way for the staged one, renamed into its place.
    if btrfs subvolume show "$dir" >/dev/null 2>&1 </dev/null; then btrfs subvolume delete "$dir" >/dev/null </dev/null; else rmdir "$dir"; fi
    mv -T "$staging/$id" "$dir"
    rmdir "$staging"
    trap - EXIT
    echo extracted
    ;;
  import)
    name="$3" v="$4"
    [[ "$name" =~ ^[A-Za-z0-9][A-Za-z0-9_.-]*$ && "$v" =~ ^[A-Za-z0-9][A-Za-z0-9_.-]*$ ]] || { echo "bad volume name: $name $v" >&2; exit 2; }
    hold_lock
    if ! podman volume exists "$v" </dev/null; then
      # The labels docker-compose looks for, so `up` takes this volume as the project's own.
      podman volume create --label "com.docker.compose.project=$id" --label "com.docker.compose.volume=$name" "$v" </dev/null >/dev/null
    fi
    owner=$(podman volume inspect "$v" --format '{{index .Labels "com.docker.compose.project"}}' </dev/null)
    [ "$owner" = "$id" ] || { echo "volume $v does not belong to $id" >&2; exit 5; }
    # Empty: created just now, or its content was set aside.
    empty "$(mountpoint_of "$v")"
    podman volume import "$v" -
    echo imported
    ;;
  rollback)
    had_old="$3"
    store_mounted
    stop_running
    # Without the record, which volumes the restore made is unknown: nothing is changed.
    if [ "$had_old" = 1 ] && [ -d "$vaside" ] && [ ! -f "$vaside/.volumes" ]; then
      echo "$vaside has no record of the app's volumes; nothing was changed" >&2
      exit 7
    fi
    remove_containers
    drop_staging
    if [ "$had_old" != 1 ]; then
      # Nothing of this app existed before the restore: the folder and volumes are the restored ones.
      rm -rf --one-file-system "$dir"
      for v in $(project_volumes); do podman volume rm -f "$v" </dev/null >/dev/null; done
    elif [ -d "$vaside" ]; then
      # `aside` ran: put back what it moved. Without the set-aside folder (aside stopped before it
      # moved it), $dir is still the app's own folder and stays.
      if [ -e "$aside" ]; then
        rm -rf --one-file-system "$dir"
        mv "$aside" "$dir"
      elif [ -e "$vaside/.no-folder" ]; then
        rm -rf --one-file-system "$dir"
      fi
      # Volumes the restore created, which the app did not have before. A recorded volume that
      # `aside` did not reach yet still holds its own content and stays as it is.
      for v in $(project_volumes); do
        if ! grep -qxF -- "$v" "$vaside/.volumes"; then podman volume rm -f "$v" </dev/null >/dev/null; fi
      done
      for d in "$vaside"/*/; do
        v=$(basename "$d")
        mp=$(mountpoint_of "$v")
        # Before `aside` completed nothing was imported, and what it had not moved yet is the
        # app's own: only moved back, never emptied first. After it, the volume is emptied of the
        # restore's data once: a rollback cut off while moving back never empties it again.
        if [ -e "$vaside/.complete" ] && [ ! -e "$vaside/.emptied-$v" ]; then
          empty "$mp"
          touch "$vaside/.emptied-$v"
        fi
        move_content "$d" "$mp"
        rmdir "$d"
      done
      rm -f "$vaside/.no-folder" "$vaside/.volumes" "$vaside/.complete" "$vaside"/.emptied-*
      rmdir "$vaside"
    fi
    echo rolled back
    ;;
  commit)
    store_mounted
    rm -rf --one-file-system "$aside" "$vaside" "$vaside.new"
    echo committed
    ;;
  stop)
    stop_running
    echo stopped
    ;;
  *) echo "bad command: $cmd" >&2; exit 2 ;;
esac
