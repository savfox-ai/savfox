# Savfox Desktop

On Windows, run the desktop setup program for a per-user or all-users installation. For portable installations, extract the desktop archive into a writable folder. Keep `savfox-desktop` and `savfox-gateway` together, then run `savfox-desktop` (both names end in `.exe` on Windows). Windows x64 uses WebView2. macOS supports Intel and Apple silicon. Linux x64 requires GTK 3 and WebKitGTK 4.1.

The native Tao/Wry window runs the Glory/Sapid client against its own loopback gateway. The application reuses the local Savfox configuration and sessions. It creates a new token on each launch and closes its gateway when the window closes. Browser clients keep their existing connection and authentication settings.

## Updates

Choose **System configuration → Desktop updates** or search for **Desktop updates** in the command palette. Desktop checks the latest stable GitHub release on startup and every 24 hours by default. Choose manual checks, every six hours, daily or weekly. Automatic downloading is off by default. These preferences are saved immediately in the local application data directory under `Savfox Desktop/updates.json`.

Select **Check now**, then **Download update**. Downloads continue across page changes. Select 1–20 parallel connections (default 5). A server returning the entire file uses one stream. Cancelling discards unfinished data. Save your work and choose **Restart to update**. Desktop verifies the package again, closes its local gateway, updates both programs and restarts. Automatic downloads never restart the app.

Windows Setup preserves the original installation folder and scope. All-users installs and protected directories use the verified installer from the local user cache. Windows may ask for administrator approval. The helper reopens Desktop as the original user even if you cancel. The Windows release manifest and GitHub asset digests must agree before a package is accepted.

Portable installations require a writable folder. The helper keeps both original programs until the new window connects to its gateway. A failed replacement or startup restores the originals and reopens Desktop.

## Development

After the [workspace setup](../../CONTRIBUTING.md#setup) and [web build setup](gateway/web-build-release.md), run `just desktop`. On Ubuntu install `libwebkit2gtk-4.1-dev libgtk-3-dev libxdo-dev` first. To test the updater run `cargo test --locked -p savfox-desktop --features desktop`. The network fixtures use loopback only.
