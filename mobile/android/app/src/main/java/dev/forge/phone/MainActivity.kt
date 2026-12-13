package dev.forge.phone

import android.Manifest
import android.content.Intent
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Tab
import androidx.compose.material3.TabRow
import androidx.compose.material3.Text
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.google.mlkit.vision.barcode.common.Barcode
import com.google.mlkit.vision.codescanner.GmsBarcodeScannerOptions
import com.google.mlkit.vision.codescanner.GmsBarcodeScanning
import org.json.JSONObject
import java.text.DateFormat
import java.util.Date

/** Three things only: health of every project, approvals agents wait on, and alerts. */
class MainActivity : ComponentActivity() {
    private var tab = mutableIntStateOf(0)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        tab.intValue = intent.getIntExtra("tab", 0)
        Notes.channels(this)
        setContent {
            val dark = isSystemInDarkTheme()
            val ember = Color(0xFFF0682A)
            MaterialTheme(colorScheme = if (dark) darkColorScheme(primary = ember) else lightColorScheme(primary = ember)) {
                Surface(Modifier.fillMaxSize()) { Root() }
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        tab.intValue = intent.getIntExtra("tab", tab.intValue)
    }

    override fun onResume() {
        super.onResume()
        WatchService.start(this)
        refresh()
    }

    /** One fetch now (the service may be off or between reconnects). */
    fun refresh() {
        val api = Store(this).api() ?: return
        Thread {
            try { Hub.set(api.health()) } catch (e: Exception) { if (Hub.link != "Live") Hub.set(l = e.message ?: "Can't reach Forge") }
        }.start()
    }

    private fun askNotifications() {
        if (Build.VERSION.SDK_INT >= 33) requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 1)
    }

    @Composable
    private fun Root() {
        var paired by remember { mutableStateOf(Store(this).paired) }
        if (!paired) {
            PairScreen { paired = true; askNotifications(); WatchService.start(this); refresh() }
        } else {
            LaunchedEffect(Unit) { askNotifications() }
            Main(onUnpaired = { paired = false })
        }
    }

    // pairing -------------------------------------------------------------------------------------------------------

    @Composable
    private fun PairScreen(done: () -> Unit) {
        var link by remember { mutableStateOf("") }
        var name by remember { mutableStateOf(Build.MODEL ?: "Phone") }
        var msg by remember { mutableStateOf("") }
        var busy by remember { mutableStateOf(false) }
        fun pair(text: String) {
            val l = Links.parse(text) ?: run { msg = "That is not a Forge pairing link (http://<address>:7791/#pair=...)."; return }
            busy = true
            msg = "Pairing with ${l.base}"
            Thread {
                val r = try {
                    val key = Api(l.base, null).pair(l.token, name.trim().ifBlank { "Phone" })
                    Store(this).save(l.base, key, name.trim())
                    null
                } catch (e: Exception) { e.message ?: "Pairing failed." }
                runOnUiThread { busy = false; if (r == null) done() else msg = r }
            }.start()
        }
        Column(Modifier.safeDrawingPadding().padding(24.dp), verticalArrangement = Arrangement.spacedBy(14.dp)) {
            Text("Forge", fontSize = 30.sp, fontWeight = FontWeight.Bold)
            Text("Pair this phone: on the computer open Forge > Settings > Phone > Pair a phone, then scan its QR code. Tailscale must be on on this phone.")
            OutlinedTextField(name, { name = it }, label = { Text("This phone's name") }, singleLine = true, modifier = Modifier.fillMaxWidth())
            Button(enabled = !busy, modifier = Modifier.fillMaxWidth(), onClick = {
                val opts = GmsBarcodeScannerOptions.Builder().setBarcodeFormats(Barcode.FORMAT_QR_CODE).build()
                GmsBarcodeScanning.getClient(this@MainActivity, opts).startScan()
                    .addOnSuccessListener { b -> b.rawValue?.let { link = it; pair(it) } }
                    .addOnFailureListener { e -> msg = "Scanner: ${e.message}. Paste the link instead." }
            }) { Text("Scan the QR code") }
            Text("Or paste the pairing link:", style = MaterialTheme.typography.bodySmall)
            OutlinedTextField(link, { link = it }, label = { Text("http://100.x.y.z:7791/#pair=...") }, modifier = Modifier.fillMaxWidth())
            OutlinedButton(enabled = !busy && link.isNotBlank(), modifier = Modifier.fillMaxWidth(), onClick = { pair(link) }) { Text("Pair") }
            if (msg.isNotBlank()) Text(msg, color = MaterialTheme.colorScheme.error)
        }
    }

    // paired --------------------------------------------------------------------------------------------------------

