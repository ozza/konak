# Konak's boot unit (konak-boot.service) and its script (konak-boot.sh, given as $1 in base64):
# written at setup (after engine.sh) and again at every Konak start, so an install an older Konak
# set up runs the current ones from the distro's next boot. Each file is written only when it
# differs, and systemd reloads only then; no other file is touched (but the uninstall's marker,
# below). Prints "refreshed <path>" per file written. KONAK_ETC and KONAK_LIB only exist so the script can be tested outside the distro.
set -euo pipefail
units=${KONAK_ETC:-/etc}/systemd/system
lib=${KONAK_LIB:-/usr/local/lib/konak}
boot=$(printf '%s' "$1" | base64 -d)
unit=$(cat <<'EOF'
[Unit]
Description=Konak: start restartable containers of apps whose folders are mounted, then rebuild their netavark rules
After=network-online.target podman.socket
# App folders live on the btrfs state store (storage.sh); never start containers on the bare mountpoint.
RequiresMountsFor=/var/lib/konak/apps
[Service]
Type=oneshot
RemainAfterExit=true
ExecStart=/usr/local/lib/konak/boot.sh
[Install]
WantedBy=default.target
EOF
)
changed=0
# Writes file $1 with mode $2 and text $3 when its text differs.
put() {
  if [ -f "$1" ] && [ "$(cat -- "$1")" = "$3" ]; then return 0; fi
  printf '%s
' "$3" > "$1.tmp"
  chmod "$2" "$1.tmp"
  mv -fT "$1.tmp" "$1"
  echo "refreshed $1"
  changed=1
}
mkdir -p "$lib" "$units"
put "$lib/boot.sh" 755 "$boot"
put "$units/konak-boot.service" 644 "$unit"
if [ "$changed" = 1 ]; then systemctl daemon-reload; fi
systemctl is-enabled --quiet konak-boot.service || systemctl enable konak-boot.service >/dev/null 2>&1
# An uninstall that kept the data disabled the unit (uninstall.rs STOP_CONTAINERS_SH), so this boot
# of the distro ran without it: start it now, as a boot would have.
if [ -f "$lib/boot-disabled-by-uninstall" ]; then
  rm -f -- "$lib/boot-disabled-by-uninstall"
  systemctl start --no-block konak-boot.service
  echo "konak-boot.service started again after an uninstall that kept the data"
fi
