package org.socialmesh.android

import android.app.Activity
import android.app.AlertDialog
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.ImageDecoder
import android.net.Uri
import android.text.InputType
import android.util.LruCache
import android.view.Gravity
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.widget.Button
import android.widget.CheckBox
import android.widget.EditText
import android.widget.HorizontalScrollView
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.io.DataOutputStream
import java.util.concurrent.Executors

/**
 * Photos: made ready to send (scaled down and re-encoded, which also drops
 * whatever the camera wrote into the file; the library strips again), and
 * loaded for showing.
 */
internal object Photos {
    /** Longest side of a photo as sent: plenty for a phone, small enough for Bluetooth. */
    private const val MAX_SIDE = 1600
    const val MAX = 4

    private val loader = Executors.newFixedThreadPool(2)
    private val cache = object : LruCache<String, Bitmap>(24 * 1024 * 1024) {
        override fun sizeOf(key: String, value: Bitmap) = value.byteCount
    }

    /** The photo at [uri], upright, at most [MAX_SIDE] on its longest side, as JPEG. Slow: off the main thread. */
    fun prepare(activity: Activity, uri: Uri): ByteArray {
        val source = ImageDecoder.createSource(activity.contentResolver, uri)
        // ImageDecoder applies the camera's rotation, so dropping EXIF doesn't leave it sideways.
        val bitmap = ImageDecoder.decodeBitmap(source) { decoder, info, _ ->
            val w = info.size.width
            val h = info.size.height
            val scale = MAX_SIDE.toFloat() / maxOf(w, h)
            if (scale < 1f) decoder.setTargetSize((w * scale).toInt().coerceAtLeast(1), (h * scale).toInt().coerceAtLeast(1))
            decoder.allocator = ImageDecoder.ALLOCATOR_SOFTWARE
        }
        val out = ByteArrayOutputStream()
        bitmap.compress(Bitmap.CompressFormat.JPEG, 85, out)
        bitmap.recycle()
        return out.toByteArray()
    }

    /** Packed for the library: `u16 0 | u32 len | bytes` each (the site files format, no names). */
    fun pack(photos: List<ByteArray>): ByteArray? {
        if (photos.isEmpty()) return null
        val out = ByteArrayOutputStream()
        DataOutputStream(out).use { d ->
            for (p in photos) {
                d.writeShort(0)
                d.writeInt(p.size)
                d.write(p)
            }
        }
        return out.toByteArray()
    }

    /** Decoded no wider than [width] pixels. */
    fun decode(bytes: ByteArray, width: Int): Bitmap? {
        val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeByteArray(bytes, 0, bytes.size, bounds)
        var sample = 1
        while (bounds.outWidth / (sample * 2) >= width) sample *= 2
        return BitmapFactory.decodeByteArray(bytes, 0, bytes.size, BitmapFactory.Options().apply { inSampleSize = sample })
    }

    /**
     * An image view for photo [index] of post [id], filled in the background. If the photo
     * hasn't arrived, a note says so (the library queues it; the screen refreshes when it lands).
     */
    fun view(activity: Activity, id: String, index: Int, size: Long, maxHeightDp: Int): View {
        val key = "$id/$index"
        val holder = LinearLayout(activity).apply { orientation = LinearLayout.VERTICAL }
        val image = ImageView(activity).apply {
            adjustViewBounds = true
            maxHeight = Ui.dp(activity, maxHeightDp)
            scaleType = ImageView.ScaleType.FIT_START
            contentDescription = "Photo"
        }
        val note = Ui.note(activity, "Photo · ${Ui.size(size)} · loading…")
        holder.addView(image, LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT).apply { topMargin = Ui.dp(activity, 8) })
        holder.addView(note)
        val width = activity.resources.displayMetrics.widthPixels
        val show = { b: Bitmap? ->
            if (b != null) {
                image.setImageBitmap(b)
                note.visibility = View.GONE
                image.setOnClickListener { full(activity, id, index) }
            } else {
                note.text = "Photo · ${Ui.size(size)} · on its way: it arrives from phones nearby"
            }
        }
        val cached = cache.get(key)
        if (cached != null) {
            show(cached)
        } else {
            loader.execute {
                val b = Mesh.photo(id, index)?.let { decode(it, width) }
                if (b != null) cache.put(key, b)
                activity.runOnUiThread { show(b) }
            }
        }
        return holder
    }

    /** The photo filling the screen; tap to close. */
    private fun full(activity: Activity, id: String, index: Int) {
        loader.execute {
            val bytes = Mesh.photo(id, index) ?: return@execute
            val metrics = activity.resources.displayMetrics
            val b = decode(bytes, maxOf(metrics.widthPixels, metrics.heightPixels)) ?: return@execute
            activity.runOnUiThread {
                val d = android.app.Dialog(activity, android.R.style.Theme_Black_NoTitleBar_Fullscreen)
                d.setContentView(
                    ImageView(activity).apply {
                        setImageBitmap(b)
                        scaleType = ImageView.ScaleType.FIT_CENTER
                        setOnClickListener { d.dismiss() }
                    },
                )
                d.show()
            }
        }
    }
}

