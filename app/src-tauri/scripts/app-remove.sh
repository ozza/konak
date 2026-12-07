# Stops and removes one app's containers; with --delete-data as the second argument also its
# volumes. The app's subvolume, cache and mount units are storage.sh's (app-delete, mounts-remove,
# mounts-disable; apps::remove_steps runs them in order). Windows folders are never touched.
set -euo pipefail
id="$1" mode="${2:-keep}"
[[ "$id" =~ ^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$ ]] || { echo "bad app id: $id" >&2; exit 2; }
# KONAK_ROOT only exists so the script can be tested outside the distro.
dir=${KONAK_ROOT:-/var/lib/konak}/apps/$id
export DOCKER_HOST=unix:///run/podman/podman.sock
unset COMPOSE_FILE COMPOSE_PATH_SEPARATOR
volumes=()
if [ "$mode" = "--delete-data" ]; then volumes=(--volumes); fi
if [ -f "$dir/compose.yml" ]; then
  (cd "$dir" && docker-compose -f compose.yml -p "$id" down --remove-orphans "${volumes[@]}")
else
  # Without a compose file, whatever carries the project label goes, and a listing that fails stops
  # the removal: the app's folder is deleted next, never while a container may still use it.
  cs=$(podman ps -aq --filter "label=com.docker.compose.project=$id" </dev/null)
  for c in $cs; do podman rm -f -t 60 "$c" </dev/null >/dev/null; done
  # By project name alone, from a folder that holds no compose file (networks, and volumes with
  # --delete-data).
  (cd / && docker-compose -p "$id" down --remove-orphans "${volumes[@]}") || true
fi
echo removed
