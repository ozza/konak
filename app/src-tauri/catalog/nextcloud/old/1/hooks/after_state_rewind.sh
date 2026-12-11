occ() { docker-compose -f compose.yml -p nextcloud exec -T -u www-data app php occ "$@" </dev/null; }
st=$(occ status --output=json)
case "$st" in *'"installed":true'*) ;; *) echo "Nextcloud is not set up yet: nothing to scan"; exit 0 ;; esac
occ files:scan --all
occ files:scan-app-data
