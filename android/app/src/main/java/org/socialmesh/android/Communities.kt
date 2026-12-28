package org.socialmesh.android

import android.app.Activity
import android.app.AlertDialog
import android.content.Context
import android.content.Intent
import android.os.Bundle
import android.text.InputType
import android.view.MenuItem
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.Toast
import org.json.JSONArray
import org.json.JSONObject

/** Communities this phone holds: followed ones first. Tap to open; long-press to copy the address. */
class CommunitiesActivity : Activity() {
    private lateinit var list: LinearLayout
    private val listener = Mesh.Listener { line -> if (line.startsWith("New ")) runOnUiThread { refresh() } }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        title = "Communities"
        actionBar?.setDisplayHomeAsUpEnabled(true)
        val crumbs = Crumbs.view(this)
        Crumbs.set(crumbs, listOf(Crumbs.Crumb("SocialMesh", Crumbs.home(this)), Crumbs.Crumb("Communities", null)))
        list = Ui.column(this)
        val start = Button(this).apply {
            text = "Start a community"
            setOnClickListener { startCommunity() }
        }
        setContentView(
            LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                addView(crumbs, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
                addView(ScrollView(this@CommunitiesActivity).apply { addView(list) }, LinearLayout.LayoutParams(MATCH_PARENT, 0, 1f))
                addView(
                    LinearLayout(this@CommunitiesActivity).apply {
                        val p = Ui.dp(this@CommunitiesActivity, 12)
                        setPadding(p, 0, p, p)
                        addView(start, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
                    },
                )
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

    private fun refresh() {
        list.removeAllViews()
        val json = Mesh.communitiesJson()
        if (json == null) {
            list.addView(Ui.note(this, "Start SocialMesh to see communities."))
            return
        }
        val a = JSONArray(json)
        val all = (0 until a.length()).map { a.getJSONObject(it) }
        list.addView(Ui.note(this, "Threads with titles, on one subject. Follow a community to see its threads with your posts."))
        val (followed, others) = all.partition { it.getBoolean("followed") }
        if (followed.isNotEmpty()) {
            list.addView(Ui.heading(this, "Followed"))
            for (c in followed) list.addView(card(c))
        }
        list.addView(Ui.heading(this, if (followed.isEmpty()) "Communities" else "Others"))
        if (others.isEmpty()) {
            list.addView(Ui.note(this, "None yet. They arrive from phones and computers nearby, like posts."))
        }
        for (c in others) list.addView(card(c))
    }

    private fun card(c: JSONObject): LinearLayout {
        val address = c.getString("address")
        val n = c.getInt("threads")
        val from = if (c.isNull("host")) "" else " · copied from ${c.getString("host")}"
        val mine = if (c.getBoolean("mine")) " · yours" else ""
        return Ui.card(
            this,
            onClick = { CommunityActivity.open(this, address) },
            onLongClick = { Ui.copy(this, "Address", "community:$address") },
        ).apply {
            addView(Ui.text(this@CommunitiesActivity, c.getString("name"), 17f, bold = true))
            addView(Ui.note(this@CommunitiesActivity, "$n thread${if (n == 1) "" else "s"} · ${c.getString("short")}$from$mine"))
        }
    }

    private fun startCommunity() {
        if (!Mesh.running) {
            Toast.makeText(this, "Start SocialMesh first.", Toast.LENGTH_LONG).show()
            return
        }
        val name = EditText(this).apply {
            hint = "Name"
            isSingleLine = true
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_CAP_SENTENCES
        }
        val about = EditText(this).apply {
            hint = "What it's about, and any rules"
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_MULTI_LINE or InputType.TYPE_TEXT_FLAG_CAP_SENTENCES
        }
        AlertDialog.Builder(this)
            .setTitle("Start a community")
            .setMessage("Anyone can post in it. You can change its description; you can't delete other people's posts.")
            .setView(
                LinearLayout(this).apply {
                    orientation = LinearLayout.VERTICAL
                    val p = Ui.dp(this@CommunitiesActivity, 20)
                    setPadding(p, Ui.dp(this@CommunitiesActivity, 8), p, 0)
                    addView(name)
                    addView(about)
                },
            )
            .setPositiveButton("Start") { _, _ ->
                try {
                    Mesh.newCommunity(name.text.toString(), about.text.toString())?.let { CommunityActivity.open(this, it) }
                } catch (e: RuntimeException) {
                    Toast.makeText(this, "Not started: ${e.message}", Toast.LENGTH_LONG).show()
                }
            }
            .setNegativeButton("Cancel", null)
            .show()
    }
}

/** One community: what it is, follow or not, starting a thread, and its threads. */
class CommunityActivity : Activity() {
    private lateinit var address: String
    private lateinit var crumbs: android.widget.TextView
    private lateinit var about: LinearLayout
    private lateinit var list: LinearLayout
    private lateinit var composer: Composer
    private lateinit var follow: Button
    private var followed = false
    private var showHidden = false
    private var ready = false
    private val listener = Mesh.Listener { line ->
        if (line.startsWith("New ") || line.startsWith("Downloaded")) runOnUiThread { refresh() }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        address = intent.getStringExtra(EXTRA_ADDRESS) ?: return finish()
        title = "Community"
        actionBar?.setDisplayHomeAsUpEnabled(true)
        crumbs = Crumbs.view(this)
        val column = Ui.column(this)
        about = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        follow = Button(this).apply {
            setOnClickListener {
                Mesh.followCommunity(address, !followed)
                refresh()
            }
        }
        composer = Composer(this) { refresh() }
        list = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        column.addView(about, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        column.addView(follow, LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT))
        column.addView(composer.view)
        column.addView(list, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        setContentView(
            LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                addView(crumbs, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
                addView(ScrollView(this@CommunityActivity).apply { addView(column) }, LinearLayout.LayoutParams(MATCH_PARENT, 0, 1f))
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
        about.removeAllViews()
        list.removeAllViews()
        val all = Mesh.communitiesJson()?.let { JSONArray(it) }
        val c = all?.let { a -> (0 until a.length()).map { a.getJSONObject(it) }.find { it.getString("address") == address } }
        if (c == null) {
            about.addView(Ui.note(this, if (all == null) "Start SocialMesh to see this community." else "This community isn't on this phone."))
            return
        }
        val name = c.getString("name")
        Crumbs.set(
            crumbs,
            listOf(
                Crumbs.Crumb("SocialMesh", Crumbs.home(this)),
                Crumbs.Crumb("Communities") {
                    startActivity(
                        Intent(this, CommunitiesActivity::class.java)
                            .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP),
                    )
                },
                Crumbs.Crumb(name, null),
            ),
        )
        about.addView(Ui.text(this, name, 20f, bold = true))
        val text = c.getString("about")
        if (text.isNotBlank()) about.addView(Ui.text(this, text))
        followed = c.getBoolean("followed")
        follow.text = if (followed) "Following · stop" else "Follow"
        if (!ready) {
            ready = true // once: refreshing mustn't change what's being written
            composer.threadsIn(address, if (c.isNull("outlet")) null else c.getString("outlet"))
        }
        val threads = JSONArray(Mesh.communityThreads(address, 100, showHidden) ?: "[]")
        list.addView(Ui.heading(this, "Threads"))
        if (threads.length() == 0) list.addView(Ui.note(this, "None yet."))
        for (i in 0 until threads.length()) {
            val p = threads.getJSONObject(i)
            val id = p.getString("id")
            list.addView(PostViews.card(this, p, onTap = { ThreadActivity.open(this, id) }, onChanged = { refresh() }))
        }
        // Hiding is the community's suggestion: the reader decides.
        val hidden = c.getInt("hidden")
        if (hidden > 0) {
            list.addView(
                Button(this).apply {
                    this.text = if (showHidden) "Hide what the community hides" else "Show $hidden hidden by the community"
                    setOnClickListener {
                        showHidden = !showHidden
                        refresh()
                    }
                },
                LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT),
            )
        }
    }

    companion object {
        private const val EXTRA_ADDRESS = "address"

        fun open(context: Context, address: String) {
            context.startActivity(Intent(context, CommunityActivity::class.java).putExtra(EXTRA_ADDRESS, address))
        }
    }
}
