# SP-1 findings: observing an app on COSMIC

**Date:** 2026-12-23
**Machine:** Pop!_OS laptop, COSMIC on Wayland, one 2560x1600 display at 150%. `computer-use-linux` 0.5.0. Base `e010f70`.
**Probes:** `sp1_observe` (cosmo-mcp), `sp1_capture` (cosmo-focus), `sp1_vision` (cosmo-reason), all in each crate's `examples/`. Every document held made-up text, and every capture was deleted.

## Recommendation for P1-3

**Semantic first, with one window-only still as the fallback.** Three conditions:

1. **Don't click a box from the accessibility tree.** Use the tree to find a control by role, name and state, and act through the toolkit's own action. When a click has to land on a pixel, take the position from a still of that window.
2. **Expect the fallback to be the normal path for COSMIC's own apps.** Text Editor, Files, Terminal and Store have no accessibility support in these builds, so a still is the only way to see their controls.
3. **Prove success from state, not from the call returning.** Use file mtime first, then a status or title change. No single signal worked in every app.

Before it can ship, P1-3 needs a decision on consent (section 5) and on who turns accessibility on (section 1).

## 1. Accessibility is off by default

With AT-SPI off, `get_app_state` returns an empty tree for every app (p50 96 to 100 ms). It was turned on for this test with `toolkit-accessibility`, then set back.

`list_windows` (p50 27 ms) works either way, but on COSMIC its `bounds` and `pid` are null and `focused` is false for every window.

`list_apps` returned full process command lines. That's fixed separately in CAA-6.

## 2. With accessibility on

Ten `get_app_state` calls per app, `include_screenshot: false`, default limits:

| App | Nodes | Save found? | p50 | Max | Characters |
|---|---|---|---|---|---|
| COSMIC Text Editor | 0 | no tree | 120 ms | 124 ms | 1,059 |
| COSMIC Files | 0 | no tree | 117 ms | 122 ms | 1,040 |
| Evince (GTK) | 68 | "Save As…" button, enabled, in a closed menu so no bounds | 166 ms | 172 ms | 28,235 |
| Firefox | 161 | page's Save button: enabled, with bounds | 194 ms | 233 ms | 72,815 |
| Chrome (flatpak), default | 2 | no | not timed | | about 2,300 |
| Chrome, `--force-renderer-accessibility` | 232 | page's Save button: enabled, with bounds | 297 ms | 330 ms | 113,238 |
| VSCodium (Electron), default | 2 | no | not timed | | about 2,300 |
| VSCodium, `--force-renderer-accessibility` | 222 | no; its File menu is there | 239 ms | 250 ms | 119,023 |
| LibreOffice Writer | 806 | toolbar Save button: enabled, with bounds | 666 ms | 711 ms | 389,509 |

- **COSMIC apps:** the `cosmic-edit`, `cosmic-files`, `cosmic-term` and `cosmic-store` 1.12.0 binaries contain no reference to AccessKit or AT-SPI. `cosmic-settings` does, but it wasn't tested.
- **Size:** LibreOffice's tree is about 390,000 characters, and it stopped at the default 1,000-node limit. A tree has to be cut down to the matching controls before a model sees it.
- **First read is slower:** LibreOffice took 2.5 to 4.0 s the first time.
- **One stuck app blocks the rest.** While a Chrome instance was being killed, `get_app_state` for two other apps hit the agent's 10 s deadline and returned nothing.

## 3. Bounds: every app reports them differently

None of them are relative to the screen. The first three were checked by position against a still of the same window, and VSCodium by window size only:

| App | Reported Save box (x, y, w, h) | Where it's drawn in the window | To convert |
|---|---|---|---|
| Firefox | 60, 294, 44, 23 | 40, 275 | subtract the 20 px shadow |
| Chrome page content | 75, 429, 70, 33 | 40, 276 | divide by the 1.5 scale, then subtract a 10 px shadow |
| LibreOffice | 92, 2, 44, 35 | about 92, 30 | add the 28 px menu bar |
| VSCodium | no Save visible | | shadow of 10 px; File menu box looks like physical pixels |

