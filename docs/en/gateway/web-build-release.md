# Gateway Web Build and Release

The browser application uses Glory's semantic UI and Sapid widgets. It lives in
`crates/gateway-web`; shared browser/backend models remain in
`crates/gateway-shared`. Authentication and the existing HTTP/WebSocket protocol
remain owned by the gateway.

The gateway serves the SPA shell, JavaScript and WASM at stable URLs. Keep the ETag and If-None-Match headers intact at reverse proxies so unchanged files can return HTTP 304 after revalidation.

## Dependencies and storage

The workspace requires Glory `0.15.0`, Kartis `0.15.0` and Sapid `0.15.1` from crates.io.
`Cargo.toml` requires these exact versions, and `Cargo.lock` pins their registry
sources and checksums for reproducible local, CI and Docker builds.
Sibling checkouts are not build inputs. No Git or local path overrides are used
for these packages. To adopt newer releases, update the workspace version
requirements and `scripts/ui-sources.cjs`, run `cargo update -p glory -p kartis -p sapid`,
review the lockfile changes, then repeat native, WASM and browser verification.
The `.github/actions/ui-sources` action checks the lockfile and reports all three versions.

Install the Rust `wasm32-unknown-unknown` target and a `wasm-bindgen-cli` version
matching the `wasm-bindgen` entry in `Cargo.lock`. Set `WASM_BINDGEN` or pass
`-Bindgen <path>` to select a CLI. The build validates the version before bundling.

Builds inherit Cargo and temporary-file settings. The script asks cargo metadata for the actual target directory before compilation. Generated bundles and stamps stay under its web-build subdirectory. It does not start Docker.

The gateway-web build script compiles locale TOML files into sorted translation tables and encodes the session toolbar SVGs as data URLs. Edit the source files under `crates/gateway-web/locales` and `crates/gateway-web/src/utils/icons.rs`. Both the build fingerprint and the development watcher include `crates/gateway-web/build.rs`.

## Local workflows

```powershell
just web-build                 # debug WASM bundle and gateway static sync
just web-build-release         # release bundle and static sync
just gateway                   # build frontend, then run gateway
just gateway-release
```

For development, run `just gateway-frontend` and `just gateway-backend` in separate
terminals. Node.js runs the frontend server on port 18080, watches application
sources and dependency manifests/lockfile, rebuilds WASM and reloads connected pages. It proxies
`/api`, `/health` and WebSocket `/ws` to port 18881. Set `SAVFOX_DEV_BACKEND` to
override the proxy target. `just web-serve` and `just gateway-skip-web` remain
available.

## Build boundary

`scripts/build-web.ps1` delegates to the Node.js engine in `scripts/build-web.cjs`.
It runs Cargo with `--locked` and wasm-bindgen, copies Sapid CSS from the exact
crates.io package selected by `cargo metadata` and copies application
assets, and publishes a complete bundle to `crates/gateway-server/static`. The
intermediate bundle is in `<cargo-target>/web-build/web/<profile>`. `-SkipCopy`
builds only that bundle; `-Force` rebuilds and resyncs it. Content fingerprints
include the application, locales, shared types, workspace lockfile, Glory, Sapid,
stylesheet and build tooling. A failed build never replaces the gateway bundle.

Generated static files are ignored by Git. Do not edit them by hand. The gateway
embeds them at compilation and serves `index.html` for application routes. The
bootstrap HTML uses absolute URLs so refreshing nested routes works. Unhashed
assets are served with `no-cache`.

Native release and npm workflows first build one locked Web bundle and share it
with every platform build. Each builder downloads it into `static` and runs
`node scripts/verify-web-bundle.cjs` before compiling the binary. The check rejects
missing or empty entrypoints, CSS, JavaScript and invalid WebAssembly. A native
release must not be compiled from an empty `static` directory.

For shell-independent builds, run `node scripts/build-web.cjs`; its options are
`--release`, `--skip-copy`, `--force` and `--bindgen <path>`.

## Verification and deployment

Run `cargo test -p savfox-gateway-web -p savfox-gateway-shared`, a WASM build, and the gateway's ignored
`built_frontend_assets_are_served_with_spa_fallback` test after generating the
bundle. Browser acceptance must cover authentication, navigation, RPC requests,
chat streaming and reconnect behavior.

