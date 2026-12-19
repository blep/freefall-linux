# TODO — Linux client (`blep-integration`)

State after `7b8386e`. What is still open from the review of `open "Name"`, the
planner prompt and the Drive path. Ordered by value.

Reminder before running the client on Wayland (a plain `cargo build`/`cargo test`
strips PipeWire capture): `make client-linux`.

## 1. Client state: `frontmost_app`, held keys, pointer

`Client::send_state()` exists (clients/core/src/session.rs) but **neither Rust
client ever calls it**; the brain's `client.state` is only seen in tests.

Why it matters:
- `_app_check` (src/freefall/brain/loop.py) cannot verify `open "X"` brought X
  to the front; that is why on Linux the model re-issued `open "Firefox"` on the
  next turn. `done` is also never refused with "X is not in front".
- Per-app notes (`app_notes`) apply only when the front app is known.
- `WireGate.reported_held` (src/freefall/server/dispatch.py) has no report to
  compare with the gate's own held set, so a desync after a user takeover is
  invisible.
- MCP `insert` in Drive+Private requires `state.frontmost_app == target_app`
  (src/freefall/server/session.py:1689) — always refuses today.

Constraint to know first: `privacy::frontmost_for_wire` (clients/core/src/privacy.rs)
sends only **the target app's name and only in Private mode**. On a full-screen
session another app's name must never leave the client, so full-screen `open`
verification cannot be fixed by reporting the front app — that is the privacy
rule, not a missing API.

What to do:
- Send `client.state` from the client loops (runner.rs `wait_for_task` /
  `listen_loop`, or after each command) with `held` (`Input::held`), `pointer`
  and `frontmost`.
- X11: `_NET_ACTIVE_WINDOW` → `_NET_WM_PID` → `TargetBinding` → compare with
  the bound one (clients/linux/src/x11.rs already reads `_NET_WM_PID`). That
  makes `frontmost_app` work in Private mode on X11.
- Wayland: no portable API for the active window. KWin scripting (`org.kde.KWin`
  script) could be tried for Plasma only; otherwise leave `frontmost` as None.
- Pointer: X11 `QueryPointer`; Wayland has none (send the last known or 0,0).

## 2. `open` on Windows

`clients/windows/src/win/mod.rs` wires `NoOpener`; the `open` capability is not
sent, so the Windows prompt is unchanged (the planner still uses Start for
apps).

What it takes:
- `Win32_UI_Shell` in the `windows` crate features (clients/windows/Cargo.toml
  and Cargo.lock).
- Resolver: Start Menu programs (`%APPDATA%\Microsoft\Windows\Start Menu\Programs`
  and `%ProgramData%\…`) `.lnk`/`.url` files, stem matching with the same
  cascade as Linux (exact → case-insensitive → starts-with → contains).
- Launch: `ShellExecuteW` on the `.lnk` (or `cmd /C start`); Private mode: only
  the bound app, comparing the stem with the bound `name`/`name.exe`.
- Not verifiable here (no Windows machine): cross-check with
  `cargo check --target x86_64-pc-windows-msvc -p freefall-windows` at least.

## 3. Launch semantics: activate vs new window; prove the app started

- `gio launch` D-Bus-activates apps that are DBusActivatable; any other
  single-instance app decides itself whether to focus or open a new window.
  Raising an existing window from outside needs a compositor API (KWin only) —
  not portable on Wayland. The Linux prompt says "or to switch to an app";
  either weaken that wording or implement X11 EWMH activation.
- `gio launch` exiting 0 is taken as success and `observed.opened_app` is the
  desktop Name without checking a process appeared. A `/proc` scan for the
  `Exec` basename (after a short wait) would catch a silent failure; it needs
  no new API (`proc::names` exists).

## 4. Confirmations: blanket approve, and contractually engaging actions

`ConfirmPolicy::Approve` in clients/core/src/runner.rs answers **every**
`confirm.request` with yes: unknown focused element, risky-named targets
("Pay", "Send", "Delete"), quit/close shortcuts, credentials, the risk score.
The terminal prompt was removed on purpose (the user is not at the terminal and
clicking it steals the focus the command was aimed at).

Better shape:
- Classify "contractually engaging" actions in the safety gate
  (src/freefall/safety/gate.py): purchases, payment/insurance declarations,
  anything that commits the user — a floor that is always asked, and that the
  client's auto-approve must not silently pass.
- Give the Linux client a real confirm channel instead of a terminal: the
  fork's `/bridge` web UI already talks to the brain over HTTP/WS and could
  show the summary with a Now/Cancel countdown, like the macOS pill.
- `session.create.confirmations: false` (the macOS "Settings > Safety" switch)
  is accepted only from the brain's owner; the Linux client never is one.

## 5. Private-mode link handler check is conservative

`default_handler()` reads only `[Default Applications]` in the `mimeapps.list`
files. A scheme resolved another way by KDE (or a handler id that is not
installed) is refused (`off_target_app`). The direction is right (fail closed);
extending it means mirroring `xdg-open`'s lookup.

## 6. Tests and repo state

- No test launches a real app (only the injected `Runner`; one `gio launch` of a
  dummy `/bin/sh` desktop was run by hand). An integration test under Xvfb
  could start a tiny app and assert `open` reports it.
- Pre-existing failures on this fork (not from this branch):
  - `tests/test_windows_msi_installer.py`, `test_windows_msi_python.py`,
    `test_check_msi.py`, `test_ci_gate.py`, `test_release_files.py`,
    `test_version.py`: they read `.github/workflows/*.yml`, removed in the fork.
  - `tests/test_lines_parity_fixture.py`: Unicode case-mapping differs on
    Python 3.14 (the `İ`/`ᲊ` sweep).
  - `tests/test_no_wait_for.py`: `src/freefall/server/mic_bridge.py:221` uses
    `asyncio.wait_for`.
- `local-stt` in pyproject.toml still carries `python_version < '3.14'` on
  every dependency even though `onnxruntime==1.32.0` and `onnx-asr==0.13.0`
  install and import on 3.14; the pin should be bumped and the marker dropped
  (the fork's README still says Python 3.12 is required for local STT).

## Done in this branch (context)

- `open "Name"` on Linux: `.desktop` index with the exact → fuzzy cascade,
  accent/case folding, Hidden/NoDisplay masking, OnlyShowIn/NotShowIn/TryExec
  filters, Keywords; folders from `user-dirs.dirs`; http/https/mailto links;
  `gio launch` / `gtk-launch` / `kioclient exec` and `xdg-open`; Private mode
  restricts to the bound app; nothing is launched in Background mode.
- `open` capability in `session.create`; prompt lists the command and stops
  suggesting the app search; Linux Background hint (elements only).
- Stop shortcut prefers `Logo+F12` (KDE's System Monitor owns `Logo+Escape`).
- Client approvals: `ConfirmPolicy::Approve` (see item 4 for the debt).
- `make client-linux` (PipeWire capture on Wayland) + README notes.
