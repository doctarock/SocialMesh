package org.socialmesh.android

import android.content.Context
import android.net.wifi.WifiManager
import android.util.Log
import java.io.File
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.TimeUnit
import java.util.concurrent.locks.ReentrantReadWriteLock

/**
 * The one node in this app. [MeshService] starts and stops it; the screen
 * reads from it while it's open.
 *
 * Every call into the node goes through here under a read lock, and the node
 * is freed under the write lock, so a call in flight can never touch a freed
 * node.
 */
object Mesh {
    fun interface Listener {
        /** A line worth showing (see `Mobile::next_event`), plus "Started" and "Stopped". Any thread. */
        fun onLine(line: String)
    }

    private const val TAG = "SocialMesh"
    private const val KEEP_LINES = 100

    private val lock = ReentrantReadWriteLock()
    @Volatile private var handle = 0L
    private var driver: BleDriver? = null
    private var wifi: WifiDirect? = null
    private val main = android.os.Handler(android.os.Looper.getMainLooper())
    private var multicast: WifiManager.MulticastLock? = null
    private var watcher: Thread? = null
    @Volatile private var watching = false
    private val listeners = CopyOnWriteArrayList<Listener>()
    private val recent = ArrayDeque<String>()

    val running: Boolean get() = handle != 0L

    /** Set by the unlock dialog just before starting; cleared once used. */
    @Volatile var passphrase: String? = null

    fun home(context: Context): File = File(context.applicationContext.filesDir, "mesh")

    /** The keys are encrypted and the node isn't running: starting needs the passphrase. */
    fun needsPassphrase(context: Context): Boolean = !running && Native.isLocked(home(context).absolutePath)

    fun isEncrypted(): Boolean = call { Native.isEncrypted(it) } ?: false

    /** Set/change/remove; slow (about a second): call off the main thread. Throws on a wrong current passphrase. */
    fun setPassphrase(current: String?, new: String?) {
        call { Native.setPassphrase(it, current, new) } ?: throw RuntimeException("Start SocialMesh first")
    }

    /** Start the node if it isn't running. Blocks: call it off the main thread. Throws if the node can't start. */
    @Synchronized
    fun start(context: Context) {
        if (handle != 0L) return
        val app = context.applicationContext
        // The passphrase is used once and forgotten: a restart asks again.
        val p = passphrase
        passphrase = null
        handle = Native.start(home(app).absolutePath, true, true, p)
        // Android drops LAN broadcasts (LAN discovery) unless an app holds this.
        multicast = try {
            app.getSystemService(WifiManager::class.java)?.createMulticastLock("socialmesh")?.apply {
                setReferenceCounted(false)
                acquire()
            }
        } catch (e: RuntimeException) {
            Log.w(TAG, "no multicast lock; LAN discovery may not hear others", e)
            null
        }
        // Bluetooth is used when it's on and allowed, and picked up again when it comes on.
        driver = BleDriver(app, radio).also { it.start(Radios.bluetoothUsable(app)) }
        watching = true
        watcher = Thread(::watch, "mesh-events").also { it.start() }
        Modem.attach(app)
        Radios.start(app, ::radiosChanged)
        if (WifiDirect.wanted(app)) startWifiDirect(app)
        say("Started")
        say(radioLine())
        Modem.evaluate()
    }

    /** Stop and free the node. Blocks for up to a few seconds: call it off the main thread. */
    @Synchronized
    fun stop() {
        val h = handle
        if (h == 0L) return
        watching = false
        wifi?.let { w -> main.post { w.stop() } }
        wifi = null
        Radios.stop()
        Modem.shutdown()
        driver?.stop()
        driver = null
        call { Native.stop(it) }
        watcher?.join(2000)
        watcher = null
        multicast?.let { if (it.isHeld) it.release() }
        multicast = null
        val w = lock.writeLock()
        if (w.tryLock(5, TimeUnit.SECONDS)) {
            try {
                handle = 0
                Native.free(h)
            } finally {
                w.unlock()
            }
        } else {
            // Something is stuck inside the node. Leaking it beats freeing it under a caller.
            handle = 0
            Log.w(TAG, "node still busy at stop; not freed")
        }
        say("Stopped")
    }

