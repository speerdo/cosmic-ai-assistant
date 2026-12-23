# packaging

How cosmo is packaged (phase 8, `docs/phase8-plan.md`). The packaging
argument: a few "static-ish" Rust binaries plus model files that each user
downloads, so the packages stay small and nobody redistributes a model.

| Path | What |
|---|---|
| `systemd/cosmo.service` | The daemon, as a **user** unit (`WantedBy=graphical-session.target`). |
| `desktop/…CosmoOverlay.desktop` | The overlay, started at login (`/etc/xdg/autostart`). |
| `desktop/…CosmoApplet.desktop` | The panel applet's entry (`X-CosmicApplet`). The user adds it in the panel settings. |
| `udev/70-cosmo-trigger.rules` | Tags keyboards `uaccess` so the active seat's user can read the trigger key (Fedora doesn't by default). Trade-off in `SECURITY.md`. |
| `build-deb` | Builds `cosmo` and `cosmo-applet` `.deb`s for Pop!_OS / Ubuntu into `out/`. The version rises with each commit and names it (`0.1.0+git<count>.<sha>-1`); `out/cosmo.deb` and `out/cosmo-applet.deb` link to the newest build. |
| `rpm/cosmo.spec` | The Fedora spec, for COPR (networking enabled for builds). |
| `check-deps` | Fails if a binary gains a shared-library dependency beyond the audited set. |
| `gen-licenses`, `about.toml` | Licence notices from the dependency graph (`cargo about`). GPL is refused for everything except `cosmo-applet`. |

`scripts/install-dev` installs these same files into `~/.local` for
development.

## Two packages, because of the GPL

`cosmo-applet` links two GPL-3.0-only crates from cosmic-panel, as every
COSMIC panel applet does, so that binary is GPL-3.0 as distributed. It
gets its own package, with its own licence field and a pointer to the
complete source. `cosmo` (daemon, CLI, overlay) links nothing copyleft
beyond MPL-2.0, which is file-level (`THIRD_PARTY.md`).

## What the binaries link (audited 2026-10-04)

| Binary | Shared libraries beyond glibc / libgcc |
|---|---|
| `cosmod` | `libpipewire-0.3`, `libstdc++` (ONNX Runtime and sherpa-onnx are static) |
| `cosmo` | none |
| `cosmo-overlay`, `cosmo-applet` | `libxkbcommon` (Wayland is the pure-Rust client) |

eSpeak NG (Kokoro's phonemes, GPL-3.0) is the system's
`libespeak-ng.so.1`, `dlopen`ed at run time. It's a package dependency,
never linked or shipped.

## Building

```sh
scripts/fetch-native                              # once: sherpa-onnx + ONNX Runtime, and their licence files
cargo install --locked cargo-about --features cli # once
packaging/build-deb                               # → packaging/out/*.deb
```

For COPR, point a project at `rpm/cosmo.spec` with networking on. The
build runs `fetch-native`, installs `cargo-about` into the build root,
and needs a Fedora `rust` at least as new as `rust-toolchain.toml`'s.
**The spec hasn't been built yet:** no Fedora machine or container was
available when it was written. A read-through on 2026-10-06 found and
fixed one bug that would have failed the build (a stray path in
`%install`); expect more until it has been through COPR once.

### Testing on Fedora (COSMIC spin)

Before inviting users, on a Fedora machine running COSMIC:

1. `sudo dnf install rpm-build rpmdevtools` then `rpmlint packaging/rpm/cosmo.spec`.
2. Build locally: `rpmbuild -ba packaging/rpm/cosmo.spec` (or `mock`), with
   the source tarball from `git archive --prefix=cosmic-ai-assistant-0.1.0/ -o ~/rpmbuild/SOURCES/cosmic-ai-assistant-0.1.0.tar.gz HEAD`
   (the spec expects the `v0.1.0` archive name; tag the release first for COPR).
   If `rust` is older than 1.94, use `rustup` or a newer Fedora.
3. `sudo dnf install ./cosmo-*.rpm ./cosmo-applet-*.rpm`, then
   `cosmo setup`, `cosmo doctor`.
4. Check, in this order, because each one needs the last: `systemctl --user
   status cosmo` (running), Right Ctrl hold (trigger attached: logind
   `uaccess` on Fedora), "pause the music", "open Firefox", a spoken
   confirm during a key hold, the lock behaviour (lock, then "take a
   screenshot" must refuse), and "type hello" into a text field.
5. `packaging/check-deps target/release` must still say "as audited"
   against Fedora's libraries.

## After install

Each user runs `cosmo models fetch` once (Kokoro, Silero VAD, two NeMo
speech models: about 1.6 GB, each file SHA-256 checked), then
`cosmo doctor`. The MCP agent is an npm package and isn't packaged:
`npm install -g @agent-sh/computer-use-linux@0.5.0`. The daemon finds it under
nvm or a user npm prefix even though the unit's PATH has neither.