`node scripts/check-web.cjs` runs the built bundle through Chromium against
deterministic gateway fixtures. Set `SAVFOX_PLAYWRIGHT` to a Playwright installation
when it is not installed in Glory's sibling browser test directory. It covers
authentication, deep links, session streaming, approval/question events, provider
login cancellation, channel edits, record refresh and mobile navigation. CI runs
this independently of native tests. `node scripts/check-web-proxy.cjs` verifies the
actual development server's HTTP/WebSocket proxy and static bundle paths.

Internal navigation must keep the document and WebSocket alive when clicking
either a link's label or icon, including the collapsed rail and mobile menus.
Browser acceptance also covers history, keyboard activation and opening a new
tab with Ctrl-click or Command-click. The semantic anchor handles ordinary and
modified clicks on its decorative children.

Choice controls use themed Sapid listboxes so both the trigger and expanded
options follow the application palette. Browser acceptance opens these menus,
checks their contrast and viewport bounds, and verifies pointer/keyboard period
selection against the usage RPC parameters.

Boolean fields use styled Sapid Checkbox widgets, and enable/visibility toggles
use Sapid Switch widgets. Their internal native inputs preserve keyboard and
label activation; keep Sapid styling enabled instead of drawing replacement
controls in page CSS. Shared control sizing and palette belong in
`glory-bridge.css`; page styles should only arrange those controls.

Reuse Sapid widgets for controls, navigation disclosures, action menus, cards,
badges, loading indicators, empty states and code fences. Shared helpers adapt
application state and localization. Large code fences retain a text fallback
when they exceed Sapid's byte, line or token budgets; clipboard requests above
64 KiB use the browser clipboard directly. The sidebar uses Sapid's Burger with
labels that update when the interface language changes.

Password fields keep Sapid styling enabled and include a visible field label.
The input fills its row, with Sapid's visibility action centered inside its
right section. Fieldset surfaces, legends and help
text use the application theme in both light and dark modes. Action rows wrap
at narrow widths instead of stacking by default; configuration navigation reserves
the active border width so selecting a section does not shift its label.

The shared button skin applies to styled Sapid buttons and explicit `.btn`
actions. Unstyled widgets keep their own appearance; text actions use the shared
`.btn-plain` baseline instead of page-specific background/shadow resets. Display
headings, labels and provider names in their source case, without CSS case conversion.
Buttons and links share the keyboard focus outline; keep the input focus shadow
limited to input controls instead of applying it to all focusable elements.


Visual acceptance also runs against a real, already running gateway with
`node scripts/check-web-visual.cjs`. It reads the local gateway token without
printing it and only navigates/read-loads pages. Set `SAVFOX_VISUAL_BASE`,
`SAVFOX_VISUAL_TOKEN_FILE`, and `SAVFOX_VISUAL_REFERENCE` when needed. Screenshots
and an HTML comparison report are written to `artifacts/web-visual`.
The audit covers 25 routes, including creation and provider/channel configuration
forms, at desktop/mobile sizes in both themes. It checks label/help contrast,
visible icons, form clipping, password control alignment, independent session
scrolling, composer bounds, and resizing without reloading. Long pages are also
captured halfway down and at the bottom. Checks requiring absent gateway records
are listed as skipped in the report. Compare the actual screenshots with the
pre-migration Dioxus reference as well as checking the assertions. The shell keeps
the original 56px header, 260px navigation, and 320px desktop session list; the
mobile editor must stop above the bottom navigation.

Docker resolves the same locked crates.io dependencies and copies Sapid CSS from its
Cargo package. No additional source contexts are required:

```powershell
docker buildx build -t savfox .
```

Docker uses the configured engine storage. The frontend build does not redirect Docker storage. CI builds Docker on remote runners.


Use `SAVFOX_VISUAL_VIEWPORTS=1440x900,1120x900,800x560,390x560` with
`SAVFOX_VISUAL_ROUTES=sessions` to check intermediate conversation widths and
short windows. The audit checks editor controls for clipping/overlap and verifies
the search field before and after focus.
