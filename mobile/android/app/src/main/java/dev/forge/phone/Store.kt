package dev.forge.phone

import android.content.Context
import android.os.Handler
import android.os.Looper
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import org.json.JSONArray
import org.json.JSONObject
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/** The pairing: the listener's base URL and the phone's key, sealed by a non-exportable Android Keystore key. */
class Store(ctx: Context) {
    private val p = ctx.applicationContext.getSharedPreferences("forge", Context.MODE_PRIVATE)

    val base: String? get() = p.getString("base", null)
    val name: String? get() = p.getString("name", null)
    val key: String?
        get() = p.getString("key", null)?.let {
            try { String(Sealer.open(Base64.decode(it, Base64.NO_WRAP))) } catch (_: Exception) { null }
        }
    val paired: Boolean get() = base != null && key != null
    var watch: Boolean
        get() = p.getBoolean("watch", true)
        set(v) { p.edit().putBoolean("watch", v).apply() }

    fun save(base: String, key: String, name: String) {
        p.edit().putString("base", base).putString("name", name)
            .putString("key", Base64.encodeToString(Sealer.seal(key.toByteArray()), Base64.NO_WRAP)).apply()
    }

    fun clear() = p.edit().clear().apply()

    fun api(): Api? = if (paired) Api(base!!, key!!) else null

    /** Ids already notified (alerts `a:<id>`, approvals `p:<id>`), so a reconnect never alerts twice. */
    var seen: Set<String>
        get() = p.getStringSet("seen", emptySet())!!.toSet()
        set(v) { p.edit().putStringSet("seen", v).apply() }
}

private object Sealer {
    private const val ALIAS = "forge-phone-key-v1"
    private fun key(): SecretKey {
        val ks = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        (ks.getEntry(ALIAS, null) as? KeyStore.SecretKeyEntry)?.let { return it.secretKey }
        val g = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore")
        g.init(
            KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .build(),
        )
        return g.generateKey()
    }

    fun seal(plain: ByteArray): ByteArray {
        val c = Cipher.getInstance("AES/GCM/NoPadding")
        c.init(Cipher.ENCRYPT_MODE, key())
        return c.iv + c.doFinal(plain)
    }

    fun open(sealed: ByteArray): ByteArray {
        val c = Cipher.getInstance("AES/GCM/NoPadding")
        c.init(Cipher.DECRYPT_MODE, key(), GCMParameterSpec(128, sealed, 0, 12))
        return c.doFinal(sealed, 12, sealed.size - 12)
    }
}

/** What is new in a `health` payload since the ids in [seen]: incidents and pending approvals to notify. */
object Diff {
    data class Result(val alerts: List<JSONObject>, val approvals: List<JSONObject>, val gone: List<String>, val seen: Set<String>)

    fun of(health: JSONObject, seen: Set<String>): Result {
        val alerts = health.optJSONArray("alerts").objects()
        val approvals = health.optJSONArray("approvals").objects()
        val now = alerts.map { "a:" + it.optLong("id") } + approvals.map { "p:" + it.optString("id") }
        val newAlerts = alerts.filter { "a:" + it.optLong("id") !in seen }
        val newApprovals = approvals.filter { "p:" + it.optString("id") !in seen }
        // Approvals that left the list (answered, expired): their notification goes.
        val gone = seen.filter { it.startsWith("p:") && it !in now }.map { it.removePrefix("p:") }
        return Result(newAlerts, newApprovals, gone, now.toSet())
    }
}

fun JSONArray?.objects(): List<JSONObject> = if (this == null) emptyList() else (0 until length()).mapNotNull { optJSONObject(it) }
fun JSONArray?.strings(): List<String> = if (this == null) emptyList() else (0 until length()).map { optString(it) }

/** The last `health` payload and the link state, shared by the service and the screen. */
object Hub {
    @Volatile var health: JSONObject? = null
        private set
    @Volatile var link: String = "Not connected"
        private set
    private val main = Handler(Looper.getMainLooper())
    private val listeners = mutableSetOf<() -> Unit>()

    fun set(h: JSONObject? = health, l: String = link) {
        health = h
        link = l
        main.post { synchronized(listeners) { listeners.toList() }.forEach { it() } }
    }

    fun listen(f: () -> Unit): () -> Unit {
        synchronized(listeners) { listeners += f }
        return { synchronized(listeners) { listeners -= f } }
    }
}
