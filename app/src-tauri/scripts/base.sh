# Distro base config: systemd on, and no interop, so nothing in the distro (a container escape, a
# compromised app) can start Windows programs. Konak needs none: it drives the distro from Windows.
# Automount off, so the distro does not mount every Windows drive at /mnt/<drive> (an escape would
# get the whole C: drive): Konak needs none of them. Its app folders are its own drvfs units
# (storage.sh), which a manual mount still makes, and all other data goes through wsl.exe's pipes.
# Takes effect after the distro restarts. Run at setup and at every Konak start (an install that an
# older Konak set up gets the new config), so it only writes when the file differs.
set -euo pipefail
conf='[boot]\nsystemd=true\n[interop]\nenabled=false\nappendWindowsPath=false\n[automount]\nenabled=false\n'
if [ "$(cat /etc/wsl.conf 2>/dev/null || true)" != "$(printf "$conf")" ]; then
  printf "$conf" > /etc/wsl.conf
  echo "wsl.conf written"
fi
grep PRETTY_NAME /etc/os-release
