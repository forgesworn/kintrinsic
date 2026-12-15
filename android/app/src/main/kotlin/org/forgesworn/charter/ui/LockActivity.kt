package org.forgesworn.charter.ui

import android.app.Activity
import android.app.KeyguardManager
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.graphics.Color
import android.os.Bundle
import android.text.InputType
import android.util.Log
import android.view.Gravity
import android.view.ViewGroup
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.TextView
import org.forgesworn.charter.native.CharterCore
import org.forgesworn.charter.native.wardMessageOr
import org.forgesworn.charter.service.ActivityLockController
import org.forgesworn.charter.service.usageAccessHeldNow

/**
 * The undismissable lock surface (port-spec §3.6). Pinned via LockTask so the
 * ward cannot leave; the copy comes verbatim from the Rust core (charterLockInfo)
 * — no Kotlin tz/DST math. Never trapped: the emergency-call affordance is the
 * platform's, always reachable under LockTask.
 */
class LockActivity : Activity() {

    private companion object {
        private const val TAG = "LockActivity"
        const val ASK_POLL_MS = 4_000L
        /** How long an unanswered ask waits before the ward may ask again. */
        const val ASK_STALE_SECS = 20 * 60L
        const val CALL_POLL_MS = 1_500L
        /** Hold-to-call: long enough that a pocket can't do it, short enough
         *  that a frightened child can (no PIN, no reading required). */
        const val HOLD_MS = 2_000L
        /** A false emergency call is its own harm — hold longer. */
        const val EMERGENCY_HOLD_MS = 3_500L
        /** After the hold completes: a visible chance to change your mind. */
        const val CANCEL_WINDOW_SECS = 3
        /** Clock cadence. Cheap (a string compare), and only while resumed. */
        const val TICK_MS = 1_000L
        /** Vitals move slowly; re-read every Nth tick, not every tick. */
        const val VITALS_EVERY = 5
        /** How soon after an Open-row (or Wi-Fi, Bluetooth) launch the shade's
         *  onStop is taken as that app covering it. */
        const val LAUNCH_COVER_MS = 10_000L
        /** The platform emergency dialer's action (see [startCall]). */
        const val ACTION_DIAL_EMERGENCY = "com.android.phone.EmergencyDialer.DIAL"
    }

    /** One-shot per lock: latched once the ward has asked on THIS lock spell. */
    private var asked = false
    /** The ward opened the usage-access setting from the shade this spell. */
    private var usageAccessPressed = false
    /** The usage-access row's line, to report what the press did on return. */
    private var usageAccessStatus: TextView? = null
    private var askReqId: String? = null
    /** The type the ward picked for the ask (§Times); null = the default. */
    private var askTimeId: String? = null
    /** How many minutes the ward last asked for on this shade; null = not yet. */
    private var askMinutes: Int? = null

    /**
     * The ask's outcome AS THE CORE KNOWS IT, re-read on every render.
     *
     * This used to live only in a captured TextView reference: the outcome
     * poll wrote "Your guardian said not this time." straight into the view it
     * closed over. But `render()` rebuilds the whole view tree on every
     * onResume — every time the screen sleeps and wakes — so after the first
     * blank of the screen the poll was painting an orphaned view, and the
     * fresh one printed "Asked!" forever from the `asked` flag alone. decented
     * denied an ask on 2026-07-26 and Rob's phone never stopped saying it was
     * waiting. The shade must READ the answer, never remember it.
     */
    private var askOutcome: String? = null
    private var askCreatedAt = 0L
    private var askStatusView: TextView? = null
    private var askButton: Button? = null
    private var pairedNow = false

    /** The call being started by the last hold-to-call press, if any. */
    private var callSequencer: CallSequencer? = null

    /** Between onResume and onPause: one third of the shade being clear (see
     *  [startCall]). */
    private var shadeResumed = false

    /** The shade's window focus, as last reported to [onWindowFocusChanged]; read by
     *  the call sequencer's `clear()` so it never depends on platform call ordering. */
    private var shadeFocused = false

    /**
     * The status line under the lifeline buttons, as of the CURRENT render, and
     * the text that must outlive a render (a route's instruction, the failure
     * advice). [renderViews] rebuilds the whole tree, so a view captured by an
     * earlier press would be detached by the time a late route reports: every
     * write goes through [showCallStatus], which reads the live view then.
     */
    private var callStatusView: TextView? = null
    private var callStatusText = ""

    /** The hold-to-call clock: the main thread's handler for the delays,
     *  `elapsedRealtime` for the deadlines. The handler's delays stop while the
     *  device sleeps; `elapsedRealtime` does not. */
    private val callTimer = object : CallSequencer.Timer {
        override fun postDelayed(task: Runnable, delayMs: Long) {
            ui.postDelayed(task, delayMs)
        }

        override fun cancel(task: Runnable) {
            ui.removeCallbacks(task)
        }

        override fun now(): Long = android.os.SystemClock.elapsedRealtime()
    }

    /**
     * Hold-to-call presses in their 3-2-1 window. Held here, not in a button,
     * so a render (a resume, a rotation) rebuilds each one still counting and
     * cancellable; a countdown kept in the button it started on went on
     * counting on a detached view, out of the ward's reach. One at a time, and
     * only while the ward can see it (see [CallCountdowns]).
     */
    private val countdowns = CallCountdowns(
        callTimer,
        object : CallCountdowns.Host {
            override fun paint(key: String, text: String) {
                callButtons[key]?.text = text
            }

            override fun inSight(): Boolean = shadeInSight()

            override fun complete(c: CallCountdown) {
                if (isDestroyed || isFinishing) return
                placeCall(c.number, c.emergency)
            }

            override fun cancelled() {
                val kept = callStatusText
                showCallStatus(CallCountdown.lineAfterCancel(kept), sticky = kept.isNotEmpty())
            }
        },
    )

    /** The lifeline buttons of the current render, by [CallCountdown.key]. */
    private val callButtons = mutableMapOf<String, Button>()

    /** The break-glass status line of the current render (read at write time). */
    private var breakGlassStatusView: TextView? = null

    /** Break-glass runs here, never queued behind the ask worker's relay IO. */
    private val breakGlassExecutor: java.util.concurrent.ExecutorService by lazy {
        java.util.concurrent.Executors.newSingleThreadExecutor { r ->
            Thread(r, "break-glass").apply { isDaemon = true }
        }
    }
    private lateinit var askThread: android.os.HandlerThread
    private lateinit var askWorker: android.os.Handler

    /** UI-thread timing for the hold-to-call gates. The ask worker is for JNI
     *  reads ONLY — these runnables touch views, so they must not run there. */
    private val ui = android.os.Handler(android.os.Looper.getMainLooper())

    /** The End-call bar of the current render (the trapped-call fix): shown
     *  while telephony is active so a call can ALWAYS be ended from the
     *  shade, even if the in-call UI fails to surface over LockTask. */
    private var endCallButton: Button? = null

    /** `elapsedRealtime` when [openBehindLock] last started another app's UI,
     *  0 = none; consumed by the next onStop (see [onStop]). */
    private var launchedBehindAt = 0L

    /** The guardian-reset-your-screen-lock line of the current render, and the
     *  words [callPoll] last read for it: kept so a reset that lands while the
     *  shade is up shows at once, not at the next resume. */
    private var screenLockLine: TextView? = null
    @Volatile private var screenLockNotice: String? = null

    /** "Unlock phone" of the current render: shown while the phone's own lock
     *  is up, kept so [callPoll] can show and hide it as that changes. */
    private var unlockButton: Button? = null

    /** Whether the user's credential-encrypted storage was unlocked at the
     *  last [callPoll]; null before the first. The Open row cannot list apps
     *  before the first unlock after a boot, so the shade is repainted on the
     *  edge into unlocked, however the phone was unlocked. */
    @Volatile private var userWasUnlocked: Boolean? = null

    /** The lifeline the current render was built from: [callPoll] repaints the
     *  shade when the core's differs, so a number, the emergency button or the
     *  emergency unlock the guardian changes reaches a shade already up. */
    @Volatile private var renderedLifeline: CharterCore.LifelineView? = null

    /** The Wi-Fi and Bluetooth row of the current render, kept so [callPoll] can
     *  hide it the moment the while-locked restrictions stop being in force. */
    private var connectionsRow: android.view.View? = null

    /**
     * The vital signs (2026-07-25). LockTask runs without SYSTEM_INFO,
     * so the system status bar — clock, battery, signal — is gone while the
     * shade is up. A ward out of hours still needs to know the time (a phone
     * is a clock), whether it's about to die, and whether it could reach
     * anyone. Held as fields so the tick updates them in place instead of
     * rebuilding the view tree once a second.
     */
    private var clockView: TextView? = null
    private var dateView: TextView? = null
    private var vitalsBar: VitalsBar? = null
    private var tick = 0L

    /** Runs only between onResume and onPause — never behind a dark screen. */
    private val clockTick = object : Runnable {
        override fun run() {
            if (isDestroyed || isFinishing) return
            paintClock()
            if (tick % VITALS_EVERY == 0L) {
                askWorker.post {
                    val snap = runCatching { Vitals.read(this@LockActivity) }.getOrNull()
                    if (snap != null) runOnUiThread { vitalsBar?.update(snap) }
                }
            }
            tick++
            ui.postDelayed(this, TICK_MS)
        }
    }

