package org.socialmesh.android

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.os.Bundle
import android.view.MenuItem
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.widget.LinearLayout
import android.widget.ScrollView
import org.json.JSONObject

/**
 * A post and its replies, nested. Tap a post to reply to it (the post at the
 * top, by default); the box at the bottom writes the reply, with your name
 * or as this thread's Anonymous.
 */
class ThreadActivity : Activity() {
    private lateinit var id: String
    private lateinit var list: LinearLayout
    private lateinit var composer: Composer
    private lateinit var scroll: ScrollView
    private var anonymousAs: String? = null
    private val listener = Mesh.Listener { line ->
        if (line.startsWith("New ") || line.startsWith("Downloaded")) runOnUiThread { refresh() }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        id = intent.getStringExtra(EXTRA_ID) ?: return finish()
        title = "Thread"
        actionBar?.setDisplayHomeAsUpEnabled(true)
        val crumbs = Crumbs.view(this)
        Crumbs.set(crumbs, listOf(Crumbs.Crumb("SocialMesh", Crumbs.home(this)), Crumbs.Crumb("Thread", null)))

        val column = Ui.column(this)
        list = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        column.addView(list, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        composer = Composer(this) { refresh() }
        column.addView(composer.view)
        scroll = ScrollView(this).apply { addView(column) }
        setContentView(
            LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                addView(crumbs, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
                addView(scroll, LinearLayout.LayoutParams(MATCH_PARENT, 0, 1f))
            },
        )
    }

    override fun onStart() {
        super.onStart()
        Mesh.addListener(listener)
        refresh()
    }

    override fun onStop() {
        Mesh.removeListener(listener)
        super.onStop()
    }

    override fun onOptionsItemSelected(item: MenuItem): Boolean {
        if (item.itemId == android.R.id.home) {
            finish()
            return true
        }
        return super.onOptionsItemSelected(item)
    }

    @Deprecated("Activity result API: this app uses the platform Activity")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        if (requestCode == Composer.REQ_PHOTOS && resultCode == RESULT_OK) composer.onPhotosPicked(data)
        @Suppress("DEPRECATION")
        super.onActivityResult(requestCode, resultCode, data)
    }

    private fun refresh() {
        list.removeAllViews()
        val json = try {
            Mesh.thread(id)
        } catch (e: RuntimeException) {
            list.addView(Ui.note(this, "This post isn't on this phone: ${e.message}"))
            return
        }
        if (json == null) {
            list.addView(Ui.note(this, "Start SocialMesh to see this thread."))
            return
        }
        val t = JSONObject(json)
        val first = anonymousAs == null
        anonymousAs = t.optString("anonymous_as")
        val posts = t.getJSONArray("posts")
        val step = Ui.dp(this, 14)
        for (i in 0 until posts.length()) {
            val p = posts.getJSONObject(i)
            val depth = p.optInt("depth")
            val view = if (p.optBoolean("muted")) {
                Ui.card(this).apply { addView(PostViews.muted(this@ThreadActivity)) }
            } else if (p.optBoolean("removed")) {
                Ui.card(this).apply { addView(PostViews.removed(this@ThreadActivity)) }
            } else {
                PostViews.card(this, p, anonymousAs, allPhotos = true, onTap = null, onChanged = { refresh() }).apply {
                    setOnClickListener { replyTo(p) }
                }
            }
            (view.layoutParams as? LinearLayout.LayoutParams)?.leftMargin = step * minOf(depth, 4)
            list.addView(view)
            if (i == 0 && first) composer.replyTo(p.getString("id"), null, anonymousAs, outlet(p))
        }
        if (posts.length() > 1) {
            list.addView(Ui.note(this, "Tap a post to reply to it."), 1)
        }
    }

    private fun outlet(p: JSONObject): String? = if (p.isNull("outlet")) null else p.getString("outlet")

    private fun replyTo(p: JSONObject) {
        composer.replyTo(p.getString("id"), PostViews.who(p, anonymousAs), anonymousAs, outlet(p))
        composer.focus()
        scroll.post { scroll.fullScroll(ScrollView.FOCUS_DOWN) }
    }

    companion object {
        private const val EXTRA_ID = "id"

        fun open(context: Context, id: String) {
            context.startActivity(Intent(context, ThreadActivity::class.java).putExtra(EXTRA_ID, id))
        }
    }
}
