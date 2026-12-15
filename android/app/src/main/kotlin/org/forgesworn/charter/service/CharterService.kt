package org.forgesworn.charter.service

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.os.Handler
import android.os.HandlerThread
import android.os.IBinder
import android.os.PowerManager
import android.os.SystemClock
import android.util.Log
import org.forgesworn.charter.MainActivity
import org.forgesworn.charter.admin.QrSetup

/**
 * The loop host (port-spec §3.3) — the Android analog of charterd's run loop.
 * A foreground service that drives [WardenController.tickAndApply] on a worker
 * thread. Started by [BootReceiver] on boot/replace and by the DPC on provision;
 * enforcement re-arms level-triggered on every (re)start, so a crash/restart
 * self-heals rather than losing (or getting stuck in) a lock.
 *
 * ## Why the loop watches the screen
 *
 * A ward's phone spends most of the day in a pocket, and a dark screen is the
 * one state in which Kintrinsic has nothing to decide: no app is being used, so no
 * time accrues, nobody is waiting at a lock screen for an answer, and no
 * warning is worth showing. Ticking twice a second and opening a fresh relay
 * connection four times a minute through all of that was the whole background
 * drain — thousands of needless CPU and radio wake-ups a day on a phone doing
 * nothing (decented, 2026-08-01).
 *
 * So both loops slow right down while the screen is off and snap back the
 * instant it lights, before the ward can reach anything. Nothing here changes
 * *what* is enforced: every decision stays level-triggered off the stored
 * charter, so a slow tick lands the same lock a fast one would, only later —
 * and "later" is bounded by the screen coming on, which is the first moment a
 * lock could matter. The relay poll's own cursor self-heals a missed window.
 *
 * ## Why an alarm as well
 *
 * A `Handler` timer runs on the uptime clock, which stops while the CPU
 * sleeps, so in Doze the dark tick and the dark poll did not happen for hours
 * (05-B2), and nothing brought the warden back if the process was killed
 * (05-G1). [LivenessAlarm] fires through Doze every minute (every five on the
 * guardian's "Longer battery" setting while the screen is off, pulled forward
 * to the next known rule boundary) and [kick]s the
 * loops: it runs a tick or a poll that is overdue, holding a wake lock only
 * for as long as that takes, and restarts the service if it had died. It is
 * also the watchdog the port-spec names: a tick wedged for
 * [LivenessPolicy.WEDGED_MS] restarts the process.
 */
class CharterService : Service() {

    private lateinit var worker: HandlerThread
    private lateinit var handler: Handler
    private lateinit var slowWorker: HandlerThread
    private lateinit var slowHandler: Handler
    private lateinit var controller: WardenController
    /** The local link's own thread: NsdManager callbacks, the link monitor
     *  and the link's JNI calls, off the tick and poll threads. Those JNI calls
     *  take the native warden lock briefly, so one can still wait while a
     *  request is being sent (`charterSubmitRequest` holds it across its
     *  relay publish); nothing on this thread is UI-critical. */
    private lateinit var linkWorker: HandlerThread
    private lateinit var linkHandler: Handler
    private lateinit var linkDiscovery: LinkDiscovery
    /** The last `appliedSeq` the link monitor saw (link thread only). */
    private var lastAppliedSeq: Long? = null
    @Volatile private var running = false
    /** The screen's state as the LOOP understands it — see [screenReceiver]. */
    @Volatile private var interactive = true
    /** Both loops are running and may be re-paced — see [repace]. */
    @Volatile private var armed = false

    /** When the last enforcement tick / relay poll finished, and when the
     *  running tick (if any) started — `elapsedRealtime`, which counts deep
     *  sleep. 0 = never / none. Read by [kick]. */
    @Volatile private var lastTickAt = 0L
    @Volatile private var tickStartedAt = 0L
    @Volatile private var lastPollAt = 0L
    @Volatile private var pollStartedAt = 0L

    private var tickWake: PowerManager.WakeLock? = null
    private var pollWake: PowerManager.WakeLock? = null

    /** Brings the in-call screen up when a call rings during a lockout. */
    private val ringing by lazy { RingingWatch(this) { ActivityLockController.lockAlive } }

