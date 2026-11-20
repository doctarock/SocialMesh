package org.socialmesh.android

import android.Manifest
import android.annotation.SuppressLint
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.net.wifi.p2p.WifiP2pConfig
import android.net.wifi.p2p.WifiP2pGroup
import android.net.wifi.p2p.WifiP2pInfo
import android.net.wifi.p2p.WifiP2pManager
import android.net.wifi.p2p.nsd.WifiP2pDnsSdServiceInfo
import android.net.wifi.p2p.nsd.WifiP2pDnsSdServiceRequest
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.util.Log
import java.security.SecureRandom
import java.util.concurrent.Executors

/**
 * Wi-Fi Direct: phones nearby link over Wi-Fi with no router, much faster
 * than Bluetooth (photos, sites).
 *
 * Each phone advertises a SocialMesh service by Wi-Fi Direct service
 * discovery with a random token, nothing else. When phones see each other,
 * the one with the smallest token forms a group with a random name and
 * passphrase and adds both to its advert; the others join with them, which
 * needs no "accept" prompt on either phone. Joining a group that's already
 * advertised always wins over forming a new one, so phones gather into one
 * group around its owner. Once in, it's plain IP: the owner's node listens
 * on the group address and members dial it ([Native.wifiPeer]).
 *
 * The group's passphrase is in the advert in the clear. That's deliberate:
 * it isn't what protects anything. Every link is encrypted by the node
 * itself, as on every other medium; the passphrase only lets phones join
 * without a prompt.
 *
 * Token, group name and passphrase are new every run and whenever the link
 * key changes (the group is closed and formed again), like the Bluetooth
 * advert. What it can't hide: Android shows this phone's Wi-Fi Direct name
 * (Settings → Wi-Fi → Wi-Fi Direct) to anyone scanning nearby while it's on.
 */
@SuppressLint("MissingPermission") // checked by allowed() before anything runs
internal class WifiDirect(private val context: Context, private val say: (String) -> Unit) {
    private val main = Handler(Looper.getMainLooper())
    /** Native calls, off the main thread, in order. */
    private val native = Executors.newSingleThreadExecutor { Thread(it, "mesh-wifi") }
    private val random = SecureRandom()
    private val manager: WifiP2pManager? = context.getSystemService(WifiP2pManager::class.java)
    private var channel: WifiP2pManager.Channel? = null

    private var running = false
    private var enabled = false
    private var token = newToken()

    /** The group this phone owns ("name" to "passphrase"), while it owns one. */
    private var owned: Pair<String, String>? = null
    /** In a group (owner or member). */
    private var grouped = false
    /** The owner's address while this phone is a member. */
    private var ownerAddress: String? = null
    /** Joining or forming is in flight: don't start another. */
    private var busy = false
    private var advertised: Map<String, String>? = null

    private val receiver = object : BroadcastReceiver() {
        override fun onReceive(c: Context, intent: Intent) {
            when (intent.action) {
                WifiP2pManager.WIFI_P2P_STATE_CHANGED_ACTION -> {
                    val on = intent.getIntExtra(WifiP2pManager.EXTRA_WIFI_STATE, 0) == WifiP2pManager.WIFI_P2P_STATE_ENABLED
                    if (on != enabled) {
                        enabled = on
                        if (on) begin() else lost()
                        say(if (on) "Wi-Fi Direct on" else "Wi-Fi Direct off (Wi-Fi is off)")
                    }
                }
                WifiP2pManager.WIFI_P2P_CONNECTION_CHANGED_ACTION -> checkGroup()
            }
        }
    }

    private val tick = object : Runnable {
        override fun run() {
            if (!running) return
            if (enabled) {
                discover()
                ownerAddress?.let { a -> native.execute { Mesh.wifiPeer(a) } }
            }
            // Looking costs battery: often while alone, rarely once in a group.
            main.postDelayed(this, if (grouped) 120_000L else 30_000L)
        }
    }

    /** Start (main thread). Does nothing without Wi-Fi Direct hardware or permission. */
    fun start() {
        if (running) return
        val m = manager
        if (m == null || !context.packageManager.hasSystemFeature(PackageManager.FEATURE_WIFI_DIRECT)) {
            say("This phone has no Wi-Fi Direct.")
            return
        }
        if (!allowed(context)) {
            say("Wi-Fi Direct needs the nearby devices permission.")
            return
        }
        channel = m.initialize(context, Looper.getMainLooper()) { channel = null }
        running = true
        // The advert is the instance name: a query for the service type returns it straight
        // away, where the TXT record would take a second query per phone.
        m.setDnsSdResponseListeners(channel, { instance, _, _ -> parse(instance)?.let(::heard) }, null)
        val filter = IntentFilter().apply {
            addAction(WifiP2pManager.WIFI_P2P_STATE_CHANGED_ACTION)
            addAction(WifiP2pManager.WIFI_P2P_CONNECTION_CHANGED_ACTION)
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            context.registerReceiver(receiver, filter, Context.RECEIVER_NOT_EXPORTED)
        } else {
            context.registerReceiver(receiver, filter)
        }
        // The state broadcast is sticky: it arrives straight away and calls begin().
        main.postDelayed(tick, 5_000L)
    }

