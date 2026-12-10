occ() { docker-compose -p nextcloud exec -T -u www-data app php occ "$@" </dev/null; }
st=$(occ status --output=json)
case "$st" in *'"installed":true'*) occ config:system:set trusted_domains 0 --value="$KONAK_HOST"; occ config:system:set overwrite.cli.url --value="$KONAK_URL" ;; esac
