# Changelog

## [1.8.1] - 2026-12-29

### Fixes

- **keychain**: Every keychain call runs on one thread
- **deps**: Make the dependency audit pass again (#202)
- **drive**: A Mac's drive keeps syncing after a large batch of changes (theca/computer#200)
- No panic when output is cut off, no apt notice about i386 (theca/computer#189, theca/computer#192)
- **sync**: A change made here is no longer undone by a late message (theca/computer#194)

### Build and CI

- Release from prod, and let CI make the version tag

## [1.8.0] - 2026-12-22

### Features

- **sync**: A reboot or a passing error no longer stops a pair or a drive for good

### Fixes

- **ci**: The Microsoft Store job runs on Windows
- **test**: A progress row left by an earlier engine is awaited, not read after converge
- **sync**: A pair's marker is written once while the engine runs, not at each round

## [1.7.0] - 2026-12-20

### Features

- **progress**: The app says what is left to sync, and when a long sync is over (theca/computer#5)
- **a11y**: The app's window can be used with a keyboard alone and with a screen reader (theca/computer#164)

### Fixes

- **dev**: A worktree's scripts/dev.sh starts services of its own
- **drive**: Removing a drive keeps what a program saves into it meanwhile, and an engine no longer stops when a pair is removed under it (theca/computer#53, theca/computer#113)
- **errors**: A computer's error reports carry only the warnings logged since its yes (theca/computer#146)
- **deps**: Serde 1.0.229 was yanked, update it to 1.0.230
- **release**: Release.sh does not count its own file as untested
- **app**: The window is no longer empty on Linux with NVIDIA's driver
- **ui**: Vite 8.3.8 and semver 7.8.6, for two new advisories
- **test**: USING.md's environment variables include WebKit's DMA-BUF one
- **ci**: The Windows runner's Postgres is unpacked by Windows' own tar

### Documentation

- Release.sh no longer needs the CI image, since it runs no tests

## [1.6.2] - 2026-12-06

### Fixes

- **drive**: A Mac drive's folder keeps its name, `Theca`, instead of becoming `Theca-<hex>` (theca/computer#129)

## [1.6.1] - 2026-12-05

### Fixes

- A deleted folder reaches the trash as one entry, a Mac drive misses no change, and the flaky tests steady

## [1.6.0] - 2026-12-04

### Features

- **statistics**: The app counts its update checks and asks once before sending a daily summary
- **errors**: The computer asks, then sends its panics and errors as redacted error reports (theca/computer#142, #143, #144)

### Fixes

- **deps**: Cross-spawn 7.1.2 for GHSA-ghv9-86vm-4v8m
- **deps**: Minimatch past GHSA-hqmv-qgp3-jx75 in the app's page, which failed the dependency audit (theca/computer#147)
- **errors**: The crash test measures what the guard adds after the SDK's hook, not the whole crash (theca/computer#143)
- **drive**: On a Mac, a file opened while Theca was stopped opens again once Theca is back (theca/computer#129)
- **deps**: Pin-project-lite 0.2.19, 0.2.17 was yanked and failed cargo deny (theca/computer#148)

## [1.5.0] - 2026-11-27

### Features

- **computer**: A Mac drive browses fast, quits cleanly and starts without a prompt; the window has pages

### Documentation

- USING.md links Theca's Microsoft Store page

## [1.4.0] - 2026-11-24

### Features

- **drive**: One Theca entry for every drive, in a drives folder; start at login named Theca (**breaking**)

### Fixes

- **ci**: Winget's manifests start with their schema header
- **ci**: The Microsoft Store takes the installer from packages.theca.rs
- **deps**: Cookie 0.18.3, for RUSTSEC-2026-0594 (private cookie nonces repeating after a fork)
- **state**: Every write transaction takes the write lock when it begins

## [1.3.1] - 2026-11-22

### Fixes

- **ci**: The cask's macOS requirement in Homebrew 7's form, and winget's license link
- **windows**: The app opens no console window, and every release run keeps screenshots of the installed app
- **deps**: Url 2.5.9, for RUSTSEC-2026-0592 (a stack overflow in Url::origin on nested blob: URLs)

### Documentation

- The release from this workspace stops at the merge, and its pipelines run alone
- A release ends with its announcement on Discord

## [1.3.0] - 2026-11-19

### Features

- **update**: The app and headless update themselves (theca/computer#3)
- The macOS and Windows packages are signed by the developer
- The computer app's channels: our apt and dnf repositories, a Homebrew tap, winget and the Store
- **computer**: The app starts at login and the daemon runs as a service

### Fixes

- **ci**: The app's tests run after the others, never beside them
- **drive**: A failed or killed drive test can no longer hang its machine

### Documentation

- Cite the wiki instead of the docs repo's files

## [1.2.0] - 2026-11-11

### Features

- **drive**: Libraries as drives on Linux, Windows and macOS
- **logs**: Logs to files, a day each, with their context
- **libraries**: A first step to choose them, and what new ones do

### Fixes

- Core 1.6.2, a network error without its URL's query
- **drive**: A download never shows a drive's file under another name

## [1.1.0] - 2026-11-10

### Features

- Ignore files (.thecaignore): what they name is never uploaded

### Fixes

- **ci**: Run the checks on prod and version tags, before any release

### Documentation

- USING.md is theca.rs/computer: sprints keep it current

## [1.0.0] - 2026-11-07

The first stable release: from now on, what the app keeps only moves forward, and its commands keep working within 1.x.

### Breaking

- `theca add --auto-sync-mb` is gone: `theca account <account> --auto-sync-mb <n>` sets it, and `--folder` an account's default folder.
- The app's identifier is now `rs.theca.computer`.

### Features

- What the app keeps (its state file) is upgraded by every new version, 0.2.0's included: no more deleting it by hand. A copy of the previous one is kept beside it (`state.sqlite.v2`), without the app password.
- The app password moves into the system's keychain: the login keychain on macOS, the Credential Manager on Windows, the Secret Service on Linux. Where there is none (most headless servers), it stays in the state file and the login says so; `theca login --no-keyring` (`THECA_NO_KEYRING`) keeps it there. Until the app is signed, each new version asks once on macOS to read it: click Always Allow.
- `theca account` shows and changes an account's settings.
- Exit codes: 3 when `theca status` finds a folder not syncing, 4 when an account must log in again. Only 0 or not is promised; the codes are indications.
- [USING.md](https://github.com/theca-cloud/computer/blob/1.0.0/USING.md): installing it, the app password, headless use.

## [0.2.0] - 2026-11-07

### Breaking

- Needs a server on Theca's community edition 1.4.4 or later (`core` 1.4.0), and says so when logging in to an older one.
- The state an earlier version wrote is refused: delete the file it names, then log in and add your folders again (their files stay, and are adopted).

### Fixes

- A file is deleted or overwritten only if it is still the synced one, found by its file ID: on Linux, an unsynced `REPORT.txt` beside the synced `Report.txt` could be deleted.
- A download never overwrites a file saved while it lands.
- Names are compared exactly as the server does; two server names that are one file on macOS or Windows (`σ` and `ς`) are listed, never merged.
- A first sync into a folder keeps the server's spelling of names (the next round renamed them on the server).
- An external disk mounted again is followed when its files show it's the same disk, and a folder stopped while its disk was gone syncs again by itself once it's back.
- Ctrl-C, SIGTERM and Quit stop within seconds, leaving no partial download behind.
- A folder that stops syncing is notified by the app, logged, and makes `theca status` fail.
- A server restored from a backup is noticed even after new changes.
- Two state files never share a lock file.

## [0.1.0] - 2026-11-06

### Features

- The sync client: local folders kept identical to Theca libraries, both ways
- **release**: Packages for macOS, Windows and Linux, built and released on GitHub

### Fixes

- **gui**: A long folder path no longer widens the window
- **ci**: The linux workflow runs only on a linux/amd64 agent
- **tests**: A stopped device's engine has stopped; failed scenarios show the engines' logs
- **sync**: A new file given a deleted file's inode is no move
- **tests**: Each scenario's database is dropped when it ends
- **tests**: The engine's notices and entries are awaited, not read at once after converging
- The sync client never loses a user's files (sprint 11)

### Documentation

- **ci**: Our agents take only the workflows labelled for them
- **ci**: The Windows VM is started by hand, like the Mac agents
- **ci**: Starting and stopping the Mac and Windows agents, at the top
- **readme**: A Discord link, for questions, support and saying you run Theca

### Build and CI

- **release**: Releases before 1.0 are GitHub pre-releases, saying to keep a backup

