Install records captured from a real Konak install, not hand-written: the clean-PC VM (Windows 11,
installed from main 7652c67 on 2026-11-29, then updated to the app-records branch build on 2026-12-04,
which backfilled these records at its first start). jellyfin.json is `revision: null` because that install
predates the catalog's Jellyfin hostname change. Records hold secret names only, never values.
