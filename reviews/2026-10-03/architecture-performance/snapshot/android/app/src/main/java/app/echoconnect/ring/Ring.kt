package app.echoconnect.ring

import android.app.*
import android.content.*
import android.media.*
import android.os.*
import app.echoconnect.*
import app.echoconnect.ui.RingActivity
import org.json.JSONObject

object Ring : Plugin {
    override val handles = setOf("kdeconnect.findmyphone.request")
    private var sound: Ringtone? = null
    private var volume: Int? = null
    override fun onPacket(ctx: Context, laptop: String, type: String, body: JSONObject) {
        if (!Prefs.on(ctx, "ring")) return
        Work.main.post { if (sound != null) stop(ctx) else startRing(ctx) }
    }
    private fun startRing(ctx: Context) {
        val audio = ctx.getSystemService(AudioManager::class.java)
        volume = audio.getStreamVolume(AudioManager.STREAM_ALARM)
        audio.setStreamVolume(AudioManager.STREAM_ALARM, audio.getStreamMaxVolume(AudioManager.STREAM_ALARM), 0)
        sound = RingtoneManager.getRingtone(ctx, RingtoneManager.getDefaultUri(RingtoneManager.TYPE_ALARM)).apply {
            audioAttributes = AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_ALARM).build()
            isLooping = true
            play()
        }
        ctx.getSystemService(Vibrator::class.java).vibrate(VibrationEffect.createWaveform(longArrayOf(0, 700, 500), 0))
        val intent = PendingIntent.getActivity(ctx, 30, Intent(ctx, RingActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK), PendingIntent.FLAG_IMMUTABLE)
        ctx.getSystemService(NotificationManager::class.java).notify(Notify.ID_RING, Notification.Builder(ctx, Notify.RING)
            .setSmallIcon(R.drawable.ic_phone_ring).setContentTitle("Your laptop is ringing this phone")
            .setCategory(Notification.CATEGORY_ALARM).setContentIntent(intent).setFullScreenIntent(intent, true)
            .addAction(Notification.Action.Builder(null, "Stop ringing", Notify.action(ctx, NotificationActions.STOP_RING, 31)).build()).build())
        Work.main.postDelayed({ stop(ctx) }, 120_000)
    }
    fun stop(ctx: Context) {
        sound?.stop(); sound = null
        ctx.getSystemService(Vibrator::class.java).cancel()
        volume?.let { ctx.getSystemService(AudioManager::class.java).setStreamVolume(AudioManager.STREAM_ALARM, it, 0) }; volume = null
        ctx.getSystemService(NotificationManager::class.java).cancel(Notify.ID_RING)
    }
}