    @Composable
    private fun Main(onUnpaired: () -> Unit) {
        var health by remember { mutableStateOf(Hub.health) }
        var link by remember { mutableStateOf(Hub.link) }
        DisposableEffect(Unit) {
            val off = Hub.listen { health = Hub.health; link = Hub.link }
            onDispose { off() }
        }
        val approvals = health?.optJSONArray("approvals").objects()
        val alerts = health?.optJSONArray("alerts").objects()
        Column(Modifier.safeDrawingPadding()) {
            Row(Modifier.fillMaxWidth().padding(16.dp, 12.dp), verticalAlignment = Alignment.CenterVertically) {
                Text("Forge", fontSize = 22.sp, fontWeight = FontWeight.Bold)
                Spacer(Modifier.width(12.dp))
                Dot(if (link == "Live") "green" else "grey")
                Spacer(Modifier.width(6.dp))
                Text(link, style = MaterialTheme.typography.bodySmall, maxLines = 1)
            }
            TabRow(tab.intValue) {
                Tab(tab.intValue == 0, { tab.intValue = 0 }, text = { Text(if (alerts.isEmpty()) "Health" else "Health (${alerts.size})") })
                Tab(tab.intValue == 1, { tab.intValue = 1 }, text = { Text(if (approvals.isEmpty()) "Approvals" else "Approvals (${approvals.size})") })
                Tab(tab.intValue == 2, { tab.intValue = 2 }, text = { Text("Settings") })
            }
            when (tab.intValue) {
                0 -> HealthTab(health, alerts)
                1 -> ApprovalsTab(approvals)
                else -> SettingsTab(onUnpaired)
            }
        }
    }

    @Composable
    private fun Dot(c: String) {
        val color = when (c) { "green" -> Color(0xFF2EB67D); "amber" -> Color(0xFFE8A317); "red" -> Color(0xFFE0453A); else -> Color(0xFF9AA0A6) }
        Box(Modifier.size(10.dp).clip(CircleShape).background(color))
    }

    private fun ago(ms: Long): String = if (ms <= 0) "" else DateFormat.getDateTimeInstance(DateFormat.SHORT, DateFormat.SHORT).format(Date(ms))

    @Composable
    private fun HealthTab(health: JSONObject?, alerts: List<JSONObject>) {
        val projects = health?.optJSONArray("projects").objects()
        LazyColumn(Modifier.fillMaxSize().padding(horizontal = 12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            item { Spacer(Modifier.size(4.dp)) }
            if (health == null) item { Text("Waiting for Forge...", Modifier.padding(8.dp)) }
            if (alerts.isNotEmpty()) item { Text("Open alerts", fontWeight = FontWeight.SemiBold) }
            items(alerts, key = { "a" + it.optLong("id") }) { a ->
                Card(colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.errorContainer), modifier = Modifier.fillMaxWidth()) {
                    Column(Modifier.padding(12.dp)) {
                        Text(a.optString("title"), fontWeight = FontWeight.SemiBold)
                        val where = listOf(a.optString("projectName"), a.optString("service")).filter { it.isNotBlank() && it != "null" }.joinToString(" / ")
                        if (where.isNotBlank()) Text(where, style = MaterialTheme.typography.bodySmall)
                        if (a.optString("body").isNotBlank()) Text(a.optString("body"), style = MaterialTheme.typography.bodySmall)
                        Text("${a.optString("kind")} - ${ago(a.optLong("openedAt"))}", style = MaterialTheme.typography.labelSmall)
                    }
                }
            }
            if (projects.isNotEmpty()) item { Text("Projects", fontWeight = FontWeight.SemiBold) }
            items(projects, key = { "p" + it.optString("id") }) { p ->
                Card(Modifier.fillMaxWidth()) {
                    Row(Modifier.padding(12.dp), verticalAlignment = Alignment.CenterVertically) {
                        Dot(p.optString("dot"))
                        Spacer(Modifier.width(10.dp))
                        Column(Modifier.weight(1f)) {
                            Text(p.optString("name"), fontWeight = FontWeight.Medium)
                            val prob = p.optString("problem").takeIf { it.isNotBlank() && it != "null" }
                            Text(prob ?: "${p.optInt("running")} of ${p.optInt("services")} running", style = MaterialTheme.typography.bodySmall, color = if (prob != null) MaterialTheme.colorScheme.error else Color.Unspecified)
                        }
                        Text(p.optString("env"), style = MaterialTheme.typography.labelSmall)
                    }
                }
            }
            item { OutlinedButton({ refresh() }, Modifier.fillMaxWidth()) { Text("Refresh") } }
        }
    }

