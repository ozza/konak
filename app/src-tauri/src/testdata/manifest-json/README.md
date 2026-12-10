The JSON of every definition and format-3 record as `serde_json::to_string` wrote it before the definition
fields moved behind `catalog::Definition` (the app interface). `catalog/<id>-<rev>.json` is a catalog
definition; `records/<id>.json` is the fixture of the same name in `records/format3`, read and written again.
These files are never regenerated; every later change must still write exactly these bytes.
