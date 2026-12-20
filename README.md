<div align="center">

# Konak

**Turn your Windows PC into a home server for your family, without touching a terminal.**

![Windows 11](https://img.shields.io/badge/Windows-11-0078D4?style=flat-square)
![Rust + Tauri](https://img.shields.io/badge/Rust-Tauri-B7410E?style=flat-square)
![Apps](https://img.shields.io/badge/apps-12-2563EB?style=flat-square)
[![GPL-3.0](https://img.shields.io/badge/license-GPL--3.0-3DA639?style=flat-square)](LICENSE)
![Status](https://img.shields.io/badge/status-early%20release-D9A03A?style=flat-square)
![Vibe coded](https://img.shields.io/badge/vibe-coded-8A63D2?style=flat-square)

**English** · [Türkçe](README.tr.md)

<img src="docs/hero.svg" alt="A Windows PC running Konak in the middle. A TV, a phone, a laptop and a tablet at home open its apps by name: movies.local, photos.local, cloud.local and recipes.local." width="760">

</div>

Your films, your phone's photos, your files, your passwords, your family's recipes and budget: Konak
runs the apps for them on the PC you already have, and every device at home opens them by name, like
`http://movies.local`. Your data stays in your house, and there is no subscription.

Self-hosting usually takes a weekend and a terminal: a Linux environment, containers, network names,
firewall rules, certificates, backups. Konak does all of it. You pick an app, click Install, and
finish its setup in the browser.

> [!WARNING]
> **Konak is an early release.** Features, file formats and the install layout can still change. Do not keep data in it that you have
> no other copy of.

> [!NOTE]
> **This project is vibe coded.** The code was written with an AI assistant. Look through it before you
> trust it with your data.

<div align="center">

<a href="docs/screenshots/app-detail-light.png"><picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/app-detail-dark.png">
  <img alt="An app's page in Konak: its address on the home network, an update waiting, status and resources" src="docs/screenshots/app-detail-light.png" width="900">
</picture></a>

</div>

## Install

You need:

- Windows 11 on an x64 PC (Intel or AMD; ARM PCs are not supported yet), with virtualization turned on
  in the firmware (most PCs have it on).
- Memory: 8 GB is enough for a few small apps; 16 GB for the photo and media apps together.
- Disk space: a few GB for Konak's own Linux environment, then each app's images (a few hundred MB to a
  few GB) and its data.
- An internet connection while Konak sets up and while it installs or updates an app.

1. Download `Konak_<version>_x64-setup.exe` from the [latest release](https://github.com/ozza/konak/releases/latest).
2. Run it. The installer is not code-signed yet, so Windows may show "Windows protected your PC". Choose
   **More info**, check that the app is Konak, then **Run anyway**. The release page lists the file's
   SHA-256, which shows that the download arrived whole.
3. Konak opens and sets up the rest. It asks for administrator rights once. If WSL is not on the PC yet,
   it may ask for one restart and continues by itself afterwards.

Konak looks for its own updates once a day and shows them on its Updates page, or installs them at night
if you turn that on. It installs only updates signed with its own release key. Your apps restart with
Konak during an update and are unavailable for a few minutes.

### What Konak connects to

Konak sends no usage data. It goes online only for these:

- Once a day, GitHub, to see whether a newer Konak exists (Settings can turn this off), and the download
  when you install one.
- During setup: Microsoft for WSL, the Debian image and its package mirrors, and GitHub for
  docker-compose.
- When you install, update or restore an app: Docker Hub and GitHub's container registry, for the app's
  images.

The apps themselves may go online on their own, for example to fetch film artwork.

### Backups and restore

Set a backup folder and a password in Settings › Backups. Each backup is one encrypted file with your apps'
settings and databases, Konak's own settings and its certificate, and the files you tick under "What to back
up" (your Photos and Media folders, the files of each app).

- **The password.** Konak keeps it on this PC, protected for your Windows account, so scheduled backups run
  on their own. Write it down somewhere else too: a backup cannot be opened without the password it was made
  with, and nobody can recover a lost one. After a password change, older backups still need the old one.
- **Replace.** Restoring an app that is already installed asks first. With **Replace … with the backup**
  ticked, the app and its current data are swapped for the backup, and the current data is deleted once the restore succeeds; this
  cannot be undone. Without it the restore does not start; untick that app to restore the others. If a restore fails part-way, the app goes back to how it
  was.
- **The certificate.** Konak's certificate comes back from a backup only on a PC with no apps installed yet,
  such as a new PC. Then phones and other devices that trusted the old PC keep working. On a PC that already
  has apps, Konak keeps its own certificate, and each device has to trust it once.

### Uninstall

Uninstall Konak in Windows Settings › Apps › Installed apps. On the uninstaller's first page, **Delete
the application data** decides what happens to Konak's data:

- Not ticked (the default): the apps and everything they keep inside Konak (settings, passwords,
  databases) stay on the disk, often several GB, and Konak picks up where it left off when you install
  it again. To delete them later, install Konak again and uninstall it with the box ticked.
- Ticked: Konak asks once more, then deletes them for good.

Either way these stay: your Photos and Media folders and the folders that hold your apps' files, your
backup files, and WSL itself. Phones and other PCs that installed Konak's certificate keep it until you
remove it in their certificate settings. A home network that setup switched to Private stays Private.
A silent uninstall (`/S`, as software managers run it) shows no Windows dialog or administrator prompt, so
it also leaves Konak's certificate trusted on this PC and its firewall rules in place; run the uninstaller
from Windows Settings to remove them too.

## Apps

Twelve apps a household can use every day:

| | App | What it is for |
|---|---|---|
| Films and music | [Jellyfin](https://jellyfin.org) | Watch your films, shows and music on any device. |
| Audiobooks | [Audiobookshelf](https://www.audiobookshelf.org) | Listen anywhere and pick up where you left off. |
| Photos | [Immich](https://immich.app) | Back up your phone's photos and videos and browse them in one place. |
| Files | [Nextcloud](https://nextcloud.com) | Your own cloud for files, calendars and contacts. |
| Documents | [Paperless-ngx](https://docs.paperless-ngx.com) | Scan your papers and find any bill or contract by its text. |
| Passwords | [Vaultwarden](https://github.com/dani-garcia/vaultwarden) | A password manager for the Bitwarden apps and browser extensions. |
| Notes | [Memos](https://usememos.com) | Quick notes, lists and links in a simple timeline. |
| Bookmarks | [Linkding](https://linkding.link) | Save the web pages you want to keep and find them again. |
| Recipes | [Mealie](https://mealie.io) | Recipes, the week's meal plan and shopping lists. |
| To-do lists | [Vikunja](https://vikunja.io) | Shared to-do lists, chores and boards. |
| Budget | [Actual Budget](https://actualbudget.org) | Plan the household budget and track every expense. |
| Monitoring | [Uptime Kuma](https://uptime.kuma.pet) | Tells you when one of your apps or websites stops. |

Every app went through install, backup, restore, update and Undo on a clean Windows PC before it joined.
The catalog keeps growing. Missing an app you use? [Suggest it](../../issues).

The Android apps of Vaultwarden and Actual Budget, which need a secure connection, are not tested yet.

## Features

- **One click to set up.** One administrator prompt installs WSL 2, Konak's own hidden Linux
  environment, the firewall rules and a local certificate authority. No Docker Desktop needed.
- **Names instead of ports.** Every app gets a `.local` name you can change. A phone that cannot open
  `.local` names reaches most apps by the PC's IP address instead.
- **Guided installs.** A short wizard says what the app does, the memory it needs and where its files
  live, and checks the PC before it starts.
- **Updates you can undo.** Konak takes a snapshot of the app before an update, goes back to it if
  something fails, and lets you undo the update for 7 days.
- **Encrypted backups.** Apps, their data and your Photos and Media folders go into one encrypted file,
  on a schedule. Restore everything or only some apps, on the same PC or a new one.
- **Home network only.** Apps are reachable at home and blocked on public networks. Windows never asks
  to "allow access".
- **HTTPS where it matters.** Apps that need a secure connection get certificates from Konak's own
  authority, which can only sign `.local` names. Browsers accept them once the device trusts that
  authority. Windows' own `curl.exe` also asks for a revocation list, which a home authority does not
  publish, so it refuses these sites unless it is run with `--ssl-no-revoke`.
- **Explains problems.** Built-in checks for the network, the firewall, port 80 and WSL, each with the
  fix in plain words.
- **Works with AI assistants.** A local MCP server lets an AI agent read status and logs, troubleshoot
  and take a backup. Every change it asks for waits for your click.
- **English and Turkish,** light and dark.

## Screenshots

Add an app: the catalog, each app's memory need and the install panel.

<a href="docs/screenshots/add-app-dark.png"><img alt="The app catalog with categories, each app's memory need and the install panel" src="docs/screenshots/add-app-dark.png" width="900"></a>

Backups: a daily schedule, what goes into them and the backups so far.

<a href="docs/screenshots/backup-dark.png"><img alt="Backup settings: a daily schedule, what to back up and the list of backups" src="docs/screenshots/backup-dark.png" width="900"></a>

## How it works

```
Konak (Tauri app + tray)
├── Caddy             reverse proxy on your LAN IP: <name>.local → the app
├── mDNS responder    announces konak.local and every app name
└── WSL 2 distro "konak"
    └── Podman + docker-compose
        └── one compose project per app, published on 127.0.0.1 only
```

Konak is a [Tauri](https://tauri.app) app with a Rust core and a Svelte interface. Caddy and the mDNS
responder run as Windows programs. Each app is a plain compose project with images pinned by digest,
and other devices reach it only through Caddy. An app in the catalog is one folder: its definition, its
compose file and its texts in both languages.

## Platforms

| Platform | Status |
|---|---|
| Windows 11 (x64) | Early release |
| Linux | Planned |
| macOS | Planned |

## Roadmap

- More apps in the catalog
- Remote access from outside the home through a guided Tailscale setup
- Your own domain (for example `home.arpa`) instead of `.local` names
- Linux and macOS versions

## Contributing

Issues, app suggestions and ideas are welcome. Please open an issue before starting on a larger change.
To add an app, follow the checklist in [`app/README.md`](app/README.md#adding-an-app): a pull request
touches that app's folder and one line of the lock file.

<details>
<summary><b>Build from source</b></summary>

You need Windows 11 x64, [Node.js](https://nodejs.org), [Rust](https://rustup.rs) and the Visual Studio
Build Tools with "Desktop development with C++".

```powershell
cd app
npm install
powershell -File scripts/prepare-bins.ps1   # fetches Caddy, builds the mDNS responder
npm run tauri build                          # per-user installer in src-tauri/target/release/bundle/nsis/
```

[`app/README.md`](app/README.md) covers development runs, where Konak keeps its files, the MCP server,
adding an app, uninstalling and making a release.

</details>

## License

Konak is free software under the [GNU General Public License](LICENSE), version 3 or later. The apps it
installs, and the tools it bundles such as Caddy, keep their own licenses.
