# Changelog

All notable changes to Konak are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Every change goes under **Unreleased** until the release that ships it.

## [Unreleased]

## [0.1.4] - 2026-12-25

### Added
- **A running restore can be cancelled.** The restore window has a "Cancel restore" button. The app being
  restored goes back to how it was, apps and files that were already restored stay, and the apps after it are
  not touched. The summary names the folders whose files are not all back, and the restore can be started
  again for the rest. The Settings page can cancel it too.

### Fixed
- **A failed restore no longer says the app is back to how it was when it is not.** When Konak could not finish
  putting the earlier app back, the message still said it had; it now says so and what to do. An earlier app
  that is back but did not start again is named as well.
- **Quit says what it waits for at start.** While Konak finishes an interrupted backup, restore or update, a
  refused Quit no longer speaks of a running restore.

## [0.1.3] - 2026-12-21

### Fixed
- **An interrupted backup no longer blocks an uninstall.** When Konak ended in the middle of a backup or
  restore and Windows later gave its process number to another Konak process, the uninstall could wait
  for a backup that was not running and then refuse.
- **The window shows apps that are busy when it opens.** An app Konak was still working on when the window
  opened or reloaded (after a language change, or while Konak finished an interrupted backup, restore or
  update) now shows as busy until it is done, and its update section no longer warns that it is offline
  meanwhile.
- **The window opens even when Konak's settings do not answer.** It waits at most a few seconds for them,
  and the theme can be changed when the settings cannot be read. The Settings page also stops waiting after a
  few seconds and says so, instead of showing "Loading" for as long as they do not answer.
- **Backup and restore details are easier to follow.** The backup history shows the details of a failed
  run and writes out "Not checked" for a backup this PC has no record of; the restore summary says why a
  folder could not be restored; after opening a backup the keyboard focus moves to what it holds; and the
  restore warns when an app keeps files in the Photos or Media folder that the backup does not hold.
- **Smaller fixes in the window:** an empty size shows as 0 KB, every checkbox, option and password field
  shows where the keyboard is, the sidebar group with This PC and Updates is called "Konak", and two
  backup settings texts are clearer.
- **An update finished at start never puts the old settings back over the updated data.** When Konak
  ended at the very end of an app update and could not save the new install record at the next start,
  the app could be set up again from its old revision, or restarted on its old revision's folders; it now
  keeps running as updated, on the updated folders, until the record is saved. The next Stop, Start or other
  action on the app tries the save again, so it no longer waits for Konak to be restarted.
- **Undo keeps its full time after an interrupted update.** An update that Konak finished at its next
  start counted the Undo days from that start instead of from the update.
- **Stop waits for an unfinished update or restore.** Stopping an app whose update or restore Konak had
  not finished yet could take the app down in the middle of Konak putting it right; it is now refused
  with the same message as Start.
- **An app keeps its address when its install record cannot be read for a moment.** Its site no longer
  disappears, and the address names on the network no longer restart, each time the record cannot be
  read.
- **Backup and restore folder warnings cover every app.** The notes about Photos, Media and an app's own
  folders also name apps that Konak's catalog no longer has.
- **The restore note about an older backup says "revision"** and promises an update only for apps
  Konak still offers. An app installed by a newer Konak now says so on its update page, also when
  this Konak no longer offers the app.
- **A backup is never mistaken for one made on another PC** because of a decimal number in an install
  record.
- **Leftover temporary files are cleaned up.** Files a crash left while Konak saved an install record
  or its backup key are removed at the next start.
- **A restore never half-finishes an app.** When Konak could not note that an app's restore was about to be
  completed, it went on anyway, and a Konak closed right then could later undo that app to data already deleted.
  The app's restore now fails instead, and the app keeps the data it had. When the drive is too full for
  Konak to put its list of apps back as well, the next start puts it back, and no later app is restored meanwhile.
- **An undone restore puts back an app's pending setup steps.** When a restore of an app was undone, a
  set-up Konak still owed the app (after a rename or an update) was forgotten, and a step meant for the
  restored data could run on the old data instead.
