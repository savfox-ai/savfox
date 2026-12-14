import SavfoxKit
import SwiftUI

@available(macOS 14.0, *)
@main
struct SavfoxMenuApp: App {
    @AppStorage("gatewayWebAddress") private var address = "http://localhost:18881/"

    @State private var draft = ""

    var body: some Scene {
        MenuBarExtra("Savfox", systemImage: "globe") {
            if let url = GatewayWebURL.parse(address) {
                Link("Open Gateway in browser", destination: url)
            } else {
                Text("Set a valid Gateway web address in Settings.")
            }
            SettingsLink { Text("Settings…") }
            Divider()
            Button("Quit Savfox") {
                NSApplication.shared.terminate(nil)
            }
            .keyboardShortcut("q")
        }
        Settings {
            Form {
                TextField("Gateway web address", text: $draft)
                    .onAppear { draft = address }
                if let url = GatewayWebURL.parse(draft) {
                    Button("Save") { address = url.absoluteString }
                        .disabled(address == url.absoluteString)
                } else {
                    Text("Enter an HTTP or HTTPS address without credentials, query or fragment.")
                        .foregroundStyle(.secondary)
                }
            }
            .padding()
            .frame(width: 460)
        }
    }
}
