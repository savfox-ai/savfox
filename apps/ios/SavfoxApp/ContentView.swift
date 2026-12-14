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
                        Link("Open Gateway in browser", destination: url)
                    } else {
                        Text("Enter an HTTP or HTTPS address. Use the browser to sign in.")
                            .foregroundStyle(.secondary)
                    }
                }
            }
            .navigationTitle("Savfox")
        }
    }
}
