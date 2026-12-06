# What an app's state folder may hold, one rule for the backup (backup.rs FOLDER_SH, NOT_FILES_SH)
# and the restore's extract (app-restore.sh), which both start with this file: files, folders, and
# symbolic links below the top of the folder whose target is relative and stays inside it. Such a
# link (apps ship them, e.g. Nextcloud's *.js.map.license -> *.js.license) is kept and restored as a
# link. Anything else (an absolute or escaping link, a link at the top, a socket, fifo or device) is
# left out of a backup with a note and refuses a restore.
#
# "Stays inside" is decided on the text, never by following anything: the target is some leading
# `../` steps, no more than the folders above the link inside the app folder, then plain names (no
# `.` or `..` after them). A link can then only ever lead up its own real parent folders, which are
# inside, and down again, so even a chain of such links stays inside.

# Whether a link at $1 (its path inside the app folder) with target $2 keeps the rule.
link_inside() {
  local p=$1 t=$2 up=0 slashes
  # Not at the top: the top holds .env and the state folders, which are never links.
  [[ "$p" == */* ]] || return 1
  [ -n "$t" ] && [[ "$t" != /* ]] || return 1
  while [[ "$t" == ../* ]]; do t=${t#../}; up=$((up + 1)); done
  if [ "$t" = .. ]; then t=""; up=$((up + 1)); fi
  slashes=${p//[!\/]/}
  [ "$up" -le "${#slashes}" ] || return 1
  [[ "/$t/" != */../* && "/$t/" != */./* && "$t" != *//* ]]
}

# The entries of folder $1 that break the rule, as paths inside it, each ended by a NUL.
not_app_entries() {
  local p
  find "$1" -xdev -mindepth 1 ! \( -type f -o -type d \) -printf '%P\0' </dev/null |
    while IFS= read -r -d '' p; do
      if [ -L "$1/$p" ] && link_inside "$p" "$(readlink -- "$1/$p")"; then continue; fi
      printf '%s\0' "$p"
    done
}

# Every entry of folder $1 the rule keeps (itself, its files, folders and inside links), as paths
# starting with $1, each ended by a NUL, folders before what they hold.
app_entries() {
  local p
  find "$1" -xdev \( -type f -o -type d \) -print0 </dev/null
  find "$1" -xdev -mindepth 1 -type l -printf '%P\0' </dev/null |
    while IFS= read -r -d '' p; do
      if link_inside "$p" "$(readlink -- "$1/$p")"; then printf '%s\0' "$1/$p"; fi
    done
}
