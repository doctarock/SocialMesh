package org.socialmesh.android

/**
 * The SocialMesh node, in Rust (apps/mesh-mobile, built into libsocialmesh.so).
 * A node is a `Long` handle. Every call blocks and is safe from any thread.
 */
object Native {
    init {
        System.loadLibrary("socialmesh")
    }

    /** Open or create the node in [home] and start it. Throws on failure. */
    /** [passphrase]: if the keys are encrypted. Throws `LOCKED…` / `WRONG_PASSPHRASE…` when it's needed or wrong. */
    @JvmStatic external fun start(home: String, beacon: Boolean, lan: Boolean, passphrase: String?): Long

    /** Whether the keys in [home] are encrypted (asked before starting). */
    @JvmStatic external fun isLocked(home: String): Boolean

    /** Whether the running node's keys are encrypted. */
    @JvmStatic external fun isEncrypted(handle: Long): Boolean

    /** Set, change, or ([new] null) remove the passphrase; [current] must match one that's set. Throws. */
    @JvmStatic external fun setPassphrase(handle: Long, current: String?, new: String?)

    @JvmStatic external fun stop(handle: Long)

    /** Release the node: once, after [stop] and after the Bluetooth driver has stopped. */
    @JvmStatic external fun free(handle: Long)

    /** Next encoded command for the Bluetooth driver, or null after [timeoutMs]. */
    @JvmStatic external fun nextRadioCommand(handle: Long, timeoutMs: Int): ByteArray?

    /** Hand the node an encoded Bluetooth event. Blocks while the node catches up. */
    @JvmStatic external fun radioEvent(handle: Long, event: ByteArray): Boolean

    /** Publish a signed text post. Returns its id (hex). */
    @JvmStatic external fun publish(handle: Long, text: String): String?

    /** Newest posts as a JSON array of {id, author, mine, created_ms, body}. */
    @JvmStatic external fun feedJson(handle: Long, limit: Int): String?

    /** Next line worth showing the user, or null after [timeoutMs]. */
    @JvmStatic external fun nextEvent(handle: Long, timeoutMs: Int): String?

    /** Live links, "peer medium" per line. */
    @JvmStatic external fun links(handle: Long): String?

    /** "posting-id link-key" (short forms). */
    @JvmStatic external fun ids(handle: Long): String?

    /** The newest public post as sound: 16-bit mono PCM, 8 kHz. Throws if nothing is public. */
    @JvmStatic external fun soundOfNewest(handle: Long, fast: Boolean): ByteArray?

    /** Microphone audio (16-bit mono PCM at [rate]). Returns lines to show, newline-separated, or null. */
    @JvmStatic external fun hear(handle: Long, pcm: ByteArray, rate: Int): String?

    /** Forget partly heard sound. */
    @JvmStatic external fun stopHearing(handle: Long)

    /** Sites held here: JSON array of {address, short, title, version, files, have, size, ownerless}. */
    @JvmStatic external fun sitesJson(handle: Long): String?

    /** Queue a site's files for download. Returns its first page's path. Throws if the site isn't held. */
    @JvmStatic external fun siteWant(handle: Long, address: String): String?

    /** Files present and in total, as `have shl 32 or all`, or -1. */
    @JvmStatic external fun siteProgress(handle: Long, address: String): Long

    /** One file for the viewer, packed (see SiteActivity.unpack), or null. */
    @JvmStatic external fun siteFile(handle: Long, address: String, path: String): ByteArray?

    /** The `nth` of the newest public posts as sound (they take turns). */
    @JvmStatic external fun soundOfRecent(handle: Long, nth: Int, fast: Boolean): ByteArray?

    /** Someone nearby is playing a post right now. */
    @JvmStatic external fun soundBusy(handle: Long): Boolean

    /** `{saved: [{addr, id, last_seen_ms, linked}], found: [{addr, id, linked}]}`. */
    @JvmStatic external fun hostsJson(handle: Long): String?

    /** Save and connect to a host (`host[:port]` or a `mesh1:` invitation). Returns what happened. */
    @JvmStatic external fun addHost(handle: Long, input: String): String?

    @JvmStatic external fun removeHost(handle: Long, addr: String): Boolean

    /** `{title, address, version}` for an app's code. */
    @JvmStatic external fun appInfo(handle: Long, address: String): String?

