package dev.forge.phone

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import org.json.JSONObject

/**
 * Keeps one Server-Sent Events link to the phone listener (over Tailscale) and posts a notification for each new
 * incident (crash, crash loop, health, deploy failed, disk low, secret found) and each new approval an agent waits on.
 */
class WatchService : Service() {
    @Volatile private var running = false
    private var thread: Thread? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        Notes.channels(this)
        val n = Notification.Builder(this, Notes.QUIET)
            .setSmallIcon(R.drawable.ic_stat_forge)
            .setContentTitle("Forge is watching")
            .setContentText("Alerts and approvals arrive here.")
            .setContentIntent(Notes.openApp(this))
            .setOngoing(true)
            .build()
        if (Build.VERSION.SDK_INT >= 34) startForeground(1, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE) else startForeground(1, n)
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (thread?.isAlive != true) {
            running = true
            thread = Thread({ loop() }, "forge-watch").also { it.start() }
        }
        return START_STICKY
    }

    override fun onDestroy() {
        running = false
        thread?.interrupt()
        Hub.set(l = "Not connected")
        super.onDestroy()
    }

    private fun loop() {
        val store = Store(this)
        var wait = 2_000L
        while (running) {
            val api = store.api() ?: break
            try {
                Hub.set(l = "Connecting")
                api.stream({ running }) { h ->
                    wait = 2_000L
                    Hub.set(h, "Live")
                    deliver(store, h)
                }
                Hub.set(l = "Reconnecting")
            } catch (e: ApiError) {
                Hub.set(l = e.message ?: "Forge refused")
                if (e.code == 401) {
                    Notes.post(this, 2, Notes.ALERTS, "Forge: this phone is not paired", e.message ?: "", Notes.openApp(this))
                    break
                }
            } catch (e: Exception) {
                Hub.set(l = "Can't reach Forge (is Tailscale on?)")
            }
            try { Thread.sleep(wait) } catch (_: InterruptedException) { break }
            wait = (wait * 2).coerceAtMost(60_000L)
        }
        stopSelf()
    }

    private fun deliver(store: Store, h: JSONObject) {
        val d = Diff.of(h, store.seen)
        for (a in d.alerts) Notes.alert(this, a)
        for (p in d.approvals) Notes.approval(this, p)
        for (id in d.gone) Notes.cancel(this, Notes.approvalNoteId(id))
        store.seen = d.seen
    }

    companion object {
        fun start(ctx: Context) {
            val s = Store(ctx)
            if (!s.paired || !s.watch) return
            ctx.startForegroundService(Intent(ctx, WatchService::class.java))
        }

        fun stop(ctx: Context) = ctx.stopService(Intent(ctx, WatchService::class.java))
    }
}

object Notes {
    const val ALERTS = "alerts"
    const val APPROVALS = "approvals"
    const val QUIET = "watch"

    fun channels(ctx: Context) {
        val m = ctx.getSystemService(NotificationManager::class.java)
        m.createNotificationChannel(NotificationChannel(ALERTS, "Alerts", NotificationManager.IMPORTANCE_HIGH).apply { description = "Crashes, health checks, failed deploys, disk, secrets" })
        m.createNotificationChannel(NotificationChannel(APPROVALS, "Approvals", NotificationManager.IMPORTANCE_HIGH).apply { description = "An agent waits for your Allow or Deny" })
        m.createNotificationChannel(NotificationChannel(QUIET, "Watching", NotificationManager.IMPORTANCE_MIN).apply { description = "The link to Forge" })
    }

    fun openApp(ctx: Context, tab: Int = 0): PendingIntent = PendingIntent.getActivity(
        ctx, 100 + tab,
        Intent(ctx, MainActivity::class.java).putExtra("tab", tab).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )

    fun approvalNoteId(id: String) = 0x10000 + (id.hashCode() and 0xffff)

    fun post(ctx: Context, id: Int, channel: String, title: String, text: String, tap: PendingIntent, build: (Notification.Builder) -> Unit = {}) {
        if (Build.VERSION.SDK_INT >= 33 && ctx.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) return
        val b = Notification.Builder(ctx, channel)
            .setSmallIcon(R.drawable.ic_stat_forge)
            .setContentTitle(title)
            .setContentText(text)
            .setStyle(Notification.BigTextStyle().bigText(text))
            .setContentIntent(tap)
            .setAutoCancel(true)
        build(b)
        ctx.getSystemService(NotificationManager::class.java).notify(id, b.build())
    }

    fun cancel(ctx: Context, id: Int) = ctx.getSystemService(NotificationManager::class.java).cancel(id)

    fun alert(ctx: Context, a: JSONObject) {
        val where = listOfNotNull(a.optString("projectName").ifBlank { null } ?: a.optString("project").ifBlank { null }, a.optString("service").ifBlank { null }).joinToString(" / ")
        val title = a.optString("title").ifBlank { a.optString("kind") }
        post(ctx, 0x20000 + (a.optLong("id").toInt() and 0xffff), ALERTS, title, listOf(where, a.optString("body")).filter { it.isNotBlank() }.joinToString("\n"), openApp(ctx, 0))
    }

    fun approval(ctx: Context, p: JSONObject) {
        val id = p.optString("id")
        val hereOnly = p.optBoolean("hereOnly")
        val lines = (p.optJSONArray("lines").strings() + p.optJSONArray("action").strings()).joinToString("\n")
        val nid = approvalNoteId(id)
        post(ctx, nid, APPROVALS, "Agent wants to: " + p.optString("title"), lines.ifBlank { p.optString("kind") }, openApp(ctx, 1)) { b ->
            b.setAutoCancel(false)
            b.addAction(Notification.Action.Builder(null, "Deny", answerIntent(ctx, id, p.optString("digest"), false, nid)).build())
            if (hereOnly) {
                // Allow needs this phone's PIN: the app asks for it.
                b.addAction(Notification.Action.Builder(null, "Allow with PIN", openApp(ctx, 1)).build())
            } else {
                b.addAction(Notification.Action.Builder(null, "Allow", answerIntent(ctx, id, p.optString("digest"), true, nid)).build())
            }
        }
    }

    private fun answerIntent(ctx: Context, id: String, digest: String, allow: Boolean, nid: Int): PendingIntent = PendingIntent.getBroadcast(
        ctx, nid * 2 + if (allow) 1 else 0,
        Intent(ctx, AnswerReceiver::class.java).putExtra("id", id).putExtra("digest", digest).putExtra("allow", allow).putExtra("nid", nid),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )
}

/** Allow / Deny from an approval notification. */
class AnswerReceiver : BroadcastReceiver() {
    override fun onReceive(ctx: Context, i: Intent) {
        val pending = goAsync()
        val app = ctx.applicationContext
        Thread {
            val nid = i.getIntExtra("nid", 0)
            val allow = i.getBooleanExtra("allow", false)
            val msg = try {
                Store(app).api()!!.answer(i.getStringExtra("id")!!, allow, i.getStringExtra("digest") ?: "")
                if (allow) "Allowed." else "Denied."
            } catch (e: Exception) {
                "Not answered: ${e.message}"
            }
            Notes.post(app, nid, Notes.APPROVALS, "Forge approval", msg, Notes.openApp(app, 1)) { it.setTimeoutAfter(15_000) }
            pending.finish()
        }.start()
    }
}

class BootReceiver : BroadcastReceiver() {
    override fun onReceive(ctx: Context, i: Intent) {
        if (i.action == Intent.ACTION_BOOT_COMPLETED || i.action == Intent.ACTION_MY_PACKAGE_REPLACED) WatchService.start(ctx)
    }
}
