# Brick

[![Release](https://img.shields.io/github/v/release/IsogiE/Brick-Releases?label=release)](https://github.com/IsogiE/Brick-Releases/releases/latest)
[![Build](https://github.com/IsogiE/Brick/actions/workflows/release.yml/badge.svg?branch=main)](https://github.com/IsogiE/Brick/actions/workflows/release.yml)
![Platforms](https://img.shields.io/badge/platforms-Windows%20%7C%20Linux-blue)
[![License](https://img.shields.io/github/license/IsogiE/Brick)](LICENSE)
[![Issues](https://img.shields.io/github/issues/IsogiE/Brick)](https://github.com/IsogiE/Brick/issues)

A small desktop updater for [Advance Raid Tools](https://github.com/IsogiE/AdvanceRaidTools) & VoD reviewer, written in Rust with egui.

Brick is developed and maintained by Lucas Thoolen (GitHub: IsogiE).

## Download

Get the latest build from [Releases](https://github.com/IsogiE/Brick-Releases/releases/latest).

| Platform | Package |
| --- | --- |
| Windows | `.exe` installer; installs for the current user |
| Linux | AppImage, Debian `.deb`, or Arch package archive with `PKGBUILD` |

Packaged Linux builds require Ubuntu 24.04 or a compatible distribution with glibc 2.39 or newer. The AppImage bundles its GTK, WebKit and media runtime.

Run Brick, sign in with Discord, and select your World of Warcraft folder. You can add more than one installation. Retail, Classic, PTR, and beta clients are supported.

Discord credentials are protected with Windows DPAPI or the Linux desktop keyring (Secret Service, such as GNOME Keyring or KWallet). Linux needs an unlocked keyring to save or restore a login.

Brick also keeps a few optional addons up to date: the third-party troubleshooting addons BugGrabber, BugSack and AddOn Profiler and the media packs WeakAuras SharedMedia and Advance Raid Tools Media are on by default, and AdvanceWigs, the guild's own BigWigs build, is available as an opt-in. Home lists every managed addon with its version and status; each optional one has its own toggle. Brick never rehosts them. The `extra-addons` job in the Addon feed workflow signs a manifest that pins each author's own download by URL, size and SHA-256 (the author's GitHub release zip, or for BugGrabber the files of the newest tag in its public CurseForge repository), and Brick downloads from those sources. A copy installed by another addon manager at the same version is left alone. WeakAuras SharedMedia's TOC carries no version, so Brick knows its release only from its own install record: a copy from another manager is replaced once with the same release, then left alone until a new one comes out. AdvanceWigs is private to the guild and is not in that manifest: the Brick API serves the build officers published in BigWigs Forge to signed-in members, and Brick installs it after checking the SHA-256 the API announced.

Closing or minimizing the window keeps Brick in the tray. **Open at login** controls startup; **Start minimized** keeps that login launch in the tray. Brick's own updates appear in the app when a new release is available.

## Build from source

Use the current stable Rust toolchain. On Windows, install the MSVC C++ build tools and Windows SDK. On Ubuntu/Debian, install the native dependencies first:

```sh
sudo apt install build-essential pkg-config libssl-dev libdbus-1-dev \
  libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev \
  libxkbcommon-dev libxkbcommon-x11-dev librsvg2-dev
```

```sh
git clone https://github.com/IsogiE/Brick.git
cd Brick
cargo run --locked
```

The desktop app builds without production credentials. Discord sign-in and signed update feeds need service configuration for a working deployment.

Build an optimized executable with `cargo build --release --locked`. To package it, install Cargo Packager:

```sh
cargo install cargo-packager --locked
```

Then run `cargo packager --release --formats nsis` on Windows, or `NO_STRIP=1 cargo packager --release --formats appimage` on Linux. Linux AppImage packaging also needs `patchelf`. Packages are written to `dist/packages/`.

Linux CI and releases use the prebuilt WebKit runtime pinned in `packaging/linux/runtime.lock.json`. They verify its immutable release metadata, SHA-256 and archive contents before installation. CI exercises JavaScript and H.264 playback with that runtime before compiling Brick. The separate `packaging/linux/build-runtime-artifact.sh` recipe builds a replacement runtime on Ubuntu 24.04; ordinary Brick releases do not compile WebKit.

New WebKitGTK maintenance releases can be applied without a person. This is on while the repository has an Actions secret named `WEBKITGTK_UPDATE_TOKEN`. Without it, the daily monitor fails on a new release and a person does the three steps: `version` and `sha256` in `packaging/linux/build-runtime-artifact.sh`, the Linux runtime workflow with Publish on, then `packaging/linux/runtime.lock.json` and the tag in `scripts/check-release-runtime.mjs`.

When it is on and the daily monitor finds a newer release of the pinned stable series (2.54.7 after 2.54.6), the WebKitGTK update workflow verifies the release's OpenPGP signature against `security/webkitgtk-release-keys.asc`, opens a pull request that points the build recipe at it, merges that once the Linux and Windows checks pass, runs the Linux runtime workflow to build and publish the runtime, and then opens and merges a second pull request that pins the published runtime. It never publishes a Brick version: its merges do not run Release, so a version bump that was waiting for the update needs Release run by hand. A new feature series (2.56.0) is not applied automatically; the monitor reports it and a person changes the recipe. If a step fails, the workflow stops and comments on the monitor's tracking issue, and the next daily run tries that step again with a new pull request.

The secret is a fine-grained personal access token. GitHub holds the checks of a pull request that a workflow's own token opened until a person approves them, and runs them at once for a pull request opened with a personal access token, so the workflow opens its two pull requests with this token and does everything else with its own. To create it, open [a new fine-grained token](https://github.com/settings/personal-access-tokens/new?name=Brick%20WebKitGTK%20updates&description=Opens%20the%20automatic%20WebKitGTK%20update%20pull%20requests.%20Stored%20as%20the%20WEBKITGTK_UPDATE_TOKEN%20secret.&expires_in=none&pull_requests=write), choose "Only select repositories" and this repository under Repository access, leave "Pull requests: Read and write" as the only permission you add, and generate the token. Then save it under Settings, Secrets and variables, Actions as a repository secret named `WEBKITGTK_UPDATE_TOKEN`. With that permission alone the token can open and edit pull requests in this repository; pushing code and merging need the Contents permission, which it does not have. GitHub removes a token that has not been used for a year. To turn automatic updates off, delete the secret.

Releases are automatic. Merge a version bump (`npm run version:release` with `BRICK_APP_VERSION` set) to main; once CI, Security and CodeQL pass on that commit, the Release workflow builds on GitHub-hosted runners, signs the Windows binaries through Certum SimplySign, verifies the attested candidates and publishes them to Brick-Releases with the signed update feed. It needs the `release` environment secrets `BRICK_CERTUM_USERNAME`, `BRICK_CERTUM_OTP_URI` and `BRICK_APP_UPDATE_KEY_B64` (base64 PKCS#8 Ed25519 update key), plus the `BRICK_RELEASE_TOKEN` repository secret for Brick-Releases. Running Release by hand retries the current main commit.

## Working on the code

| Path | Contents |
| --- | --- |
| `src/ui.rs`, `src/tray.rs` | Native UI and tray behavior |
| `src/addon.rs` | WoW detection, settings, and addon installation |
| `src/addon/extras.rs` | Optional addons (BugGrabber, BugSack, AddOn Profiler, AdvanceWigs, WeakAuras SharedMedia, Advance Raid Tools Media) |
| `src/app_update.rs`, `src/download.rs` | App updates and bounded downloads |
| `src/discord_auth.rs`, `src/presence.rs` | Discord login and roster client |
| `src/guild_ui.rs` | Guild tab and character pages, from the server's Battle.net character sync |
| `src/attendance_ui.rs` | Attendance tab: your out and late dates, and who is missing each raid night |
| `src/avatars.rs` | Discord profile pictures for member rows, kept in the encrypted cache, with coloured initials as the fallback |
| `src/planner_ui.rs` | Raids tab: each reset's raids, who brings which character, and officer planning |
| `src/art_ui.rs` | Send to ART: a planned raid's groups boss by boss, copied as an ART Raid Groups import |
| `scripts/`, `packaging/` | Build tooling, installer template, and build checks |

Run the checks before opening a pull request:

```sh
cargo fmt --check
cargo check --locked
cargo test --locked
node --test scripts/publish-*.test.mjs tests/*.test.mjs packaging/linux/bwrap-wrapper.test.mjs
```

Node.js 22.23.2 or newer is used for build scripts. The desktop app itself only needs Rust and its native dependencies. CI checks Windows and Linux.

Bug reports should include the Brick version, operating system, and steps to reproduce. For tray or startup issues, mention whether Brick was opened manually or started at login.

## License

[MIT](https://github.com/IsogiE/Brick/blob/main/LICENSE)