    /** One enforcement tick, timed for the watchdog. Worker thread only. */
    private fun runTick(screenWas: Boolean? = null) {
        tickStartedAt = SystemClock.elapsedRealtime()
        try {
            // Takes once READ_PHONE_STATE is held (granted at init); a no-op after.
            ringing.ensure()
            controller.tickAndApply(screenWas = screenWas)
            if (RelayPollPace.waiting()) {
                RelayPollPace.reconcile(org.forgesworn.charter.native.CharterCore.listRequests(128).associate { it.reqId to it.state })
            }
            // The D8 widget rides the tick (worker thread — JNI-safe);
            // level-triggered inside push(), so unchanged minutes are free.
            // Avoid widget JNI and launcher IPC while the display is off.
            if (screenWas == null && interactive) org.forgesworn.charter.ui.TimeLeftWidget.push(this)
            refreshAlarmBoundary()
        } catch (t: Throwable) {
            Log.e(TAG, "tick failed", t)
            // Whatever boundary was noted is now stale: keep the minute alarm
            // until a tick gets through (a stale "none" would hold five minutes).
            LivenessAlarm.noteBoundary(null, unknown = true)
            if (!interactive) LivenessAlarm.arm(this)
        } finally {
            tickStartedAt = 0L
            lastTickAt = SystemClock.elapsedRealtime()
        }
    }

    /**
     * "Longer battery" with the screen off stretches the liveness alarm to five
     * minutes, so after each such tick find the next moment the rules change
     * and re-time the alarm to land on it (see [LivenessHorizon]). Only in that
     * state: every other mode and a lit screen keep the minute alarm untouched.
     * If the rules cannot be read the alarm stays at a minute. Worker thread.
     */
    private fun refreshAlarmBoundary() {
        if (interactive || !RelayPollPace.longerBattery()) return
        runCatching {
            val nowMs = SystemClock.elapsedRealtime()
            val graceSecs = controller.listeningGraceEndsAtMs?.takeIf { it > nowMs }?.let { (it - nowMs) / 1000 }
            val secs = LivenessHorizon.nextChangeSecs(System.currentTimeMillis() / 1000, graceSecs)
            LivenessAlarm.noteBoundary(secs?.let { nowMs + it * 1000 })
        }.onFailure {
            Log.w(TAG, "could not read the next rule boundary: keeping the minute alarm", it)
            LivenessAlarm.noteBoundary(null, unknown = true)
        }
        LivenessAlarm.arm(this)
    }

    /** One relay round plus the install drain. Slow worker only. */
    private fun runPoll() {
        pollStartedAt = SystemClock.elapsedRealtime()
        try {
            RelayPollPace.configure(org.forgesworn.charter.native.CharterCore.pairingState().battery)
            val r = controller.pollOnce()
            handler.post { if (running) runTick() }
            // Every round logged: this is the bring-up visibility for the
            // on-metal gates (offline reasons are routine, not silent).
            Log.i(TAG, "poll: $r")
            // Same worker (both are blocking IO): enact any guardian-approved
            // installs the poll just delivered a grant for. Off the poll
            // watchdog: a download on a slow link is not a wedged relay, and
            // killing the process for it meant a slow phone never updated.
            // The download keeps its own deadline and resumes next round.
            pollStartedAt = 0L
            val installed = controller.drainAndInstall()
            if (installed > 0) Log.i(TAG, "drained $installed install(s)")
        } catch (t: Throwable) {
            Log.e(TAG, "poll failed", t)
        } finally {
            pollStartedAt = 0L
            lastPollAt = SystemClock.elapsedRealtime()
        }
    }

