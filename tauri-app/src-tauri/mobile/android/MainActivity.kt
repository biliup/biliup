package com.biliup.app

import android.Manifest
import android.annotation.SuppressLint
import android.content.ContentValues
import android.content.Context
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Environment
import android.os.Handler
import android.os.Looper
import android.provider.MediaStore
import android.util.Log
import android.webkit.CookieManager
import android.webkit.URLUtil
import android.webkit.WebView
import android.widget.Toast
import androidx.activity.enableEdgeToEdge
import androidx.annotation.RequiresApi
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.io.InputStream
import java.net.HttpURLConnection
import java.net.URL
import java.util.concurrent.Executors

class MainActivity : TauriActivity() {

    private external fun initTlsVerifier(context: Context)

    override fun onCreate(savedInstanceState: Bundle?) {
        // Edge-to-edge must be enabled before `super.onCreate` so Android 15/16
        // system bar transparency and light/dark icon contrast work properly.
        enableEdgeToEdge()
        // Initialize `rustls-platform-verifier` before `super.onCreate` spawns
        // Tauri's Rust runtime and embedded server.
        ensureNativeTlsVerifierInitialized()
        super.onCreate(savedInstanceState)
        requestNotificationPermissionIfNeeded()
        startLocalForegroundService()
    }

    @SuppressLint("SetJavaScriptEnabled")
    override fun onWebViewCreate(webView: WebView) {
        super.onWebViewCreate(webView)
        webView.settings.apply {
            domStorageEnabled = true
            mediaPlaybackRequiresUserGesture = false
            databaseEnabled = true
        }
        CookieManager.getInstance().setAcceptCookie(true)

        webView.setDownloadListener { url, userAgent, contentDisposition, mimetype, _ ->
            startInAppDownload(url, userAgent, contentDisposition, mimetype)
        }
    }

    private fun ensureNativeTlsVerifierInitialized() {
        try {
            System.loadLibrary(NATIVE_LIB_NAME)
            initTlsVerifier(applicationContext)
        } catch (err: Throwable) {
            Log.e(TAG, "Failed to initialize rustls-platform-verifier", err)
        }
    }