**LibreOffice shows the danger.** The centre of its reported Save box is on the View menu, so a click there would open View and look like it worked. Chrome mixes units in one tree: its window frame is in logical pixels and its page content in physical ones.

For P1-4's ring, the window's place on the screen is also needed. `zcosmic_toplevel_info_v1` has a `geometry` event with it, which `cosmo-focus` doesn't use yet. Untested.

## 4. Did the save work?

| Signal | Result |
|---|---|
| File mtime | changed within 0.2 s of a LibreOffice save |
| Window title | a web page's title change showed up in Firefox; LibreOffice's title was the same before, during and after |
| Status text in the tree | Firefox went from "Not saved" to "Saved" |
| Save button's state | no use in LibreOffice: enabled before, during and after |

Not tested: the unsaved-changes marker in COSMIC Text Editor and VSCodium. It needs typing, so it moved to SP-2.

## 5. Stills

- **`screenshot` never returned an image.** It failed twice after about 20 s, waiting on the portal's prompt. Its GNOME fallbacks don't exist on COSMIC. It also crops by window bounds, which are null on COSMIC, so window-only capture through it probably can't work.
- **The compositor can capture one window by itself.** `ext_image_copy_capture` with a foreign-toplevel source took 4 to 14 ms. It didn't raise the window, included nothing else on the desktop, and left out the shadow. The image is in logical pixels, so a position in it is a position in the window.

### Product question for P1-3: the permission prompt

What xdg-desktop-portal 1.18.4 (the installed version) does, read from its `screenshot.c`, not tested:

- **A "yes" sticks.** It's stored per app id, and later non-interactive captures skip the prompt.
- **So does a "no".** Any answer from the prompt other than Allow is stored as "no", including the prompt being closed. From then on the portal refuses without asking again.
- **A prompt still open stores nothing.** `computer-use-linux` gives up after about 20 s, but the prompt can be answered later and that answer still counts. Whether COSMIC ever closes an unanswered prompt by itself isn't known.
- **An app the portal can't identify shares one entry with every other such app.** The prompt then says "Allow Applications to Take Screenshots?" and names nobody. Which id `cosmo.service` gets needs checking: if it has none, a "yes" for Cosmo is a "yes" for all of them.

So one accidental "no" would turn Cosmo's screenshots off for good, with a timeout or a generic error as the only sign. P1-3 should detect a stored "no", say so, and explain how to undo it.

Capturing a window straight from the compositor skips this prompt. This spike used it on its own test windows, with the laptop owner's permission. That doesn't settle whether Cosmo should ship that way: it would mean reading windows without the consent step users expect.

## 6. One still to one vision model

`anthropic/claude-haiku-5.5` on OpenRouter, with the key Cosmo already stores. The still was LibreOffice Writer at 800x600, whose Save is a small icon with no label among about 30 others. A hit is a box centre on the icon itself, not on the arrow beside it.

| Still | Hits | p50 | Max | Tokens per run | Cost for ten |
|---|---|---|---|---|---|
| LibreOffice window | 10 of 10 | 1,257 ms | 2,301 ms | 720 in, 92 to 141 out | $0.0013 |
| Headless render of a plain web page | 10 of 10 | 687 ms | 1,638 ms | 1,700 in, 14 out | $0.0018 |

This is one busy window and one control. It doesn't show how the model does when the control is missing, or with two that look alike.

## 7. Not tested

- Acting on a control through its accessibility action. That's input, so it belongs to SP-2.
- Vision on COSMIC's own apps, on a missing control, or on more than one still.
- Two displays, or any scale other than 150%.
- What the portal does when Cosmo itself asks, rather than the app this ran under.