    /**
     * The local link monitor: discovery follows the link (browse only while
     * no guardian session is up), and a wrap the link applied posts an
     * enforcement tick at once, so a change made on the home network shows
     * within seconds even while the dark tick is a minute apart. Link thread.
     */
    private val linkMonitor = object : Runnable {
        override fun run() {
            if (!running) return
            val st = runCatching { org.forgesworn.charter.native.CharterCore.linkState() }.getOrNull()
            if (st != null) {
                linkDiscovery.onLinkState(st)
                if (LinkPolicy.appliedMoved(lastAppliedSeq, st.appliedSeq)) {
                    Log.i(TAG, "local link applied a change: ticking now")
                    handler.post { runTick() }
                }
                lastAppliedSeq = st.appliedSeq
            }
            linkHandler.postDelayed(this, if (interactive) LINK_MONITOR_MS else DARK_LINK_MONITOR_MS)
        }
    }

    /** Retry the local link now (network change, screen-on, liveness alarm):
     *  its native timers stop while the phone sleeps. Any thread.
     *  [rediscover] also ends a resting discovery window; the liveness alarm
     *  passes false, since it fires about every minute and would otherwise keep
     *  discovery (and its MulticastLock) running all the time. */
    private fun kickLink(rediscover: Boolean = true) {
        if (!::linkHandler.isInitialized) return
        linkHandler.post {
            runCatching { org.forgesworn.charter.native.CharterCore.linkKick() }
            // A resting discovery browses again at once.
            if (rediscover) linkDiscovery.wake()
        }
        linkHandler.removeCallbacks(linkMonitor)
        linkHandler.post(linkMonitor)
    }

    /** Set once this process has brought a QR-set-up phone's pairing check
     *  forward (docs/qr-setup.md); never twice per process. */
    private var pairingNudged = false

    /**
     * QR setup: once the setup wizard is done, an unpaired phone holding a
     * pairing link opens its pairing check and leaves a notice in the shade.
     * Does not rely on `onProfileProvisioningComplete`, which a fully managed
     * QR setup may never send. Never pairs anything: the link only pre-fills
     * the field behind the on-screen check (see `QrSetup`).
     */
    private fun maybeNudgePairing() {
        if (pairingNudged || !QrSetup.hasHeld(this)) return
        val paired = runCatching { org.forgesworn.charter.native.CharterCore.pairingState().paired }.getOrNull()
        val nudge = QrSetup.pairingNudge(QrSetup.held(this) != null, paired, QrSetup.userSetupComplete(this))
        if (nudge == QrSetup.Nudge.NONE) return
        pairingNudged = true
        if (nudge.notify) QrSetup.postPairingNotice(this)
        if (nudge.open) QrSetup.openPairingCheck(this)
    }

    private val tick = object : Runnable {
        override fun run() {
            if (!running) return
            runTick()
            runCatching { maybeNudgePairing() }
            handler.postDelayed(this, if (interactive) TICK_MS else DARK_TICK_MS)
        }
    }

