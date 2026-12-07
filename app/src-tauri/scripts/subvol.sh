# Subvolumes inside an app's subvolume, for storage.sh, app-restore.sh and the backup's NOT_FILES_SH,
# which start with this file. A container can make a btrfs subvolume in its own folder (it needs no
# capability for that). A snapshot holds an empty folder in its place, and btrfs never deletes a
# subvolume that still holds one.

# The subvolumes inside subvolume $1/$2 ($1 the store's mount point, $2 a path inside it), as paths
# inside the store, one per line, deepest first. Nothing when $1/$2 is not a subvolume: btrfs would
# list the children of the subvolume that holds the folder. Only paths below $2 are ever named.
nested_subvols() {
  local store=$1 rel=$2 line p
  btrfs subvolume show "$store/$rel" >/dev/null 2>&1 </dev/null || return 0
  btrfs subvolume list -o "$store/$rel" </dev/null | while IFS= read -r line; do
    p=${line#* path }
    p=${p#<FS_TREE>/}
    [[ "$p" == "$rel"/* ]] || continue
    nested_subvols "$store" "$p"
    printf '%s\n' "$p"
  done
}

# Deletes the subvolume or folder $1/$2 with every subvolume inside it; a link at that name is
# removed itself, never followed.
delete_tree() {
  local store=$1 rel=$2 p
  if [ -L "$store/$rel" ]; then rm -f -- "$store/$rel"; return; fi
  [ -e "$store/$rel" ] || return 0
  while IFS= read -r p; do
    btrfs subvolume delete "$store/$p" >/dev/null </dev/null || return
  done < <(nested_subvols "$store" "$rel")
  if btrfs subvolume show "$store/$rel" >/dev/null 2>&1 </dev/null; then
    btrfs subvolume delete "$store/$rel" >/dev/null </dev/null
  else
    rm -rf --one-file-system -- "${store:?}/$rel"
  fi
}