/**
 * Writing a post or a reply: the text, up to four photos, and whether it
 * goes out with your name or anonymously. The activity forwards
 * [REQ_PHOTOS] results to [onPhotosPicked].
 */
internal class Composer(private val activity: Activity, private val onPosted: (String) -> Unit) {
    private val input = EditText(activity).apply {
        inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_MULTI_LINE or InputType.TYPE_TEXT_FLAG_CAP_SENTENCES
        minLines = 2
        maxLines = 8
        gravity = Gravity.TOP or Gravity.START
    }
    private val replyingTo = Ui.note(activity, "").apply { visibility = View.GONE }
    private val strip = LinearLayout(activity).apply { orientation = LinearLayout.HORIZONTAL }
    private val stripScroll = HorizontalScrollView(activity).apply {
        addView(strip)
        visibility = View.GONE
    }
    private val anonymous = CheckBox(activity).apply {
        text = "Anonymous"
        setOnCheckedChangeListener { _, _ -> explain() }
    }
    private val note = Ui.note(activity, "")
    private val photoButton = Button(activity).apply {
        text = "Photo"
        setOnClickListener { pick() }
    }
    private val postButton = Button(activity).apply {
        text = "Post"
        setOnClickListener { send() }
    }
    private val photos = mutableListOf<ByteArray>()

    /** The post replied to (null: a new thread), and the short ID an anonymous reply shows there. */
    private var parent: String? = null
    private var anonymousAs: String? = null

    val view: LinearLayout = Ui.card(activity).apply {
        addView(replyingTo)
        addView(input, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        addView(stripScroll, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        addView(
            LinearLayout(activity).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                addView(anonymous, LinearLayout.LayoutParams(0, WRAP_CONTENT, 1f))
                addView(photoButton)
                addView(postButton)
            },
            LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT),
        )
        addView(note)
    }

    init {
        replyTo(null, null, null)
    }

    /** Reply to [id] (by [who], for the label), or write a new post if null. */
    fun replyTo(id: String?, who: String?, anonymousAs: String?) {
        parent = id
        this.anonymousAs = anonymousAs
        input.hint = if (id == null) "Write a post" else "Write a reply"
        postButton.text = if (id == null) "Post" else "Reply"
        replyingTo.text = if (who != null) "Replying to $who" else ""
        replyingTo.visibility = if (who != null) View.VISIBLE else View.GONE
        explain()
    }

    fun focus() {
        input.requestFocus()
    }

    private fun explain() {
        note.text = when {
            !anonymous.isChecked -> "Signed by you. It reaches people as you meet them."
            parent == null ->
                "No name on it. It goes to another phone first and spreads from there, so it can't be traced to " +
                    "this one. It can't be withdrawn."
            else ->
                "Shown as Anonymous ${anonymousAs ?: ""}: the same name for all your replies in this thread, and a " +
                    "different one in every other thread. Sent by way of another phone."
        }
    }

