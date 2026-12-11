# Konak

**Turn your Windows PC into a home server, without touching a terminal.**

Konak (Turkish for *mansion*) runs self-hosted apps on the PC you already have: your films, your photo
backups, your files, your passwords, your family's recipes and budget. Every device at home reaches
them by name, like `http://movies.local`. Your data stays in your house, and no subscription is needed.

Konak does the parts that usually take a weekend and a terminal: the Linux environment, the containers,
the network names, the firewall, the certificates and the backups. You pick an app, click Install and
finish its setup in the browser.

> [!WARNING]
> **Konak is in active development.** It is not released yet. Features, file formats and the install
> layout can still change between versions, and there is no published installer. Do not keep data in it
> that you have no other copy of.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/app-detail-dark.png">
  <img alt="An app's page in Konak: its address on the home network, an update waiting, status and resources" src="docs/screenshots/app-detail-light.png">
</picture>

## Apps

The catalog starts with twelve apps a household can use every day:

| App | What it is for |
|---|---|
| [Jellyfin](https://jellyfin.org) | Watch your films, shows and music on any device. |
| [Audiobookshelf](https://www.audiobookshelf.org) | Listen to your audiobooks anywhere and pick up where you left off. |
| [Immich](https://immich.app) | Back up the photos and videos from your phone and browse them in one place. |
| [Nextcloud](https://nextcloud.com) | Your own cloud for files, calendars and contacts. |
| [Paperless-ngx](https://docs.paperless-ngx.com) | Scan your paper documents and find any bill or contract again by its text. |
| [Vaultwarden](https://github.com/dani-garcia/vaultwarden) | A password manager that works with the Bitwarden apps and browser extensions. |
| [Memos](https://usememos.com) | Quick notes, lists and links in a simple timeline. |
| [Linkding](https://linkding.link) | Save the web pages you want to keep, tag them and find them again. |
| [Mealie](https://mealie.io) | Your family's recipes, the week's meal plan and shopping lists. |
| [Vikunja](https://vikunja.io) | Shared to-do lists, chores and boards for the household. |
| [Actual Budget](https://actualbudget.org) | Plan your household budget and track every expense. |
| [Uptime Kuma](https://uptime.kuma.pet) | Checks that your apps and websites are up and tells you when one stops. |

Each app is tested on a clean Windows PC before it joins the catalog: install, backup, restore, update
and Undo. The catalog keeps growing, and an app is a single folder, so adding one is a small, reviewable
change. Missing an app you use? [Open an issue](../../issues) and suggest it.

The Android apps of Vaultwarden and Actual Budget, which need a secure connection, are not tested yet.

## What it does

- **One-click setup.** Konak asks for administrator permission once. It installs WSL 2 if it is
  missing, its own hidden Linux environment (Debian with Podman), the firewall rules and a local
  certificate authority. It does not need Docker Desktop, and it runs side by side with it and with
  your other WSL distributions.
- **Guided installs.** A short wizard explains what the app does, the memory it needs, where its files
  live and the name it gets. Konak checks memory and network first. You finish the app's own setup
  on this PC, and only then can other devices reach it. Where an app makes its first account itself,
  Konak shows you its user name and password until you make the app available.
- **Names instead of ports.** Every app gets a `.local` name announced over mDNS (`movies.local`,
  `photos.local`, ...), and you can rename it. `http://konak.local` is a home page that lists your apps.
  A phone that cannot open `.local` names can reach most apps by the PC's IP address instead.
- **Updates you can undo.** When a newer version of an app is in the catalog, Konak shows each step
  and asks before any step that needs your agreement. It keeps a copy of the app first, puts it back if
  a step fails, and lets you undo the update for 7 days.
- **Backup and restore.** Your apps, their data and, if you choose, your Photos and Media folders go into
  one encrypted file, on a schedule or on demand. Restore everything or only some apps, on the same PC
  or on a new one. A restore that fails part-way puts back what was there before.
- **HTTPS where it matters.** Apps that need a secure connection get certificates from Konak's own
  certificate authority, which can only issue certificates for `.local` names. Each device installs its
  root certificate once, with guides for iPhone, Android, Windows and macOS.
- **Home network only.** Apps are reachable on private networks and blocked on public ones. Konak adds
  its own firewall rules, so Windows never asks to "allow access". It offers to switch a home network
  that Windows marks as Public to Private, and warns while the network is Public.
- **Built-in diagnostics.** Konak checks its environment, the network, port 80, the firewall and WSL's
  networking mode (NAT or mirrored), and explains each problem in plain language, with the fix.
- **An MCP server for AI agents.** AI assistants can check status, read logs, troubleshoot and take a
  backup through Konak, instead of driving PowerShell or WSL directly. Every change an agent asks for
  waits for your click in the Konak window. The server is local only, and it hides passwords and keys
  in everything it returns.
- **English and Turkish.** The interface follows your Windows display language, in a light or dark theme.

<table>
  <tr>
    <th>Add an app</th>
    <th>Backups</th>
  </tr>
  <tr>
    <td>
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/add-app-dark.png">
        <img alt="The app catalog, with categories, each app's memory need and the install panel" src="docs/screenshots/add-app-light.png">
      </picture>
    </td>
    <td>
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/backup-dark.png">
        <img alt="Backup settings: a daily schedule, what to back up and the list of backups" src="docs/screenshots/backup-light.png">
      </picture>
    </td>
  </tr>
</table>

## Platforms

| Platform | Status |
|---|---|
| Windows 11 (x64) | In development |
| Linux | Planned |
| macOS | Planned |

The Windows version runs Linux containers in its own WSL 2 distribution. Linux and macOS versions are
planned and will use the same app catalog and interface.

## How it works

```
Konak (Tauri app + tray)
├── Caddy             reverse proxy on your LAN IP: <name>.local → the app
├── mDNS responder    announces konak.local and every app name
└── WSL 2 distro "konak"
    └── Podman + docker-compose
        └── one compose project per app, published on 127.0.0.1 only
```

Konak itself is a [Tauri](https://tauri.app) app: a Rust core with a Svelte and Tailwind CSS interface.
Caddy and the mDNS responder run as native Windows processes. Apps are plain compose projects with
images pinned by digest, reachable from other devices only through Caddy.

Each app in the catalog is one folder: its definition, its compose file, its texts in both languages
and, when it needs them, scripts for moments of its life such as an update. Konak reads every app
through one interface and never names an app in its own code.

## Building from source

There is no installer to download yet. To build one on Windows 11 x64, you need Node.js and Rust:

```powershell
cd app
npm install
powershell -File scripts/prepare-bins.ps1   # fetches Caddy, builds the mDNS responder
npm run tauri build                          # per-user NSIS installer in src-tauri/target/release/bundle/nsis/
```

[`app/README.md`](app/README.md) covers development runs, where Konak keeps its files, the MCP server,
adding an app to the catalog (the app interface, its lifecycle, a checklist and the schema for
`app.json`) and uninstalling.

## Roadmap

- A first release, with an installer and updates of Konak itself
- More apps in the catalog
- Remote access from outside the home through a guided Tailscale setup
- Your own domain (for example `home.arpa`) as an alternative to `.local` names
- Linux and macOS versions

## Contributing

Konak is developed in the open, and the code changes quickly. Issues, app suggestions and ideas are
welcome. Please open an issue before starting on a larger change. To add an app, follow the checklist
in [`app/README.md`](app/README.md#adding-an-app); a pull request touches that app's folder and one
line of the lock file.

## License

Konak is free software, licensed under the [GNU General Public License](LICENSE), version 3 or
(at your option) any later version. The apps it installs, and the tools it bundles such as Caddy,
keep their own licenses.
