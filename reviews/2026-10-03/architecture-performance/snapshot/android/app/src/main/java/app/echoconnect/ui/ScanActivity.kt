package app.echoconnect.ui

import android.Manifest
import android.os.Bundle
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.result.contract.ActivityResultContracts
import androidx.camera.core.*
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.core.content.ContextCompat
import app.echoconnect.*
import com.google.mlkit.vision.barcode.BarcodeScanning
import com.google.mlkit.vision.common.InputImage
import org.json.JSONObject
import java.util.concurrent.Executors

@androidx.annotation.OptIn(androidx.camera.core.ExperimentalGetImage::class)
class ScanActivity : ComponentActivity() {
    private val executor = Executors.newSingleThreadExecutor()
    private var consumed = false
    private val scanner = BarcodeScanning.getClient()
    private val permission = registerForActivityResult(ActivityResultContracts.RequestPermission()) { if (it) camera() else finish() }
    override fun onCreate(saved: Bundle?) { super.onCreate(saved); permission.launch(Manifest.permission.CAMERA) }
    @androidx.camera.core.ExperimentalGetImage
    private fun camera() {
        val preview = PreviewView(this)
        setContentView(preview)
        val provider = ProcessCameraProvider.getInstance(this)
        provider.addListener({
            val p = provider.get()
            val display = Preview.Builder().build().apply { surfaceProvider = preview.surfaceProvider }
            val analysis = ImageAnalysis.Builder().setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST).build()
            analysis.setAnalyzer(executor) { frame ->
                val image = frame.image
                if (image == null || consumed) { frame.close(); return@setAnalyzer }
                scanner.process(InputImage.fromMediaImage(image, frame.imageInfo.rotationDegrees)).addOnSuccessListener { codes ->
                    codes.firstNotNullOfOrNull { it.rawValue }?.let { raw ->
                        runCatching {
                            val o = JSONObject(raw)
                            require(o.optInt("version") == 1 && o.optString("app") == "echoconnect")
                            val id = o.getString("id"); val fingerprint = o.getString("fingerprint")
                            require(fingerprint.matches(Regex("[0-9a-fA-F]{64}")))
                            Connect.expectQr(id, fingerprint.lowercase())
                            if (Connect.connect(o.getString("host"), o.optInt("port", 1716))) {
                                consumed = true
                                o.optString("bluetooth").takeIf { it.matches(Regex("([0-9A-Fa-f]{2}:){5}[0-9A-Fa-f]{2}")) }?.let { Prefs.setLaptopBluetooth(this, it) }
                                finish()
                            }
                        }.onFailure { Toast.makeText(this, "Scan the pairing code shown by EchoFiles", Toast.LENGTH_SHORT).show() }
                    }
                }.addOnCompleteListener { frame.close() }
            }
            p.bindToLifecycle(this, CameraSelector.DEFAULT_BACK_CAMERA, display, analysis)
        }, ContextCompat.getMainExecutor(this))
    }
    override fun onDestroy() { scanner.close(); executor.shutdown(); super.onDestroy() }
}
