import SavfoxKit
import SwiftUI

@main
struct SavfoxApp: App {
    var body: some Scene {
        WindowGroup { ContentView() }
    }
}

struct ContentView: View {
    @State private var address = ""

    var body: some View {
        NavigationStack {
            Form {
                Section("Gateway web address") {
                    TextField("https://example.org/savfox/", text: $address)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .keyboardType(.URL)
                    if let url = GatewayWebURL.parse(address) {
                        Text(url.absoluteString)
                            .textSelection(.enabled)
                        Link("Open Gateway in browser", destination: url)
                    } else {
                        Text("Use HTTP or HTTPS without credentials, query or fragment. Encode spaces as %20. Sign in using the browser.")
                            .foregroundStyle(.secondary)
                    }
                }
            }
            .navigationTitle("Savfox")
        }
    }
}