- **Opening a backup file in the restore dialog stays quick.** Looking for the backup's certificate no longer
  reads through all of a large backup made by an earlier Konak; past a limit the dialog shows it without it.
- **A restore that Konak finished at its start says when the app's install record could not be saved.**
  The window shows a notice naming the app, instead of only a line in the log. Dismissing another restore
  notice shown before it no longer hides it, and a restore that failed while Konak was running no longer
  shows it as cut short by Konak closing.
- **A backup cut short is in the backup history.** When Konak was closed or the PC turned off during a
  backup, the run left no trace; it is now listed as a backup that did not finish.
- **A cancelled backup lists only the apps it got to.** Its row in the backup history named every app chosen,
  also those it never reached.
- **A restore that stops at its first checks says when it changed something.** If it first had to undo or
  complete an earlier restore that had not finished, it now says so instead of reading as if nothing changed.
- **Files with long non-English names are restored.** A file whose name has many accented or Turkish letters
  was refused although Windows accepts the name. A file name too close to Windows' limit of 255 characters
  for the restore to write it safely is reported as a name the restore refused, instead of a system error.
- **Restored photos and files keep their dates.** Files a restore writes into Photos, Media or an app's folder
  get the date they had when they were backed up, instead of the day of the restore. A file whose date the
  target cannot hold (a USB drive refuses dates before 1980) is still restored, with the day of the restore.
- **A restore says when a file may be incomplete.** A file that was being changed while the backup read it is
  still restored, but the restore now says its copy may be incomplete instead of passing it off as whole.
- **No leftover temporary files from a cut-short restore.** The hidden temporary files a restore leaves when
  Konak ends in the middle of it are removed by the next restore into the same folders.
- **A stopped app stays stopped after an interrupted backup.** An app that was not running when a backup reached
  it was started by Konak's next start if the backup had been cut short.
- **A backup says when an app did not come back.** After its snapshot, an app counts as running again only once
  it answers, as after an install; one that does not is reported instead of being taken as fine. An app that
  did not answer before the backup either is not waited for, and Cancel ends the wait.
- **An uninstall waits for a backup that starts at the last moment.** A backup, restore or app install that
  started while the uninstall was getting ready to stop Konak is now waited for instead of being cut off. If
  one keeps starting, the uninstall stops without changing anything, as it does while a long backup runs.
- **An AI agent is told when Konak's settings file is damaged.** The status, logs and name check tools
  reported a damaged file as "setup not done, no apps"; they now say the file cannot be read. The backup
  info tool says so too, instead of estimating a backup of no apps.
- **The setup tells a restart by Windows' boot counter.** A clock change while the setup waited for its
  restart could make it think the PC had restarted, or miss that it had.
- **Apps stay off after an uninstall that keeps the data.** Their containers no longer start again when
  Konak's Linux environment is started later; reinstalling Konak starts them as before.
- **An AI agent's restart of a stopped app is refused, as in the Konak window.** It used to ask you to
  approve a restart that then started the app; the agent is now told to start it instead.
- **A new app gets a port no other program uses on any address of the PC**, not only on 127.0.0.1, so it
  cannot clash with a program that listens on all addresses.
- **An AI agent that names an app by its address reaches that app.** When an app was renamed to another
  app's id, `<name>.local` led the agent's tools to the other app.
- **A backup folder on a network share can be written with forward slashes** (`//nas/backups`); it was
  refused as not a full path. The share must still be on the local network.
- **The network check gives up after 30 seconds** when Windows does not answer, instead of waiting
  forever; this also covers Konak's lookup of the program that holds port 80.

### Security
- **Image download errors are masked in the log.** What the image download printed during an update
  is checked for secrets before it is written to the log or shown.
- **Error details of a backup or restore never show an app's secrets.** The technical details of a failed
  backup, restore or app restore are masked with the app's own secret values, not only by common patterns.
