package ai.savfox.app

import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.compose.foundation.layout.*
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.Saver
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import androidx.compose.ui.platform.LocalUriHandler

/**
 * Main entry point for the Savfox Android app.
 */
class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContent {
            SavfoxTheme {
                SavfoxApp()
            }
        }
    }
}

@Composable
fun SavfoxApp() {
    // Restore only validated URLs. Never persist rejected credentials or query parameters.
    var address by rememberSaveable(stateSaver = Saver<String, String>(
        save = { GatewayWebURL.parse(it) }, restore = { it }
    )) { mutableStateOf("") }
    var failed by remember { mutableStateOf(false) }
    val browser = LocalUriHandler.current
    val url = GatewayWebURL.parse(address)
    Column(
        modifier = Modifier.fillMaxSize().padding(24.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp, Alignment.CenterVertically),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        Text("Savfox", style = MaterialTheme.typography.headlineMedium)
        OutlinedTextField(
            value = address,
            onValueChange = { address = it; failed = false },
            label = { Text("Gateway web address") },
            placeholder = { Text("https://example.org/savfox/") },
            singleLine = true,
            isError = address.isNotBlank() && url == null,
        )
        if (url != null) {
            Text(url)
        } else {
            Text("Use HTTP or HTTPS without credentials, query or fragment. Encode spaces as %20.")
        }
        Text("Use the browser to sign in.")
        Button(enabled = url != null, onClick = {
            if (url != null) {
                try {
                    browser.openUri(url)
                } catch (_: IllegalArgumentException) {
                    failed = true
                }
            }
        }) { Text("Open Gateway in browser") }
        if (failed) Text("No browser could open this address.")
    }
}

@Composable
fun SavfoxTheme(content: @Composable () -> Unit) {
    MaterialTheme(content = content)
}
