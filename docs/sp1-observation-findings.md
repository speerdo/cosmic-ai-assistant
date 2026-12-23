# SP-1 findings: observing an app on COSMIC

**Date:** 2026-12-23
**Status:** INCOMPLETE. The accessibility-on runs and the live window still are waiting on the laptop owner's permission, so there is no P1-3 recommendation yet.
**Machine:** Pop!_OS laptop, COSMIC on Wayland, one 2560x1600 display at 150%. `computer-use-linux` 0.5.0. Base `e010f70`.
**Probes:** `crates/cosmo-mcp/examples/sp1_observe.rs`, `crates/cosmo-reason/examples/sp1_vision.rs`. All documents used held made-up text.

## 1. With AT-SPI off (the current setting)

`org.a11y.Status IsEnabled` and `toolkit-accessibility` are both false, as in phase 0. `get_app_state` then refuses before it looks at the app ("GNOME accessibility is disabled; call setup_accessibility first"), so every app returns an empty tree: no Save, no role, no state, no bounds.

Ten `get_app_state` calls per app, by `window_id`, with no screenshot:

| App | Kind | Nodes | p50 | Max | Characters |
|---|---|---|---|---|---|
| COSMIC Text Editor | COSMIC | 0 | 100 ms | 102 ms | 1330 |
| COSMIC Files | COSMIC | 0 | 97 ms | 98 ms | 1316 |
| Evince | GTK | 0 | 97 ms | 99 ms | 1292 |
| Firefox | browser | 0 | 97 ms | 102 ms | 1315 |
| Chrome (flatpak) | browser | 0 | 97 ms | 98 ms | 1354 |
| VSCodium | Electron | 0 | 96 ms | 98 ms | 1319 |
| LibreOffice Writer | LibreOffice | 0 | 97 ms | 99 ms | 1330 |

The other read-only calls still work:

- `list_windows`: p50 27 ms, max 29 ms. It gives a title, app id and window id, but `bounds` and `pid` are null and `focused` is false for every window.
- `list_apps`: p50 24 ms, max 28 ms. **It includes the full command line of some running processes**, which can hold private arguments. Its output shouldn't go to a cloud model unfiltered.

## 2. Postconditions that don't need AT-SPI

- **File mtime** changed within 0.2 s of a LibreOffice save.
- **Window title** followed a web page's own title change from "edited" to "saved" in Firefox.
- **LibreOffice's title is no use:** it was the same before the edit, while modified, and after the save.

Not tested: the modified marker in COSMIC Text Editor and VSCodium, which needs real or injected typing.

## 3. Screenshots

- `screenshot` failed twice, each time after about 20 s, with "timed out waiting for XDG portal screenshot response". Its GNOME Shell and `gnome-screenshot` fallbacks don't exist on COSMIC.
- The portal's permission store then held a "no" for the app the probe ran under. Whether that was a click or a lapsed prompt isn't known. No further capture was tried.
- `screenshot` crops using the window's bounds by its own description, and `list_windows` has none on COSMIC, so cropping to one window probably can't work. Untested.
- The compositor advertises `ext_foreign_toplevel_image_capture_source_manager_v1` and `ext_image_copy_capture_manager_v1`, which are meant for capturing a single window. Untested.

### Product question for P1-3: the permission prompt

What xdg-desktop-portal 1.18.4 (the installed version) does, read from its `screenshot.c`, not tested:

- **A "yes" sticks.** It's stored per app id, and later non-interactive captures skip the prompt.
- **So does a "no".** Any answer from the prompt other than Allow is stored as "no", including the prompt being closed. From then on the portal refuses without asking again.
- **A prompt still open stores nothing.** `computer-use-linux` gives up after about 20 s, but the prompt can be answered later and that answer still counts. Whether COSMIC ever closes an unanswered prompt by itself isn't known.
- **An app the portal can't identify shares one entry with every other such app.** The prompt then says "Allow Applications to Take Screenshots?" and names nobody. Which id `cosmo.service` gets needs checking: if it has none, a "yes" for Cosmo is a "yes" for all of them.

So one accidental "no" would turn Cosmo's screenshots off for good, with a timeout or a generic error as the only sign. P1-3 should detect a stored "no", say so, and explain how to undo it.

Capturing a window straight from the compositor skips this prompt. If this spike ends up using it on a test window, that doesn't settle whether Cosmo should ship that way: it would mean reading windows without the consent step users expect.

## 4. One still to one vision model: synthetic check only

This used a **headless browser render** of a test page (1350x900, one large Save button, almost nothing else on it), not a capture of a real window. It shows that the probe works and gives a best case. It doesn't show how the model does on a busy toolbar.

`anthropic/claude-haiku-5.5` on OpenRouter, 10 runs: 10 of 10 box centres inside the button, p50 687 ms, max 1638 ms, 1700 input and 14 output tokens per run, $0.0018 for all ten.

## 5. Still to do

1. Repeat section 1 with AT-SPI on: tree, Save's role, name, state and bounds, and what the bounds are relative to.
2. Capture one real test window and repeat section 4 on it.
3. Recommend semantic only, semantic with a still as fallback, or still first.
