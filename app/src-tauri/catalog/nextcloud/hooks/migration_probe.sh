occ() { docker-compose -f compose.yml -p nextcloud exec -T -u www-data app php occ "$@" </dev/null; }
st=$(occ status --output=json)
case "$st" in *'"installed":true'*) ;; *) echo "Nextcloud is not set up yet: nothing to migrate"; exit 0 ;; esac
case "$st" in *'"needsDbUpgrade":false'*) ;; *) echo "Nextcloud is still upgrading its database"; exit 1 ;; esac
case "$st" in *'"maintenance":false'*) ;; *) echo "Nextcloud is still in maintenance mode"; exit 1 ;; esac
