#!/bin/bash
# konak-boot.service's script: at each boot of the distro, starts Konak's containers that have a
# restart policy (Podman does not restart them itself), then rebuilds their netavark rules. An app
# whose mount units (storage.sh mounts-write) are not active is skipped and named in the journal:
# its containers never start on empty mount points, and the other apps start. The reason is also
# written to /var/lib/konak/boot-skipped/<id> ("storage_folder_missing: <Windows folder>"), which
# Konak shows on the app's page; storage.sh removes it once the app's mounts start.
# KONAK_ETC and KONAK_ROOT only exist so the script can be tested outside the distro.
set -uo pipefail
units=${KONAK_ETC:-/etc}/systemd/system
root=${KONAK_ROOT:-/var/lib/konak}
# A remount storage.sh left for an app's next start (its owner or mode changed while it ran) is
# void: every mount unit was started afresh at this boot, with its current owner and mode. The
# skip reasons of the last boot are void too.
rm -rf -- "$root/mounts-pending" "$root/boot-skipped"

# Whether every mount unit of app $1 is active; names the first that is not.
app_ready() {
  local f n rest win
  for f in "$units/konak-mount-$1-"*.service; do
    [ -f "$f" ] || continue
    n=${f##*/} rest=${f##*/konak-mount-"$1"-}
    rest=${rest%.service}
    [[ "$rest" =~ ^[a-z][a-z0-9_]*$ ]] || continue
    if ! systemctl is-active --quiet "$n"; then
      echo "konak-boot: $1 not started: $n is not active"
      win=$(sed -n 's/^# Windows folder: //p' "$f" | head -n 1)
      # The comment drops a trailing backslash; a drive root gets it back.
      if [[ "$win" =~ ^[A-Za-z]:$ ]]; then win+='\'; fi
      mkdir -p "$root/boot-skipped"
      printf 'storage_folder_missing: %s\n' "$win" > "$root/boot-skipped/$1"
      return 1
    fi
  done
}

declare -A ready=()
start=()
while read -r c project; do
  [ -n "$c" ] || continue
  # Compose labels every container with its project, the app id; others have no mounts of Konak's.
  if [[ "$project" =~ ^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$ ]]; then
    if [ -z "${ready[$project]+set}" ]; then
      if app_ready "$project"; then ready[$project]=1; else ready[$project]=0; fi
    fi
    [ "${ready[$project]}" = 1 ] || continue
  fi
  start+=("$c")
done < <(podman ps -a --filter restart-policy=always --filter restart-policy=unless-stopped --format '{{.ID}} {{index .Labels "com.docker.compose.project"}}')
if [ "${#start[@]}" -gt 0 ]; then
  podman start "${start[@]}" >/dev/null || echo "konak-boot: some containers did not start"
fi
# Rebuild rules for Konak's own networks only. Dropping the whole `inet netavark` table would also
# wipe the port forwards of any other Podman distro, since all WSL distros share one network namespace.
podman network reload --all >/dev/null || echo "konak-boot: podman network reload failed"
exit 0