    private fun requestNotificationPermissionIfNeeded() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return
        val granted = ContextCompat.checkSelfPermission(
            this,
            Manifest.permission.POST_NOTIFICATIONS,
        ) == PackageManager.PERMISSION_GRANTED
        if (!granted) {
            ActivityCompat.requestPermissions(
                this,
                arrayOf(Manifest.permission.POST_NOTIFICATIONS),
                REQUEST_POST_NOTIFICATIONS,
            )
        }
    }

    private fun startLocalForegroundService() {
        try {
            BiliupForegroundService.start(this)
        } catch (_: RuntimeException) {
            // Avoid crashing if background start restrictions momentarily deny launch.
        }
    }

    private fun startInAppDownload(
        url: String?,
        userAgent: String?,
        contentDisposition: String?,
        mimetype: String?,
    ) {
        if (url.isNullOrBlank()) return
        val parsed = runCatching { Uri.parse(url) }.getOrNull() ?: return
        val scheme = parsed.scheme?.lowercase() ?: return
        val host = parsed.host?.lowercase() ?: return
        if (scheme != "https" && !(scheme == "http" && isLoopbackHost(host))) {
            return
        }

        val fileName = sanitizeFileName(URLUtil.guessFileName(url, contentDisposition, mimetype))
        val effectiveMime = mimetype?.takeIf { it.isNotBlank() } ?: "application/octet-stream"
        val cookies = CookieManager.getInstance().getCookie(url)
        val appContext = applicationContext

        Toast.makeText(this, "已开始下载：$fileName", Toast.LENGTH_SHORT).show()

        downloadExecutor.execute {
            val result = runCatching {
                streamDownloadToStorage(
                    context = appContext,
                    initialUrl = url,
                    fileName = fileName,
                    mimeType = effectiveMime,
                    cookies = cookies,
                    userAgent = userAgent,
                )
            }
            mainHandler.post {
                result.fold(
                    onSuccess = { savedName ->
                        Toast.makeText(appContext, "下载完成：$savedName", Toast.LENGTH_SHORT).show()
                    },
                    onFailure = { err ->
                        Log.w(TAG, "In-app download failed for $fileName", err)
                        Toast.makeText(appContext, "下载失败：$fileName", Toast.LENGTH_SHORT).show()
                    },
                )
            }
        }
    }

    private fun streamDownloadToStorage(
        context: Context,
        initialUrl: String,
        fileName: String,
        mimeType: String,
        cookies: String?,
        userAgent: String?,
    ): String {
        val origin = URL(initialUrl)
        var currentUrl = origin
        var connection: HttpURLConnection? = null

        try {
            var redirects = 0
            while (true) {
                val conn = (currentUrl.openConnection() as HttpURLConnection).apply {
                    instanceFollowRedirects = false
                    connectTimeout = CONNECT_TIMEOUT_MS
                    readTimeout = READ_TIMEOUT_MS
                    if (!userAgent.isNullOrEmpty()) {
                        setRequestProperty("User-Agent", userAgent)
                    }
                    if (!cookies.isNullOrEmpty() && isSameOrigin(origin, currentUrl)) {
                        setRequestProperty("Cookie", cookies)
                    }
                }
                connection = conn
                val code = conn.responseCode
                if (code in 300..399) {
                    val location = conn.getHeaderField("Location")
                        ?: throw IOException("Redirect without Location header (HTTP $code)")
                    conn.disconnect()
                    if (redirects++ >= MAX_REDIRECTS) {
                        throw IOException("Too many redirects")
                    }
                    val nextUrl = URL(currentUrl, location)
                    val nextProto = nextUrl.protocol.lowercase()
                    val nextHost = nextUrl.host.lowercase()
                    if (nextProto != "https" && !(nextProto == "http" && isLoopbackHost(nextHost))) {
                        throw IOException("Blocked redirect to insecure URL: $nextProto://$nextHost")
                    }
                    currentUrl = nextUrl
                    continue
                }
                if (code !in 200..299) {
                    throw IOException("HTTP $code")
                }
                conn.inputStream.use { input ->
                    return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                        saveToMediaStoreDownloads(context, input, fileName, mimeType)
                    } else {
                        saveToAppExternalDownloads(context, input, fileName)
                    }
                }
            }
        } finally {
            connection?.disconnect()
        }
    }

    @RequiresApi(Build.VERSION_CODES.Q)
    private fun saveToMediaStoreDownloads(
        context: Context,
        input: InputStream,
        fileName: String,
        mimeType: String,
    ): String {
        val resolver = context.contentResolver
        val values = ContentValues().apply {
            put(MediaStore.Downloads.DISPLAY_NAME, fileName)
            put(MediaStore.Downloads.MIME_TYPE, mimeType)
            put(MediaStore.Downloads.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS)
            put(MediaStore.Downloads.IS_PENDING, 1)
        }
        val uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
            ?: throw IOException("Failed to create MediaStore download entry")
        try {
            resolver.openOutputStream(uri)?.use { output ->
                input.copyTo(output, BUFFER_SIZE)
            } ?: throw IOException("Failed to open MediaStore output stream")
            val completed = ContentValues().apply {
                put(MediaStore.Downloads.IS_PENDING, 0)
            }
            resolver.update(uri, completed, null, null)
            return fileName
        } catch (err: Throwable) {
            resolver.delete(uri, null, null)
            throw err
        }
    }

    private fun saveToAppExternalDownloads(
        context: Context,
        input: InputStream,
        fileName: String,
    ): String {
        val dir = context.getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS)
            ?: File(context.filesDir, "downloads")
        if (!dir.exists() && !dir.mkdirs()) {
            throw IOException("Unable to create downloads directory: ${dir.absolutePath}")
        }
        val target = resolveUniqueFile(dir, fileName)
        val partial = File(dir, "${target.name}.part")
        try {
            FileOutputStream(partial).use { output ->
                input.copyTo(output, BUFFER_SIZE)
            }
            if (!partial.renameTo(target)) {
                partial.copyTo(target, overwrite = true)
                partial.delete()
            }
            return target.name
        } catch (err: Throwable) {
            partial.delete()
            throw err
        }
    }

    companion object {
        private const val TAG = "BiliupMainActivity"
        private const val NATIVE_LIB_NAME = "biliup_desktop_lib"
        private const val REQUEST_POST_NOTIFICATIONS = 1001
        private const val CONNECT_TIMEOUT_MS = 15_000
        private const val READ_TIMEOUT_MS = 30_000
        private const val BUFFER_SIZE = 64 * 1024
        private const val MAX_REDIRECTS = 5

        private val mainHandler = Handler(Looper.getMainLooper())

        private val downloadExecutor = Executors.newFixedThreadPool(2) { runnable ->
            Thread(runnable, "biliup-download").apply { isDaemon = true }
        }

        private fun isLoopbackHost(host: String): Boolean =
            host == "127.0.0.1" || host == "localhost" || host == "::1" || host == "[::1]"

        private fun isSameOrigin(a: URL, b: URL): Boolean {
            val portA = if (a.port != -1) a.port else a.defaultPort
            val portB = if (b.port != -1) b.port else b.defaultPort
            return a.protocol.equals(b.protocol, ignoreCase = true) &&
                a.host.equals(b.host, ignoreCase = true) &&
                portA == portB
        }

        private fun sanitizeFileName(raw: String): String {
            val cleaned = raw
                .replace('/', '_')
                .replace('\\', '_')
                .replace("\u0000", "")
                .trim()
                .trimStart('.')
            return if (cleaned.isEmpty()) "download.bin" else cleaned
        }

        private fun resolveUniqueFile(dir: File, fileName: String): File {
            val initial = File(dir, fileName)
            if (!initial.exists()) return initial
            val dot = fileName.lastIndexOf('.')
            val base = if (dot > 0) fileName.substring(0, dot) else fileName
            val ext = if (dot > 0) fileName.substring(dot) else ""
            var index = 1
            while (true) {
                val candidate = File(dir, "$base ($index)$ext")
                if (!candidate.exists()) return candidate
                index++
            }
        }
    }
}
