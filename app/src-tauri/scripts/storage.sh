# Konak's state store: a btrfs filesystem in a sparse file, mounted at /var/lib/konak/apps by a
# systemd mount unit, with one subvolume per app so its state can be snapshotted.
#   ensure          set the store up once and mount it; idempotent. Exit 2 when the apps folder holds
#                   data but is not the store (a distro an older Konak set up): nothing is changed.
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

is_store() { [ "$(findmnt -n -o FSTYPE --mountpoint "$apps" 2>/dev/null)" = btrfs ]; }
app_id() {
  [[ "${1:-}" =~ ^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$ ]] || { echo "bad app id: ${1:-}" >&2; exit 2; }
  echo "$1"
}

case "${1:-}" in
  ensure)
    if ! is_store && [ -n "$(ls -A "$apps" 2>/dev/null)" ]; then
      echo "legacy layout: $apps holds app folders but is not Konak's btrfs state store" >&2
      exit 2
    fi
    mkdir -p "$etc/modules-load.d" "$etc/systemd/system" "$root/cache"
    echo btrfs > "$etc/modules-load.d/konak-btrfs.conf"
    modprobe btrfs
    # Made under a temp name, so a cut-short run never leaves an unformatted store behind.
    if [ ! -f "$img" ]; then
      rm -f "$img.new"
      truncate -s 1T "$img.new"
      mkfs.btrfs -q "$img.new"
      mv -T "$img.new" "$img"
    fi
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
    systemctl enable --now "$unit"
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
      [ -e "$s" ] || continue
      if btrfs subvolume show "$s" >/dev/null 2>&1; then btrfs subvolume delete "$s" >/dev/null; else rm -rf -- "$s"; fi
    done
    rm -rf -- "${root:?}/cache/$id"
    ;;
  *)
    echo "usage: storage.sh ensure | app-create <id> | app-delete <id>" >&2
    exit 64
    ;;
esac
