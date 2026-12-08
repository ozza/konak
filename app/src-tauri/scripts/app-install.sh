# Installs one catalog app, or re-renders it. Idempotent: generated secrets are kept, and
# `up -d` recreates only containers whose config changed (a rename re-renders KONAK_HOST/KONAK_URL
# this way). Empty arguments are passed as "-" because wsl.exe may drop empty strings.
# Args: id port health_path compose_b64 env_b64 secrets storage_b64 [post_hook_b64] [mode]
#       [health_timeout_s] [migration_probe_b64]
#   env_b64:    KEY=VALUE lines, already templated by Konak (KONAK_HOST, KONAK_URL, KONAK_PORT, ...);
#               the script adds KONAK_TZ, the distro's time zone
#   secrets:    space-separated var names; a missing one gets `openssl rand -hex 32`
#   storage_b64: "VAR<TAB>path" lines, written to .env: /var/lib/konak/apps/<id>/<path> (state) and
#               /var/lib/konak/cache/<id>/<path> (cache), both made here inside the app's subvolume
#               and cache folder (storage.sh app-create makes those; this script refuses to run
#               without the app folder, so it never makes a plain one); /mnt/konak/<id>/<var
#               lowercased> (content, library), the mount point of the app's storage.sh unit, which
#               Konak starts before an `up`. A cache line may end in "<TAB>name name": files made
#               empty in that folder when missing (markers an app checks for at start)
#   mode:       up (default) starts the app; render only writes compose.yml and .env, so a stopped
#               app stays stopped (its next `up -d` uses them)
#   health_timeout_s: how long the app may take to answer, and its migration probe to pass (300)
#   migration_probe_b64: bash run in the app folder with .env exported, every 5 s until it exits 0
set -euo pipefail
dash() { [ "$1" = "-" ] && echo "" || echo "$1"; }
id="$1" port="$2" health="$3" secrets=$(dash "$6") mode="${9:-up}" timeout="${10:-300}"
# One decode per command: set -e sees only the last command substitution of a line.
compose=$(dash "$4" | base64 -d)
env=$(dash "$5" | base64 -d)
storage=$(dash "$7" | base64 -d)
hook=$(dash "${8:--}" | base64 -d)
probe=$(dash "${11:--}" | base64 -d)
[[ "$id" =~ ^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$ ]] || { echo "bad app id: $id" >&2; exit 2; }
[[ "$port" =~ ^[0-9]+$ ]] || { echo "bad port: $port" >&2; exit 2; }
[[ "$mode" = up || "$mode" = render ]] || { echo "bad mode: $mode" >&2; exit 2; }
[[ "$timeout" =~ ^[1-9][0-9]{0,5}$ ]] || { echo "bad health timeout: $timeout" >&2; exit 2; }

# KONAK_APPS_DIR and KONAK_CACHE_DIR only exist so the script can be tested outside the distro.
dir=${KONAK_APPS_DIR:-/var/lib/konak/apps}/$id
cache=${KONAK_CACHE_DIR:-/var/lib/konak/cache}/$id

# Each storage path must be one of the app's own places; checked before anything is written.
storage_env="" made=() seeded=()
bad_path() { echo "bad storage path for $1: $2" >&2; exit 2; }
while IFS=$'\t' read -r var path seeds extra; do
  [ -n "$var$path" ] || continue
  [[ "$var" =~ ^[A-Z][A-Z0-9_]*$ && -z "$extra" ]] || bad_path "$var" "$path"
  case "$path" in
    /var/lib/konak/apps/"$id"/*) rel=${path#/var/lib/konak/apps/"$id"/} base=$dir ;;
    /var/lib/konak/cache/"$id"/*) rel=${path#/var/lib/konak/cache/"$id"/} base=$cache ;;
    /mnt/konak/"$id"/*) rel=${path#/mnt/konak/"$id"/} base="" ;;
    *) bad_path "$var" "$path" ;;
  esac
  if [ -z "$base" ]; then
    # A mount point is the variable's own name.
    [ "$rel" = "${var,,}" ] || bad_path "$var" "$path"
  else
    # Never the app's whole folder (its .env holds the secrets) or cache folder.
    [[ -n "$rel" && "$rel" != */ ]] || bad_path "$var" "$path"
    IFS=/ read -ra parts <<< "$rel"
    for p in "${parts[@]}"; do [[ "$p" =~ ^[A-Za-z0-9._-]+$ && "$p" != . && "$p" != .. ]] || bad_path "$var" "$path"; done
    made+=("$base/$rel")
  fi
  if [ -n "$seeds" ]; then
    [ "$base" = "$cache" ] || bad_path "$var" "$path"
    read -ra names <<< "$seeds"
    for n in "${names[@]}"; do
      [[ "$n" =~ ^[A-Za-z0-9._-]+$ && "$n" != . && "$n" != .. ]] || { echo "bad seed file for $var: $n" >&2; exit 2; }
      seeded+=("$base/$rel/$n")
    done
  fi
  storage_env+="$var=$path"$'\n'