    private val callPoll = object : Runnable {
        override fun run() {
            if (isDestroyed || isFinishing) return
            val inCall = runCatching {
                (getSystemService(Context.TELECOM_SERVICE) as android.telecom.TelecomManager)
                    .isInCall
            }.getOrDefault(false)
            // Level-triggered: on this worker because it is a binder read.
            val closed = Connections.lockedSurfaceClosed(this@LockActivity)
            // The screen-lock notice (A2): read from the history every pass. A
            // history that will not read keeps the line already shown.
            val read = runCatching {
                org.forgesworn.charter.enforce.FileScreenLockHistory.get(this@LockActivity).records()
            }.getOrNull()
            // Formatting is guarded too: a damaged record (an out-of-range time)
            // must never crash the shade in a loop during a lockout, so it keeps
            // the line already shown, as an unreadable history does.
            val notice = if (read == null) {
                screenLockNotice
            } else {
                runCatching {
                    org.forgesworn.charter.enforce.ScreenLockCopy.currentNotice(read, java.time.ZoneId.systemDefault())
                }.getOrElse { screenLockNotice }
            }
            screenLockNotice = notice
            val unlock = unlockWanted()
            val userUnlocked = runCatching {
                getSystemService(android.os.UserManager::class.java).isUserUnlocked
            }.getOrDefault(true)
            val repaint = userWasUnlocked == false && userUnlocked
            userWasUnlocked = userUnlocked
            // The lifeline, every pass: a repaint rebuilds the call buttons and
            // calls off a countdown whose number has changed or gone.
            val lifelineChanged = lifelineRepaintWanted(renderedLifeline, CharterCore.lifelineViewOrNull())
            if (repaint || lifelineChanged) {
                Log.i(TAG, if (repaint) "storage unlocked: repainting the shade" else "lifeline changed: repainting the shade")
                runOnUiThread { if (!isDestroyed && !isFinishing) render() }
            }
            runOnUiThread {
                paintScreenLockLine(notice)
                unlockButton?.visibility = if (unlock) android.view.View.VISIBLE else android.view.View.GONE
                endCallButton?.visibility = if (inCall) android.view.View.VISIBLE
                else android.view.View.GONE
                connectionsRow?.visibility = if (closed) android.view.View.VISIBLE
                else android.view.View.GONE
            }
            askWorker.postDelayed(this, CALL_POLL_MS)
        }
    }

