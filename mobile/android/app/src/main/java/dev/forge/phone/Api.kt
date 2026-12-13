package dev.forge.phone

import org.json.JSONObject
import java.io.BufferedReader
import java.io.IOException
import java.io.InputStreamReader
import java.net.HttpURLConnection
import java.net.URL
import java.net.URLDecoder

/** What the window's QR code carries: `http://<address>:<port>/#pair=<one-time code>`. */
data class PairLink(val base: String, val token: String)

object Links {
    /** The listener's base URL and the code, or null when the text is not a Forge pairing link. */
    fun parse(text: String): PairLink? {
        val t = text.trim()
        val hash = t.indexOf('#')
        if (hash < 0) return null
        val head = t.substring(0, hash)
        val token = t.substring(hash + 1).split('&').map { it.split('=', limit = 2) }
            .firstOrNull { it.size == 2 && it[0] == "pair" }?.get(1)?.let { URLDecoder.decode(it, "UTF-8") }
        if (token.isNullOrBlank()) return null
        val u = try { URL(head) } catch (_: Exception) { return null }
        if (u.protocol != "http" && u.protocol != "https") return null
        if (u.host.isNullOrBlank()) return null
        val port = if (u.port > 0) ":${u.port}" else ""
        return PairLink("${u.protocol}://${u.host}$port", token)
    }

    /** The phone's key from the pairing answer's `Set-Cookie` headers. */
    fun keyFromCookies(cookies: List<String>): String? = cookies.asSequence()
        .flatMap { it.split(';').asSequence() }
        .map { it.trim() }
        .firstOrNull { it.startsWith("forge_phone=") }
        ?.substringAfter('=')
        ?.takeIf { it.isNotBlank() }
}

class ApiError(val code: Int, message: String) : IOException(message)

/** The phone listener's API (src/packages/phone/server.rs). Every call but pairing carries the phone's key. */
class Api(private val base: String, private val key: String?) {
    private fun open(path: String, method: String): HttpURLConnection {
        val c = URL(base + path).openConnection() as HttpURLConnection
        c.requestMethod = method
        c.connectTimeout = 10_000
        c.readTimeout = 20_000
        c.useCaches = false
        c.instanceFollowRedirects = false
        key?.let { c.setRequestProperty("Authorization", "Bearer $it") }
        c.setRequestProperty("Accept", "application/json")
        return c
    }

    private fun call(path: String, method: String = "GET", body: JSONObject? = null): Pair<JSONObject, HttpURLConnection> {
        val c = open(path, method)
        try {
            if (body != null) {
                c.doOutput = true
                c.setRequestProperty("Content-Type", "application/json")
                c.setRequestProperty("X-Forge-Phone", "1")
                c.outputStream.use { it.write(body.toString().toByteArray()) }
            }
            val code = c.responseCode
            val text = (if (code < 400) c.inputStream else c.errorStream)?.bufferedReader()?.use { it.readText() } ?: ""
            val v = try { JSONObject(text.ifBlank { "{}" }) } catch (_: Exception) { JSONObject() }
            if (code >= 400) throw ApiError(code, v.optString("error").ifBlank { "Forge answered $code." })
            return v to c
        } finally {
            c.disconnect()
        }
    }

    /** Pairs with the window's one-time code; returns this phone's key. */
    fun pair(token: String, name: String): String {
        val (_, c) = call("/api/pair", "POST", JSONObject().put("token", token).put("name", name))
        val cookies = c.headerFields.entries.filter { it.key.equals("Set-Cookie", ignoreCase = true) }.flatMap { it.value }
        return Links.keyFromCookies(cookies) ?: throw IOException("Forge paired but sent no key.")
    }

    fun me(): JSONObject = call("/api/me").first
    fun health(): JSONObject = call("/api/health").first
    fun approvals(): JSONObject = call("/api/approvals").first

    fun answer(id: String, allow: Boolean, digest: String, pin: String? = null): JSONObject {
        val b = JSONObject().put("allow", allow).put("digest", digest)
        if (!pin.isNullOrBlank()) b.put("pin", pin)
        return call("/api/approvals/$id", "POST", b).first
    }

    fun setPin(pin: String, old: String?): JSONObject {
        val b = JSONObject().put("pin", pin)
        if (!old.isNullOrBlank()) b.put("old", old)
        return call("/api/pin", "POST", b).first
    }

    fun forget(): JSONObject = call("/api/forget", "POST", JSONObject()).first

    /**
     * Server-Sent Events from `/api/stream`: calls [onHealth] with each `health` event until the connection ends or
     * [alive] says stop. The server writes a keep-alive every 15 s, so a 45 s silence means the link is gone.
     */
    fun stream(alive: () -> Boolean, onHealth: (JSONObject) -> Unit) {
        val c = open("/api/stream", "GET")
        c.readTimeout = 45_000
        c.setRequestProperty("Accept", "text/event-stream")
        try {
            val code = c.responseCode
            if (code >= 400) {
                val text = c.errorStream?.bufferedReader()?.use { it.readText() } ?: ""
                val msg = try { JSONObject(text).optString("error") } catch (_: Exception) { "" }
                throw ApiError(code, msg.ifBlank { "Forge answered $code." })
            }
            val r = BufferedReader(InputStreamReader(c.inputStream))
            var event = ""
            val data = StringBuilder()
            while (alive()) {
                val line = r.readLine() ?: break
                when {
                    line.isEmpty() -> {
                        if (event == "health" && data.isNotEmpty()) {
                            try { onHealth(JSONObject(data.toString())) } catch (_: Exception) {}
                        }
                        event = ""
                        data.setLength(0)
                    }
                    line.startsWith("event:") -> event = line.substring(6).trim()
                    line.startsWith("data:") -> { if (data.isNotEmpty()) data.append('\n'); data.append(line.substring(5).trim()) }
                }
            }
        } finally {
            c.disconnect()
        }
    }
}