    /** "Bluetooth on · Wi-Fi off", as the log and the main screen say it. */
    fun radioLine(): String =
        "Bluetooth ${if (Radios.bluetooth) "on" else "off"} · Wi-Fi ${if (Radios.wifi) "on" else "off"}"

    private fun radiosChanged() {
        // Off the main thread: resuming hands events to the node, which can block.
        driver?.let { d -> Thread({ if (Radios.bluetooth) d.radioOn() else d.radioOff() }, "mesh-radio").start() }
        say(radioLine())
        Modem.radiosChanged()
    }

    // ---- Wi-Fi Direct ----------------------------------------------------------------

    val wifiDirect: Boolean get() = wifi != null

    /** Turn Wi-Fi Direct on or off, remembered for next time. */
    @Synchronized
    fun setWifiDirect(context: Context, on: Boolean) {
        val app = context.applicationContext
        WifiDirect.setWanted(app, on)
        if (!running) return
        if (on && wifi == null) {
            startWifiDirect(app)
        } else if (!on) {
            wifi?.let { w -> main.post { w.stop() } }
            wifi = null
        }
    }

    private fun startWifiDirect(app: Context) {
        if (!WifiDirect.allowed(app)) {
            say("Wi-Fi Direct needs permission to find nearby devices")
            return
        }
        val w = WifiDirect(app, ::say)
        wifi = w
        main.post { w.start() }
    }

    fun wifiListen(address: String): String? = call { Native.wifiListen(it, address) }

    fun wifiStop() {
        call { Native.wifiStop(it) }
    }

    fun wifiPeer(address: String) {
        call { Native.wifiPeer(it, address) }
    }

    fun publish(text: String): String? = call { Native.publish(it, text) }

    fun feedJson(limit: Int): String? = call { Native.feedJson(it, limit) }

    /** Post or reply; null if the node isn't running. Throws with the reason it was refused. */
    fun post(text: String, parent: String?, anonymous: Boolean, photos: ByteArray?, outside: Boolean = false): String? =
        call { Native.post(it, text, parent, anonymous, photos, outside) }

    fun communitiesJson(): String? = call { Native.communitiesJson(it) }

    fun communityThreads(address: String, limit: Int, all: Boolean): String? = call { Native.communityThreads(it, address, limit, all) }

    fun followCommunity(address: String, on: Boolean) = call { Native.followCommunity(it, address, on) }

    fun newCommunity(name: String, about: String): String? = call { Native.newCommunity(it, name, about) }

    fun startThread(address: String, title: String, text: String, anonymous: Boolean, photos: ByteArray?, outside: Boolean): String? =
        call { Native.startThread(it, address, title, text, anonymous, photos, outside) }

    fun withdraw(id: String) = call { Native.withdraw(it, id) }

    fun outsideJson(): String? = call { Native.outsideJson(it) }

    fun setOutside(agreed: Boolean, byDefault: Boolean, name: String) = call { Native.setOutside(it, agreed, byDefault, name) }

    fun thread(id: String): String? = call { Native.thread(it, id) }

    fun photo(id: String, index: Int): ByteArray? = call { Native.photo(it, id, index) }

    fun mute(author: String, on: Boolean) = call { Native.mute(it, author, on) }

    fun setHideOwnerless(on: Boolean) = call { Native.setHideOwnerless(it, on) }

    fun filtersJson(): String? = call { Native.filtersJson(it) }

    fun anonymousInThread(id: String): String? = call { Native.anonymousInThread(it, id) }

    /** Live links, "peer medium" per line. */
    fun links(): String? = call { Native.links(it) }

    /** "posting-id link-key" (short forms). */
    fun ids(): String? = call { Native.ids(it) }

