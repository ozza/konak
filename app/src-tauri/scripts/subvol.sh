# Subvolumes inside an app's subvolume, for storage.sh, app-restore.sh and the backup's NOT_FILES_SH,
# which start with this file. A container can make a btrfs subvolume in its own folder (it needs no
# capability for that). A snapshot holds an empty folder in its place, and btrfs never deletes a
# subvolume that still holds one. Callers run this only while the app's containers are stopped.

# The subvolumes inside subvolume $1/$2 ($1 the store's mount point, $2 a path inside it), as paths
# inside the store, each ended by a NUL, deepest first. Nothing when $1/$2 is not a subvolume.
# Found by walking the folder, never from `btrfs subvolume list` text (the container names them, and
# a name may hold a newline or " path "): a subvolume's top folder is inode 256 and -xdev stops
# there, so find names the ones right inside, never through a link (-type d). Each is checked again:
# a subvolume, not a link, and resolved below $1/$2.
nested_subvols() {
  local store=$1 rel=$2 real p
  btrfs subvolume show "$store/$rel" >/dev/null 2>&1 </dev/null || return 0
  real=$(realpath -e -- "$store/$rel") || return 1
  while IFS= read -r -d '' p; do
    [ ! -L "$p" ] && [[ "$p" == "$store/$rel"/* ]] || continue
    [[ "$(realpath -e -- "$p")" == "$real"/* ]] || continue
    btrfs subvolume show "$p" >/dev/null 2>&1 </dev/null || continue
    nested_subvols "$store" "${p#"$store"/}"
    printf '%s\0' "${p#"$store"/}"
  done < <(find "$store/$rel" -mindepth 1 -xdev -type d -inum 256 -print0 </dev/null)
}

# Deletes the subvolume or folder $1/$2 with every subvolume inside it; a link at that name is
# removed itself, never followed.
delete_tree() {
  local store=$1 rel=$2 p
  if [ -L "$store/$rel" ]; then rm -f -- "$store/$rel"; return; fi
  [ -e "$store/$rel" ] || return 0
  while IFS= read -r -d '' p; do
    btrfs subvolume delete "$store/$p" >/dev/null </dev/null || return
  done < <(nested_subvols "$store" "$rel")
  if btrfs subvolume show "$store/$rel" >/dev/null 2>&1 </dev/null; then
    btrfs subvolume delete "$store/$rel" >/dev/null </dev/null
  else
    rm -rf --one-file-system -- "${store:?}/$rel"
  fi
}