done <<< "$storage"

# The time zone, written as KONAK_TZ for composes to read (`TZ: ${KONAK_TZ}`) instead of binding the
# distro's /etc/localtime, which WSL keeps in step with Windows. Only an IANA zone name is written.
zone_ok() { [[ "$1" =~ ^[A-Za-z][A-Za-z0-9_+-]*(/[A-Za-z0-9_+-]+)*$ ]]; }
tz=$(timedatectl show -p Timezone --value 2>/dev/null || true)
if ! zone_ok "$tz"; then
  tz=$(readlink /etc/localtime 2>/dev/null || true)
  if [[ "$tz" == */zoneinfo/* ]]; then tz=${tz##*/zoneinfo/}; else tz=""; fi
  zone_ok "$tz" || tz=UTC
fi

# The app's lock (app-lock.sh, put before this script) until the script ends: a rewind or a restore
# rollback at Konak's next start ends a render that outlived Konak's wsl.exe before it swaps state.
hold_lock
# The app folder is the app's subvolume in the state store; a plain folder made here would hold
# state no snapshot covers.
[ -d "$dir" ] || { echo "the app folder $dir does not exist (storage.sh app-create makes it)" >&2; exit 3; }
# State and cache folders, owned by root; the app's containers set their own owners inside.
for d in "${made[@]}"; do mkdir -p -- "$d"; done
# Seed files, only where nothing (a link included) has the name. The empty temp file is made and
# given its mode in the app's cache root, which no container sees (so nothing can swap it for a link
# before chmod) and which shares the cache folders' filesystem, then hard-linked to the name: `ln`
# without -f fails when the name exists, so an existing file is never touched and a link planted
# there is never followed. Any other failure stops the install.
for f in "${seeded[@]}"; do
  if [ -e "$f" ] || [ -L "$f" ]; then continue; fi
  t=$(mktemp -p "$cache")
  chmod 644 "$t"
  if ! err=$(ln -T -- "$t" "$f" 2>&1); then
    rm -f -- "$t"
    [ -e "$f" ] || [ -L "$f" ] || { echo "could not make the seed file $f: $err" >&2; exit 1; }
  fi
  rm -f -- "$t"
done
cd "$dir"
# compose.yml and .env are written to fresh temp files and renamed over the old ones, so no write
# ever follows a link that sits at those names (`mv -T` also refuses a folder there).
tmp="" envtmp=""
trap '[ -z "$tmp" ] || rm -f -- "$tmp"; [ -z "$envtmp" ] || rm -f -- "$envtmp"' EXIT
rm -f .env.new
tmp=$(mktemp "$dir/.compose.yml.XXXXXX")
printf '%s\n' "$compose" > "$tmp"
chmod 644 "$tmp"
mv -fT "$tmp" compose.yml
tmp=""
envtmp=$(mktemp "$dir/.env.XXXXXX")
(
  umask 077
  {
    if [ -n "$env" ]; then printf '%s\n' "$env"; fi
    printf 'KONAK_TZ=%s\n' "$tz"
    printf '%s' "$storage_env"
    for s in $secrets; do
      val=$(grep -m1 "^$s=" .env 2>/dev/null | cut -d= -f2- || true)
      if [ -z "$val" ]; then
        # Plain assignments, so a failing openssl stops the script instead of writing an empty secret.
        val=$(openssl rand -hex 32)
        [[ "$val" =~ ^[0-9a-f]{64}$ ]] || { echo "could not generate $s" >&2; exit 1; }
      fi
      printf '%s=%s\n' "$s" "$val"
    done
  } > "$envtmp"
  chmod 600 "$envtmp"
  mv -fT "$envtmp" .env
)
envtmp=""
trap - EXIT
if [ "$mode" = render ]; then echo rendered; exit 0; fi

export DOCKER_HOST=unix:///run/podman/podman.sock
# Only the compose.yml written above, never another compose file in the folder or one the
# environment names (docker-compose would take a compose.yaml over it, or merge an override on top).
unset COMPOSE_FILE COMPOSE_PATH_SEPARATOR
# A mount unit storage.sh rewrote while the app ran (a new owner or mode) is still pending: `up -d`
# would bring the containers back on the old mount. They stop first, so nothing holds the old
# mount, then each pending unit is mounted again; `up` then starts them on the new mounts.
pending=${KONAK_ROOT:-/var/lib/konak}/mounts-pending
remount=()
for f in "$pending/konak-mount-$id-"*.service; do
  [ -e "$f" ] || continue
  # A variable name has no hyphen, so app `a` never takes the units of app `a-b`.
  rest=${f##*/konak-mount-"$id"-} rest=${rest%.service}
  if [[ "$rest" =~ ^[a-z][a-z0-9_]*$ ]]; then remount+=("${f##*/}"); fi
done
if [ "${#remount[@]}" -gt 0 ]; then
  docker-compose -f compose.yml -p "$id" stop 2>&1
  for n in "${remount[@]}"; do
    systemctl try-restart "$n"
    rm -f -- "$pending/$n"
  done
fi
# Progress goes to stdout with the rest, so the success line at the end is the output's last line
# (Konak reads stdout, then stderr).
docker-compose -f compose.yml -p "$id" up -d --quiet-pull --remove-orphans 2>&1

# "<container IP>:<container port>" of the app's container that publishes host port $port, or
# nothing yet (container not created or not running). The probe goes to the container directly:
# under WSL mirrored networking, traffic the distro sends to its own 127.0.0.1:<port> never gets
# netavark's masquerade (WSL's WSLOUTPUT chain overwrites the packet mark), so the container answers
# its own loopback and the connection hangs. The container address works in NAT and mirrored mode.
probe_target() {
  local c
  for c in $(podman ps -q --filter "label=com.docker.compose.project=$id" 2>/dev/null); do
    podman inspect "$c" --format '{{range $p, $b := .NetworkSettings.Ports}}{{range $b}}P {{.HostPort}} {{$p}}{{println}}{{end}}{{end}}{{range .NetworkSettings.Networks}}I {{.IPAddress}}{{println}}{{end}}' 2>/dev/null |
      awk -v hp="$port" '$1 == "P" && $2 == hp && $3 ~ /\/tcp$/ { split($3, a, "/"); cp = a[1] } $1 == "I" && $2 != "" && ip == "" { ip = $2 } END { if (cp != "" && ip != "") print ip ":" cp }'
  done | head -1
}

# A wall-clock deadline: a black-holed port makes every curl hang until its own timeout.
# The Host header stays what the app saw when it was probed on 127.0.0.1:<port>.
# Failed probes are expected while the app starts: only the last one's error is kept, and it is
# printed only when the app never answers.
healthy=0 err="" start=$SECONDS
deadline=$((SECONDS + timeout))
while [ "$SECONDS" -lt "$deadline" ]; do
  target=$(probe_target || true)
  if err=$(curl -fsS -o /dev/null --max-time 3 -H "Host: 127.0.0.1:$port" "http://${target:-127.0.0.1:$port}$health" 2>&1); then healthy=1; break; fi
  sleep 2
done
[ "$healthy" = 1 ] || { [ -z "$err" ] || echo "$err" >&2; echo "$id did not answer on $health within $timeout seconds" >&2; exit 1; }

if [ -n "$hook" ] || [ -n "$probe" ]; then
  # .env is exported line by line instead of sourced, so values are never run as shell code.
  while IFS= read -r line; do if [ -n "$line" ]; then export "$line"; fi; done < .env
fi

# The data migration a new definition starts is done when its probe passes, within the same deadline.
if [ -n "$probe" ]; then
  migrated=0 perr=""
  while :; do
    # Each try ends at the deadline too: a probe that hangs never outlives it.
    left=$((deadline - SECONDS)); [ "$left" -ge 1 ] || left=1
    if perr=$(timeout -k 5 "$left" bash -euo pipefail -c "$probe" 2>&1 </dev/null); then migrated=1; break; fi
    [ "$SECONDS" -lt "$deadline" ] || break
    sleep 5
  done
  [ "$migrated" = 1 ] || { [ -z "$perr" ] || printf '%s\n' "$perr" | tail -n 3 >&2; echo "$id migration probe did not pass within $timeout seconds" >&2; exit 1; }
fi

if [ -n "$hook" ]; then
  bash -euo pipefail -c "$hook" 2>&1
fi
echo "healthy after $((SECONDS - start)) s"