    private val hideReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            try {
                stopLockTask()
            } catch (_: Throwable) {
            }
            finish()
        }
    }

    /** The screen going off calls off every press still in its 3-2-1 window,
     *  which the ward can no longer see or tap (see [CallCountdowns]), and
     *  settles a press still being routed (see CallSequencer): with a dialler
     *  in front the shade is already stopped, so no lifecycle callback of its
     *  own says so. */
    private val screenOffReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            if (intent?.action == Intent.ACTION_SCREEN_OFF) {
                countdowns.cancelAll()
                callSequencer?.onScreenOff()
            }
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // Over the keyguard: LockTask keeps the phone's own screen lock
        // (LOCK_TASK_FEATURE_KEYGUARD), so on a phone with a PIN the shade has to
        // show above it, lifeline and all. The manifest's showOnLockScreen does
        // not do this (see there). Before any content is set.
        setShowWhenLocked(true)
        org.forgesworn.charter.service.ActivityLockController.lockAlive = true
        askThread = android.os.HandlerThread("charter-ask").apply { start() }
        askWorker = android.os.Handler(askThread.looper)
        // Best-effort pin; the service also asserts LockTask level-triggered.
        try {
            startLockTask()
        } catch (_: Throwable) {
        }
        val filter = IntentFilter(ActivityLockController.ACTION_HIDE_LOCK)
        if (android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.TIRAMISU) {
            registerReceiver(hideReceiver, filter, Context.RECEIVER_NOT_EXPORTED)
        } else {
            @Suppress("UnspecifiedRegisterReceiverFlag")
            registerReceiver(hideReceiver, filter)
        }
        // Never at the shade's expense: without it, a sleep is still caught by
        // the real-time deadlines, and a dark screen by each countdown tick.
        runCatching {
            registerReceiver(screenOffReceiver, IntentFilter(Intent.ACTION_SCREEN_OFF), Context.RECEIVER_NOT_EXPORTED)
        }
        // render() now paints after a worker round-trip (its JNI reads are off
        // the main thread); tint the window dark up front so the lock never
        // flashes a blank frame before the views land.
        window.decorView.setBackgroundColor(Color.parseColor(CharterTheme.INK_BG))
        render()
        // Watch telephony for the shade's End-call bar (the trapped-call fix).
        askWorker.post(callPoll)
        // Follow the real torch state (see paintTorch).
        runCatching { cameraManager?.registerTorchCallback(torchCallback, ui) }
    }

    /** singleTask: the warden re-delivers the lock when its reason changes
     *  (a stand-in lock becoming a schedule lock), so repaint from it. */
    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        render()
    }

    override fun onResume() {
        super.onResume()
        shadeResumed = true
        // Back from the usage-access setting with the lock still up: say
        // whether it took, rather than leave the ward guessing.
        if (usageAccessPressed && intent?.getStringExtra("reason") == CharterCore.USAGE_ACCESS_REASON) {
            usageAccessStatus?.text = usageAccessAfterPress(usageAccessHeldNow(this))
        }
        // A call route waiting for the shade to be clear (see CallSequencer).
        // The focus usually follows, through onWindowFocusChanged.
        callSequencer?.onClear()
        org.forgesworn.charter.service.RelayPollPace.show(this)
        ui.removeCallbacks(clockTick)
        tick = 0
        ui.post(clockTick)
        // Self-dismiss safety net: if the core no longer reports locked (e.g. a
        // HideLock broadcast was missed, or the window opened while the service
        // was down), take ourselves down rather than trapping the ward. The JNI
        // read runs on the worker — never the main thread (port-spec §2.3/§3.2)
        // — and the finish / re-render decision is applied on the UI thread.
        askWorker.post {
            val tl = runCatching { CharterCore.timeLeft(null, System.currentTimeMillis() / 1000) }
                .getOrNull()
            // A lock standing in for a failed app gate or a blind meter is not
            // the core's schedule lock, so the core's "unlocked" does not
            // dismiss it; the warden's HideLock does, once it recovers.
            val standIn = standInReason(intent?.getStringExtra("reason"))
            runOnUiThread {
                if (!standIn && tl != null && tl.known && !tl.locked) {
                    runCatching { stopLockTask() }
                    finish()
                } else {
                    render()
                }
            }
        }
    }

    override fun onStart() {
        super.onStart()
        ActivityLockController.coveredSince = 0L
    }

    override fun onStop() {
        // Covered by an app this shade opened (not by the screen going off, a
        // call, or the emergency dialer): the warden's tick may raise the shade
        // back over it once the keyguard locks (ActivityLockController.raise).
        // Only a launch from the last few seconds counts, so one that never
        // covered the shade cannot mark whatever covers it later.
        val now = android.os.SystemClock.elapsedRealtime()
        if (launchedBehindAt != 0L && now - launchedBehindAt <= LAUNCH_COVER_MS) {
            ActivityLockController.coveredSince = now
        }
        launchedBehindAt = 0L
        super.onStop()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        shadeFocused = hasFocus
        // The phone's own lock takes the focus without pausing the shade.
        if (hasFocus) {
            callSequencer?.onClear()
        } else {
            // Covered: the ward can no longer see or tap a countdown.
            countdowns.cancelAll()
            callSequencer?.onFocusLost()
        }
    }

    /**
     * The shade is never recreated (`configChanges` in the manifest): a
     * rotation or a dark-mode switch mid-call would otherwise drop the call
     * sequencer and its sticky status line. It is repainted instead, as it is
     * on every resume.
     */
    override fun onConfigurationChanged(newConfig: android.content.res.Configuration) {
        super.onConfigurationChanged(newConfig)
        render()
    }

    override fun onPause() {
        // Don't tick a clock nobody can see (and never hold the CPU awake for
        // it): the shade re-paints the moment it comes back.
        ui.removeCallbacks(clockTick)
        org.forgesworn.charter.service.RelayPollPace.hide(this)
        shadeResumed = false
        // Something showed over the shade: a countdown the ward can no longer
        // see is called off, and a route that leaves it clear again was closed
        // by the ward, and is not escalated (see CallSequencer).
        countdowns.cancelAll()
        callSequencer?.onPaused()
        super.onPause()
    }

    override fun onDestroy() {
        org.forgesworn.charter.service.ActivityLockController.lockAlive = false
        ActivityLockController.coveredSince = 0L
        runCatching { cameraManager?.unregisterTorchCallback(torchCallback) }
        ui.removeCallbacks(clockTick)
        countdowns.abandon()
        callSequencer?.abandon()
        // A break-glass already running finishes; none can be queued after.
        breakGlassExecutor.shutdown()
        runCatching { unregisterReceiver(hideReceiver) }
        runCatching { unregisterReceiver(screenOffReceiver) }
        // Release the ask worker's native thread — otherwise it leaks per lock
        // lifecycle (same pattern as CharterService.onDestroy).
        if (::askThread.isInitialized) askThread.quitSafely()
        super.onDestroy()
    }

    /** Only the Kintrinsic service (via HideLock) finishes this. Back is inert. */
    override fun onBackPressed() {
        // Deliberately swallowed — the ward cannot dismiss the lock.
    }

    /**
     * After asking, watch the answer land so the ward isn't left guessing:
     * granted → the unlock follows within a tick; denied → said kindly and
     * FINAL for this lock (one-shot); failed/expired → honest + retryable.
     */
    private fun watchAskOutcome(reqId: String) {
        val poll = object : Runnable {
            override fun run() {
                if (isDestroyed || isFinishing || askReqId != reqId) return
                readAskOutcome()
                runOnUiThread { paintAsk() }
                // Keep watching until the core reaches a terminal state; a
                // still-pending ask goes stale on the clock instead (paintAsk).
                if (askOutcome == null || askOutcome == "pending" || askOutcome == "enacting") {
                    askWorker.postDelayed(this, ASK_POLL_MS)
                }
            }
        }
        askWorker.postDelayed(poll, ASK_POLL_MS)
    }

    /**
     * Paint the ask row from the core's answer. Called on every rebuild and on
     * every poll, so what the ward reads is always the current truth.
     *
     * A still-pending ask goes STALE after [ASK_STALE_SECS] and hands the
     * button back: an unanswered ask otherwise strands the ward on "Asked!"
     * with a dead button for the rest of the lock — and nothing anywhere fires
     * the lifecycle's Expire event, so the core will never time it out for us.
     */
    private fun paintAsk() {
        val button = askButton ?: return
        val status = askStatusView ?: return
        if (!pairedNow) {
            // Unpaired: honest, not silently dead.
            button.isEnabled = false
            status.text = "Not paired with a guardian yet."
            status.setTextColor(Color.parseColor(CharterTheme.INK_TEXT_2))
            return
        }
        status.setTextColor(Color.parseColor(CharterTheme.OK_ON_INK))
        val stale = askCreatedAt > 0 &&
            System.currentTimeMillis() / 1000 - askCreatedAt >= ASK_STALE_SECS
        when (askOutcome) {
            "enacted", "enacting" -> {
                button.isEnabled = false
                status.text = "✓ Your guardian added more time."
            }
            "denied" -> {
                button.isEnabled = false
                status.text = "Your guardian said not this time."
            }
            "failed", "expired", "rejected", "cancelled" -> {
                asked = false
                button.isEnabled = true
                status.text = "No answer went through — you can ask again."
            }
            "pending" -> if (stale) {
                asked = false
                button.isEnabled = true
                status.text = "No answer yet — you can ask again."
            } else {
                button.isEnabled = false
                status.text = "Asked! Your guardian will see it shortly."
            }
            else -> {
                button.isEnabled = !asked
                status.text = if (asked) "Asking…" else ""
            }
        }
    }

    private fun dp(v: Int): Int = (v * resources.displayMetrics.density).toInt()

    // Every value below comes from CharterTheme — the same tokens
    // Kintrinsic's theme.css uses, so a parent's phone and a child's phone
    // finally look like one product.
    //
    // Promoted from a `renderViews`-local `fun` to a class member so
    // `paintOpenRow` — a sibling method, not a nested scope — can paint the
    // Open row's header in the same voice as everything else on the shade.
    private fun text(s: String, size: Float, color: String, topPad: Int = 0) = TextView(this).apply {
        text = s
        textSize = size
        setTextColor(Color.parseColor(color))
        gravity = Gravity.CENTER
        setPadding(0, topPad, 0, 0)
        setLineSpacing(dp(3).toFloat(), 1f)
    }

    // ── Torch ────────────────────────────────────────────────────────────────
    // A locked phone is still a light. A child walking home in the dark should
    // not have to break the glass to see — so when the guardian enables it, the
    // shade carries a torch. It is a plain system call (no camera preview, no
    // CAMERA permission), and it deliberately keeps burning if the shade goes
    // away: a torch that snuffed itself out when the phone unlocked would be a
    // nasty surprise halfway down a dark lane.
    private var torchButton: Button? = null
    private var torchOn = false
    private val cameraManager: android.hardware.camera2.CameraManager? by lazy {
        runCatching {
            getSystemService(Context.CAMERA_SERVICE) as android.hardware.camera2.CameraManager
        }.getOrNull()
    }

    /** The first camera that actually HAS a flash — `null` on a phone without
     *  one, in which case the shade shows no torch button at all rather than a
     *  dead control. */
    private val torchCameraId: String? by lazy {
        runCatching {
            cameraManager?.cameraIdList?.firstOrNull { id ->
                cameraManager
                    ?.getCameraCharacteristics(id)
                    ?.get(android.hardware.camera2.CameraCharacteristics.FLASH_INFO_AVAILABLE) == true
            }
        }.getOrNull()
    }

    /** Follow the REAL torch state, so the button never lies — the ward may
     *  have lit it from somewhere else, or the system may have cut it. */
    private val torchCallback = object : android.hardware.camera2.CameraManager.TorchCallback() {
        override fun onTorchModeChanged(cameraId: String, enabled: Boolean) {
            if (cameraId != torchCameraId) return
            runOnUiThread {
                torchOn = enabled
                paintTorch()
            }
        }
    }

    private fun paintTorch() {
        torchButton?.text = if (torchOn) "🔦 Torch on — tap to turn off" else "🔦 Torch"
    }

    private fun toggleTorch() {
        val id = torchCameraId ?: return
        val ok = runCatching { cameraManager?.setTorchMode(id, !torchOn) }.isSuccess
        if (!ok) {
            // Honest, never silent: the camera can be held by another app.
            torchButton?.text = "Couldn’t turn the torch on"
        }
    }

    /**
     * The wall clock, in the ward's own 12/24-hour setting and locale. This is
     * DISPLAY ONLY — no schedule or DST maths happens in Kotlin; the lock copy
     * still comes verbatim from the Rust core (port-spec §3.6).
     */
    /** "25 minutes" / "1 minute" / "less than a minute" — a child's units, and
     *  never a bare "0 minutes" as the grace runs out. */
    private fun humanizeMins(secs: Long): String {
        val mins = secs / 60
        return when {
            mins <= 0 -> "less than a minute"
            mins == 1L -> "1 minute"
            else -> "$mins minutes"
        }
    }

    private fun paintClock() {
        val now = java.util.Date()
        val locale = java.util.Locale.getDefault()
        runCatching {
            clockView?.text = android.text.format.DateFormat.getTimeFormat(this).format(now)
            val pattern = android.text.format.DateFormat
                .getBestDateTimePattern(locale, "EEEEdMMMM")
            dateView?.text = java.text.SimpleDateFormat(pattern, locale).format(now)
        }
    }

    /**
     * The ward's region-correct emergency number, straight from the platform
     * (SIM + network): 999 here, 911 in the US, 112 across the EU, 000 in AU
     * — and it follows the phone if the family travels. We never carry a
     * digit string for this on the wire and never keep a country table.
     * `null` when the platform won't tell us (no permission / no telephony).
     */
    private fun emergencyNumber(): String = LifelineOffer.emergencyNumberOf(
        runCatching {
            val tm = getSystemService(Context.TELEPHONY_SERVICE) as android.telephony.TelephonyManager
            tm.emergencyNumberList.values.flatten().map { it.number }
        }.getOrDefault(emptyList()),
    )

    /**
     * The emergency dialler action (Intent.ACTION_DIAL_EMERGENCY, not in the
     * public SDK), resolved against the system image only, and its component
     * if LockTask will let a lockout launch it: the platform's own
     * `com.android.phone/.EmergencyDialer`, the system or default dialler's
     * package, or a package on the lockout allowlist (see
     * [CallRoute.pickEmergencyDialler]). Every system activity that answers the
     * action is considered, the platform's own first, so a chooser never makes
     * the route skip. Null when this phone has none that qualifies, so the next
     * route runs instead. Binder reads, as `resolveActivity` always was.
     */
    private fun usableEmergencyDialler(tel: android.net.Uri): android.content.ComponentName? = runCatching {
        val probe = Intent(ACTION_DIAL_EMERGENCY, tel)
        val candidates = packageManager.queryIntentActivities(
            probe,
            android.content.pm.PackageManager.ResolveInfoFlags.of(
                android.content.pm.PackageManager.MATCH_SYSTEM_ONLY.toLong(),
            ),
        ).mapNotNull { it.activityInfo }.map { it.packageName to it.name }
        val telecom = getSystemService(Context.TELECOM_SERVICE) as? android.telecom.TelecomManager
        val dpm = getSystemService(Context.DEVICE_POLICY_SERVICE) as? android.app.admin.DevicePolicyManager
        CallRoute.pickEmergencyDialler(
            candidates = candidates,
            platformPackage = CallRoute.PLATFORM_EMERGENCY_DIALLER_PACKAGE,
            platformClass = CallRoute.PLATFORM_EMERGENCY_DIALLER_CLASS,
            dialerPackages = listOf(
                runCatching { telecom?.systemDialerPackage }.getOrNull(),
                runCatching { telecom?.defaultDialerPackage }.getOrNull(),
            ),
            lockTaskPermitted = { pkg -> runCatching { dpm?.isLockTaskPermitted(pkg) }.getOrNull() == true },
        )?.let { (pkg, cls) -> android.content.ComponentName(pkg, cls) }
    }.getOrNull()

    /**
     * Writes the status line under the lifeline buttons: to the view of the
     * CURRENT render, read now, never one an earlier press captured. A
     * [sticky] text (a route's instruction, the failure advice) is also kept,
     * so a later render, which rebuilds the view, shows it again.
     */
    private fun showCallStatus(text: String, sticky: Boolean = false) {
        callStatusText = if (sticky) text else ""
        callStatusView?.text = text
    }

    /**
     * Starts a hold-to-call button's call, by [CallRoute]'s order, and says
     * what the ward should know. A guardian's number: ACTION_CALL, which places
     * the call straight away, PIN or not (the in-call screen shows over the
     * keyguard), and nothing else.
     *
     * An emergency number (the Emergency button, or a lifeline entry the
     * platform counts as one) is different: ACTION_CALL from an app that is not
     * the dialer may be refused, may open a keypad, or may place the call
     * outright (see [CallRoute]), so the routes are the platform's emergency
     * dialler (the same screen the keyguard's own Emergency button opens, with
     * the number filled in and nothing dialled until the ward presses call),
     * the phone's own lock screen when it is showing (it carries an Emergency
     * call button), ACTION_DIAL with the number (the system dialler is on the
     * lockout allowlist), and only then ACTION_CALL. A route that throws, or
     * leaves the shade clear without having paused it, falls through to the
     * next; one the ward closed (it paused the shade, then left it clear) ends
     * the press; and no route is launched from a shade that is not clear, or
     * after a sleep (see [CallSequencer]). The status line gives the ward the
     * Emergency SOS advice from the start, whatever opens. This never touches
     * the report to the guardian, which was handed to its worker before this
     * runs.
     */
    private fun startCall(number: String, emergency: Boolean) {
        // A new press: the last one's timers and late answers are void.
        callSequencer?.abandon()
        val isEmergency = emergency || runCatching {
            (getSystemService(Context.TELEPHONY_SERVICE) as android.telephony.TelephonyManager)
                .isEmergencyNumber(number)
        }.getOrDefault(false)
        val tel = android.net.Uri.parse("tel:" + android.net.Uri.encode(number))
        val newTask = Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TOP or
            Intent.FLAG_ACTIVITY_EXCLUDE_FROM_RECENTS
        val emergencyDialler = if (isEmergency) usableEmergencyDialler(tel) else null
        val systemDial = Intent(Intent.ACTION_DIAL, tel).addFlags(newTask)
        val systemDialOk = isEmergency &&
            runCatching { systemDial.resolveActivity(packageManager) != null }.getOrDefault(false)
        val locked = isEmergency && runCatching {
            getSystemService(KeyguardManager::class.java).isKeyguardLocked
        }.getOrDefault(false)

        fun start(intent: Intent, result: (CallSequencer.Launch) -> Unit) {
            val ok = runCatching { startActivity(intent) }
                .onFailure { Log.w(TAG, "call route refused: ${it.javaClass.simpleName}") }
                .isSuccess
            result(if (ok) CallSequencer.Launch.STARTED else CallSequencer.Launch.FAILED)
        }

        val sequencer = CallSequencer(
            isEmergency = isEmergency,
            locked = locked,
            emergencyDiallerOk = emergencyDialler != null,
            systemDialOk = systemDialOk,
            shade = object : CallSequencer.Shade {
                override fun clear(): Boolean = shadeInSight()

                override fun screenOn(): Boolean = screenInteractive()

                // READ_PHONE_STATE is held (the Device Owner grants it); the
                // device-wide state is what matters, so the deprecated read is
                // the right one.
                @Suppress("DEPRECATION")
                override fun ringing(): Boolean = runCatching {
                    (getSystemService(Context.TELEPHONY_SERVICE) as android.telephony.TelephonyManager)
                        .callState == android.telephony.TelephonyManager.CALL_STATE_RINGING
                }.getOrDefault(false)
            },
            launcher = { route, result ->
                when (route) {
                    CallRoute.Route.EMERGENCY_DIALLER ->
                        start(Intent(ACTION_DIAL_EMERGENCY, tel).setComponent(emergencyDialler).addFlags(newTask), result)
                    CallRoute.Route.SYSTEM_DIAL -> start(systemDial, result)
                    CallRoute.Route.CALL -> start(Intent(Intent.ACTION_CALL, tel), result)
                    CallRoute.Route.BOUNCER -> openPhoneLock(result)
                }
            },
            timer = callTimer,
            listener = object : CallSequencer.Listener {
                override fun onRoute(route: CallRoute.Route) {
                    Log.i(TAG, "call route: $route")
                }

                override fun onLine(line: CallRoute.Line) {
                    showCallStatus(line.text, sticky = line != CallRoute.Line.BLANK)
                }

                override fun onSettled(outcome: CallSequencer.Outcome) {
                    Log.i(TAG, "call settled: $outcome")
                }
            },
        )
        callSequencer = sequencer
        sequencer.begin()
    }

    /**
     * The phone's own lock screen, whose PIN pad carries an Emergency call
     * button. [result] says how it ended: dismissed (no credential needed, or
     * it was entered), cancelled (the ward left it, perhaps for that button), or
     * failed (it could not be shown).
     */
    private fun openPhoneLock(result: (CallSequencer.Launch) -> Unit) {
        val km = getSystemService(KeyguardManager::class.java)
        if (km == null) {
            result(CallSequencer.Launch.FAILED)
            return
        }
        val requested = runCatching {
            km.requestDismissKeyguard(
                this,
                object : KeyguardManager.KeyguardDismissCallback() {
                    override fun onDismissSucceeded() = result(CallSequencer.Launch.DISMISSED)

                    override fun onDismissCancelled() = result(CallSequencer.Launch.CANCELLED)

                    override fun onDismissError() = result(CallSequencer.Launch.FAILED)
                },
            )
        }.isSuccess
        if (!requested) result(CallSequencer.Launch.FAILED)
    }

    /**
     * The shade's own emergency control is reported the moment its hold and
     * cancel window complete, whatever the routes then do (resolve, start,
     * throw or be refused). The press time is taken here, and the report then
     * the local row go to a worker: the call below never waits on either (see
     * EmergencyUse). A lifeline entry that happens to be an emergency number is
     * not reported.
     */
    private fun placeCall(number: String, emergency: Boolean) {
        if (emergency) {
            org.forgesworn.charter.enforce.EmergencyUse.pressed(
                applicationContext,
                System.currentTimeMillis() / 1000,
            )
        }
        startCall(number, emergency)
    }

    /** `PowerManager.isInteractive`. Unreadable is taken as on, so a failed
     *  read never blocks a route or calls off a press. */
    private fun screenInteractive(): Boolean =
        runCatching { getSystemService(android.os.PowerManager::class.java)?.isInteractive }
            .getOrNull() != false

    /** The shade is resumed, has the window focus and the screen is on: the
     *  ward can see and tap it. The call sequencer's `clear()` and the
     *  countdowns' `inSight()` are both this. */
    private fun shadeInSight(): Boolean =
        shadeResumed && shadeFocused && screenInteractive()

    /**
     * A lifeline button with two gates against the pocket-dial (and the
     * accidental tap): HOLD it for `holdMs` — releasing early cancels — then
     * a 3-2-1 window where any tap calls the whole thing off. Only after both
     * does the call actually fire. No PIN, no reading: a child in trouble can
     * always get through, a phone in a pocket never can. The window lives at
     * activity level (see [countdowns]), so a rebuilt button is still counting.
     * One press counts at a time: while one does, the other buttons do nothing.
     */
    private fun callButton(
        label: String,
        who: String,
        number: String,
        holdMs: Long,
        emergency: Boolean = false,
    ): Button {
        val key = CallCountdown.key(label, number, emergency)
        return CharterTheme.secondaryButton(
            this,
            CallCountdown.buttonText(label, countdowns[key]),
            onInk = true,
        ).apply {
            callButtons[key] = this
            var holdRunnable: Runnable? = null

            setOnTouchListener { v, ev ->
                when (ev.actionMasked) {
                    android.view.MotionEvent.ACTION_DOWN -> {
                        if (countdowns[key] != null) {
                            // A tap during the countdown = "no, stop".
                            countdowns.cancel(key)
                            return@setOnTouchListener true
                        }
                        // Another button is counting: one press at a time.
                        if (countdowns.any()) return@setOnTouchListener true
                        v.performHapticFeedback(android.view.HapticFeedbackConstants.VIRTUAL_KEY)
                        text = "Keep holding to call $who…"
                        val r = Runnable {
                            holdRunnable = null
                            val c = CallCountdown(label, who, number, emergency, CANCEL_WINDOW_SECS)
                            // Not when another button began counting while this
                            // one was held (two fingers), nor when the current
                            // render has no button to show or cancel it.
                            if (callButtons.containsKey(key) && countdowns.start(c)) {
                                v.performHapticFeedback(android.view.HapticFeedbackConstants.LONG_PRESS)
                            } else {
                                text = label
                            }
                        }
                        holdRunnable = r
                        ui.postDelayed(r, holdMs)
                        true
                    }
                    android.view.MotionEvent.ACTION_UP,
                    android.view.MotionEvent.ACTION_CANCEL,
                    -> {
                        // Released before the hold completed: nothing happens.
                        // Once counting, lifting the finger changes nothing.
                        holdRunnable?.let {
                            ui.removeCallbacks(it)
                            holdRunnable = null
                            text = label
                        }
                        v.performClick()
                        true
                    }
                    else -> false
                }
            }
        }
    }

    private fun render() {
        // The lock copy + pairing flag come from the Rust core (JNI); read them
        // on the worker — never the main thread (port-spec §2.3/§3.2) — then
        // build the views back on the UI thread.
        val reason = intent?.getStringExtra("reason")
        val standIn = standInReason(reason)
        val usageAccess = reason == CharterCore.USAGE_ACCESS_REASON
        val ledger = reason == CharterCore.LEDGER_UNREADABLE_REASON
        askWorker.post {
            val info = runCatching { CharterCore.lockInfo(null, System.currentTimeMillis() / 1000) }
                .getOrNull()
                .let { shadeInfo(it, standIn, usageAccess, ledger) }
            val paired = runCatching { CharterCore.pairingState().paired }.getOrDefault(false)
            val lifeline = runCatching { CharterCore.lifelineView() }
                .getOrDefault(CharterCore.LifelineView())
            renderedLifeline = lifeline
            val emergency = if (lifeline.emergencyServices) emergencyNumber() else null
            // Re-read this spell's ask from the core, so a rebuilt view tree
            // shows the real answer instead of a remembered "Asked!".
            readAskOutcome()
            val connections = CharterCore.connections()
            val closed = Connections.lockedSurfaceClosed(this)
            runOnUiThread { renderViews(info, paired, lifeline, emergency, connections, closed) }
        }
    }

    /** A binder read: either thread. */
    private fun unlockWanted(): Boolean = runCatching {
        val km = getSystemService(KeyguardManager::class.java)
        unlockOffered(km.isDeviceSecure, km.isKeyguardLocked)
    }.getOrDefault(false)

    /** Ask for the phone's own credential; on success the shade stays. */
    private fun unlockPhone() {
        val km = getSystemService(KeyguardManager::class.java) ?: return
        if (!km.isKeyguardLocked) return
        km.requestDismissKeyguard(
            this,
            object : KeyguardManager.KeyguardDismissCallback() {
                override fun onDismissSucceeded() {
                    Log.i(TAG, "phone unlocked from the shade")
                    unlockButton?.visibility = android.view.View.GONE
                    // The Open row may have been painted before the first
                    // unlock, empty; the storage-unlocked edge in [callPoll]
                    // repaints it too, should the storage still be locked here.
                    render()
                }

                override fun onDismissCancelled() {
                    Log.i(TAG, "unlock from the shade cancelled")
                }

                override fun onDismissError() {
                    Log.w(TAG, "unlock from the shade failed")
                }
            },
        )
    }

    private fun paintScreenLockLine(notice: String?) {
        screenLockLine?.apply {
            text = notice.orEmpty()
            visibility = if (notice == null) android.view.View.GONE else android.view.View.VISIBLE
        }
    }

    /** Worker-thread only: refresh [askOutcome] for this lock spell's ask. */
    private fun readAskOutcome() {
        val id = askReqId ?: return
        val rec = runCatching { CharterCore.listRequests(10).firstOrNull { it.reqId == id } }
            .getOrNull() ?: return
        askOutcome = rec.state
        askCreatedAt = rec.createdAt
    }

    /**
     * Opens another app's UI from the shade, behind the phone's own screen lock.
     *
     * LockTask keeps the keyguard (LOCK_TASK_FEATURE_KEYGUARD), so on a phone
     * with a PIN, pattern or password the shade sits over a locked keyguard. An
     * app opened from here asks for that credential first, through the system
     * bouncer, and opens only once it is given. Cancelled or failed, the ward
     * stays on the shade. When nothing is locked (no screen lock, or it was
     * already unlocked) the app opens directly: asking to dismiss a keyguard
     * that is not there fails, and would kill the Open row on lock-free phones.
     *
     * Every shade control that opens another app's UI goes through here. The
     * lifeline and emergency calls, End call and the in-call screen do not:
     * those must work with no PIN.
     *
     * [stillWanted] is checked again just before the launch (after the PIN);
     * [done] hears whether the launch went through.
     */
    private fun openBehindLock(
        what: String,
        intent: Intent,
        stillWanted: () -> Boolean = { true },
        done: (Boolean) -> Unit = {},
    ) {
        fun start() {
            if (isDestroyed || isFinishing || !stillWanted()) return
            val ok = runCatching { startActivity(intent) }
                .onFailure { Log.w(TAG, "could not open $what", it) }
                .isSuccess
            if (ok) launchedBehindAt = android.os.SystemClock.elapsedRealtime()
            done(ok)
        }
        val km = getSystemService(KeyguardManager::class.java)
        if (km == null || !km.isKeyguardLocked) {
            start()
            return
        }
        km.requestDismissKeyguard(
            this,
            object : KeyguardManager.KeyguardDismissCallback() {
                override fun onDismissSucceeded() = start()

                override fun onDismissCancelled() {
                    Log.i(TAG, "unlock to open $what cancelled: staying on the shade")
                }

                override fun onDismissError() {
                    Log.w(TAG, "unlock to open $what failed: staying on the shade")
                }
            },
        )
    }

    /**
     * The Open row: the apps the family agreed are open at any hour.
     *
     * Launching works because these packages are on the LockTask allowlist
     * (WardenController.syncLockTaskPackages) — the same path that lets the
     * in-call UI surface over the pin for a lifeline call. Leaving the app
     * returns her here, because the shade is re-asserted level-triggered from
     * `locked` on the next tick.
     *
     * Also reads the standing app policy + the schedule-driven per-app rule
     * and named-times bucket suspensions — the SAME three JNI reads
     * `WardenController.applyDecision` makes each tick before calling
     * `appGate.reconcile` — and hands them to `openRowEntries` so this row can
     * never offer a button that `appSuspendSet` is refusing to open behind it
     * (review finding I3, 2026-08-04): a named app the guardian has since
     * blocklisted, left off an allowlist, or whose own bucket is spent would
     * otherwise paint here and do nothing on every tap. Queried fresh at
     * render time rather than piped in from the service, because the two run
     * in different components with no existing channel between them, and
     * every one of these reads is already a plain, cheap, idempotent query
     * over the SAME warden state `applyDecision` reads — the same seam
     * `CharterCore.alwaysAvailable` above already uses.
     */
    /** The way out of the usage-access lock: the setting itself, behind the
     *  phone's own lock if it has one. The lock lifts on the next tick that
     *  finds access back. */
    private fun paintUsageAccessRow(root: LinearLayout) {
        val page = Connections.systemPage(this, Intent(android.provider.Settings.ACTION_USAGE_ACCESS_SETTINGS))
        val status = text("", CharterTheme.FS_SMALL, CharterTheme.INK_TEXT_2, 6)
        usageAccessStatus = status
        if (page == null) {
            status.text = USAGE_ACCESS_NO_PAGE
        } else {
            root.addView(
                CharterTheme.secondaryButton(this, "Turn usage access on", onInk = true).apply {
                    setOnClickListener {
                        openBehindLock("usage access settings", Intent(page).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)) { ok ->
                            usageAccessPressed = ok
                            status.text = if (ok) "" else "Couldn’t open the setting — tell your guardian."
                        }
                    }
                },
            )
        }
        if (usageAccessPressed) status.text = usageAccessAfterPress(usageAccessHeldNow(this))
        root.addView(status)
    }

    private fun paintOpenRow(root: LinearLayout, info: CharterCore.LockInfo?) {
        val open = runCatching {
            val now = System.currentTimeMillis() / 1000
            org.forgesworn.charter.enforce.openRowEntries(
                CharterCore.alwaysAvailable(now, true, info?.reason ?: ""),
                org.forgesworn.charter.enforce.launchableAppsPairs(this),
                appPolicy = CharterCore.appPolicy(now),
                ruleSuspensions = CharterCore.appRuleSuspensions(now).toSet(),
                bucketSuspensions = CharterCore.bucketSuspensions(now).toSet(),
            )
        }.getOrDefault(emptyList())
        if (open.isEmpty()) return

        root.addView(
            text("Open at any hour", CharterTheme.FS_SMALL, CharterTheme.INK_TEXT_2, 16),
        )
        for ((pkg, label) in open) {
            root.addView(
                CharterTheme.secondaryButton(this, label, onInk = true).apply {
                    setOnClickListener {
                        val i = packageManager.getLaunchIntentForPackage(pkg)
                        if (i == null) {
                            Log.w(TAG, "no launch intent for $pkg")
                        } else {
                            // Behind the phone's own lock: the PIN first, if set.
                            openBehindLock(pkg, i)
                        }
                    }
                },
                CharterTheme.stackParams(this, 8),
            )
        }
    }

    /**
     * One row, two buttons: Wi-Fi and Bluetooth, each opening the platform's
     * own page (the settings app is on the LockTask allowlist for exactly
     * this — WardenController.lockTaskPackages). A device without the radio,
     * or one where no system app serves the page, simply shows no button for it.
     *
     * The whole row stays hidden until the while-locked restrictions are really
     * in force, since those pages lead on to the rest of Settings. [callPoll]
     * keeps that up to date, and a tap checks once more before it opens anything.
     */
    private fun paintConnectionsRow(
        root: LinearLayout,
        posture: CharterCore.Connections?,
        closed: Boolean,
    ) {
        connectionsRow = null
        val status = text("", CharterTheme.FS_SMALL, CharterTheme.INK_TEXT_2, 6)
        val container = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            visibility = if (closed) android.view.View.VISIBLE else android.view.View.GONE
        }
        fun open(intent: Intent, what: String) {
            fun closed(): Boolean = Connections.lockedSurfaceClosed(this).also {
                if (!it) container.visibility = android.view.View.GONE
            }
            if (!closed()) return
            // Behind the phone's own lock: the PIN first, if set. The
            // restrictions are checked again once it is given.
            openBehindLock(
                "$what settings",
                intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
                stillWanted = { closed() },
            ) { ok ->
                // Honest, never silent.
                status.text = if (ok) "" else "Couldn’t open $what settings — tell your guardian."
            }
        }
        val wifi = Connections.systemPage(this, Connections.wifiIntent())
            .takeIf { Connections.hasWifi(this) }
        val bluetooth = Connections.systemPage(this, Connections.bluetoothIntent())
            .takeIf { Connections.hasBluetooth(this) }
        val buttons = buildList {
            if (wifi != null) {
                add(
                    CharterTheme.secondaryButton(this@LockActivity, "Wi-Fi", onInk = true).apply {
                        setOnClickListener { open(Intent(wifi), "Wi-Fi") }
                    },
                )
            }
            if (bluetooth != null) {
                add(
                    CharterTheme.secondaryButton(this@LockActivity, "Bluetooth", onInk = true).apply {
                        setOnClickListener { open(Intent(bluetooth), "Bluetooth") }
                    },
                )
            }
        }
        if (buttons.isEmpty()) return
        val row = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER
        }
        buttons.forEachIndexed { i, b ->
            row.addView(
                b,
                LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                    if (i > 0) marginStart = dp(8)
                },
            )
        }
        container.addView(row, CharterTheme.stackParams(this, 10))
        // Say what the guardian chose, so a network that won't join isn't a
        // mystery (the platform's own message is a terse "blocked by admin").
        Connections.limitNote(posture?.wifi, posture?.bluetooth)?.let {
            container.addView(text(it, CharterTheme.FS_SMALL, CharterTheme.INK_TEXT_2, 6))
        }
        container.addView(status)
        root.addView(container)
        connectionsRow = container
    }

    private fun renderViews(
        info: CharterCore.LockInfo?,
        paired: Boolean,
        lifelineView: CharterCore.LifelineView = CharterCore.LifelineView(),
        emergencyNumber: String? = null,
        connections: CharterCore.Connections? = null,
        lockedSurfaceClosed: Boolean = false,
    ) {
        val lifeline = lifelineView.numbers
        // The tree below replaces the old one: a status line written after this
        // point goes to a view of this render (see showCallStatus).
        callStatusView = null
        callButtons.clear()
        breakGlassStatusView = null
        // Three deliberate zones rather than one centred blob: the clock owns
        // the top, what Kintrinsic has to say sits directly under it, and the
        // ward's ways out are anchored at the BOTTOM, within thumb reach. The
        // old single centred column left a dead void under the clock and
        // pushed "Ask for more time" — the sanctioned exit — off the bottom
        // edge, where it was clipped by the gesture bar.
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER_HORIZONTAL
        }
        // Filled below: the message block, then this spring, then the actions.
        // With the ScrollView's fillViewport it pushes the actions down when
        // there is room, and collapses to nothing when a full lifeline (five
        // numbers + emergency + break-glass) needs every pixel to scroll.
        val spring = android.view.View(this)
        val springAbove = android.view.View(this)

        // ── Vital signs ────────────────────────────────────────────────────
        // Pinned to the top, ahead of anything Kintrinsic has to say: the phone
        // being out of hours never makes the time, the charge or the signal
        // less true. Locking a child out of their clock is enforcement
        // spilling into things that were never the point.
        val screen = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(Color.parseColor(CharterTheme.INK_BG))
            setPadding(dp(22), dp(18), dp(22), dp(22))
            // LockTask hides the status bar, so this window is full-bleed to
            // the physical top edge — and on a hole-punch phone (the ward's
            // Pixel 4a 5G) the battery gauge would land UNDER the camera.
            // Inset by whatever the display actually reserves: cutout, status
            // bar, gesture bar. Fixed padding was wrong on real glass.
            setOnApplyWindowInsetsListener { v, insets ->
                val pad = insets.getInsets(
                    android.view.WindowInsets.Type.statusBars() or
                        android.view.WindowInsets.Type.displayCutout() or
                        android.view.WindowInsets.Type.navigationBars(),
                )
                v.setPadding(
                    dp(22) + pad.left,
                    dp(18) + pad.top,
                    dp(22) + pad.right,
                    dp(22) + pad.bottom,
                )
                insets
            }
        }
        val bar = VitalsBar(this)
        vitalsBar = bar
        screen.addView(
            bar,
            LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            ),
        )
        clockView = TextView(this).apply {
            textSize = CharterTheme.FS_DISPLAY
            setTextColor(Color.parseColor(CharterTheme.INK_TEXT))
            gravity = Gravity.CENTER
            letterSpacing = -0.02f
            setPadding(0, dp(14), 0, 0)
        }
        dateView = text("", 16f, CharterTheme.INK_TEXT_2, dp(2))
        screen.addView(clockView)
        screen.addView(dateView)
        paintClock() // paint now — never show an empty clock waiting for a tick

        root.addView(
            springAbove,
            LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f),
        )
        root.addView(text(info?.title ?: "Locked", CharterTheme.FS_TITLE, CharterTheme.INK_TEXT, 24))
        if (!info?.comeBack.isNullOrEmpty()) {
            root.addView(text(info!!.comeBack, CharterTheme.FS_SECTION, CharterTheme.INK_TEXT_2, 14))
        }
        if (!info?.usedLine.isNullOrEmpty()) {
            root.addView(text(info!!.usedLine, CharterTheme.FS_SMALL, CharterTheme.INK_TEXT_2, 20))
        }
        if (intent?.getStringExtra("reason") == CharterCore.USAGE_ACCESS_REASON) paintUsageAccessRow(root)
        // The guardian reset this phone's screen lock: the child sees why their
        // old PIN is refused, here as on the lock screen's notification.
        screenLockLine = text("", CharterTheme.FS_SMALL, CharterTheme.WARN_ON_INK, 20).also {
            root.addView(it)
            paintScreenLockLine(screenLockNotice)
        }

        // "Ask for more time" — the sanctioned exit. One-shot per lock; the
        // ward picks how much (10 min, 20 min, 1 hour, or a typed amount —
        // the fixed 30 it used to send also fixed what the guardian could
        // answer with); limitHit routed from the CURRENT lock reason (level
        // state, M7: schedule reason → schedule pool, else budget — a bedtime
        // ask charged to the budget pool would never unlock).
        root.addView(
            spring,
            LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f),
        )

        val askStatus = text("", CharterTheme.FS_SMALL, CharterTheme.OK_ON_INK, 12)
        // A stand-down waits for a PERSON, not for minutes. The cap is applied
        // after both extension pools (contract: "Precedence — the cap is applied
        // AFTER both extension pools"), so no grant can lift it: a ward who asked
        // here was told "✓ Your guardian added more time" by a phone that stayed
        // locked, which teaches a child that asking doesn't work. The button is
        // the wrong shape for this wall, so it isn't offered — the guardian's own
        // "Allow back on" is what ends it.
        val standDown = info?.reason == "standdown"
        // A device that is off until a guardian opens it has given the ward no
        // time at all, so there is no "more" to ask for. It's also the whole
        // route in on a spare tablet someone picks up when their own phone is
        // flat, which is exactly when they cannot ask from their own phone.
        val askLabel = if (info?.dormant == true) "Ask to use this" else "Ask for more time"
        // A child with any named time is offered a type for the ask (§Times):
        // Free time or one of theirs, defaulting by the schedule. None offered
        // (no named time) is the untyped ask it has always been.
        val offered = info?.askTimes.orEmpty()
        val chosen = AskType.resolve(offered, askTimeId, info?.defaultAskTime)
        val askBtn = CharterTheme.primaryButton(this, askLabel)
        // Sends the ask for [minutes]. Called from the amount chooser below,
        // never straight from the button: how much is the ward's call.
        fun submitAsk(minutes: Int) {
            askMinutes = minutes
            askBtn.isEnabled = false
            asked = true
            askStatus.text = "Asking…"
            val limitHit = if (info?.reason == "schedule") "schedule" else "budget"
            val params = AskType.params(
                minutes,
                limitHit,
                AskType.resolve(offered, askTimeId, info?.defaultAskTime)?.id,
            )
            askWorker.post {
                val res = runCatching {
                    CharterCore.submitRequest("time.extend", params)
                }.getOrNull()
                runOnUiThread {
                    if (res?.reqId != null) {
                        askReqId = res.reqId
                        askOutcome = "pending"
                        askCreatedAt = System.currentTimeMillis() / 1000
                        paintAsk()
                        watchAskOutcome(res.reqId)
                    } else {
                        // Failed to even submit — let the ward retry.
                        asked = false
                        askOutcome = null
                        paintAsk()
                        askStatus.text = res.wardMessageOr("Couldn't reach your guardian — try again.")
                    }
                }
            }
        }
        // "Custom…": a typed number of minutes, 1..=1440 (the wire's u16 cap —
        // the core refuses anything else before it leaves, so say so here
        // rather than report a failed send). Re-shown with the hint on a bad
        // entry; a cancel sends nothing and leaves the button live.
        fun promptCustomMinutes(error: String? = null) {
            val input = EditText(this).apply {
                inputType = InputType.TYPE_CLASS_NUMBER
                hint = "Minutes"
                askMinutes?.takeIf { it !in AskMinutes.PRESETS }?.let { setText(it.toString()) }
                if (error != null) setError(error)
                setSelection(text.length)
            }
            android.app.AlertDialog.Builder(this@LockActivity)
                .setTitle("How many minutes?")
                .setView(input)
                .setPositiveButton("Ask") { dialog, _ ->
                    dialog.dismiss()
                    val minutes = AskMinutes.parseCustom(input.text?.toString())
                    if (minutes != null) submitAsk(minutes) else promptCustomMinutes(AskMinutes.CUSTOM_RANGE_HINT)
                }
                .setNegativeButton("Cancel", null)
                .show()
        }
        askBtn.setOnClickListener {
            if (asked) return@setOnClickListener
            // How much: a tap on an amount sends it, the way the type chooser
            // works; the last pick (else 20 min) is the one marked.
            val labels = AskMinutes.chooserLabels().toTypedArray()
            android.app.AlertDialog.Builder(this@LockActivity)
                .setTitle("How much more time?")
                .setSingleChoiceItems(labels, AskMinutes.checkedIndex(askMinutes)) { dialog, which ->
                    dialog.dismiss()
                    if (which == AskMinutes.CUSTOM_INDEX) {
                        promptCustomMinutes()
                    } else {
                        submitAsk(AskMinutes.PRESETS[which])
                    }
                }
                .setNegativeButton("Cancel", null)
                .show()
        }
        if (!standDown) {
            if (chosen != null && offered.size > 1) {
                root.addView(
                    CharterTheme.secondaryButton(this, AskType.chooserLabel(chosen), onInk = true).apply {
                        setOnClickListener {
                            if (asked) return@setOnClickListener
                            val labels = offered.map { it.label }.toTypedArray()
                            android.app.AlertDialog.Builder(this@LockActivity)
                                .setTitle("Ask for more…")
                                .setSingleChoiceItems(
                                    labels,
                                    offered.indexOfFirst { it.id == chosen.id }.coerceAtLeast(0),
                                ) { dialog, which ->
                                    askTimeId = offered[which].id
                                    text = AskType.chooserLabel(offered[which])
                                    dialog.dismiss()
                                }
                                .show()
                        }
                    },
                    CharterTheme.stackParams(this, 24),
                )
            }
            root.addView(askBtn, CharterTheme.stackParams(this, if (chosen != null && offered.size > 1) 8 else 24))
        }
        root.addView(askStatus)
        paintOpenRow(root, info)
        // Held as fields, like the vitals: the outcome is painted into the
        // CURRENT views on every rebuild, never into a captured one.
        askStatusView = askStatus
        // Left null under a stand-down: `paintAsk` returns early without a
        // button, so the line below is the last word rather than being
        // overwritten by a poll.
        askButton = if (standDown) null else askBtn
        pairedNow = paired
        if (standDown) {
            askStatus.text = "Your guardian said finish up for today. " +
                "They can switch this back on when they're ready."
        } else {
            paintAsk()
        }

        // A live call can ALWAYS be ended from the shade. Found on-device
        // 2026-07-24: with the dialer outside the LockTask allowlist, a
        // lifeline call ran headless — a rejected call rolled to voicemail
        // with no hang-up. The dialer is allowlisted now (init), but this
        // bar stays as the belt-and-braces: whatever happens to the in-call
        // UI, the shade itself can end the call.
        endCallButton = CharterTheme.button(
            this, "End call", CharterTheme.BRAND, "#FFFFFF", CharterTheme.BRAND_PRESS,
        ).apply {
            visibility = android.view.View.GONE
            setOnClickListener {
                val ended = runCatching {
                    @Suppress("DEPRECATION")
                    (getSystemService(Context.TELECOM_SERVICE) as android.telecom.TelecomManager)
                        .endCall()
                }.getOrDefault(false)
                if (!ended) {
                    text = "Couldn't end the call — tell your guardian"
                }
            }
        }
        root.addView(endCallButton, CharterTheme.stackParams(this, 12))

        // The communication lifeline (spec D9): a locked phone is still a
        // phone. One button per guardian number; ACTION_CALL places the call
        // directly (CALL_PHONE is DO-self-granted). The dialer/in-call UI is
        // on the LockTask allowlist (init) so the call has a face; every
        // other app stays suspended. Failure is honest, never silent.
        // A Wi-Fi-only device (a tablet) has no radio: ACTION_CALL goes nowhere.
        // Offer nothing rather than a button that takes the child's two-second
        // hold and then fails — see LifelineOffer.
        val offer = LifelineOffer.decide(
            canCall = LifelineOffer.canCall(this),
            numbers = lifeline.size,
            emergencyOn = emergencyNumber != null,
        )
        offer.note?.let { root.addView(text(it, CharterTheme.FS_SMALL, CharterTheme.INK_TEXT_2, 16)) }
        if (offer.showCallButtons || offer.showEmergency) {
            val callStatus = text("", 14f, CharterTheme.INK_TEXT_2, 8)
            for (entry in if (offer.showCallButtons) lifeline else emptyList()) {
                root.addView(
                    callButton(
                        label = "Call ${entry.label}",
                        who = entry.label,
                        number = entry.number,
                        holdMs = HOLD_MS,
                    ),
                )
            }
            // The platform's own emergency number, when the family turned it
            // on. A longer hold: a false 999 is its own harm.
            if (offer.showEmergency && emergencyNumber != null) {
                root.addView(
                    callButton(
                        label = "Emergency $emergencyNumber",
                        who = "emergency services",
                        number = emergencyNumber,
                        holdMs = EMERGENCY_HOLD_MS,
                        emergency = true,
                    ),
                )
            }
            callStatus.text = callStatusText
            callStatusView = callStatus
            root.addView(callStatus)
        }

        // The torch, when the guardian has enabled it. Sits with the lifeline
        // rather than under break-glass on purpose: needing light is not an
        // emergency, and making a child "break the glass" to see in the dark
        // would teach them the emergency button is for ordinary things.
        // A story the family agreed may finish (spec 2026-07-29). Controls only
        // appear when audio is ACTUALLY sounding and the clause exempts
        // something — a pause button over silence would be a puzzle, and one
        // over a `stop` agreement would be a promise the lock is about to break.
        val am = getSystemService(Context.AUDIO_SERVICE) as android.media.AudioManager
        val listening = runCatching {
            if (am.isMusicActive) {
                CharterCore.listeningView(System.currentTimeMillis() / 1000, true, true)
            } else {
                null
            }
        }.getOrNull()
        if (listening != null && listening.exempt.isNotEmpty()) {
            listening.secsLeft?.let { secs ->
                // Say when it ends. Cutting out silently at minute 30 is the
                // same surprise in a smaller box.
                root.addView(
                    text(
                        "Listening ends in ${humanizeMins(secs)}.",
                        CharterTheme.FS_SMALL,
                        CharterTheme.INK_TEXT_2,
                        6,
                    ),
                )
            }
            val row = LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = android.view.Gravity.CENTER
            }
            fun mediaButton(label: String, onTap: () -> Unit) =
                CharterTheme.secondaryButton(this, label, onInk = true).apply {
                    setOnClickListener { onTap() }
                }
            row.addView(
                mediaButton("Vol −") {
                    am.adjustStreamVolume(
                        android.media.AudioManager.STREAM_MUSIC,
                        android.media.AudioManager.ADJUST_LOWER,
                        android.media.AudioManager.FLAG_SHOW_UI,
                    )
                },
            )
            row.addView(
                mediaButton("Pause / play") {
                    // Goes to whoever holds the media session — we neither know
                    // nor need to know which app is playing.
                    val down = android.view.KeyEvent(
                        android.view.KeyEvent.ACTION_DOWN,
                        android.view.KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE,
                    )
                    am.dispatchMediaKeyEvent(down)
                    am.dispatchMediaKeyEvent(
                        android.view.KeyEvent(
                            android.view.KeyEvent.ACTION_UP,
                            android.view.KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE,
                        ),
                    )
                },
            )
            row.addView(
                mediaButton("Vol +") {
                    am.adjustStreamVolume(
                        android.media.AudioManager.STREAM_MUSIC,
                        android.media.AudioManager.ADJUST_RAISE,
                        android.media.AudioManager.FLAG_SHOW_UI,
                    )
                },
            )
            root.addView(row, CharterTheme.stackParams(this, 10))
        }

        if (lifelineView.torch && torchCameraId != null) {
            torchButton = CharterTheme.secondaryButton(this, "", onInk = true).apply {
                setOnClickListener { toggleTorch() }
            }
            root.addView(torchButton, CharterTheme.stackParams(this, 10))
            paintTorch()
        } else {
            torchButton = null
        }

        // Wi-Fi and Bluetooth (see Connections). LockTask takes the status bar
        // and Quick Settings with it, so without these a ward could open
        // Duolingo from the Open row and find it offline, or start a story with
        // their headphones unconnected and no way to fix either. Next to the
        // torch, in thumb reach: plumbing, offered plainly, no guardian
        // switch — connecting to a network grants no screen time.
        paintConnectionsRow(root, connections, lockedSurfaceClosed)

        // "Unlock phone": the phone's own credential, entered from the shade.
        // After a reboot the Open row is empty until the first unlock, and the
        // shade covers the keyguard, so without this the only way to the
        // bouncer was the Wi-Fi button. Unlocking opens nothing: the shade
        // stays (LockTask). It unlocks the phone's storage, so messages arrive.
        unlockButton = CharterTheme.secondaryButton(this, "Unlock phone", onInk = true).apply {
            visibility = if (unlockWanted()) android.view.View.VISIBLE else android.view.View.GONE
            setOnClickListener { unlockPhone() }
        }
        root.addView(unlockButton, CharterTheme.stackParams(this, 10))

        // Break-glass (design memo 2026-07-24): the fire alarm. Nothing stops
        // the ward using it — no approval, no network needed — and using it is
        // LOUD: journaled, the guardian is told, it shows in the week. There
        // is deliberately no cooldown or cap: a technical limit on an
        // emergency button rebuilds the cage. Overuse is a conversation.
        val bg = lifelineView.breakGlass
        if (bg != null) {
            val bgStatus = text("", 14f, CharterTheme.INK_TEXT_2, 8)
            breakGlassStatusView = bgStatus
            // Only numbers actually drawn above may be pointed to.
            val numbersAbove = offer.showCallButtons && lifeline.isNotEmpty()
            root.addView(CharterTheme.secondaryButton(this, "", onInk = true).apply {
                val mins = bg.durationMinutes
                val fullScope = bg.scope == "full"
                text = "Emergency unlock — hold"
                var holdRunnable: Runnable? = null
                // The glass has actually been broken. Lifting the finger must
                // not wipe the outcome off the screen — under `calls` the
                // message is the ONLY thing the ward gets to see, since the
                // shade itself doesn't move.
                var fired = false
                setOnTouchListener { v, ev ->
                    when (ev.actionMasked) {
                        android.view.MotionEvent.ACTION_DOWN -> {
                            v.performHapticFeedback(
                                android.view.HapticFeedbackConstants.VIRTUAL_KEY,
                            )
                            // Say plainly what the hold does (see
                            // breakGlassHoldLine).
                            bgStatus.text = breakGlassHoldLine(fullScope, mins, numbersAbove)
                            val r = Runnable {
                                v.performHapticFeedback(
                                    android.view.HapticFeedbackConstants.LONG_PRESS,
                                )
                                val pressedAt = System.currentTimeMillis() / 1000
                                fired = true
                                // The warden's lock and the journal's fsyncs are
                                // never taken on the main thread: the break goes
                                // to an executor of its own (never queued behind
                                // an ask's relay IO; it may still wait for the
                                // warden lock, which is accepted), and the
                                // result comes back here. The hold looks and
                                // feels the same, and says it is working.
                                bgStatus.text = "Working…"
                                val onWorker = Runnable {
                                    val res = runCatching { CharterCore.breakGlass(pressedAt) }
                                        .onFailure { Log.w(TAG, "break-glass failed: ${it.javaClass.simpleName}") }
                                        .getOrNull()
                                    if (res != null && res.allowed) {
                                        // The row in "Activity on this phone",
                                        // off this thread too, dated by the
                                        // press and carrying the scope. Best
                                        // effort: the unlock has happened.
                                        runCatching {
                                            org.forgesworn.charter.enforce.EmergencyUse
                                                .recordUnlock(applicationContext, pressedAt, res.scope)
                                        }
                                    }
                                    ui.post {
                                        if (isDestroyed) return@post
                                        (breakGlassStatusView ?: bgStatus).text =
                                            breakGlassLine(res, numbersAbove)
                                        if (res != null && res.allowed && res.scope == "full") {
                                            runCatching { stopLockTask() }
                                            finish()
                                        }
                                    }
                                }
                                val queued = runCatching { breakGlassExecutor.execute(onWorker) }.isSuccess
                                if (!queued) {
                                    // The executor is gone (the shade is closing):
                                    // nothing here may block the main thread.
                                    Thread(onWorker, "break-glass").apply { isDaemon = true }.start()
                                }
                            }
                            holdRunnable = r
                            ui.postDelayed(r, EMERGENCY_HOLD_MS)
                            true
                        }
                        android.view.MotionEvent.ACTION_UP,
                        android.view.MotionEvent.ACTION_CANCEL,
                        -> {
                            holdRunnable?.let { ui.removeCallbacks(it) }
                            holdRunnable = null
                            if (!fired) bgStatus.text = ""
                            v.performClick()
                            true
                        }
                        else -> false
                    }
                }
            })
            root.addView(bgStatus)
        }

        // The clock costs vertical space, and a full lifeline (5 numbers +
        // emergency + break-glass) can outgrow a small screen — so the Kintrinsic
        // block scrolls inside what's left. A lifeline button pushed off the
        // bottom edge is a call that doesn't happen.
        val scroll = android.widget.ScrollView(this).apply {
            isFillViewport = true
            addView(
                root,
                ViewGroup.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT,
                    ViewGroup.LayoutParams.WRAP_CONTENT,
                ),
            )
        }
        screen.addView(
            scroll,
            LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f),
        )

        // Vitals are read off the main thread; paint whatever we can now so
        // the strip isn't blank for the first tick.
        askWorker.post {
            val snap = runCatching { Vitals.read(this@LockActivity) }.getOrNull()
            if (snap != null) runOnUiThread { vitalsBar?.update(snap) }
        }

        setContentView(screen, ViewGroup.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))

        // A press counting on a button this render did not rebuild (no longer
        // offered, or its number changed) would fire with nothing to cancel
        // it: called off, as if tapped.
        countdowns.keepOnly(callButtons.keys.toSet())
    }
}

