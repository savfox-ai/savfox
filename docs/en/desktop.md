# Savfox Desktop

On Windows, run the desktop setup program for a per-user or all-users installation. For portable installations, extract the desktop archive into a writable folder. Keep `savfox-desktop` and `savfox-server` together, then run `savfox-desktop` (both names end in `.exe` on Windows). Windows x64 uses WebView2. macOS supports Intel and Apple silicon. Linux x64 requires GTK 3 and WebKitGTK 4.1.

Browsers and Desktop share `savfox-ui`. Desktop uses `savfox-server-manager` for process control and owns the update transaction. Standalone and Desktop distributions use the same `savfox-server` executable name. The Windows service ID is `SavfoxServer`.

## Connections and background operation

Desktop checks `127.0.0.1:18881` first. It connects to an existing gateway or launches an independent background process when the port is free. If another program occupies the port, change it under **System configuration → Local server**. Press **Ctrl + comma** (Command on macOS) to return to this panel. Service controls, logs and Desktop updates remain available offline.

- The user process shares local Savfox configuration and sessions. By default it stays running after the window closes and retries up to four consecutive crashes. Configure startup, persistence, recovery and Windows sign-in startup here. Stop the process before changing its port or network binding. LAN access is off by default and binds all IPv4 interfaces when enabled. Use it only on trusted networks.
- Automatic login requires the local gateway to prove possession of the same token. Older gateways or custom credentials may require manual login. Save an HTTPS origin and select **Open workspace** to connect remotely. Desktop skips local startup while a remote address is configured. Clear it to reconnect locally. Desktop never stops or updates external processes or remote servers.
- Local preferences and logs live in `Savfox Desktop/server.json` and `Savfox Desktop/server.log` under local application data. Background operation is independent of the CLI login task.

### Windows service

Install for all users in the default `Program Files\Savfox Desktop` folder. Stop the user process, disable sign-in startup and save. Select **Install and start** and approve elevation. Windows starts `SavfoxServer` at boot under a dedicated virtual service account. Its configuration and sessions live in `%ProgramData%\SavfoxServer\home`. Configure model credentials separately. Removing the service preserves its data. To change its port, network binding or recovery policy, remove the service, save the new settings and reinstall it.

## Updates

Choose **System configuration → Desktop updates** or search for **Desktop updates** in the command palette. Desktop checks the latest stable GitHub release on startup and every 24 hours by default. Choose manual checks, every six hours, daily or weekly. Automatic downloading is off by default. These preferences are saved immediately in the local application data directory under `Savfox Desktop/updates.json`.

Select **Check now**, then **Download update**. Downloads continue across page changes. Select 1–20 parallel connections (default 5). A server returning the entire file uses one stream. Cancelling discards unfinished data. Save your work and choose **Restart to update**. Desktop verifies the package again, stops its managed background process, updates both programs and restarts. Setup stops the matching Windows service before replacement and restores it only if previously running. Automatic downloads never restart the app.

Windows Setup preserves the original installation folder and scope. All-users installs and protected directories use the verified installer from the local user cache. Windows may ask for administrator approval. The helper reopens Desktop as the original user even if you cancel. The Windows release manifest and GitHub asset digests must agree before a package is accepted.

Portable installations require a writable folder. The helper keeps both original programs until startup verification succeeds, including reconnecting to a previously running managed local gateway. A failed replacement or startup restores the originals and reopens Desktop.

## Development

After the [workspace setup](../../CONTRIBUTING.md#setup) and [web build setup](gateway/web-build-release.md), run `just desktop`. On Ubuntu install `libwebkit2gtk-4.1-dev libgtk-3-dev libxdo-dev` first. To test the updater run `cargo test --locked -p savfox-desktop --features desktop`. The network fixtures use loopback only.