- **A restore's backup password is kept as a secret in memory.** It is wiped once the restore is done and never
  shown in any technical output. The same holds for the password typed to open a backup and for a new or
  current password in the backup settings.
- **A restore accepts only Konak's own local certificate authority.** A certificate in a backup is now
  also refused when it is valid for longer than Konak's ten years or names another owner.

## [0.1.2] - 2026-12-20

### Fixed
- **The konak.local page is never an old copy.** Browsers ask for the page again each time, so a newly
  installed or removed app shows up without clearing the browser's cache.
- **The setup program has Konak's icon** instead of the installer tool's default one.
- **A Windows user name with a curly apostrophe works.** With a name such as `O’Brien`, Konak kept reporting its
  firewall rules as missing, so apps stayed unreachable from other devices even after "Repair network access",
  and the local certificate could not be checked or removed. Every path Konak hands to PowerShell is now quoted
  for the curly apostrophes too.
- **An AI agent that names an app by its id gets that app**, also when another app's address name is that
  same word.
- **An approval Konak refuses says why.** Approving an update with a breaking change left unticked now
  says the change must be ticked, instead of saying the approval came too late.
- **Deeply nested files are restored.** A backed-up file whose full path on Windows is longer than 260
  characters failed to restore; it now comes back like any other.
- **Files with reserved Windows names get a clear message.** A backed-up file named like a Windows device
  (for example `COM¹` or `CONIN$`, possible on other systems) is refused as such instead of failing
  with a confusing error.

### Security
- **AI agent replies stay redacted when an action starts Konak's Linux side.** When an approved start,
  install or backup started Konak's stopped Linux environment, its reply was masked with known secret
  patterns only; it is now checked against the apps' real secret values.
- **Restored shortcuts cannot reach out on their own.** Shortcuts, internet links, theme files and `desktop.ini` files
  restored into the Photos or Media folder get `.disabled` added to their names, so Windows Explorer does
  not act on them (one in a tampered backup could make the PC sign in to another computer). The restore
  summary says when this happened. An app's own files keep their names, because the app keeps track of
  them by name (only a `desktop.ini` among them is disabled), and a file already there unchanged is not
  written again beside it.
- **Backups stay on your own network.** Konak no longer opens a backup folder, or a backup file to restore,
  on a network share whose computer is not on the local network (or cannot be found), because opening a
  share sends your Windows sign-in to that computer. A NAS at home still works, also one your router gives
  a public IPv6 address. A backup folder saved earlier on such a share stops backups until another folder
  is chosen, and the backup list says so instead of opening it. Windows' own folder picker may still
  connect to a share you browse to in it.
- **A restore reads only the file it checked.** The backup file is held open for the whole restore, so no
  other program can change it or put another file in its place between the check and the restore. A file
  another program is still writing (a copy or a sync) gets its own message: wait, then try again.
- **AI agents cannot flood the window with requests they drop.** An agent that sends a request and hangs up
  before you answer now counts toward the 10-minute pause, like a declined request.