    /**
     * Screen on/off is the pace-setter for both loops. These are protected
     * system broadcasts and cannot be declared in the manifest, so the service
     * holds the registration for its own lifetime.
     *
     * Each edge banks the interval that just ended with the state it was
     * actually spent in ([WardenController.tickAndApply]'s `screenWas`), THEN
     * re-paces. Without that, waking the phone would credit the whole dark
     * minute since the last slow tick as screen time and quietly bill the ward
     * a minute of their day for every glance at the clock.
     */
    private val screenReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            when (intent?.action) {
                Intent.ACTION_SCREEN_ON -> repace(nowInteractive = true)
                Intent.ACTION_SCREEN_OFF -> {
                    // Screen off re-locks: on a phone with its own screen lock,
                    // the shade comes back in front of any app opened from it,
                    // so waking never lands inside that app. Ahead of the
                    // banking tick on the same worker; the tick re-checks it.
                    handler.post { controller.raiseShade(screenOff = true) }
                    repace(nowInteractive = false)
                }
                // Unlocked by the ward: the same check, in case the screen-on
                // edge was missed (e.g. an always-on display).
                Intent.ACTION_USER_PRESENT -> userPresent()
            }
        }
    }

    /**
     * Close the books on the interval that just ended and restart both loops at
     * the new pace. Ordering is guaranteed by the single-threaded loopers: the
     * banking tick is queued ahead of the re-armed loop, so the core sees the
     * dark interval before it sees the lit one.
     */
    private fun repace(nowInteractive: Boolean) {
        val wasInteractive = interactive
        interactive = nowInteractive
        // Screen on: back to the minute alarm at once (and the enforcement tick
        // below is the immediate check). Screen off: re-time it for the dark.
        LivenessAlarm.arm(this)
        // Before the loops are armed there is nothing to re-pace and nothing to
        // bank — and re-posting `tick` here would race onCreate's own arming
        // into TWO self-perpetuating chains, doubling the drain this change
        // exists to remove. Recording the state is enough: the arming that
        // follows reads it.
        if (!running || !armed) return
        handler.removeCallbacks(tick)
        handler.post {
            // Bank the closing interval as what it WAS, not what it is now.
            runTick(screenWas = wasInteractive)
        }
        handler.post(tick)
        if (nowInteractive) kickLink()
        refreshRelay(prompt = nowInteractive)
    }

    /** The ward unlocked the phone: arm the minute alarm and check straight away. */
    private fun userPresent() {
        // Normally SCREEN_ON came first and this is just one more check. If it
        // was missed, take the same path as screen on: bank the dark interval
        // as dark, re-pace both loops and refresh the relay.
        if (!interactive) {
            repace(nowInteractive = true)
        } else {
            LivenessAlarm.arm(this)
            if (running && armed) handler.post { runTick() }
        }
    }

    // The slow (network) tick on its OWN thread: charterPollOnce blocks for
    // seconds on relay IO, and the Rust side releases the warden lock around
    // the network phases — so a slow relay costs a poll, never an enforcement
    // tick (the two-thread rule, port-spec §3.2).
    private fun pollInterval() = RelayPollPace.interval(interactive)

    private val relayLoop by lazy {
        RelayRoundLoop(
            now = { SystemClock.elapsedRealtime() },
            active = { running && armed }, interactive = { interactive },
            interval = { pollInterval() },
            post = { runnable, delay -> slowHandler.postDelayed(runnable, delay); Unit },
            remove = { slowHandler.removeCallbacks(it) }, work = { runPoll() },
        )
    }
    private val slowTick get() = relayLoop.round
    private fun refreshRelay(prompt: Boolean) = relayLoop.refresh(prompt)

    override fun onCreate() {
        super.onCreate()
        startForeground(NOTIF_ID, notification())
        worker = HandlerThread("charter-worker").apply { start() }
        handler = Handler(worker.looper)
        slowWorker = HandlerThread("charter-slow-worker").apply { start() }
        slowHandler = Handler(slowWorker.looper)
        RelayPollPace.onChange = {
            refreshRelay(prompt = true)
        }
        // The guardian moved the battery setting: re-time the alarm now.
        RelayPollPace.onModeChange = { LivenessAlarm.arm(this) }
        linkWorker = HandlerThread("charter-link-worker").apply { start() }
        linkHandler = Handler(linkWorker.looper)
        linkDiscovery = LinkDiscovery(this, linkHandler) { kickLink() }
        controller = WardenController.real(this)
        // Seed from the real screen rather than assuming lit: a service started
        // by BootReceiver or restarted by START_STICKY overnight would
        // otherwise spend the rest of the night at the fast pace.
        interactive = runCatching {
            (getSystemService(Context.POWER_SERVICE) as PowerManager).isInteractive
        }.getOrDefault(true)
        registerReceiver(
            screenReceiver,
            IntentFilter().apply {
                addAction(Intent.ACTION_SCREEN_ON)
                addAction(Intent.ACTION_SCREEN_OFF)
                addAction(Intent.ACTION_USER_PRESENT)
            },
            Context.RECEIVER_NOT_EXPORTED,
        )
        val pm = getSystemService(PowerManager::class.java)
        tickWake = runCatching {
            pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "charter:tick").apply { setReferenceCounted(false) }
        }.getOrNull()
        pollWake = runCatching {
            pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "charter:poll").apply { setReferenceCounted(false) }
        }.getOrNull()
        // Outside the power-save allowlist Doze rate-limits the liveness
        // alarm to roughly one every nine minutes. Said once, loudly, so a
        // phone test can tell the two cases apart.
        if (runCatching { pm.isIgnoringBatteryOptimizations(packageName) }.getOrDefault(false)) {
            Log.i(TAG, "on the power-save allowlist: the liveness alarm runs every minute in Doze")
        } else {
            Log.w(TAG, "NOT on the power-save allowlist: Doze may pace the liveness alarm to ~9 min")
        }
        running = true
        LivenessAlarm.arm(this)
        handler.post {
            // A native-load failure (a missing or mismatched library) throws
            // out of init; it must not kill the process into a START_STICKY
            // crash loop with the loops never armed (05-B13). The tick retries
            // a failed init on its own pace.
            tickStartedAt = SystemClock.elapsedRealtime()
            try {
                controller.init()
            } catch (t: Throwable) {
                Log.e(TAG, "warden init threw (the tick retries it)", t)
            } finally {
                tickStartedAt = 0L
            }
            armed = true
            handler.post(tick)
            slowHandler.post(slowTick)
            linkHandler.post { linkDiscovery.start() }
            linkHandler.post(linkMonitor)
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        // Every start may arrive through startForegroundService (the alarm,
        // the boot receiver, the DNS filter), so the foreground promise is
        // kept on every one, not only the first.
        runCatching { startForeground(NOTIF_ID, notification()) }
            .onFailure { Log.e(TAG, "startForeground failed", it) }
        LivenessAlarm.arm(this)
        if (intent?.action == ACTION_KICK) kick()
        return START_STICKY
    }

    /**
     * The liveness alarm's visit (05-B2/05-G1): run whatever the frozen
     * `Handler` loops have missed, each under a wake lock held only until it
     * finishes, and restart a wedged process. Main thread; the work itself is
     * posted to the loops' own workers, so it is serialised with them.
     */
    private fun kick() {
        try {
            val now = SystemClock.elapsedRealtime()
            if (LivenessPolicy.wedged(now, tickStartedAt)) {
                // A tick stuck this long holds every lock and decision where it
                // was. Restarting is the only move left: START_STICKY and the
                // alarm bring the service back, and it re-applies everything.
                Log.e(TAG, "enforcement tick wedged for ${(now - tickStartedAt) / 1000}s: restarting the process")
                android.os.Process.killProcess(android.os.Process.myPid())
                return
            }
            if (LivenessPolicy.pollWedged(now, pollStartedAt)) {
                // Same for the slow worker: a poll hung in relay IO stops every
                // later poll (and with it every guardian clause), and the
                // queue behind it never drains. Restart, as for the tick.
                Log.e(TAG, "relay poll hung for ${(now - pollStartedAt) / 1000}s: restarting the process")
                android.os.Process.killProcess(android.os.Process.myPid())
                return
            }
            if (!running || !armed) return
            val tickDue = LivenessPolicy.tickDue(
                now, lastTickAt, interactive, TICK_MS, LivenessAlarm.boundaryPassed(lastTickAt, now),
            )
            val pollDue = LivenessPolicy.pollDue(now, lastPollAt, interactive, pollInterval(), pollInterval())
            Log.i(TAG, "liveness kick: tick due=$tickDue poll due=$pollDue screen=${if (interactive) "on" else "off"}")
            kickLink(rediscover = false)
            if (tickDue) {
                val wl = tickWake
                runCatching { wl?.acquire(TICK_WAKE_MS) }
                val posted = handler.post {
                    try {
                        val n = SystemClock.elapsedRealtime()
                        if (LivenessPolicy.tickDue(
                                n, lastTickAt, interactive, TICK_MS, LivenessAlarm.boundaryPassed(lastTickAt, n),
                            )
                        ) runTick()
                    } finally {
                        runCatching { wl?.takeIf { it.isHeld }?.release() }
                    }
                }
                if (!posted) runCatching { wl?.takeIf { it.isHeld }?.release() }
            }
            if (pollDue) {
                val wl = pollWake
                runCatching { wl?.acquire(POLL_WAKE_MS) }
                val posted = slowHandler.post {
                    try {
                        val n = SystemClock.elapsedRealtime()
                        if (LivenessPolicy.pollDue(n, lastPollAt, interactive, pollInterval(), pollInterval())) {
                            relayLoop.overdueRound()
                        }
                    } finally {
                        runCatching { wl?.takeIf { it.isHeld }?.release() }
                    }
                }
                if (!posted) runCatching { wl?.takeIf { it.isHeld }?.release() }
            }
        } finally {
            LivenessReceiver.releaseBridge()
        }
    }

    override fun onDestroy() {
        RelayPollPace.onChange = null
        RelayPollPace.onModeChange = null
        running = false
        armed = false
        runCatching { unregisterReceiver(screenReceiver) }
        ringing.stop()
        runCatching { tickWake?.takeIf { it.isHeld }?.release() }
        runCatching { pollWake?.takeIf { it.isHeld }?.release() }
        if (::worker.isInitialized) worker.quitSafely()
        if (::slowWorker.isInitialized) slowWorker.quitSafely()
        if (::linkWorker.isInitialized) {
            linkHandler.removeCallbacks(linkMonitor)
            // quitSafely runs what is already queued, so the stop goes first.
            linkHandler.post { linkDiscovery.stop() }
            linkWorker.quitSafely()
        }
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun notification(): Notification {
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        val channel = NotificationChannel(CHANNEL, "Kintrinsic", NotificationManager.IMPORTANCE_LOW).apply {
            description = "Keeps screen-time limits running"
        }
        nm.createNotificationChannel(channel)
        return Notification.Builder(this, CHANNEL)
            .setContentTitle("Kintrinsic")
            .setContentText("Screen-time limits are active")
            .setSmallIcon(android.R.drawable.ic_lock_idle_lock)
            .setContentIntent(openApp(this))
            .setOngoing(true)
            .build()
    }

    companion object {
        private const val TAG = "CharterService"
        private const val CHANNEL = "charter-warden"
        private const val NOTIF_ID = 1001
        internal const val TICK_MS = 2_000L
        const val ACTION_KICK = "org.forgesworn.charter.KICK"
        /** Upper bounds on the kick's wake locks; each is released as soon as
         *  its tick or poll finishes. A poll is several relay round trips. */
        private const val TICK_WAKE_MS = 20_000L
        private const val POLL_WAKE_MS = 90_000L

        /**
         * The enforcement pace while the screen is off. Nothing accrues in the
         * dark and no lock can be met, so this only has to be short enough that
         * the books are never badly stale — and it MUST stay well under the
         * core's 300s per-tick accrual clamp, or a long dark stretch would
         * silently drop the interval it is meant to credit as idle.
         */
        internal const val DARK_TICK_MS = 60_000L

        /** Every Kintrinsic notification taps through to the app (ward request:
         *  a notification you can't act on is a dead end). */
        fun openApp(context: Context): PendingIntent = PendingIntent.getActivity(
            context,
            0,
            Intent(context, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )

        /** Relay poll cadence (D4: connection-per-poll; 2-day cursor self-heals). */
        internal const val SLOW_TICK_MS = RelayPollPace.USING_MS

        /**
         * The relay pace while the screen is off. Each poll is a fresh
         * connection, and a radio brought up four times a minute all night is
         * the single most expensive thing this app did. A phone in a pocket has
         * nobody waiting on the answer: what matters is that the poll happens
         * the moment the screen lights, which [repace] guarantees.
         */
        internal const val DARK_SLOW_TICK_MS = RelayPollPace.ASLEEP_MS

        /** How often the local link monitor reads the link's state: lit, a
         *  locally applied change is ticked within this; dark, it only keeps
         *  discovery in step (the screen-on kick runs it at once). */
        internal const val LINK_MONITOR_MS = 3_000L
        internal const val DARK_LINK_MONITOR_MS = 30_000L

        fun start(context: Context) {
            val intent = Intent(context, CharterService::class.java)
            context.startForegroundService(intent)
        }

        /** The liveness alarm's entry: starts the service if it is not
         *  running, and asks it to run whatever is overdue. */
        fun kick(context: Context) {
            context.startForegroundService(
                Intent(context, CharterService::class.java).setAction(ACTION_KICK),
            )
        }
    }
}
