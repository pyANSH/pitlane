package dev.forge.phone

import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class LogicTest {
    @Test
    fun pairLinks() {
        assertEquals(PairLink("http://100.64.0.10:7791", "abc123"), Links.parse(" http://100.64.0.10:7791/#pair=abc123 "))
        assertEquals(PairLink("https://forge-pc.local:7791", "t"), Links.parse("https://forge-pc.local:7791/#pair=t"))
        assertNull(Links.parse("http://100.64.0.10:7791/"))
        assertNull(Links.parse("forge://x#pair=t"))
        assertNull(Links.parse("http://h:1/#pair="))
    }

    @Test
    fun keyFromCookies() {
        assertEquals("K1", Links.keyFromCookies(listOf("forge_phone=K1; Path=/; Max-Age=31536000; HttpOnly; SameSite=Strict")))
        assertNull(Links.keyFromCookies(listOf("other=1")))
    }

    @Test
    fun diffAlertsOnceAndDropsAnsweredApprovals() {
        val h1 = JSONObject("""{"alerts":[{"id":7,"title":"api crashed"}],"approvals":[{"id":"ap_1"},{"id":"ap_2"}]}""")
        val d1 = Diff.of(h1, emptySet())
        assertEquals(1, d1.alerts.size)
        assertEquals(2, d1.approvals.size)
        val h2 = JSONObject("""{"alerts":[{"id":7},{"id":8}],"approvals":[{"id":"ap_2"}]}""")
        val d2 = Diff.of(h2, d1.seen)
        assertEquals(listOf(8L), d2.alerts.map { it.optLong("id") })
        assertEquals(0, d2.approvals.size)
        assertEquals(listOf("ap_1"), d2.gone)
    }
}