    /** The newest public post as 8 kHz PCM, or null if the node isn't running. Throws if nothing is public. */
    fun soundOfNewest(fast: Boolean): ByteArray? = call { Native.soundOfNewest(it, fast) }

    /** Microphone audio; anything worth saying about it is said to the listeners. */
    fun hear(pcm: ByteArray, rate: Int) {
        val lines = call { Native.hear(it, pcm, rate) } ?: return
        for (l in lines.split('\n')) say(l)
    }

    /** The [nth] of the newest public posts as sound (taking turns), or null if stopped. Throws if nothing is public. */
    fun soundOfRecent(nth: Int, fast: Boolean): ByteArray? = call { Native.soundOfRecent(it, nth, fast) }

    /** Someone nearby is playing a post right now. */
    fun soundBusy(): Boolean = call { Native.soundBusy(it) } ?: false

    /** Saved hosts and hosts found on this network (JSON). */
    fun hostsJson(): String? = call { Native.hostsJson(it) }

    /** Save and connect to a host or invitation; blocks for several seconds. Throws on bad input. */
    fun addHost(input: String): String? = call { Native.addHost(it, input) }

    fun removeHost(addr: String): Boolean = call { Native.removeHost(it, addr) } ?: false

    fun stopHearing() {
        call { Native.stopHearing(it) }
    }

    fun sitesJson(): String? = call { Native.sitesJson(it) }

    fun siteWant(address: String): String? = call { Native.siteWant(it, address) }

    /** (files here, files in total), or null. */
    fun siteProgress(address: String): Pair<Int, Int>? {
        val v = call { Native.siteProgress(it, address) } ?: return null
        if (v < 0) return null
        return (v ushr 32).toInt() to (v and 0xffffffffL).toInt()
    }

    fun siteFile(address: String, path: String): ByteArray? = call { Native.siteFile(it, address, path) }

    fun mySitesJson(): String? = call { Native.mySitesJson(it) }

    fun appInfo(address: String): String? = call { Native.appInfo(it, address) }

    fun appEntries(address: String): String? = call { Native.appEntries(it, address) }

    fun appAnonymousId(address: String): String? = call { Native.appAnonymousId(it, address) }

    fun appSubmit(address: String, data: String, anonymous: Boolean): String? =
        call { Native.appSubmit(it, address, data, anonymous) }

    fun publishSite(key: String?, ownerless: Boolean, title: String, index: String, files: ByteArray, keepMetadata: Boolean): String? =
        call { Native.publishSite(it, key, ownerless, title, index, files, keepMetadata) }

    /** The latest lines, oldest first. */
    fun recentLines(): List<String> = synchronized(recent) { recent.toList() }

    fun addListener(l: Listener) {
        listeners.add(l)
    }

    fun removeListener(l: Listener) {
        listeners.remove(l)
    }

    /** Show a line as if the node had said it. */
    fun report(line: String) = say(line)

    private val radio = object : BleDriver.Node {
        override fun nextRadioCommand(timeoutMs: Int): ByteArray? = call { Native.nextRadioCommand(it, timeoutMs) }

        override fun radioEvent(event: ByteArray): Boolean = call { Native.radioEvent(it, event) } ?: false
    }

    /** [f] with the live node, or null if there isn't one. */
    private inline fun <T> call(f: (Long) -> T): T? {
        val r = lock.readLock()
        r.lock()
        try {
            val h = handle
            return if (h == 0L) null else f(h)
        } finally {
            r.unlock()
        }
    }

    private fun watch() {
        while (watching) {
            val line = call { Native.nextEvent(it, 500) } ?: continue
            // A new link key: Wi-Fi Direct changes its advert and group with it, as Bluetooth does.
            if (line.startsWith("New link key")) wifi?.let { w -> main.post { w.rotate() } }
            say(line)
        }
    }

    private fun say(line: String) {
        synchronized(recent) {
            recent.addLast(line)
            while (recent.size > KEEP_LINES) recent.removeFirst()
        }
        for (l in listeners) l.onLine(line)
    }
}