- **You see when AI agents cannot make changes.** If another program takes the connection name Konak's AI
  agent tools use, or the connection cannot be opened for another reason, the panel says so (agents can
  still read; for another reason, Konak's log says what went wrong) and Konak tries again every 30 seconds.
- **Konak runs only Windows' own tools.** PowerShell, WSL and the other Windows tools Konak starts are taken
  from the Windows folder by their full path, and the step that runs as administrator loads PowerShell's
  modules only from Windows' own folder, so a program dropped into Konak's install folder or your Documents
  cannot run in their place.
- **Other Windows accounts cannot block AI agents' changes.** The connection Konak's AI agent tools use gets
  a new unguessable name each time Konak opens it, kept where only your account can read it, so another
  account on the PC cannot take the name first. A program that slips in beside Konak's connection is
  skipped: the agent's request goes to Konak itself.
- **Restores and backups cannot be redirected by another account on the PC.** While a restore puts a file
  in place, and while a backup reads a folder, the folders on the way are held so they cannot be renamed
  or swapped for a link to somewhere else.
- **A restore uses only what it checked, even from a network share.** Each part of the backup file is
  compared with what the check read, as it is restored; a share that serves something else the second
  time stops the restore before that part is used.
- **Backups made elsewhere are marked.** When a backup was made on another PC or another Konak install,
  the restore dialog says that apps restored from it run with its data as whoever made it left them, and
  it suggests Konak's default folders instead of the folders that backup names.

## [0.1.1] - 2026-12-12

### Fixed
- **Update texts say what really happens.** The update dialog no longer promises that the app always runs as
  before: Konak tries to put the saved state back and says what to do if that fails too. A refused update no
  longer says "the app is as it was before" next to a notice that it is offline. The Undo deadline shows the
  time as well as the day. An app set up by a newer Konak gets its own reason why it cannot be updated. Turkish
  update texts use one word for a revision.
- **"A backup is already running" only when it is one.** A backup or restore that cannot start while a
  restore or an app update runs now names that run.
- **Restore messages show the way out.** When an earlier restore did not finish, the message names the app
  and says to remove it with its data, then restore again, instead of asking for a removal twice.
- **Restore works on a PC with no network.** It no longer stops because the PC has no LAN address; the
  apps' addresses by IP follow once the PC is on the network.
- **Windows waits for a restore.** While a restore runs and the Konak window is open, signing out or shutting
  down shows why Konak is holding it; the restore dialog says to keep Konak and Windows running.
- **Fewer false alarms in the diagnostics.** In WSL's standard (NAT) networking a busy port 80 is no longer
  blamed on another WSL distribution, and an older WSL that cannot name its networking mode no longer shows
  a warning. The fallback ports are reported as blocked only when WSL really reserves them and no other
  pair is left. Konak's own web server, restarted during a check, is no longer reported as a program
  holding port 80.
- **Certificate steps in the right order.** On iPhone and iPad the fingerprint is checked before Install,
  and the Windows step shows the fingerprint exactly as `certutil` prints it.
- **An app being installed shows in the side list** with "Installing…", and the app count includes it.
- **Closing the window can no longer crash Konak** after an internal error in an AI agent's request, and the
  "waiting for your approval" notification goes away once the request is answered or ends.
- **The backup list opens faster** after the first time, and a backup made with another password (such as
  the one before a change) is marked as such instead of looking like a normal backup.
- **Old backups are cleaned up in every case.** A backup made while Konak could not read its own install id
  is now deleted by the "number to keep" like the others. An app whose settings file cannot be read is still
  backed up, and the run says that a restore uses the default settings for it.
- **Language fixes.** Searching the app list finds a name whether it is typed with "I" or "İ", "ı" or "i". A
  PC on a work domain network shows "Domain network" instead of "Private network", and a PC with no network
  shows neither. The tray menu, notifications, Konak's own dialogs and the konak.local page follow Konak's
  Language setting instead of the Windows language, and change with it.

### Documentation
- The README has a section on backups: the password, replacing installed apps and when Konak's certificate
  comes back from a backup.

## [0.1.0] - 2026-12-12

The first public release.

### Added
- **Konak updates itself.** Konak looks for a newer version on GitHub shortly after start and once a day
  (a setting turns this off) and shows it on the Updates page, with its notes and an "Install now"
  button; Konak then restarts in the same folder, and the apps restart with it (a few minutes). A new
  setting installs Konak's updates on their own at night (03:00-05:00, while the PC is on), off by
  default. An update never starts while a backup, restore, app install or app update runs, is installed
  only when it is signed with Konak's release key for that version, and never goes back to an older
  version. Settings show Konak's version.
- **Installer and uninstaller.** The installer names its publisher, Konak contributors. On uninstall,
  "Delete the application data" is the one choice about Konak's data; Konak asks once more before it
  deletes anything. The README lists the system requirements, what Konak connects to, and what an
  uninstall keeps.
- **Konak's own icon** for the installer, the window, the taskbar and the tray, instead of the
  framework's default.
- **Licences.** The installer ships the licence notices of the third-party software in it; Settings
  links to them and to the source code.
- **Unsupported PCs are told at once.** Setup stops with a clear message on an ARM PC or on Windows 10,
  before it installs anything.
- **Twelve apps in the catalog.** The app catalog now holds twelve apps for a family: films and music, photo
  backup, files and calendars, passwords, documents, recipes, budget, audiobooks, notes, to-do lists,
  bookmarks and app monitoring. Each was tested on a clean PC through install, backup and restore, and
  through update and Undo where a newer version exists.
- **Install wizard.** Every install from the panel goes through a short, explanatory wizard built from
  the app's catalog entry: what the app does and the memory it needs, where its files live (any folder on
  any drive, checked before Install), which shared folders it uses (Photos, Media), its `.local` address,
  and whether its files go into backups. A summary page lists every choice before anything is installed.