/**
 * Whether the shade must repaint for its lifeline: the core's ([current], null
 * when it could not be read) differs from the one the shade was built from
 * ([rendered], null before the first render). A failed read never repaints.
 */
internal fun lifelineRepaintWanted(
    rendered: CharterCore.LifelineView?,
    current: CharterCore.LifelineView?,
): Boolean = rendered != null && current != null && rendered != current

/**
 * What the break-glass line says once the core has answered ([res] null: the
 * call threw). [numbersAbove]: the shade drew lifeline numbers above it.
 *
 * - The full scope unlocks the phone: "Unlocked.".
 * - The calls scope changes nothing about enforcement, so it is NOT
 *   "Unlocked": telling a child otherwise while the shade sits in front of
 *   them is the silent lie this whole screen exists to avoid. Journaled means
 *   saved on this phone, not delivered: the alert goes out when the phone is
 *   online, and nothing here can know the guardian has seen it. So it never
 *   says the guardian has been told, only that the alert is saved and will be
 *   sent, or that it could not be saved.
 * - It points to the numbers above only when there are some.
 * - Only the core's "not-enabled" means the family switched it off. Any other
 *   refusal, an error, an empty answer or one that would not parse is a fault
 *   the ward can retry, never "switched off".
 */
internal fun breakGlassLine(res: CharterCore.BreakGlassResult?, numbersAbove: Boolean): String {
    val call = if (numbersAbove) " You can call the numbers above now." else ""
    return when {
        res == null -> BREAK_GLASS_TRY_AGAIN
        res.allowed && res.scope == "full" -> "Unlocked."
        res.allowed && res.journaled ->
            "Your alert is saved. It will be sent to your guardian when this phone is online.$call"
        res.allowed ->
            "Your alert couldn't be saved, so your guardian may not get it.$call"
        res.reason == "not-enabled" -> "Emergency unlock isn't switched on for this phone."
        else -> BREAK_GLASS_TRY_AGAIN
    }
}