    @Composable
    private fun ApprovalsTab(approvals: List<JSONObject>) {
        LazyColumn(Modifier.fillMaxSize().padding(horizontal = 12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            item { Spacer(Modifier.size(4.dp)) }
            if (approvals.isEmpty()) item { Text("Nothing waits for you.", Modifier.padding(8.dp)) }
            items(approvals, key = { it.optString("id") }) { p -> ApprovalCard(p) }
        }
    }

    @Composable
    private fun ApprovalCard(p: JSONObject) {
        var pin by remember { mutableStateOf("") }
        var msg by remember { mutableStateOf("") }
        var busy by remember { mutableStateOf(false) }
        val hereOnly = p.optBoolean("hereOnly")
        fun answer(allow: Boolean) {
            val api = Store(this).api() ?: return
            busy = true
            Thread {
                val r = try {
                    api.answer(p.optString("id"), allow, p.optString("digest"), if (allow && hereOnly) pin else null)
                    if (allow) "Allowed." else "Denied."
                } catch (e: Exception) { e.message ?: "Failed." }
                runOnUiThread { busy = false; msg = r; refresh() }
            }.start()
        }
        Card(Modifier.fillMaxWidth()) {
            Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                Text("An agent wants to " + p.optString("title"), fontWeight = FontWeight.SemiBold)
                val proj = p.optString("project")
                if (proj.isNotBlank() && proj != "null") Text("Project: $proj", style = MaterialTheme.typography.bodySmall)
                p.optJSONArray("lines").strings().forEach { Text(it, style = MaterialTheme.typography.bodySmall) }
                val action = p.optJSONArray("action").strings()
                if (action.isNotEmpty()) {
                    Text("On Allow, Forge runs:", style = MaterialTheme.typography.labelMedium)
                    action.forEach { Text(it, style = MaterialTheme.typography.bodySmall, fontWeight = FontWeight.Light) }
                }
                Text("Expires ${ago(p.optLong("expiresAt"))}", style = MaterialTheme.typography.labelSmall)
                if (hereOnly) {
                    Text("Normally answered at the computer: Allow needs this phone's PIN (Settings tab).", style = MaterialTheme.typography.bodySmall)
                    OutlinedTextField(pin, { pin = it.filter(Char::isDigit) }, label = { Text("PIN") }, singleLine = true,
                        visualTransformation = PasswordVisualTransformation(), keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.NumberPassword))
                }
                Row(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                    OutlinedButton({ answer(false) }, enabled = !busy) { Text("Deny") }
                    Button({ answer(true) }, enabled = !busy && (!hereOnly || pin.length >= 4)) { Text("Allow") }
                }
                if (msg.isNotBlank()) Text(msg, style = MaterialTheme.typography.bodySmall)
            }
        }
    }

    @Composable
    private fun SettingsTab(onUnpaired: () -> Unit) {
        val store = remember { Store(this) }
        var watch by remember { mutableStateOf(store.watch) }
        var pin by remember { mutableStateOf("") }
        var old by remember { mutableStateOf("") }
        var msg by remember { mutableStateOf("") }
        var unlock by remember { mutableStateOf("") }
        LaunchedEffect(Unit) {
            val api = store.api() ?: return@LaunchedEffect
            Thread { try { val d = api.me().optJSONObject("device"); runOnUiThread { unlock = d?.optString("unlock") ?: "" } } catch (_: Exception) {} }.start()
        }
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Text("Forge: ${store.base}", style = MaterialTheme.typography.bodyMedium)
            Text("This phone: ${store.name}", style = MaterialTheme.typography.bodyMedium)
            Row(verticalAlignment = Alignment.CenterVertically) {
                Column(Modifier.weight(1f)) {
                    Text("Alerts in the background")
                    Text("Keeps a link to Forge over Tailscale (a small ongoing notification).", style = MaterialTheme.typography.bodySmall)
                }
                Switch(watch, { watch = it; store.watch = it; if (it) WatchService.start(this@MainActivity) else WatchService.stop(this@MainActivity) })
            }
            Text(if (unlock == "pin" || unlock == "biometric") "PIN: set (change it below)" else "PIN: not set. Approvals meant for the computer need it.", fontWeight = FontWeight.Medium)
            if (unlock == "pin" || unlock == "biometric") OutlinedTextField(old, { old = it.filter(Char::isDigit) }, label = { Text("Current PIN") }, singleLine = true,
                visualTransformation = PasswordVisualTransformation(), keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.NumberPassword))
            OutlinedTextField(pin, { pin = it.filter(Char::isDigit) }, label = { Text("New PIN (4 to 12 digits)") }, singleLine = true,
                visualTransformation = PasswordVisualTransformation(), keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.NumberPassword))
            OutlinedButton(enabled = pin.length >= 4, onClick = {
                val api = store.api() ?: return@OutlinedButton
                Thread {
                    val r = try { api.setPin(pin, old); "PIN saved." } catch (e: Exception) { e.message ?: "Failed." }
                    runOnUiThread { msg = r; if (r == "PIN saved.") { unlock = "pin"; pin = ""; old = "" } }
                }.start()
            }) { Text("Save PIN") }
            Spacer(Modifier.size(12.dp))
            OutlinedButton(onClick = {
                val api = store.api()
                Thread {
                    try { api?.forget() } catch (_: Exception) {}
                    runOnUiThread { WatchService.stop(this@MainActivity); store.clear(); Hub.set(null, "Not connected"); onUnpaired() }
                }.start()
            }) { Text("Unpair this phone") }
            if (msg.isNotBlank()) Text(msg)
        }
    }
}