- **Apps by IP address.** Apps that allow it can now be opened by the PC's IP address and port, from
  devices that cannot open `.local` names. The app page and AI agents show the address while it works.
- **First sign-in shown in the panel.** Apps whose first account is set up at install show its user and
  password on the app page (Show and Copy) until the app is made available on the network; the password
  is generated for each install, never a known default. Copy keeps it out of clipboard history and cloud
  sync and clears it after a minute. Apps that come with a default account say on the same page how to
  sign in and that its password must be changed first.
- **Files and backups on the app page.** Each app's page shows its folders (with "Show in File
  Explorer"), whether its files are backed up, and where each choice can be changed.
- **Backups for AI agents.** AI agents can show what a backup would hold and, after you approve it in the
  Konak window, take one, with the backup settings' choices or with changes for that backup only. The
  backup password is never given to them.
- **Snapshot-based updates.** Before an update, Konak takes an instant snapshot of the app's settings and
  databases instead of a full copy. A failed update returns to it, and Undo uses it for 7 days. A stopped
  app stays stopped after an Undo.
- **Shorter backup downtime.** A backup stops each app only for the moment its snapshot is taken, then
  reads the archive while the app runs again.
- **Real disk space on the This PC page**, for Konak's drive and for every drive that holds an app's
  folder, and a warning before Konak's drive runs low.
- **A warning for folders synced by cloud apps** (OneDrive, Dropbox, iCloud, Google Drive, Box) when one
  is chosen for an app's files.