/**
 * What the emergency unlock says while it is held. Only the full scope opens
 * the phone (the warden lifts the lock on it alone). Under the calls scope the
 * hold sends the guardian an alert and the shade stays, so that is the promise,
 * and the numbers above are pointed to only when there are some.
 */
internal fun breakGlassHoldLine(fullScope: Boolean, mins: Int, numbersAbove: Boolean): String = when {
    fullScope -> "Keep holding: this opens your whole phone for $mins minutes."
    numbersAbove ->
        "Keep holding: this sends your guardian an alert that you need them. The phone " +
            "stays locked — the numbers above still call, as they always do."
    else -> "Keep holding: this sends your guardian an alert that you need them. The phone stays locked."
}

internal const val BREAK_GLASS_TRY_AGAIN = "Couldn't use the emergency unlock. Try again."

/**
 * The copy the shade shows. The core's lock copy describes the CORE's lock, and
 * the core is not what put up a lock standing in for a failing app gate
 * ([org.forgesworn.charter.service.DegradedAppGate]): asked about that one it
 * answers "Unlocked", which a locked shade then printed as its headline
 * (emulator round, 2026-09-28). A shade is only ever up while the ward is
 * locked, so it never says otherwise: the stand-in gets its own words, and any
 * other core "not locked" (a lock the core has just lifted, which the shade is
 * about to dismiss itself for) reads plainly as "Locked".
 */
