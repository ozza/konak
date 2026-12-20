# Konak app

Konak's desktop app: Tauri 2 + SvelteKit (SPA) + Tailwind CSS.

What it does today:
- **Installs the platform from scratch:**
  - one UAC prompt (WSL when missing, firewall rules, an optional switch to the Private network profile);
  - a reboot when WSL needs one, after which it resumes on its own;
  - its own Debian WSL distro with systemd, Podman, pinned docker-compose and Konak's boot unit;
  - Caddy and the mDNS responder on the LAN IP, serving Konak's home page at `http://konak.local`.
- **Installs apps from the embedded catalog** (`src-tauri/catalog/<id>/`: `app.json` + upstream `compose.yml`, images pinned by digest; beside them, outside the definition, `meta.json` (category, tile colour, panel order) and `locales/en.json` + `tr.json` (the app's texts); earlier revisions of an app in `<id>/old/<rev>/`, every published definition hashed in `catalog/revisions.lock`). Each app gets a host port in 17100–17199, assigned at install and kept in its install record (never in `app.json`), bound to 127.0.0.1 in the distro and a `.local` name proxied by Caddy. Apps with `"https": true` are served with `tls internal` from Konak's own root CA, which is name-constrained to `.local`.
- **Serves apps by the LAN IP too** (`lan_access`): an HTTP app that allows it also answers at `http://<LAN IP>:<app port + 100>` (17200–17299), for devices that cannot open `.local` names.
- **Shows an app's first account** (`first_login`) when the app makes it from env values: the user and the generated password stay on the app page, with a Copy that clears the clipboard after 60 s, until the app is claimed.
- **Updates apps along their revisions,** after a confirmation that lists every step: a copy of the app first, a rollback from it when a step fails, and Undo for 7 days.
- **Backs up and restores** apps, their data, the Photos and Media folders and Konak's CA into one encrypted file per run, on a schedule with retention or on demand.
- **Then stays in the tray** and supervises the distro keepalive, Caddy and mDNS every 10 s, including when the LAN IP or the app list changes.

## Build
1. `npm install`
2. `powershell -File scripts/prepare-bins.ps1`
   - Downloads Caddy and checks its checksum.
   - Builds `mdns-responder` (Konak's own mDNS responder, in `app/mdns-responder/`).
   - Puts both into `src-tauri/resources/bin/`, which is git-ignored.
3. `npm run tauri build`. The result is a per-user NSIS installer at `src-tauri/target/release/bundle/nsis/`.
   Without the updater key (`TAURI_SIGNING_PRIVATE_KEY`) the installer is still made, but the command then ends
   with an error about the missing private key: expected for a local test build, which has no update signature.

## Release
Releases are built by hand on the owner's PC and published on GitHub Releases. Konak's updater
(`src/konak_update.rs`) reads `https://github.com/ozza/konak/releases/latest/download/latest.json` and installs
only an installer signed with the release key (`RELEASE_KEY_ID` in `src/konak_update.rs`, whose public half is
`plugins.updater.pubkey` in `tauri.conf.json`), whose signature names the version `latest.json` announces
(`requireSignedVersion`), and never an older version. The installer is downloaded only from the endpoint's
host. A test (`the_updater_config_is_the_release_config`) keeps these settings on every pull request; they are
compiled into every shipped Konak and cannot be changed for it afterwards. Losing that key, or its password,
means installed copies can never take an update.

1. On main, equal to origin/main, move **Unreleased** in `CHANGELOG.md` to `## [<version>] - <date>`; the
   version is the same in `tauri.conf.json`, `Cargo.toml` and `package.json`.
2. `powershell -File scripts/release.ps1 -KeyFile <the updater key>`: builds without the key, then asks the
   key's password and signs the installer in a separate step (connect the key's disk only for that step),
   verifies the signature against the release key and checks that it names this installer and version, and
   writes `latest.json` and `release-notes.md` (the CHANGELOG section and the installer's SHA-256) beside the
   installer. It publishes nothing; it prints the tag and `gh release create` commands.
3. Publish the installer and `latest.json` together in one release (not a draft or pre-release: the updater
   follows `releases/latest`). GitHub's immutable releases must be on for the repository (Settings ›
   General › Releases), so a published release's files and tag cannot be changed afterwards.

The key stays outside the repo and the dev PC's disk (a password manager or an offline disk).

During an update the updater stops Caddy, mDNS and the keepalive, starts the installer (`/P /UPDATE /R`) and
exits; the installer starts Konak again (with `--autostart` when Konak had been started at sign-in; a click
on "Install now" brings the window back through `show-after-update`). When the installer does not start,
Konak starts its services again and keeps running. When the installer starts but fails (a locked file, or
the user cancels it), Konak stays closed and the apps are offline until Konak is started again; the installer
shows its own error. `plugins.updater.windows.installMode` stays `passive`: with `quiet` (`/S`) both the
installer hook and the updater's `/R` would start Konak.

## Icon
`icon-src/konak.svg` is the source of every icon: `npx tauri icon icon-src/konak.svg -o <folder>`, then copy the
files `src-tauri/icons/` already has, and the 64 px one to `static/favicon.png`.

## Where things live (installed)
- `%LOCALAPPDATA%\Konak`:
  - state (`state.json`) and the settings (`settings.json`);
  - the backup password (`backup-password.dpapi`), DPAPI-protected for this Windows user; the backup schedule's
    state (`backup-schedule.json`), the backup history (`backup-history.json`) and this install's id, written into
    its backups so retention deletes only its own files (`install-id`);
  - logs (`logs/install.log`, `caddy.log`, `mdns.log`);
  - the generated `Caddyfile`, Caddy's storage (`caddy\`) and the `konak.local` page (`site\`);
  - the root CA (`ca\root.crt`, `ca\root.key`; the folder is readable by the current user only);
  - the supervisor heartbeat (`supervisor.json`);
  - each app's install record, the definition it was rendered from (`records\<id>.json`, the previous one as `.prev`);
  - the run markers `--stop` and an uninstall wait on (`op-running.json` for a backup, restore or update,
    `install-running.json` for an app install);
  - the record of a backup or restore that has not finished (`backup-inflight.json`, `restore-inflight.json`;
    the next start cleans up or rolls back) and the note that a restore was rolled back
    (`restore-rolled-back.json`, until the panel's notice is dismissed);
  - the install key that proves a backup was made here (`install-key.dpapi`), DPAPI-protected for this
    Windows user and never exported;
  - the record of an update or Undo that has not finished (`update-inflight.json`; the next start finishes it
    or rolls it back); the snapshots kept for Undo are in the distro's app store;
  - the distro disk (`wsl\`).
- App data lives in the distro under `/var/lib/konak/apps/<id>/` (generated secrets in `.env`, mode 600).
- Media goes in `%USERPROFILE%\Konak\Media`, photos in `%USERPROFILE%\Konak\Photos`.
- Distro name: `konak`.
- Autostart: `HKCU\...\Run\Konak` = `"<exe>" --autostart`.

## Running on a development machine
These environment variables keep a dev run away from a real install:

| Variable | Effect |
|---|---|
| `KONAK_HOME` | Data folder instead of `%LOCALAPPDATA%\Konak` |
| `KONAK_DISTRO` | Distro name instead of `konak` |
| `KONAK_MEDIA` | Media folder |
| `KONAK_PHOTOS` | Photos folder |
| `KONAK_DATA` | Content root (each app's content folder defaults to `<root>\<app name>`) instead of `%USERPROFILE%\Konak\Data` |
| `KONAK_SKIP_ELEVATION=1` | Skips the UAC step and autostart registration. WSL must already be installed, and no firewall rules are added, so other LAN devices cannot reach the app. |
| `KONAK_DEV_AUTO_INSTALL=1` | Starts the install at launch, without a click (debug builds only) |

Port 80 and 443 on the LAN IP must be free. Stop any other web server that holds them first.

### The panel in a browser
`npm run dev` and a plain browser show the panel with a mocked backend (`src/lib/dev/mock.ts`, left out of
production builds). URL flags give other states, listed at the top of that file: for example `?empty` (no apps),
`?setup` (the first-run flow), `?lang=tr`. `?showcase` is the household the README's screenshots show; take them
at 1280x800, in the light and the dark theme.
`?konakupd` offers a Konak update on the Updates page (`&konakfail` makes Install now fail).

### Script tests
The tests of the distro scripts run under Git for Windows' bash (`KONAK_TEST_BASH` names another one)
and skip when it is missing. Set `KONAK_REQUIRE_SCRIPT_TESTS=1` to make a missing bash fail them instead.

### Checking the local CA against Caddy
`cargo test write_root_and_caddyfile -- --ignored` with `KONAK_CA_CHECK_DIR` set writes a root and a
Caddyfile on 127.0.0.1:18080/18443 into that folder. Run `resources/bin/caddy.exe run --config <dir>/Caddyfile`,
then `openssl s_client -connect 127.0.0.1:18443 -servername test.local -CAfile <dir>/ca/root.crt -verify_hostname test.local`
must verify, and the same for `outside.example` must fail with "permitted subtree violation".

## MCP server
`konak.exe --mcp` runs a headless MCP server on stdin/stdout (official Rust SDK `rmcp`), so AI agents can inspect Konak instead of driving PowerShell or WSL themselves.
- **Local stdio only.** No network listener; the client starts the process.
- **Reads never change anything,** and none starts the Konak distro: when it is stopped, tools say "distro not running".
- **Every write waits for a person.** The write tools forward each request to the running Konak window, which
  asks the user to approve it. Nothing runs without that click. Without a running Konak they fail with
  "Konak is not running".
- **Redacted.** Every string in every reply passes through the same redactor as the UI.

Register it with an MCP client, for example Claude Code:
`claude mcp add konak -- "<install folder>\konak.exe" --mcp`. The per-user installer's default folder is `%LOCALAPPDATA%\Konak`.
The dev environment variables above (`KONAK_HOME`, `KONAK_DISTRO`) apply to it too.

| Tool | Returns |
|---|---|
| `konak_status` | Setup steps, distro state, installed apps with status, URL, IP address (when the app has one) and containers, supervisor heartbeat age (stale after 60 s) |
| `app_logs {app, lines?}` | Last log lines of an app, by id or name (default 200, at most 1000) |
| `network_check` | LAN IP, its adapter and network category, Konak's firewall rules for `caddy.exe` and `mdns-responder.exe`, the owner of port 80 on the LAN IP |
| `mdns_check {name}` | Name syntax, use by Konak, and whether another LAN device answers to `<name>.local` |
| `resources` | Free space on the Konak drive, distro disk size, host RAM, memory and disk inside the distro when running |
| `diagnose` | ok/warn/fail, evidence and a suggested fix for: shared-namespace `FORWARD` policy, stale netavark rules, distro keepalive, port 80 owner, LAN adapter choice |
| `pending_updates` | Per installed app: up to date, the update steps with their breaking and security flags (or why there is none), the last update, a skipped revision, and an estimate of downtime and disk space |
| `backup_info` | What a backup would hold with the backup settings' choices (apps, shared folders, app files, estimate) and whether one can run now; no paths, never the password |

Write tools, each confirmed in the Konak window: `install_app {app}`, `remove_app {app, delete_data?}`,
`start_app {app}`, `stop_app {app}`, `restart_app {app}`, `rename_app {app, name}`, `claim_app {app}`,
`update_app {app, to, accept_breaking?}` (every breaking step up to `to` must be listed), `backup_now`
(its dialog lists the apps, shared folders and app files the run holds, and whether that is the backup
settings' choice or one made for this backup only).
A call waits for the answer (5 minutes) and then for the operation (up to 15 minutes) and returns
`done`, `failed`, `denied`, `busy`, `invalid` or `running`. A finished `backup_now` returns its run's own
entry instead of `done`: `{result, size_bytes, left_out}`, where `result` is `finished` or
`finished_with_items_left_out` and `left_out` holds a reason code per item left out.

How the confirmation works (`src-tauri/src/pipe.rs`, `confirm.rs`, `src/lib/panel/McpConfirm.svelte`):
- `konak.exe --mcp` sends each request over a named pipe, `\\.\pipe\konak-<user hash>-<id>-<distro>`, to the
  running Konak. `<id>` is 128 random bits Konak picks each time it creates the pipe and writes to
  `mcp-pipe.id` in its data folder (readable by the user alone), so another account cannot predict the
  name. The pipe accepts only the current Windows user, local clients and medium integrity or higher.
  The client checks that the server is the same konak.exe file running as the same user, and opens the
  pipe again (up to 5 times) when it is not.
- Konak validates the request first: an unknown app, an invalid name, an app busy with another
  operation or a request that would change nothing is refused without a dialog.
- The dialog names the requesting program (as it reports itself, unverified), the action and its
  consequence. Deny has the focus, Approve arms after 1.5 s, and Escape, closing the window or no answer
  in 5 minutes deny. An identical request denied in the last 2 minutes is refused without a dialog, and
  after 3 denials within 10 minutes every request is refused for 10 minutes.
- An update's dialog also lists each step, the downtime and the disk space, and Approve stays off until
  the person ticks every breaking step. After the click Konak validates the request again and runs only
  the plan it showed.
- Every request and its outcome is written to `install.log`.
- Limit: the click guards this channel only. A program running as the same user can still act outside
  it, for example by running `wsl` commands itself or by automating clicks; that is inherent to a
  same-user design.

## Adding an app
An app is one folder, `src-tauri/catalog/<id>/`, plus the lock line below (and a new category's key, see
`meta.json`): `build.rs` embeds every folder it finds, and the panel, the installer and the MCP tools read the
catalog. Three cases also touch code outside the folder; the tests name the first and the third:
- A database image Konak has no entry for (its repository's last part is one of `catalog::DB_IMAGES`, such as a new `postgres`,
  `mariadb` or `mongo` repository): add it to `MIGRATION_LIMITS` in `src-tauri/src/restore.rs`, with how many
  majors it can step up by itself (0 for a database that refuses data of another major). A restore of an older
  backup is refused by that limit; without an entry it would bring old data under the new image.
- Secrets the app puts in URLs (share links, reset codes): a pattern in `src-tauri/src/redact.rs`, so logs and
  MCP replies mask them. The `secrets` list in `app.json` covers only `.env` values.
- `claim_at_install: true` (the app has no first-visitor admin to protect): the security test
  `only_apps_without_a_first_visitor_admin_skip_the_local_setup` in `src-tauri/src/catalog.rs` lists the apps
  allowed to skip the local-only setup; add the app there only with the reason it is safe.
- `app.json`: the definition (id, `default_name`, `revision` 1, `health_path`, `storage`, `min_ram_mb`,
  `images` and so on). It has no port (Konak assigns one from 17100-17199 at install) and no hook keys
  (`after_state_rewind`, `post_rename`, `migration_probe`; a hook key in it is refused). `format` is left out
  at 1.
- `compose.yml`: the upstream compose file, images pinned by digest.
- `meta.json`: `category`, `color` and `order` (panel order, ties by id); no other key. `color` is a lowercase
  `#rrggbb` (the test rejects uppercase), and white text on it needs a contrast of at least 4.5:1. `category`
  must be a key under `panel.category` in the central `src/locales/en.json` and `tr.json`; a category that does
  not exist yet needs one `panel.category.<name>` key in each of those two files, the only shared touch-point.
- `locales/en.json` and `locales/tr.json`: the app's texts, with the same keys in both. `name` and
  `description` are required; `wizard.folder.<VAR>` and `wizard.library.<name>` only for a content folder or
  library the definition has; `wizard.address` optional; `setup` optional (see "When an app needs something
  special"); `notes.<rev>` from revision 2 on, only for a revision the app has. Any other key is refused (the
  panel would never read it).
- `hooks/<name>.sh` (optional): only `after_state_rewind.sh`, `post_rename.sh` and `migration_probe.sh`. The
  file's bytes are the hook and are fed to bash, so by convention it has no shebang (it would only be a
  comment; the existing hooks are byte-identical to the JSON strings they replaced), and it is never empty. Any other file name in `hooks/` fails the build.

Then:
1. Add the app's line to `src-tauri/catalog/revisions.lock`, from
   `cargo test --lib print_lock_lines -- --ignored --nocapture` (run in `src-tauri`), keeping the file sorted.
   The hash is taken from the files on disk, and the repository stores them with LF line endings: save them
   with LF (a script that writes CRLF on Windows gives a line that fails in CI).
2. `cargo test` (in `src-tauri`) checks the folder, the texts, the hash against the lock and the hooks.
3. `npm run check` (in `app`) checks that `en.json` and `tr.json` match, centrally and in every app folder.
CI runs both on every pull request. A published definition never changes: see the next section.

### The app interface
The engine reads an app only through one trait, `AppDefinition` in `src-tauri/src/catalog.rs`: its name, port,
storage, env, compose file, update facts, its first account when Konak sets it up (`first_login`), and a
`hook(Moment)` for each point of its life where it may ship a script. The only implementation is the parsed definition folder, so an app stays data; Konak's logic names no app
(the few exceptions are listed under "Adding an app": the migration limits per database image, redaction
patterns for secrets in URLs, and the claim-at-install test). The trait's doc comments are the contract.

`src-tauri/catalog/app.schema.json` is the JSON Schema of an `app.json`, generated from the definition type
(`catalog::app_json_schema`; the field descriptions are its doc comments). It leaves out what `app.json` may not
carry (`port`, `compose`, the hook keys) and refuses unknown keys, as the parser does. A test fails when the file
is stale; regenerate it with `cargo test --lib print_app_schema -- --ignored --nocapture` (run in `src-tauri`)
and keep the printed JSON from the first `{` line to the last `}` line.

The repository's `.vscode/settings.json` maps every `catalog/*/app.json` (and `old/*/app.json`) to the schema, so
VS Code completes keys and flags mistakes while you write one. Another editor needs the same mapping: schema file
`app/src-tauri/catalog/app.schema.json`, files `app/src-tauri/catalog/*/app.json` and
`app/src-tauri/catalog/*/old/*/app.json`.

### Lifecycle
A hook is a bash script in the app's `hooks/` folder that Konak runs at one moment of the app's life. Each runs as
root in the app's directory with its `.env` exported, and must be safe to run again. These moments exist today:

| Moment | File | When | Gets | Time limit | A failure |
|---|---|---|---|---|---|
| `AfterRewind` | `after_state_rewind.sh` | The app's state went back in time but its files did not (Undo, a failed update, a restore). Only for an app with content or a writable library, and only while the app is up (a stopped app runs it at its next start). | The app's `.env`, exported. | `after_state_rewind_timeout_s` in `app.json` (default 1800 s) | In an Undo, update or restore: shown as a note. At a start: only logged, and it runs again at the next start. |
| `AfterRename` | `post_rename.sh` | After the containers were recreated by a rename, a re-render after a claim, a postponed re-render, a restore, or an update's rewind (even with the name unchanged). | The app's `.env` with the current name. | None of its own | Fails that operation (a rename is rendered back to the old name). |
| `MigrationCheck` | `migration_probe.sh` | On every render that starts the app (install, rename, claim, restore, update), after the health check and before `AfterRename`, to tell a data migration is done: exit 0 means done. Retried every 5 s. | The app's `.env`, exported. | Shares one deadline of `health_timeout_s` with the health wait | If it never passes, the render fails (an update is rolled back). |

Designed, not available yet: a moment is built with the first app that needs it, never ahead of that. What is
designed, and may still change when one is built:
- `AfterInstall`: once, after the first successful start of a new install; a failure rolls the install back.
- `AfterStart`: after every start and restart, once healthy; a failure is logged and the app stays up.
- `BeforeStop`: before a stop, a remove or an update step (a backup runs `BeforeBackup` instead); a failure is logged and the stop goes on.
- `BeforeBackup`: before the app's snapshot in a backup, for example to dump a database; a failure leaves the app out of that backup, with a reason.
- `AfterRestore`: after a restore brought the app back, before it is served; a failure fails and rolls back that app's restore.
- `AfterUpdate`: after the last step of a successful update; a failure rolls the update back.

### When an app needs something special
Konak's logic never names an app (see "Adding an app" for the few exceptions). An app's own need (where it keeps a cache, a setting it must be given, a step
after a restore) is written in its folder with the building blocks every app has:
- `app.json` `storage`: each folder the app writes, by role. `state` is in snapshots and backups, `cache` is
  never (rebuildable), `content` is the user's own Windows folder, `library` a shared one (Photos, Media), with
  access, owner and mode. Konak makes each folder and hands its path to the compose file as the entry's variable
  (`${NAME}` in `compose.yml`). `content` and `library` folders are mounted `noexec,nosuid,nodev`: a file
  there cannot be started as a program (a plugin binary, an executable script), so an app keeps those in `state`.
- `app.json` `env`, and `compose.yml` itself: settings the app reads from its environment or command line,
  extra mounts, the image's own options. Konak's `${KONAK_HOST}`, `${KONAK_URL}`, `${KONAK_PORT}` and friends are
  filled in at render. An `env` or `claimed_env` value may name only the variables Konak writes above it
  (`apps::ENV_PLACEHOLDERS`: `KONAK_HOST`, `KONAK_HOSTPORT`, `KONAK_URL`, `KONAK_PORT`, `KONAK_PROXY_NET`,
  `KONAK_LAN_URL`; anything else is refused): `.env` resolves a name only against the lines above it, and
  `KONAK_TZ`, the secrets and the storage paths come after `env`, so they would reach the app empty. Name
  those in `compose.yml` instead.
- `app.json` `lan_access`: the app can also be served by the PC's LAN IP, `http://<LAN IP>:<IP port>` (the IP port is the
  app port + 100, 17200-17299), for devices that cannot resolve `.local` names (once claimed, HTTP apps only; left out, it is false). An app that pins its
  own address (allowed hosts, trusted origins, a public URL) adds `${KONAK_LAN_URL}` to that setting in `env` or
  `claimed_env`: Konak fills in that address (empty while the PC has no LAN IP) and re-renders the claimed apps
  that use it when the LAN IP changes. It is read only there; `compose.yml` and the hooks may not name it, and
  a definition that uses it needs `lan_access: true` (which an HTTPS app may not set).
- `hooks/*.sh`: shell run in the distro at the moments Konak offers (after a state rewind, after a rename,
  and the migration check that runs on every start, after the health check); see "Lifecycle". Everything an app can tell Konak is one method of the
  `AppDefinition` trait (see "The app interface").
- `app.json` `first_login`: `{ "user": "admin", "password": "<VAR>" }` for an app whose first account comes
  from env values instead of a first-visitor admin page. `password` names an entry of `secrets` (generated at
  install, kept only in the app's `.env` in the distro). The app's `compose.yml` hands both to its own
  variables, the password by name (`<APP>_ADMIN_PASSWORD: ${<VAR>}` under `environment:`; an `env` entry
  cannot, see above), the user as written. While the app is not claimed, the app page shows the user and,
  on Show, the password, read from the `.env` at that moment; Copy puts it on the Windows clipboard from
  Konak itself, out of clipboard history and cloud sync, and clears it after a minute. It is never written
  to a Windows file or a log, and MCP never returns it. It needs `claim_at_install: false`, and `user` is 1-64 characters of
  A-Z a-z 0-9 . _ @ + -. After the claim the block is gone; the app owns its password.
- `locales/*.json` `setup`: a short plain text, in both languages, that the app page shows while the app is
  not claimed, where the first sign-in is finished (next to `first_login` when the app has both). For what
  only the app's own words can say, such as a fixed default account that cannot be set through env: which
  details to sign in with, and to change the password before "Done, make it available".
- The other `app.json` fields: memory, health path, HTTPS, claim at install, secrets to redact.

When no block fits, the answer is a new block every app can use (a new hook moment, storage role or field),
built as a Konak feature with its own design and review, never code that names one app.

### Checklist for a new app
Read the upstream compose file, the documentation and the image's Dockerfile, then answer each question; the
answer goes into the folder (or, when no block fits, into a proposal for a new block):
1. Which folders does it write? For each: settings and databases (`state`), rebuildable data such as caches,
   thumbnails or downloaded artwork (`cache`), the user's own files (`content`), a shared folder (`library`).
   Watch for rebuildable data kept inside a `state` folder (mount a `cache` entry over that sub-folder).
2. Which user does it run as (`runs_as`), and which owner and mode do its content and library folders need?
3. Which settings come from the environment (`env`), and which need Konak's values (`${KONAK_HOST}`,
   `${KONAK_URL}`, `${KONAK_PROXY_NET}` for trusted proxies)?
4. Its web port inside the container, its health path, its memory need, whether it needs HTTPS.
5. Can it be served by a second address, `http://<LAN IP>:<IP port>` (`lan_access`)? Which env lists its allowed
   hosts or origins (add `${KONAK_LAN_URL}` there)?
6. Does the first visitor become its admin? Then it stays reachable from this PC only until claimed
   (`claim_at_install: false`).
   Does its first account come only from env values (no admin page for the first visitor)? Generate the
   password as a `secrets` entry and name it in `first_login`; never a fixed default password.
   Does it ship a known default password that env cannot change? Write a `setup` text that gives those
   details and says to change the password before "Done, make it available".
7. Does it keep a database whose major version cannot be skipped? (`DB_IMAGES`, `MIGRATION_LIMITS`, a
   `migration_probe` hook from revision 2 on.)
8. Does it need a step after its state is rewound (a rescan) or after a rename (its own URL settings)?
9. Does it put secrets in URLs (share links, reset codes)? (A pattern in `redact.rs`.)
10. Images pinned by digest; no host network, no privileged container, no named volumes.
Then try it on the VM: install, watch which folders grow, and run a backup, a restore, an update, an Undo and a
rename. Rebuildable data that grows inside `state` is found here.

## Adding a catalog revision
A published definition never changes; a change to an app is a new revision.
1. Move the app's current `app.json`, `compose.yml` and `hooks/` folder to `src-tauri/catalog/<id>/old/<rev>/`.
   Old definitions stay, hooks included: an install on any of them still needs its update path, so while the
   app is in the catalog the lock never drops a line.
2. Write the new files: `revision` one higher; `from`, the lowest revision that can update to it directly;
   `breaking` when the person must agree (a major version or database change, a new volume, port or
   secret; the tests check it against the diff); `security` for a security fix; `images`, the version of
   every image (required above revision 1); a `migration_probe.sh` for a database image (in `hooks/`, the `MigrationCheck` moment);
   `health_timeout_s` when the first start migrates for long; `after_state_rewind_timeout_s` (default 1800 s)
   when the app's rescan of a large folder takes longer.
3. Add `notes.<rev>` (the release notes) to both of the app's own locale files
   (`src-tauri/catalog/<id>/locales/en.json` and `tr.json`).
4. Run `cargo test --lib print_lock_lines -- --ignored --nocapture` and add the new line to
   `src-tauri/catalog/revisions.lock`, keeping it sorted.
5. Run `cargo test`, then `powershell -File scripts/release-check.ps1` (network) to check every image
   digest and authored version against its registry.

An app that leaves the catalog drops its folder and, with it, its lock lines (the one exception to the rule
above), and its id is added to `catalog::DEPARTED` (`src/catalog.rs`). Its frozen fixtures and pins under
`src/testdata` stay: for an id in that list the tests only check that they still decode and validate, and skip
the comparison with a catalog definition. An id that is neither in the catalog nor in the list fails those tests. An install of it keeps running from its record,
and can be removed and backed up; it gets no updates, and a backup of it restores only on the Konak install
that made it (another install refuses it with `unknown_app`, as no definition can vouch for the record).

## Uninstall
Run the uninstaller from Windows Settings. Its first page has Tauri's "Delete the application data"
box (not ticked by default); when it is ticked, Konak asks once more, with a message that says what goes
and what stays (default No). Silent (`/S`) and passive runs never show the page, so they keep the data,
and a silent run also leaves the steps that need a Windows dialog or a UAC prompt (the root certificate in
the trust store, the firewall group) for a later uninstall from Settings. Updates (`/UPDATE`) skip the
cleanup. Then it runs `konak.exe --uninstall [--purge]`
(`src-tauri/src/uninstall.rs`, hooked in through `src-tauri/windows/hooks.nsh`):

While a backup, restore, app update or startup recovery runs, the uninstall (and an update's `--stop`) waits up
to 3 minutes, then refuses with exit code 3 and changes nothing. A script that needs that exit code
must run the uninstaller in place, `uninstall.exe /S _?=<install folder>`: a plain `uninstall.exe /S`
copies itself to a temp folder, runs from there and returns 0 at once (NSIS behaviour). After a
silent update that stopped Konak, the installer starts it again (`--autostart`, to the tray).

- `--uninstall` stops a running Konak and the caddy, mdns-responder and wsl keepalive it started.
  They are matched by exact executable path and command line, never by name. It then runs
  `wsl --terminate` on Konak's distro, removes `HKCU\...\Run\Konak` only if it points at this install,
  and removes the Konak root from the CurrentUser Root store if its thumbprint is there (Windows asks to
  confirm). It also removes the `Konak` firewall group with one UAC prompt, only if such rules exist.
- `--purge` also runs `wsl --unregister` on the distro and deletes the Konak home. The default home is
  also the install folder, so the installed files are left for the uninstaller. A path guard refuses
  any folder that holds the Media/Photos folders, the user profile, AppData or Temp, and any folder that
  is neither the default home nor a folder with Konak's `state.json`. The home is deleted only when
  WSL then certainly no longer lists the distro; if WSL cannot be asked, the home is kept and the log
  says so.
- The Media and Photos folders under the user profile are never deleted.
- Without `--purge` the data, the distro and the CA stay in `%LOCALAPPDATA%\Konak`. The uninstaller
  deletes only its own files there, so a reinstall picks up where it left off.
- Every action is logged to `%TEMP%\konak-uninstall-<unix time>.log`, and a summary is printed on stdout.

Firewall rules created by earlier builds (with `\\?\` program paths) may read as missing after an
upgrade; "Repair network access" in the panel recreates them with one UAC prompt.

Dev runs use the same overrides as above (`KONAK_HOME`, `KONAK_DISTRO`, `KONAK_MEDIA`, `KONAK_PHOTOS`, `KONAK_DATA`),
but only together with `KONAK_SKIP_ELEVATION=1`; otherwise `--uninstall` ignores them and works on
the default home and the `konak` distro.
With `KONAK_SKIP_ELEVATION=1`, the Run value, the certificate store and the firewall steps are
skipped and logged as skipped.