- **Start afresh after a removal that kept the data.** An app removed with its data kept can now be
  installed as new: "Start afresh…" on the Add app page (and on the install wizard's kept-folder page)
  deletes the settings, databases, update copies, cache and backup choices Konak kept for it, after a confirmation that
  lists what goes and the Windows folders that stay untouched. This also frees an app whose kept folder
  is gone or no longer allowed.
- **Restore into a chosen folder.** When a restore brings back an app that is new to this PC, the
  restore dialog shows where its files go (the folder from the backup when it exists here, else the
  default) and lets you choose another, checked as the install wizard checks it. An installed app, or one
  whose data was kept at its removal, keeps its own folder.

### Changed
- **Storage model.** Every catalog app declares each folder it writes by role: settings and databases
  (kept in Konak's snapshot-capable store), rebuildable cache, the user's own files (a Windows folder per
  app), and shared folders (Photos, Media). Updates, Undo, backups, restores and removal follow these
  roles. Removing an app never deletes its Windows folders.
- Backups include app settings and databases always, and user files only when ticked (none by default).
- A restore needs about the app's size in free space, not twice that.
- A stopped app is withdrawn from the network (its `.local` name and its site) until it starts again.
- **Apps get their port when they are installed.** A catalog entry no longer fixes an app's port:
  Konak gives each new install the first free port of its block (17100-17199). Apps that are already
  installed keep their port, and backups made before this change restore as before.
- **One folder per catalog app.** An app's definition, its texts in both languages, its category
  and colour and its hooks now live in one folder, checked by the tests and by CI on every pull
  request (see *Adding an app* in `app/README.md`).
- **One interface for every app.** Konak reads each app only through one interface, so an app's special
  needs are written in its folder, never in Konak's code. `app.json` has a schema that editors use to
  explain each field and flag mistakes, and `app/README.md` documents the interface, the moments of an
  app's life its scripts can use, and a checklist for adding an app.
- MCP: `konak_status` lists the catalog's app ids; the tool texts no longer name apps.

### Fixed
- A scheduled backup that fails, or that Konak's closing cuts off, is tried again an hour later, up to
  three times, instead of waiting for the next scheduled day.
- When port 80 is taken and Konak's web server restarts, it keeps the same fallback ports, so app
  addresses and bookmarks stay the same.
- After the Linux environment restarts, Konak checks its app storage again at once instead of during
  the next app action, which could freeze the window; when the check fails, the panel shows the storage
  notice with Try again.
- A WSL service that stops answering no longer hangs the panel's checks or AI agents' tools: Konak waits
  ten seconds for it and then reports WSL as not responding.
- When Konak has to make a new root certificate because the old one's key is gone, the old one no longer
  stays trusted on this PC: it is removed at the next "Trust on this PC" or at uninstall.
- The uninstaller says when a cleanup step did not finish (for example a declined certificate or
  administrator prompt) and where the details are, instead of finishing silently.
- A restore cut off by Konak closing is rolled back at the next start as before, and the panel now says
  so, instead of leaving the user to think it finished.
- Folder names that differ only in upper and lower case (`Report.pdf`, `report.pdf`) are kept as two files
  in app folders, including folders that a restore creates.
- Apps installed right after first-run setup could not find their own folder until the Linux environment
  restarted.
- Apps whose network address changed after the Linux environment restarted could be unreachable.
- When Konak's Linux environment hangs (seen right after a Windows start), Konak no longer piles up
  waiting WSL processes: the panel's status reads give up after 30 seconds and end what they started,
  a poll is not repeated while the last one waits, apps show "Status unknown" instead of loading
  forever, and the diagnostics say the environment does not answer and how to restart it. The
  diagnostics, the log preview and the AI agent tools now also end then: none of them waits for good,
  and nothing they would show unredacted is returned. The advice first says to wait a minute and
  check again.
- Apps installed before the app port range moved keep their port: repairs, renames, updates,
  rollbacks and restores no longer refuse them.
- The background helpers that keep Konak's Linux environment and the `.local` names running are
  restarted with growing pauses when they keep stopping, instead of every 10 seconds.
- The message after an install or a Start afresh that was refused before it began no longer says that
  something was stopped, taken back or left half-deleted.
- Many smaller fixes from the audits of the storage work, around crash recovery, retention of backups,
  free-space checks and texts in both languages.

### Security
- After 3 AI agent requests are declined (or left unanswered) within 10 minutes, Konak declines further
  requests without a dialog for 10 minutes and says so once in its window.
- A chosen folder that leads into a WSL distribution, a drive root, or another app's or Konak's own folder
  is refused.
- A folder that holds Windows or app settings and secrets (the Windows and program folders, app data,
  every user folder itself, and key folders such as `.ssh`, also of other users), or a folder that holds
  one, is refused for an app's files. When Windows cannot say where these folders are, the chosen folder is refused.
- App folders are mounted without the right to run programs or setuid files from them, and Konak's Linux
  environment no longer mounts the Windows drives automatically.
- Backups and restores keep only files, folders and links that stay inside the app's folder.
- Error texts sent to AI agents carry no Windows paths.
- Folders Konak creates for an app's files, Photos, Media or a restore, and an empty folder you choose for
  an app's files, are private to your Windows account (and to Windows itself and administrators). Folders
  that hold files keep their permissions, and so do folders on a network drive or a disk without
  permissions (FAT, exFAT).
