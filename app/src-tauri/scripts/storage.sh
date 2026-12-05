# Konak's state store: a btrfs filesystem in a sparse file, mounted at /var/lib/konak/apps by a
# systemd mount unit, with one subvolume per app so its state can be snapshotted.
#   ensure          set the store up once and mount it; idempotent. Exit 3 ("legacy layout") when the
#                   apps folder holds data and there is no store image (a distro an older Konak set
#                   up); exit 4 ("stray files") when the image exists but files sit in the unmounted
#                   mountpoint. Nothing is changed in either case.
#   app-create <id> the app's subvolume (a no-op when it is one) and its cache folder
#   app-delete <id> the app's subvolume, its snapshots (<id>@*) and its cache folder
# KONAK_ROOT, KONAK_ETC and KONAK_PROC only exist so the script can be tested outside the distro.

# systemd and Podman use PID 1's mount namespace; a `wsl -d` shell has its own, where a mount is
# not seen by them. So the script re-enters PID 1's namespace first, once. Fed through stdin
# (`shell::distro_script`), the new bash reads the rest of the script from there: bash reads a pipe
# one byte at a time, so this whole `if` is consumed and nothing after it.
proc=${KONAK_PROC:-/proc}
if [ -z "${KONAK_IN_PID1_NS:-}" ] && [ "$(stat -Lc %i "$proc/self/ns/mnt" 2>/dev/null)" != "$(stat -Lc %i "$proc/1/ns/mnt" 2>/dev/null)" ]; then
  export KONAK_IN_PID1_NS=1
  if [ -n "${BASH_SOURCE[0]:-}" ]; then exec nsenter --target 1 --mount -- bash "${BASH_SOURCE[0]}" "$@"; fi
  exec nsenter --target 1 --mount -- bash -s -- "$@"
fi
set -euo pipefail
root=${KONAK_ROOT:-/var/lib/konak}
etc=${KONAK_ETC:-/etc}
apps=$root/apps img=$root/state.img
unit=var-lib-konak-apps.mount

# The store is mounted when the apps folder is a btrfs mount whose source is the loop device of
# Konak's image (not just any btrfs).
is_store() {
  [ "$(findmnt -n -o FSTYPE --mountpoint "$apps" 2>/dev/null)" = btrfs ] || return 1
  local src
  src=$(findmnt -n -o SOURCE --mountpoint "$apps" 2>/dev/null) || return 1
  src=${src%%\[*}
  [ -n "$src" ] && losetup -n -O NAME -j "$img" 2>/dev/null | grep -qxF -- "$src"
}
app_id() {
  [[ "${1:-}" =~ ^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$ ]] || { echo "bad app id: ${1:-}" >&2; exit 2; }
  echo "$1"
}

case "${1:-}" in
  ensure)
    mkdir -p "$root"
    # One ensure at a time (Konak's start and an install step could overlap).
    exec 9> "$root/.storage.lock"
    flock 9
    if ! is_store; then
      entries=""
      if [ -e "$apps" ]; then entries=$(ls -A -- "$apps") || { echo "cannot read $apps" >&2; exit 1; }; fi
      if [ -n "$entries" ]; then
        if [ ! -e "$img" ]; then
          echo "legacy layout: $apps holds app folders but Konak's btrfs state store does not exist" >&2
          exit 3
        fi
        echo "stray files: $apps holds files but Konak's state store is not mounted there" >&2
        exit 4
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
Options=loop,noatime
[Install]
WantedBy=multi-user.target
EOF
    mv -fT "$etc/systemd/system/$unit.tmp" "$etc/systemd/system/$unit"
    mkdir -p "$apps"
    systemctl daemon-reload
    # A failed start is reported below, with the one exit code that means "not mounted".
    systemctl enable --now "$unit" || echo "systemctl could not start $unit" >&2
    is_store || { echo "the state store did not mount at $apps" >&2; exit 1; }
    ;;
  app-create)
    id=$(app_id "${2:-}")
    is_store || { echo "the state store is not mounted at $apps" >&2; exit 1; }
    if ! btrfs subvolume show "$apps/$id" >/dev/null 2>&1; then
      [ ! -e "$apps/$id" ] || { echo "$apps/$id exists and is not a subvolume" >&2; exit 1; }
      btrfs subvolume create "$apps/$id" >/dev/null
    fi
    mkdir -p "$root/cache/$id"
    ;;
  app-delete)
    id=$(app_id "${2:-}")
    is_store || { echo "the state store is not mounted at $apps" >&2; exit 1; }
    for s in "$apps/$id" "$apps/$id"@*; do
      # A link at that name is removed itself, never followed.
      if [ -L "$s" ]; then rm -f -- "$s"; continue; fi
      [ -e "$s" ] || continue
      if btrfs subvolume show "$s" >/dev/null 2>&1; then btrfs subvolume delete "$s" >/dev/null; else rm -rf --one-file-system -- "$s"; fi
    done
    rm -rf -- "${root:?}/cache/$id"
    ;;
  *)
    echo "usage: storage.sh ensure | app-create <id> | app-delete <id>" >&2
    exit 64
    ;;
esac