    /** Stop (main thread): leave the group, stop advertising. */
    fun stop() {
        if (!running) return
        running = false
        main.removeCallbacks(tick)
        try {
            context.unregisterReceiver(receiver)
        } catch (e: IllegalArgumentException) {
        }
        val m = manager
        val c = channel
        if (m != null && c != null) {
            m.clearServiceRequests(c, null)
            m.clearLocalServices(c, null)
            m.stopPeerDiscovery(c, null)
            if (grouped) m.removeGroup(c, null)
            c.close()
        }
        channel = null
        lost()
        native.execute { Mesh.wifiStop() }
    }

    /** The link key changed: a new token, and the old group closed, so nothing ties the two together. */
    fun rotate() {
        if (!running) return
        token = newToken()
        val m = manager
        val c = channel
        if (grouped && m != null && c != null) m.removeGroup(c, null)
        lost()
        advertise()
    }

    private fun begin() {
        val m = manager ?: return
        val c = channel ?: return
        m.clearServiceRequests(c, null)
        m.addServiceRequest(c, WifiP2pDnsSdServiceRequest.newInstance(SERVICE), null)
        advertise()
        checkGroup()
        discover()
    }

    private fun lost() {
        owned = null
        grouped = false
        ownerAddress = null
        busy = false
    }

    private fun discover() {
        val m = manager ?: return
        val c = channel ?: return
        // Some phones answer service queries only while discoverable: look for peers too.
        m.discoverPeers(c, object : WifiP2pManager.ActionListener {
            override fun onSuccess() {}
            override fun onFailure(reason: Int) {
                Log.d(TAG, "discoverPeers failed: $reason")
            }
        })
        m.discoverServices(c, object : WifiP2pManager.ActionListener {
            override fun onSuccess() {
                Log.d(TAG, "Wi-Fi Direct: looking (token $token, grouped $grouped)")
            }
            override fun onFailure(reason: Int) {
                Log.d(TAG, "discoverServices failed: $reason")
                // On Android 12 and older, Wi-Fi Direct discovery also needs location turned on.
                if (reason == WifiP2pManager.ERROR && Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) {
                    say("Wi-Fi Direct can't look for phones: is Location on?")
                }
            }
        })
    }

    /** Advertise the token, and the group's name and passphrase while this phone owns one. */
    private fun advertise() {
        val m = manager ?: return
        val c = channel ?: return
        val txt = mutableMapOf("v" to "1", "t" to token)
        owned?.let { (name, pass) ->
            txt["n"] = name
            txt["p"] = pass
        }
        if (txt == advertised) return
        advertised = txt
        m.clearLocalServices(c, object : WifiP2pManager.ActionListener {
            override fun onSuccess() {
                val info = WifiP2pDnsSdServiceInfo.newInstance(encode(txt), SERVICE, mapOf("v" to "1"))
                m.addLocalService(c, info, object : WifiP2pManager.ActionListener {
                    override fun onSuccess() {
                        Log.d(TAG, "Wi-Fi Direct: advertising ${txt.keys}")
                    }
                    override fun onFailure(reason: Int) {
                        Log.d(TAG, "addLocalService failed: $reason")
                        advertised = null
                    }
                })
            }
            override fun onFailure(reason: Int) {
                advertised = null
            }
        })
    }

    /** `sm1_<token>[_<group name>_<passphrase>]`: tokens and passphrases are letters and digits. */
    private fun encode(a: Map<String, String>): String =
        listOfNotNull("sm1", a["t"], a["n"], a["p"]).joinToString("_")

    private fun parse(instance: String?): Map<String, String>? {
        val f = instance?.split('_') ?: return null
        if (f.size < 2 || f[0] != "sm1") return null
        val m = mutableMapOf("v" to "1", "t" to f[1])
        if (f.size >= 4) {
            m["n"] = f[2]
            m["p"] = f[3]
        }
        return m
    }

    /** Another phone's advert. */
    private fun heard(txt: Map<String, String>) {
        Log.d(TAG, "Wi-Fi Direct: heard ${txt["t"]} group=${txt.containsKey("n")} (busy $busy, grouped $grouped)")
        if (!running || txt["v"] != "1") return
        val theirs = txt["t"] ?: return
        if (theirs == token || busy) return
        val name = txt["n"]
        val pass = txt["p"]
        val m = manager ?: return
        val c = channel ?: return
        when {
            // They own a group: join it, unless already in one. Two owners: the one with the
            // larger token gives its group up and joins, if nobody is in it yet.
            name != null && pass != null && valid(name, pass) -> {
                if (owned != null) {
                    if (token < theirs || !ownerAlone) return
                    busy = true
                    m.removeGroup(c, null)
                    lost()
                    advertise()
                    main.postDelayed({ join(name, pass) }, 2_000L)
                } else if (!grouped) {
                    join(name, pass)
                }
            }
            // Neither has a group: the smaller token forms one.
            !grouped && token < theirs -> form()
        }
    }