/** The shade offers "Unlock phone" only while the phone has its own lock and
 *  that lock is up: with none, or once unlocked, there is nothing to enter. */
internal fun unlockOffered(secure: Boolean, keyguardLocked: Boolean): Boolean = secure && keyguardLocked

internal const val USAGE_ACCESS_NO_PAGE =
    "This phone has no usage access page to open. Ask your guardian to turn it back on for Kintrinsic. " +
        "The emergency unlock and emergency calls still work."

/** What the usage-access row says once the ward is back from the setting. */
internal fun usageAccessAfterPress(held: Boolean): String = if (held) {
    "Usage access is back on. This lifts in a moment."
} else {
    "Usage access is still off. If it won’t switch on, tell your guardian. " +
        "The emergency unlock and emergency calls still work."
}

/** A lock the warden puts up in place of something that failed, not the core's
 *  own: a failing app gate, usage access switched off on a metered ward, or a
 *  usage ledger that will not read. */
internal fun standInReason(reason: String?): Boolean =
    reason == org.forgesworn.charter.service.DegradedAppGate.DEGRADED_REASON ||
        reason == CharterCore.USAGE_ACCESS_REASON ||
        reason == CharterCore.LEDGER_UNREADABLE_REASON

internal fun shadeInfo(
    info: CharterCore.LockInfo?,
    standIn: Boolean,
    usageAccess: Boolean = false,
    ledger: Boolean = false,
): CharterCore.LockInfo? {
    if (info == null || info.locked) return info
    return if (usageAccess) {
        info.copy(
            locked = true,
            title = "Locked for now",
            comeBack = "Usage access is off, so this phone can't count screen time. Turn it back on to carry on.",
            dormant = false,
        )
    } else if (ledger) {
        info.copy(
            locked = true,
            title = "Locked for now",
            comeBack = "This phone can't read its screen-time record at the moment. It opens again as soon as it can.",
            dormant = false,
        )
    } else if (standIn) {
        info.copy(
            locked = true,
            title = "Locked for now",
            comeBack = "This phone can't check its apps at the moment. It opens again as soon as it can.",
            dormant = false,
        )
    } else {
        info.copy(locked = true, title = "Locked", comeBack = "", dormant = false)
    }
}