    private fun pick() {
        if (photos.size >= Photos.MAX) {
            toast("At most ${Photos.MAX} photos in a post.")
            return
        }
        val i = Intent(Intent.ACTION_GET_CONTENT).setType("image/*").addCategory(Intent.CATEGORY_OPENABLE)
            .putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
        activity.startActivityForResult(Intent.createChooser(i, "Add a photo"), REQ_PHOTOS)
    }

    fun onPhotosPicked(data: Intent?) {
        val uris = mutableListOf<Uri>()
        data?.clipData?.let { c -> for (i in 0 until c.itemCount) uris += c.getItemAt(i).uri }
        if (uris.isEmpty()) data?.data?.let { uris += it }
        if (uris.isEmpty()) return
        val room = Photos.MAX - photos.size
        if (uris.size > room) toast("At most ${Photos.MAX} photos in a post; added the first $room.")
        Thread {
            val ready = uris.take(room).mapNotNull { uri ->
                try {
                    Photos.prepare(activity, uri)
                } catch (e: Exception) {
                    activity.runOnUiThread { toast("Couldn't read that photo: ${e.message}") }
                    null
                }
            }
            activity.runOnUiThread {
                photos += ready
                showStrip()
            }
        }.start()
    }

    private fun showStrip() {
        strip.removeAllViews()
        val side = Ui.dp(activity, 72)
        photos.forEachIndexed { i, bytes ->
            strip.addView(
                ImageView(activity).apply {
                    setImageBitmap(Photos.decode(bytes, side))
                    scaleType = ImageView.ScaleType.CENTER_CROP
                    contentDescription = "Photo ${i + 1}; tap to remove"
                    setOnClickListener {
                        photos.removeAt(i)
                        showStrip()
                    }
                },
                LinearLayout.LayoutParams(side, side).apply { setMargins(0, Ui.dp(activity, 6), Ui.dp(activity, 6), 0) },
            )
        }
        stripScroll.visibility = if (photos.isEmpty()) View.GONE else View.VISIBLE
        photoButton.text = if (photos.isEmpty()) "Photo" else "Photo (${photos.size})"
    }

    private fun send() {
        val text = input.text.toString().trim()
        if (text.isEmpty() && photos.isEmpty()) {
            input.error = "Write something first"
            return
        }
        if (!Mesh.running) {
            toast("Start SocialMesh to post.")
            return
        }
        val anon = anonymous.isChecked
        if (anon && parent == null) {
            AlertDialog.Builder(activity)
                .setTitle("Post anonymously?")
                .setMessage("No one can tell who wrote it, including you later: it can't be edited or withdrawn.")
                .setPositiveButton("Post") { _, _ -> sendNow(text, true) }
                .setNegativeButton("Cancel", null)
                .show()
        } else {
            sendNow(text, anon)
        }
    }

    private fun sendNow(text: String, anon: Boolean) {
        val packed = Photos.pack(photos)
        val parent = parent
        postButton.isEnabled = false
        Thread {
            val r = try {
                Result.success(Mesh.post(text, parent, anon, packed))
            } catch (e: RuntimeException) {
                Result.failure(e)
            }
            activity.runOnUiThread {
                postButton.isEnabled = true
                r.onSuccess { id ->
                    if (id == null) {
                        toast("Start SocialMesh to post.")
                        return@onSuccess
                    }
                    input.setText("")
                    photos.clear()
                    showStrip()
                    anonymous.isChecked = false
                    toast(if (anon) "Sent anonymously: it appears once it's spread" else "Posted")
                    onPosted(id)
                }.onFailure { e -> toast("Not posted: ${e.message}") }
            }
        }.start()
    }

    private fun toast(s: String) = Toast.makeText(activity, s, Toast.LENGTH_LONG).show()

    companion object {
        const val REQ_PHOTOS = 40
    }
}

