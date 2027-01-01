# Gateway launchers

Open the gateway's HTTP or HTTPS address in the system browser and sign in there. A reverse proxy path such as `https://example.org/team/savfox/` is preserved. Encode spaces in paths as `%20` and reserved path characters such as a literal pipe as `%7C`. Surrounding spaces are trimmed, but a pasted newline or other control character invalidates the address. The launchers reject malformed percent escapes, embedded whitespace, out-of-range ports, credentials, query strings and fragments. The browser opens the validated URL shown on screen. The macOS menu stores the validated address only after Save.

The Apple samples import the local [SavfoxKit](shared/SavfoxKit/Package.swift) package. The menu uses SettingsLink on macOS 14 or newer, and the iOS view requires iOS 16. Run `swift test --package-path apps/shared/SavfoxKit` on macOS to check address parsing. Bonjour discovery remains available in the package.

The Android activity uses Compose Material 3 and the system URI handler. The URL parser and its standalone Java test have no Android dependencies. This directory contains sample sources without Xcode application projects or a Gradle application build.