    /** Whether the group this phone owns has no one else in it yet. */
    private var ownerAlone = true

    private fun form() {
        val m = manager ?: return
        val c = channel ?: return
        val name = "DIRECT-" + alnum(2) + "-SM" + alnum(6)
        val pass = alnum(16)
        val config = WifiP2pConfig.Builder()
            .setNetworkName(name)
            .setPassphrase(pass)
            .enablePersistentMode(false)
            .build()
        busy = true
        m.createGroup(c, config, object : WifiP2pManager.ActionListener {
            override fun onSuccess() {
                busy = false
                owned = name to pass
                ownerAlone = true
                advertise()
            }
            override fun onFailure(reason: Int) {
                busy = false
                Log.d(TAG, "createGroup failed: $reason")
            }
        })
    }

    private fun join(name: String, pass: String) {
        val m = manager ?: return
        val c = channel ?: return
        val config = WifiP2pConfig.Builder()
            .setNetworkName(name)
            .setPassphrase(pass)
            .enablePersistentMode(false)
            .build()
        busy = true
        m.connect(c, config, object : WifiP2pManager.ActionListener {
            override fun onSuccess() {
                // Done when the connection broadcast says the group formed.
                main.postDelayed({ busy = false }, 30_000L)
            }
            override fun onFailure(reason: Int) {
                busy = false
                Log.d(TAG, "connect failed: $reason")
            }
        })
    }

    /** What the group looks like now; tell the node. */
    private fun checkGroup() {
        val m = manager ?: return
        val c = channel ?: return
        m.requestConnectionInfo(c) { info: WifiP2pInfo? ->
            if (info == null || !info.groupFormed || info.groupOwnerAddress == null) {
                if (grouped) say("Left the Wi-Fi Direct group")
                val wasOwner = owned != null
                lost()
                native.execute { Mesh.wifiStop() }
                if (wasOwner) advertise()
                return@requestConnectionInfo
            }
            val address = info.groupOwnerAddress.hostAddress ?: return@requestConnectionInfo
            busy = false
            val fresh = !grouped
            grouped = true
            if (info.isGroupOwner) {
                ownerAddress = null
                m.requestGroupInfo(c) { g: WifiP2pGroup? ->
                    ownerAlone = (g?.clientList?.size ?: 0) == 0
                    // A group this phone owns but didn't form here (left over): adopt its name.
                    if (owned == null && g != null && g.passphrase != null) owned = g.networkName to g.passphrase
                    advertise()
                }
                native.execute {
                    try {
                        Mesh.wifiListen(address)
                    } catch (e: RuntimeException) {
                        say("Wi-Fi Direct: couldn't listen: ${e.message}")
                    }
                }
                if (fresh) say("Formed a Wi-Fi Direct group")
            } else {
                ownerAddress = address
                native.execute { Mesh.wifiStop() }
                native.execute { Mesh.wifiPeer(address) }
                if (fresh) say("Joined a Wi-Fi Direct group")
            }
        }
    }

    private fun newToken(): String = alnum(12)

    private fun alnum(n: Int): String {
        val chars = "abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789"
        return String(CharArray(n) { chars[random.nextInt(chars.length)] })
    }

    /** What Android accepts for a group: "DIRECT-xy" name, 8–63 character passphrase. */
    private fun valid(name: String, pass: String): Boolean =
        name.startsWith("DIRECT-") && name.length in 9..32 && pass.length in 8..63

    companion object {
        private const val TAG = "SocialMesh"
        private const val SERVICE = "_socialmesh._tcp"

        /** To ask for. Android 12 asks for both locations together; Wi-Fi Direct needs the precise one. */
        fun permissions(): List<String> = when {
            Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU -> listOf(Manifest.permission.NEARBY_WIFI_DEVICES)
            else -> listOf(Manifest.permission.ACCESS_FINE_LOCATION, Manifest.permission.ACCESS_COARSE_LOCATION)
        }

        fun allowed(context: Context): Boolean = context.checkSelfPermission(
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) Manifest.permission.NEARBY_WIFI_DEVICES
            else Manifest.permission.ACCESS_FINE_LOCATION,
        ) == PackageManager.PERMISSION_GRANTED

        private const val PREFS = "socialmesh"
        private const val KEY = "wifi_direct"

        /** The person's choice; on unless turned off. */
        fun wanted(context: Context): Boolean =
            context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getBoolean(KEY, true)

        fun setWanted(context: Context, on: Boolean) {
            context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit().putBoolean(KEY, on).apply()
        }
    }
}
