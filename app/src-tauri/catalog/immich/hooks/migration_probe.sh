# Immich runs its database migrations before its API listens, so the API answering with the version this
# definition runs means the migrations of that version are done.
v=$(docker-compose -f compose.yml -p immich exec -T immich-server curl -fsS http://localhost:2283/api/server/version </dev/null) || { echo "Immich does not answer yet"; exit 1; }
want=${IMMICH_VERSION#v}
maj=${want%%.*}; rest=${want#*.}; min=${rest%%.*}; pat=${rest#*.}
case "$v" in *"\"major\":$maj,\"minor\":$min,\"patch\":$pat"*) ;; *) echo "Immich runs $v, not $IMMICH_VERSION yet"; exit 1 ;; esac