    /** Entries sent to an app, as its code sees them (JSON array). */
    @JvmStatic external fun appEntries(handle: Long, address: String): String?

    /** The short ID this person's anonymous entries to an app are signed with. */
    @JvmStatic external fun appAnonymousId(handle: Long, address: String): String?

    /** Publish an entry the person agreed to (anonymously for this app, or signed as them). Returns its ID. */
    @JvmStatic external fun appSubmit(handle: Long, address: String, data: String, anonymous: Boolean): String?

    /** This device's site keys: JSON array of {key, address, short, title, version}. */
    @JvmStatic external fun mySitesJson(handle: Long): String?

    /**
     * Publish a site: a new version of the site under [key], a new site if [key] is null, or an
     * anonymous one if [ownerless]. [files] are packed (see PublishSiteActivity.pack). Throws with
     * a message starting "METADATA " for a file whose hidden details can't be removed.
     */
    @JvmStatic external fun publishSite(
        handle: Long,
        key: String?,
        ownerless: Boolean,
        title: String,
        index: String,
        files: ByteArray,
        keepMetadata: Boolean,
    ): String?

    /**
     * Post, or reply to [parent] (null: a new thread). [anonymous]: no name on a new post; on a
     * reply, this person's key for that thread only. [photos]: JPEG/PNG packed like publishSite's
     * files, or null. [outside]: also send a signed reply back where the post it answers came
     * from. Returns the post's ID; throws, with a message starting "NOT_AGREED" if the person
     * hasn't agreed to that yet.
     */
    @JvmStatic external fun post(
        handle: Long,
        text: String,
        parent: String?,
        anonymous: Boolean,
        photos: ByteArray?,
        outside: Boolean,
    ): String?

    /** [{address, short, name, about, threads, followed, mine, host, outlet}]; the last two may be null. */
    @JvmStatic external fun communitiesJson(handle: Long): String?

    /** A community's newest threads, as the feed gives posts. */
    @JvmStatic external fun communityThreads(handle: Long, address: String, limit: Int, all: Boolean): String?

    @JvmStatic external fun followCommunity(handle: Long, address: String, on: Boolean)

    /** Start a community. Returns its address; throws. */
    @JvmStatic external fun newCommunity(handle: Long, name: String, about: String): String?

    /** Start a thread in a community; [anonymous], [photos] and [outside] as for [post]. */
    @JvmStatic external fun startThread(
        handle: Long,
        address: String,
        title: String,
        text: String,
        anonymous: Boolean,
        photos: ByteArray?,
        outside: Boolean,
    ): String?

    /** Ask for a post sent outside to be deleted there. Throws. */
    @JvmStatic external fun withdraw(handle: Long, id: String)

    /** {"agreed", "by_default", "name", "notice"}: whether replies leave SocialMesh. */
    @JvmStatic external fun outsideJson(handle: Long): String?

    @JvmStatic external fun setOutside(handle: Long, agreed: Boolean, byDefault: Boolean, name: String)

    /** {"anonymous_as", "posts": [post with "depth", or {"id","depth","muted":true}]}. */
    @JvmStatic external fun thread(handle: Long, id: String): String?

    /** A post's photo, or null while it hasn't arrived (it's then queued to download). */
    @JvmStatic external fun photo(handle: Long, id: String, index: Int): ByteArray?

    /** Mute or unmute an author, by the feed's "author_id". */
    @JvmStatic external fun mute(handle: Long, author: String, on: Boolean)

    @JvmStatic external fun setHideOwnerless(handle: Long, on: Boolean)

    /** {"hide_ownerless": bool, "muted": [author id hex]}. */
    @JvmStatic external fun filtersJson(handle: Long): String?

    /** The short ID this person's anonymous replies in [id]'s thread show. */
    @JvmStatic external fun anonymousInThread(handle: Long, id: String): String?

    /** In a Wi-Fi Direct group with address [local]: accept links there. Returns the address bound; throws. */
    @JvmStatic external fun wifiListen(handle: Long, local: String): String?

    /** The Wi-Fi Direct group is gone: stop listening. */
    @JvmStatic external fun wifiStop(handle: Long)

    /** The group owner is at [address]: link to it (repeat every minute or so while in the group). */
    @JvmStatic external fun wifiPeer(handle: Long, address: String)
}
