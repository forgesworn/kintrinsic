package org.forgesworn.mycharter.web

/**
 * Saving a guardian key backup through the system document picker, for the
 * page's "Download" in this shell: a WebView saves nothing for an
 * `<a download>`, so the page used to record a backup that never existed.
 *
 * The page calls [begin], then polls [stateJson] until the phase is `saved`,
 * `cancelled` or `failed`; it records the backup only on `saved`, which is
 * reported once the bytes are written. The text is held only until then, and
 * cleared on every outcome. A picker whose answer never comes back (the
 * activity was recreated, the process killed) fails after [PICK_TIMEOUT_MS]
 * rather than leaving the saver "picking" for ever. [U] is the picked
 * document's handle (a `Uri` in the app), kept generic so this runs in a
 * plain unit test.
 */
class BackupSaver<U>(
    /** Opens the picker for a new document with this suggested name. */
    private val launch: (suggestedName: String) -> Unit,
    /** Writes the bytes to the picked document, throwing on any failure. */
    private val write: (doc: U, bytes: ByteArray) -> Unit,
    /** Deletes a document picked for a save that is no longer held, so no
     *  empty "backup" file is left behind. */
    private val discard: (doc: U) -> Unit = {},
    private val now: () -> Long = System::currentTimeMillis,
) {
    private var pending: ByteArray? = null
    private var phase = "idle"
    private var error: String? = null
    private var startedAt = 0L

    /** "started", or "busy" while a save is already waiting on the picker. */
    @Synchronized
    fun begin(text: String, fileName: String): String {
        expireStalePick()
        if (phase == "picking") return "busy"
        pending = text.toByteArray(Charsets.UTF_8)
        phase = "picking"
        error = null
        startedAt = now()
        try {
            launch(safeName(fileName))
        } catch (_: Throwable) {
            finish("failed", "Couldn't open the file picker.")
        }
        return "started"
    }

    /** The picker's answer: null when the guardian backed out. */
    @Synchronized
    fun onPicked(doc: U?) {
        expireStalePick()
        val bytes = pending
        if (bytes == null) {
            // Nothing held (a restart, or a pick that already timed out): the
            // picker has created an empty file, which must not pass for a backup.
            if (doc != null) runCatching { discard(doc) }
            return
        }
        if (doc == null) {
            finish("cancelled", null)
            return
        }
        try {
            write(doc, bytes)
            finish("saved", null)
        } catch (_: Throwable) {
            runCatching { discard(doc) }
            finish("failed", "Couldn't write the file.")
        }
    }

    /** `{"phase":"idle|picking|saved|cancelled|failed","error":string|null}` */
    @Synchronized
    fun stateJson(): String {
        expireStalePick()
        return """{"phase":"$phase","error":${error?.let { "\"$it\"" } ?: "null"}}"""
    }

    private fun expireStalePick() {
        if (phase == "picking" && now() - startedAt >= PICK_TIMEOUT_MS) {
            finish("failed", "The file picker didn't answer.")
        }
    }

    private fun finish(next: String, why: String?) {
        pending?.fill(0)
        pending = null
        phase = next
        error = why
    }

    companion object {
        const val DEFAULT_NAME = "kintrinsic-guardian-backup.txt"

        /** As long as the page waits for an answer. */
        const val PICK_TIMEOUT_MS = 10 * 60_000L

        /** A plain file name: letters, digits, dot, dash and underscore only. */
        fun safeName(name: String): String {
            val clean = name.filter { it.isLetterOrDigit() || it == '.' || it == '-' || it == '_' }.take(80)
            return if (clean.isEmpty() || clean.startsWith(".")) DEFAULT_NAME else clean
        }
    }
}
