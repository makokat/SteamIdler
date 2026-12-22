# Steam Idler (desktop)

A Windows desktop app, written in Rust, that idles Steam games and farms trading card drops
on several accounts at once. There's nothing to open in a browser: start the app and
everything is in its window. It talks to Steam directly, so the Steam client doesn't need
to be running.

## Install

Download `Steam Idler_2.1.0_x64-setup.exe` from the Releases page and run it. It installs to
`C:\SteamIdler` without admin rights and adds Start menu and desktop shortcuts.
It needs Microsoft Edge WebView2, which comes with Windows 10 and 11.

The installer isn't code-signed, so Windows SmartScreen may show "Windows protected your PC".
Click **More info**, then **Run anyway**.

## First start

Click **Add account** and sign in with a QR code (scan it in the Steam mobile app) or with
your account name and password. Repeat for more accounts.

## Using it

What it does:

- **Card Farm**: checks your badges, idles up to 33 games that still have card drops, and
  closes and reopens them every N minutes (you choose N).
- **Game Idler**: idle up to 33 games you pick by app ID or store link.
- **Accounts**: add as many as you like. Each runs on its own, and *Start all / Stop all*
  controls every account at once.
- **Online status**: Online, Away, Busy, Snooze, Looking to Play/Trade, Invisible or Offline.
- **Redeem Keys**: paste keys, or any text that contains them, and they're activated one
  at a time with a result for each.

**Closing the window** while something is idling keeps it running in the background, with
an icon in the system tray (bottom right). Click the icon to bring the window back.
Right-click it for *Start all*, *Stop all* and *Quit*. If nothing is idling, closing the
window quits the app.

**Playing a game yourself** pauses idling on that account. About 30 seconds after you quit the
game, idling picks up where it left off. Other accounts keep idling the whole time.

## Where data is kept

Everything lives in `C:\SteamIdler`:

| Path | What it is |
| --- | --- |
| `steam-idler.exe`, `uninstall.exe` | The program |
| `data\config.json` | Accounts, settings and login tokens |
| `data\guard.json` | Lets this PC skip the email code on the next password sign-in |
| `webview\` | The window's browser cache |

Treat `data\` like a password: anyone with `config.json` can sign in to those Steam
accounts. Never share it or commit it (the `.gitignore` blocks it). If it ever leaks,
use "Sign out of all other devices" in your Steam account settings.

Uninstalling keeps `data\` unless you tick "Delete the application data".

## Building from source

1. Install Rust: `winget install Rustlang.Rustup`. You also need the Visual Studio C++
   build tools, which come with Visual Studio.
2. Install the Tauri CLI: `cargo install tauri-cli --version "^2" --locked`.
3. Build the app and installer from this folder: `cargo tauri build`.
   The installer lands in `target/release/bundle/nsis/`. It uses `installer.nsi`, Tauri's
   NSIS template changed to install into `C:\SteamIdler`.
   For a quick test build, run `cargo run`.

### Layout

| Path | What it is |
| --- | --- |
| `src/main.rs` | Window, tray icon, and the commands the UI calls |
| `src/hub.rs` | Accounts, sign-in, card farm, idling, key redemption |
| `src/web.rs` | Steam Community sign-in, badge page parsing, receipts |
| `src/config.rs` | Where data is kept, saving settings, moving older data over |
| `ui/` | The window's HTML, CSS and JS |
| `vendor/steam-vent` | Steam network library (MIT, by Robin Appelman), patched: see its `PATCHES.md` |
| `installer.nsi` | Installer template |

`IDLER_DATA_DIR=<folder>` makes the app use a different data folder, which is handy for
testing without touching your real accounts.

## Disclaimer

Not affiliated with or endorsed by Valve. Steam's terms don't explicitly allow automated
tools, so use it at your own risk.