/** A post as a card: who and when, the text, photos, replies; long press for copy and mute. */
internal object PostViews {
    fun who(p: JSONObject, anonymousAs: String? = null): String = when {
        p.optBoolean("mine") && anonymousAs != null && p.optString("author") == anonymousAs -> "You (Anonymous $anonymousAs)"
        p.optBoolean("mine") -> "You"
        p.isNull("author") -> "Anonymous"
        else -> p.getString("author")
    }

    fun card(
        activity: Activity,
        p: JSONObject,
        anonymousAs: String? = null,
        allPhotos: Boolean = false,
        onTap: (() -> Unit)?,
        onChanged: () -> Unit,
    ): LinearLayout {
        val id = p.getString("id")
        val c = Ui.card(activity, onClick = onTap, onLongClick = { actions(activity, p, onChanged) })
        val replies = p.optInt("replies")
        c.addView(Ui.note(activity, "${who(p, anonymousAs)} · ${Ui.ago(p.getLong("created_ms"))}"))
        val body = p.optString("body")
        if (body.isNotEmpty()) c.addView(Ui.text(activity, body, 16f))
        val photos = p.optJSONArray("photos")
        if (photos != null) {
            val shown = if (allPhotos) photos.length() else minOf(1, photos.length())
            for (i in 0 until shown) {
                c.addView(Photos.view(activity, id, i, photos.getJSONObject(i).optLong("size"), if (allPhotos) 360 else 220))
            }
            if (photos.length() > shown) c.addView(Ui.note(activity, "+${photos.length() - shown} more photo${if (photos.length() - shown == 1) "" else "s"}"))
        }
        if (onTap != null) {
            c.addView(
                Ui.note(activity, if (replies == 0) "Reply" else "$replies repl${if (replies == 1) "y" else "ies"} · Reply").apply {
                    setTextColor(Ui.accent(activity))
                    setPadding(0, Ui.dp(activity, 8), 0, 0)
                },
            )
        }
        return c
    }

    /** Long press: copy the text; mute the author (unless it's you, or there's no author). */
    private fun actions(activity: Activity, p: JSONObject, onChanged: () -> Unit) {
        val items = mutableListOf("Copy text" to { Ui.copy(activity, "Post", p.optString("body")) })
        val author = if (p.isNull("author_id")) null else p.optString("author_id")
        if (author != null && !p.optBoolean("mine")) {
            items += "Mute ${p.getString("author")}" to {
                AlertDialog.Builder(activity)
                    .setTitle("Mute ${p.getString("author")}?")
                    .setMessage(
                        "You won't see their posts, and their replies show as muted. Only on this phone: they " +
                            "aren't told, and their posts still pass through it to others. Unmute from the menu.",
                    )
                    .setPositiveButton("Mute") { _, _ ->
                        Mesh.mute(author, true)
                        onChanged()
                    }
                    .setNegativeButton("Cancel", null)
                    .show()
            }
        }
        AlertDialog.Builder(activity)
            .setItems(items.map { it.first }.toTypedArray()) { _, which -> items[which].second() }
            .show()
    }

    /** A muted reply keeps its place in the thread. */
    fun muted(activity: Activity): TextView = Ui.note(activity, "A reply from someone you muted")

    /** Menu: who's muted (tap to unmute). */
    fun mutedList(activity: Activity, onChanged: () -> Unit) {
        val muted = Mesh.filtersJson()?.let { JSONObject(it).optJSONArray("muted") }
        if (muted == null || muted.length() == 0) {
            Toast.makeText(activity, "No one is muted.", Toast.LENGTH_SHORT).show()
            return
        }
        val ids = (0 until muted.length()).map { muted.getString(it) }
        // The short form people see: the first four bytes after the format byte.
        val labels = ids.map { it.drop(2).take(8).uppercase() }.toTypedArray()
        AlertDialog.Builder(activity)
            .setTitle("Muted (tap to unmute)")
            .setItems(labels) { _, which ->
                Mesh.mute(ids[which], false)
                onChanged()
                Toast.makeText(activity, "Unmuted ${labels[which]}", Toast.LENGTH_SHORT).show()
            }
            .setNegativeButton("Close", null)
            .show()
    }
}
