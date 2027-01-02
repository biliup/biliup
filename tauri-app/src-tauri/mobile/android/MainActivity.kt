package com.biliup.app

import android.Manifest
import android.annotation.SuppressLint
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Bitmap
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Environment
import android.os.Handler
import android.os.Looper
import android.os.Message
import android.provider.MediaStore
import android.system.Os
import android.util.Base64
import android.util.Log
import android.view.View
import android.webkit.ConsoleMessage
import android.webkit.CookieManager
import android.webkit.GeolocationPermissions
import android.webkit.JavascriptInterface
import android.webkit.JsPromptResult
import android.webkit.JsResult
import android.webkit.PermissionRequest
import android.webkit.URLUtil
import android.webkit.ValueCallback
import android.webkit.WebChromeClient
import android.webkit.WebView
import android.widget.Toast
import androidx.activity.OnBackPressedCallback
import androidx.activity.enableEdgeToEdge
import androidx.annotation.RequiresApi
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.io.IOException
import java.io.InputStream
import java.net.HttpURLConnection
import java.net.URL
import java.nio.charset.StandardCharsets
import java.util.UUID
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.Executors

class MainActivity : TauriActivity() {

    private external fun initTlsVerifier(context: Context)

    private var activeWebView: WebView? = null
    private val pendingBlobDownloads = ConcurrentHashMap<String, PendingBlobDownload>()
    private val pendingBlobTimeouts = ConcurrentHashMap<String, Runnable>()

    private val backPressedCallback = object : OnBackPressedCallback(true) {
        override fun handleOnBackPressed() {
            val webView = activeWebView
            if (webView != null && canSafelyGoBack(webView)) {
                webView.goBack()
            } else {
                // Keep the Activity and BiliupForegroundService alive in the background
                // instead of finishing MainActivity (which triggers tao's std::process::exit(0)).
                moveTaskToBack(true)
            }
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        // Edge-to-edge must be enabled before `super.onCreate` so Android 15/16
        // system bar transparency and light/dark icon contrast work properly.
        enableEdgeToEdge()
        // Export `nativeLibraryDir` (for optional bundled `libffmpeg.so`) and
        // extract APK-bundled render fonts into `filesDir/render-tools/fonts/`
        // before `super.onCreate` spawns Tauri's Rust runtime and server.
        configureNativeLibDirEnv()
        extractBundledRenderFonts()
        // Initialize `rustls-platform-verifier` before `super.onCreate` spawns
        // Tauri's Rust runtime and embedded server.
        ensureNativeTlsVerifierInitialized()
        super.onCreate(savedInstanceState)
        applyEdgeToEdgeInsets()
        installHighestPriorityBackCallback()
        requestNotificationPermissionIfNeeded()
        startLocalForegroundService()
    }

    override fun setContentView(view: View?) {
        super.setContentView(view)
        val webView = (view as? WebView) ?: activeWebView
        if (webView != null) {
            wrapWebChromeClientIfSupported(webView)
            installHighestPriorityBackCallback()
        }
        findViewById<View>(android.R.id.content)?.let { ViewCompat.requestApplyInsets(it) }
    }

    override fun onPause() {
        super.onPause()
        runCatching { CookieManager.getInstance().flush() }
    }

    override fun onDestroy() {
        activeWebView = null
        val timeoutIds = pendingBlobTimeouts.keys.toList()
        for (id in timeoutIds) {
            cancelBlobTimeout(id)
        }
        val leftovers = pendingBlobDownloads.keys.toList()
        for (id in leftovers) {
            pendingBlobDownloads.remove(id)?.abort()
        }
        super.onDestroy()
    }

    @Suppress("DEPRECATION")
    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray,
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == REQUEST_POST_NOTIFICATIONS &&
            grantResults.isNotEmpty() &&
            grantResults[0] == PackageManager.PERMISSION_GRANTED
        ) {
            startLocalForegroundService()
        }
    }

    @SuppressLint("SetJavaScriptEnabled")
    override fun onWebViewCreate(webView: WebView) {
        super.onWebViewCreate(webView)
        activeWebView = webView
        webView.settings.apply {
            domStorageEnabled = true
            mediaPlaybackRequiresUserGesture = false
            databaseEnabled = true
        }
        CookieManager.getInstance().setAcceptCookie(true)
        webView.addJavascriptInterface(BlobDownloadBridge(), BLOB_BRIDGE_NAME)

        webView.setDownloadListener { url, userAgent, contentDisposition, mimetype, _ ->
            val currentPageUrl = webView.url
            startInAppDownload(webView, currentPageUrl, url, userAgent, contentDisposition, mimetype)
        }

        installHighestPriorityBackCallback()
        // wry sets RustWebChromeClient and calls setContentView right after onWebViewCreate;
        // re-apply once posted so we always wrap RustWebChromeClient and win back-button priority.
        webView.post {
            wrapWebChromeClientIfSupported(webView)
            installHighestPriorityBackCallback()
            findViewById<View>(android.R.id.content)?.let { ViewCompat.requestApplyInsets(it) }
        }
    }

    private fun applyEdgeToEdgeInsets() {
        val contentView = findViewById<View>(android.R.id.content) ?: return
        ViewCompat.setOnApplyWindowInsetsListener(contentView) { view, windowInsets ->
            val safeBars = windowInsets.getInsets(
                WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout(),
            )
            val ime = windowInsets.getInsets(WindowInsetsCompat.Type.ime())
            view.setPadding(
                maxOf(safeBars.left, ime.left),
                maxOf(safeBars.top, ime.top),
                maxOf(safeBars.right, ime.right),
                maxOf(safeBars.bottom, ime.bottom),
            )
            WindowInsetsCompat.CONSUMED
        }
        ViewCompat.requestApplyInsets(contentView)
    }

    private fun installHighestPriorityBackCallback() {
        backPressedCallback.remove()
        onBackPressedDispatcher.addCallback(this, backPressedCallback)
    }

    private fun canSafelyGoBack(webView: WebView): Boolean {
        if (!webView.canGoBack()) return false
        val history = runCatching { webView.copyBackForwardList() }.getOrNull() ?: return false
        val previousIndex = history.currentIndex - 1
        if (previousIndex < 0) return false
        val previousUrl = history.getItemAtIndex(previousIndex)?.url
        return !isBlockedBackHistoryUrl(previousUrl)
    }

    private fun wrapWebChromeClientIfSupported(webView: WebView) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return
        val current = runCatching { webView.webChromeClient }.getOrNull() ?: return
        if (current is ForwardingWebChromeClient) return
        webView.webChromeClient = ForwardingWebChromeClient(current)
    }

    private fun configureNativeLibDirEnv() {
        val nativeLibDir = applicationInfo?.nativeLibraryDir
        if (nativeLibDir.isNullOrBlank()) return
        runCatching {
            Os.setenv(ENV_APP_NATIVE_LIB_DIR, nativeLibDir, true)
        }.onFailure { err ->
            Log.w(TAG, "Failed to export $ENV_APP_NATIVE_LIB_DIR", err)
        }
    }

    private fun extractBundledRenderFonts() {
        try {
            val assetManager = applicationContext.assets
            val entries = readBundledRenderFontEntries(assetManager)
            if (entries.isEmpty()) return

            val targetDir = File(applicationContext.filesDir, RENDER_TOOLS_FONTS_ASSET_DIR)
            if (!targetDir.exists() && !targetDir.mkdirs()) {
                Log.w(TAG, "Unable to create render fonts directory: ${targetDir.absolutePath}")
                return
            }

            var extractedCount = 0
            for ((fileName, manifestBytes) in entries) {
                val assetPath = "$RENDER_TOOLS_FONTS_ASSET_DIR/$fileName"
                val targetFile = File(targetDir, fileName)
                val expectedBytes = manifestBytes ?: runCatching {
                    assetManager.openFd(assetPath).use { it.length }
                }.getOrNull()
                if (expectedBytes != null && targetFile.isFile && targetFile.length() == expectedBytes) {
                    continue
                }
                val partFile = File(targetDir, "$fileName.part")
                try {
                    assetManager.open(assetPath).use { input ->
                        FileOutputStream(partFile).use { output ->
                            input.copyTo(output, BUFFER_SIZE)
                            output.flush()
                        }
                    }
                    if (!partFile.renameTo(targetFile)) {
                        partFile.copyTo(targetFile, overwrite = true)
                        partFile.delete()
                    }
                    extractedCount++
                } catch (err: Throwable) {
                    runCatching { partFile.delete() }
                    Log.w(TAG, "Failed to extract bundled render font asset: $fileName", err)
                }
            }
            if (extractedCount > 0) {
                Log.i(
                    TAG,
                    "Extracted $extractedCount bundled render font asset(s) to ${targetDir.absolutePath}",
                )
            }
        } catch (err: Throwable) {
            Log.w(TAG, "Failed to extract bundled render fonts", err)
        }
    }

    private fun readBundledRenderFontEntries(
        assetManager: android.content.res.AssetManager,
    ): List<Pair<String, Long?>> {
        val manifestEntries = runCatching {
            assetManager.open("$RENDER_TOOLS_FONTS_ASSET_DIR/manifest.txt").bufferedReader(StandardCharsets.UTF_8).use { reader ->
                val list = mutableListOf<Pair<String, Long?>>()
                reader.forEachLine { rawLine ->
                    val line = rawLine.trim()
                    if (line.isEmpty() || line.startsWith("#")) return@forEachLine
                    val tabIdx = line.indexOf('\t')
                    val name = (if (tabIdx >= 0) line.substring(0, tabIdx) else line).trim()
                    if (!isSafeRenderFontAssetName(name)) return@forEachLine
                    val size = if (tabIdx >= 0) {
                        line.substring(tabIdx + 1).trim().toLongOrNull()
                    } else {
                        null
                    }
                    list.add(name to size)
                }
                list
            }
        }.getOrNull()
        if (!manifestEntries.isNullOrEmpty()) {
            return manifestEntries
        }

        val listed = runCatching { assetManager.list(RENDER_TOOLS_FONTS_ASSET_DIR) }.getOrNull()
            ?: return emptyList()
        return listed
            .filter { isSafeRenderFontAssetName(it) }
            .map { it to null }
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
        } catch (err: RuntimeException) {
            Log.w(TAG, "Unable to start foreground service right now", err)
        }
    }

    private fun startInAppDownload(
        webView: WebView,
        currentPageUrl: String?,
        url: String?,
        userAgent: String?,
        contentDisposition: String?,
        mimetype: String?,
    ) {
        if (url.isNullOrBlank()) return
        if (url.startsWith("blob:", ignoreCase = true)) {
            startBlobDownload(webView, currentPageUrl, url, contentDisposition, mimetype)
            return
        }

        val parsed = runCatching { Uri.parse(url) }.getOrNull() ?: return
        val scheme = parsed.scheme?.lowercase() ?: return
        val host = parsed.host?.lowercase() ?: return
        if (scheme != "https" && !(scheme == "http" && isLoopbackHost(host))) {
            return
        }
        if (isLoopbackHost(host) && !isTrustedLocalOrigin(currentPageUrl)) {
            Log.w(TAG, "Blocked loopback download initiated from untrusted origin")
            Toast.makeText(applicationContext, "下载失败：来源不受信任", Toast.LENGTH_SHORT).show()
            return
        }

        val fileName = resolveDownloadFileName(url, contentDisposition, mimetype)
        val effectiveMime = mimetype?.takeIf { it.isNotBlank() } ?: "application/octet-stream"
        val cookies = if (isSameOrigin(currentPageUrl, url)) {
            CookieManager.getInstance().getCookie(url)
        } else {
            null
        }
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

    private fun startBlobDownload(
        webView: WebView,
        currentPageUrl: String?,
        blobUrl: String,
        contentDisposition: String?,
        mimetype: String?,
    ) {
        val fileName = resolveDownloadFileName(blobUrl, contentDisposition, mimetype)
        val innerBlobUrl = if (blobUrl.startsWith("blob:", ignoreCase = true)) {
            blobUrl.substring(5)
        } else {
            ""
        }
        val originAllowed = isTrustedLocalOrigin(currentPageUrl) &&
            isAllowedBlobUrl(blobUrl) &&
            (!isLoopbackHttpOrigin(currentPageUrl) || isSameOrigin(currentPageUrl, innerBlobUrl))
        if (!originAllowed) {
            Log.w(TAG, "Blocked blob download from untrusted or mismatched origin")
            Toast.makeText(applicationContext, "下载失败：$fileName", Toast.LENGTH_SHORT).show()
            return
        }
        val effectiveMime = mimetype?.takeIf { it.isNotBlank() } ?: "application/octet-stream"
        val transferId = UUID.randomUUID().toString()
        val appContext = applicationContext
        val tempFile = File(appContext.cacheDir, "biliup-blob-$transferId.tmp")
        val pending = PendingBlobDownload(fileName, effectiveMime, tempFile)
        pendingBlobDownloads[transferId] = pending

        Toast.makeText(this, "已开始下载：$fileName", Toast.LENGTH_SHORT).show()

        val timeoutRunnable = Runnable {
            pendingBlobTimeouts.remove(transferId)
            val stale = pendingBlobDownloads.remove(transferId)
            if (stale != null) {
                stale.abort()
                Log.w(TAG, "Timed out blob download for ${stale.fileName}")
                Toast.makeText(appContext, "下载失败：${stale.fileName}", Toast.LENGTH_SHORT).show()
            }
        }
        pendingBlobTimeouts[transferId] = timeoutRunnable
        mainHandler.postDelayed(timeoutRunnable, BLOB_TRANSFER_TIMEOUT_MS)

        val quotedUrl = JSONObject.quote(blobUrl)
        val quotedId = JSONObject.quote(transferId)
        val script = """
            (function(blobUrl, transferId) {
              var bridge = window.$BLOB_BRIDGE_NAME;
              if (!bridge) return;
              fetch(blobUrl)
                .then(function(res) {
                  if (!res.ok) throw new Error("HTTP " + res.status);
                  return res.arrayBuffer();
                })
                .then(function(buf) {
                  var bytes = new Uint8Array(buf);
                  if (bytes.length > $MAX_BLOB_DOWNLOAD_BYTES) {
                    throw new Error("文件超过 128 MB 上限");
                  }
                  var chunkSize = 196608;
                  for (var offset = 0; offset < bytes.length; offset += chunkSize) {
                    var end = Math.min(offset + chunkSize, bytes.length);
                    var parts = [];
                    for (var i = offset; i < end; i += 8192) {
                      var sliceEnd = Math.min(i + 8192, end);
                      parts.push(String.fromCharCode.apply(null, bytes.subarray(i, sliceEnd)));
                    }
                    bridge.onBlobChunk(transferId, btoa(parts.join("")));
                  }
                  bridge.onBlobComplete(transferId);
                })
                .catch(function(err) {
                  bridge.onBlobError(transferId, String(err && err.message ? err.message : err));
                });
            })($quotedUrl, $quotedId);
        """.trimIndent()
        if (Looper.myLooper() == Looper.getMainLooper()) {
            webView.evaluateJavascript(script, null)
        } else {
            webView.post {
                webView.evaluateJavascript(script, null)
            }
        }
    }

    private fun cancelBlobTimeout(transferId: String) {
        pendingBlobTimeouts.remove(transferId)?.let { mainHandler.removeCallbacks(it) }
    }

    private fun finishDownload(transferId: String) {
        cancelBlobTimeout(transferId)
        val pending = pendingBlobDownloads.remove(transferId) ?: return
        val appContext = applicationContext
        downloadExecutor.execute {
            val result = runCatching {
                val tempFile = pending.finish()
                try {
                    FileInputStream(tempFile).use { input ->
                        saveStreamToDownloads(appContext, input, pending.fileName, pending.mimeType)
                    }
                } finally {
                    runCatching { tempFile.delete() }
                }
            }
            mainHandler.post {
                result.fold(
                    onSuccess = { savedName ->
                        Toast.makeText(appContext, "下载完成：$savedName", Toast.LENGTH_SHORT).show()
                    },
                    onFailure = { err ->
                        pending.abort()
                        Log.w(TAG, "Blob download save failed for ${pending.fileName}", err)
                        Toast.makeText(
                            appContext,
                            "下载失败：${pending.fileName}",
                            Toast.LENGTH_SHORT,
                        ).show()
                    },
                )
            }
        }
    }

    private fun failDownload(transferId: String, logReason: String, err: Throwable? = null) {
        cancelBlobTimeout(transferId)
        val pending = pendingBlobDownloads.remove(transferId) ?: return
        pending.abort()
        if (err != null) {
            Log.w(TAG, "$logReason for ${pending.fileName}", err)
        } else {
            Log.w(TAG, "$logReason for ${pending.fileName}")
        }
        val appContext = applicationContext
        mainHandler.post {
            Toast.makeText(
                appContext,
                "下载失败：${pending.fileName}",
                Toast.LENGTH_SHORT,
            ).show()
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
        val initialIsLoopback = isLoopbackHost(origin.host.lowercase())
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
                    if (isLoopbackHost(nextHost) && !initialIsLoopback) {
                        throw IOException("Blocked redirect from external origin to loopback host: $nextHost")
                    }
                    currentUrl = nextUrl
                    continue
                }
                if (code !in 200..299) {
                    throw IOException("HTTP $code")
                }
                val resolvedName = extractFileNameFromContentDisposition(
                    conn.getHeaderField("Content-Disposition"),
                )?.let(::sanitizeFileName) ?: fileName
                conn.inputStream.use { input ->
                    return saveStreamToDownloads(context, input, resolvedName, mimeType)
                }
            }
        } finally {
            connection?.disconnect()
        }
    }

    private fun saveStreamToDownloads(
        context: Context,
        input: InputStream,
        fileName: String,
        mimeType: String,
    ): String {
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            saveToMediaStoreDownloads(context, input, fileName, mimeType)
        } else {
            saveToAppExternalDownloads(context, input, fileName)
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

    private inner class BlobDownloadBridge {
        @JavascriptInterface
        fun onBlobChunk(transferId: String?, base64Chunk: String?) {
            val id = transferId ?: return
            val chunk = base64Chunk ?: return
            val pending = pendingBlobDownloads[id] ?: return
            try {
                pending.appendBase64(chunk)
            } catch (err: Throwable) {
                failDownload(id, "Blob chunk write failed", err)
            }
        }

        @JavascriptInterface
        fun onBlobComplete(transferId: String?) {
            val id = transferId ?: return
            finishDownload(id)
        }

        @JavascriptInterface
        fun onBlobError(transferId: String?, message: String?) {
            val id = transferId ?: return
            failDownload(id, "Blob download failed: $message")
        }
    }

    private class PendingBlobDownload(
        val fileName: String,
        val mimeType: String,
        private val tempFile: File,
    ) {
        private var output: FileOutputStream? = null
        private var bytesWritten: Long = 0L
        private var closed: Boolean = false

        @Synchronized
        fun appendBase64(chunk: String) {
            if (closed) throw IOException("Transfer already closed")
            if (chunk.length > MAX_BLOB_BASE64_CHUNK_CHARS) {
                throw IOException("Blob chunk exceeds limit ($MAX_BLOB_BASE64_CHUNK_CHARS chars)")
            }
            val upperBoundDecoded = (chunk.length.toLong() * 3L) / 4L
            if (bytesWritten + upperBoundDecoded > MAX_BLOB_DOWNLOAD_BYTES) {
                var nonWsChars = 0L
                var padChars = 0L
                for (ch in chunk) {
                    if (!ch.isWhitespace()) {
                        nonWsChars++
                        if (ch == '=') padChars++
                    }
                }
                val estimatedDecoded = ((nonWsChars * 3L) / 4L - padChars).coerceAtLeast(0L)
                if (bytesWritten + estimatedDecoded > MAX_BLOB_DOWNLOAD_BYTES) {
                    throw IOException("Blob download exceeds limit ($MAX_BLOB_DOWNLOAD_BYTES bytes)")
                }
            }
            val decoded = Base64.decode(chunk, Base64.DEFAULT)
            if (bytesWritten + decoded.size > MAX_BLOB_DOWNLOAD_BYTES) {
                throw IOException("Blob download exceeds limit ($MAX_BLOB_DOWNLOAD_BYTES bytes)")
            }
            val stream = output ?: FileOutputStream(tempFile).also { output = it }
            stream.write(decoded)
            bytesWritten += decoded.size
        }

        @Synchronized
        fun finish(): File {
            if (closed) throw IOException("Transfer already closed")
            closed = true
            val stream = output
            output = null
            if (stream != null) {
                stream.flush()
                stream.close()
            } else {
                FileOutputStream(tempFile).close()
            }
            return tempFile
        }

        @Synchronized
        fun abort() {
            closed = true
            runCatching { output?.close() }
            output = null
            runCatching { tempFile.delete() }
        }
    }

    /**
     * Wraps wry's `RustWebChromeClient` so Release builds always emit JS
     * `ERROR`/`WARNING` console messages to logcat and `<input type="file">`
     * with unmapped extensions (such as `.ttf,.otf,.woff,.woff2`) never crashes.
     */
    private class ForwardingWebChromeClient(
        private val delegate: WebChromeClient,
    ) : WebChromeClient() {

        override fun onConsoleMessage(consoleMessage: ConsoleMessage?): Boolean {
            if (consoleMessage != null) {
                val formatted = "${consoleMessage.sourceId()}:${consoleMessage.lineNumber()} ${consoleMessage.message()}"
                when (consoleMessage.messageLevel()) {
                    ConsoleMessage.MessageLevel.ERROR -> Log.e(WEBVIEW_LOG_TAG, formatted)
                    ConsoleMessage.MessageLevel.WARNING -> Log.w(WEBVIEW_LOG_TAG, formatted)
                    else -> {}
                }
                return delegate.onConsoleMessage(consoleMessage)
            }
            return super.onConsoleMessage(null)
        }

        override fun onShowFileChooser(
            webView: WebView?,
            filePathCallback: ValueCallback<Array<Uri>>?,
            fileChooserParams: FileChooserParams?,
        ): Boolean {
            if (webView == null || filePathCallback == null || fileChooserParams == null) {
                filePathCallback?.onReceiveValue(null)
                return true
            }
            val effectiveParams = if (shouldUseDocumentFilePicker(fileChooserParams)) {
                DocumentAnyFileChooserParams(fileChooserParams)
            } else {
                fileChooserParams
            }
            return try {
                delegate.onShowFileChooser(webView, filePathCallback, effectiveParams)
            } catch (err: Throwable) {
                Log.e(
                    WEBVIEW_LOG_TAG,
                    "RustWebChromeClient.onShowFileChooser failed; retrying with generic */* MIME",
                    err,
                )
                try {
                    delegate.onShowFileChooser(
                        webView,
                        filePathCallback,
                        SafeAnyFileChooserParams(fileChooserParams),
                    )
                } catch (fallbackErr: Throwable) {
                    Log.e(WEBVIEW_LOG_TAG, "Fallback file chooser failed", fallbackErr)
                    filePathCallback.onReceiveValue(null)
                    true
                }
            }
        }

        override fun onShowCustomView(view: View?, callback: CustomViewCallback?) {
            if (view != null && callback != null) {
                delegate.onShowCustomView(view, callback)
            } else {
                super.onShowCustomView(view, callback)
            }
        }

        override fun onHideCustomView() {
            delegate.onHideCustomView()
        }

        override fun onPermissionRequest(request: PermissionRequest?) {
            if (request != null) {
                delegate.onPermissionRequest(request)
            } else {
                super.onPermissionRequest(null)
            }
        }

        override fun onPermissionRequestCanceled(request: PermissionRequest?) {
            delegate.onPermissionRequestCanceled(request)
        }

        override fun onJsAlert(
            view: WebView?,
            url: String?,
            message: String?,
            result: JsResult?,
        ): Boolean {
            return if (view != null && url != null && message != null && result != null) {
                delegate.onJsAlert(view, url, message, result)
            } else {
                super.onJsAlert(view, url, message, result)
            }
        }

        override fun onJsConfirm(
            view: WebView?,
            url: String?,
            message: String?,
            result: JsResult?,
        ): Boolean {
            return if (view != null && url != null && message != null && result != null) {
                delegate.onJsConfirm(view, url, message, result)
            } else {
                super.onJsConfirm(view, url, message, result)
            }
        }

        override fun onJsPrompt(
            view: WebView?,
            url: String?,
            message: String?,
            defaultValue: String?,
            result: JsPromptResult?,
        ): Boolean {
            return if (
                view != null &&
                url != null &&
                message != null &&
                defaultValue != null &&
                result != null
            ) {
                delegate.onJsPrompt(view, url, message, defaultValue, result)
            } else {
                super.onJsPrompt(view, url, message, defaultValue, result)
            }
        }

        override fun onJsBeforeUnload(
            view: WebView?,
            url: String?,
            message: String?,
            result: JsResult?,
        ): Boolean {
            return delegate.onJsBeforeUnload(view, url, message, result)
        }

        override fun onGeolocationPermissionsShowPrompt(
            origin: String?,
            callback: GeolocationPermissions.Callback?,
        ) {
            if (origin != null && callback != null) {
                delegate.onGeolocationPermissionsShowPrompt(origin, callback)
            } else {
                super.onGeolocationPermissionsShowPrompt(origin, callback)
            }
        }

        override fun onGeolocationPermissionsHidePrompt() {
            delegate.onGeolocationPermissionsHidePrompt()
        }

        override fun onReceivedTitle(view: WebView?, title: String?) {
            if (view != null && title != null) {
                delegate.onReceivedTitle(view, title)
            } else {
                super.onReceivedTitle(view, title)
            }
        }

        override fun onProgressChanged(view: WebView?, newProgress: Int) {
            delegate.onProgressChanged(view, newProgress)
        }

        override fun onReceivedIcon(view: WebView?, icon: Bitmap?) {
            delegate.onReceivedIcon(view, icon)
        }

        override fun onCreateWindow(
            view: WebView?,
            isDialog: Boolean,
            isUserGesture: Boolean,
            resultMsg: Message?,
        ): Boolean {
            return delegate.onCreateWindow(view, isDialog, isUserGesture, resultMsg)
        }

        override fun onCloseWindow(window: WebView?) {
            delegate.onCloseWindow(window)
        }

        override fun getDefaultVideoPoster(): Bitmap? = delegate.defaultVideoPoster

        override fun getVideoLoadingProgressView(): View? = delegate.videoLoadingProgressView
    }

    /**
     * Opens the system Storage Access Framework file manager (`ACTION_OPEN_DOCUMENT`)
     * with wildcard MIME type so Android OEM document pickers never grey out `.json`, `.cookie`,
     * `.cookies`, or extensionless text files while returning a readable `content://` URI.
     */
    private class DocumentAnyFileChooserParams(
        private val original: WebChromeClient.FileChooserParams,
    ) : WebChromeClient.FileChooserParams() {
        override fun getMode(): Int = original.mode
        override fun getAcceptTypes(): Array<String> = arrayOf("*/*")
        override fun isCaptureEnabled(): Boolean = false
        override fun getTitle(): CharSequence? = original.title
        override fun getFilenameHint(): String? = original.filenameHint
        override fun createIntent(): Intent = Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            type = "*/*"
            if (original.mode == MODE_OPEN_MULTIPLE) {
                putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
            }
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
    }

    private class SafeAnyFileChooserParams(
        private val original: WebChromeClient.FileChooserParams,
    ) : WebChromeClient.FileChooserParams() {
        override fun getMode(): Int = original.mode
        override fun getAcceptTypes(): Array<String> = arrayOf("*/*")
        override fun isCaptureEnabled(): Boolean = original.isCaptureEnabled
        override fun getTitle(): CharSequence? = original.title
        override fun getFilenameHint(): String? = original.filenameHint
        override fun createIntent(): Intent = Intent(Intent.ACTION_GET_CONTENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            type = "*/*"
            if (original.mode == MODE_OPEN_MULTIPLE) {
                putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
            }
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
    }

    companion object {
        private const val TAG = "BiliupMainActivity"
        private const val WEBVIEW_LOG_TAG = "BiliupWebView"
        private const val NATIVE_LIB_NAME = "biliup_desktop_lib"
        private const val ENV_APP_NATIVE_LIB_DIR = "APP_NATIVE_LIB_DIR"
        private const val RENDER_TOOLS_FONTS_ASSET_DIR = "render-tools/fonts"
        private const val BLOB_BRIDGE_NAME = "__BILIUP_DOWNLOAD_BRIDGE__"
        private const val REQUEST_POST_NOTIFICATIONS = 1001
        private const val CONNECT_TIMEOUT_MS = 15_000
        private const val READ_TIMEOUT_MS = 30_000
        private const val BLOB_TRANSFER_TIMEOUT_MS = 60_000L
        private const val MAX_BLOB_DOWNLOAD_BYTES = 128L * 1024L * 1024L
        private const val MAX_BLOB_BASE64_CHUNK_CHARS = 700_000
        private const val MAX_FILENAME_UTF8_BYTES = 200
        private const val BUFFER_SIZE = 64 * 1024
        private const val MAX_REDIRECTS = 5

        private val RFC5987_FILENAME_REGEX =
            Regex("""(?i)(?:^|;\s*)filename\*\s*=\s*(?:"([^"]+)"|([^;\r\n]+))""")
        private val QUOTED_FILENAME_REGEX =
            Regex("(?i)(?:^|;\\s*)filename\\s*=\\s*\"([^\"\\r\\n]+)\"")
        private val UNQUOTED_FILENAME_REGEX =
            Regex("""(?i)(?:^|;\s*)filename\s*=\s*([^;\r\n"]+)""")

        private val mainHandler = Handler(Looper.getMainLooper())

        private val downloadExecutor = Executors.newFixedThreadPool(2) { runnable ->
            Thread(runnable, "biliup-download").apply { isDaemon = true }
        }

        private fun isSafeRenderFontAssetName(name: String): Boolean {
            if (name.isEmpty() || name.equals("manifest.txt", ignoreCase = true)) return false
            if (name.contains('/') || name.contains('\\') || name.contains("..")) return false
            val lower = name.lowercase()
            return lower.endsWith(".otf") ||
                lower.endsWith(".ttf") ||
                lower.endsWith(".ttc") ||
                lower.endsWith(".txt")
        }

        private fun shouldUseDocumentFilePicker(
            params: WebChromeClient.FileChooserParams,
        ): Boolean {
            if (params.isCaptureEnabled) return false
            val tokens = params.acceptTypes
                ?.flatMap { it.split(',') }
                ?.map { it.trim().lowercase() }
                ?.filter { it.isNotEmpty() }
                ?: emptyList()
            if (tokens.isEmpty()) return false

            val hasMediaType = tokens.any { token ->
                token.startsWith("image/") ||
                    token.startsWith("video/") ||
                    token.startsWith("audio/") ||
                    token == ".jpg" ||
                    token == ".jpeg" ||
                    token == ".png" ||
                    token == ".webp" ||
                    token == ".mp4"
            }
            if (hasMediaType) return false

            return tokens.any { token ->
                token == ".txt" ||
                    token == ".json" ||
                    token == ".cookie" ||
                    token == ".cookies" ||
                    token == "text/plain" ||
                    token == "application/json" ||
                    token == "*/*"
            }
        }

        private fun isLoopbackHost(host: String): Boolean =
            host == "127.0.0.1" || host == "localhost" || host == "::1" || host == "[::1]"

        private fun normalizeHost(host: String): String =
            host.lowercase().removePrefix("[").removeSuffix("]")

        private fun effectivePort(scheme: String, port: Int): Int = when {
            port != -1 -> port
            scheme == "http" -> 80
            scheme == "https" -> 443
            else -> -1
        }

        private fun isTrustedLocalOrigin(rawUrl: String?): Boolean {
            if (rawUrl.isNullOrBlank()) return false
            val uri = runCatching { Uri.parse(rawUrl) }.getOrNull() ?: return false
            if (!uri.userInfo.isNullOrEmpty()) return false
            val scheme = uri.scheme?.lowercase() ?: return false
            val host = uri.host?.lowercase() ?: return false
            val port = uri.port
            return when (scheme) {
                "http" -> (isLoopbackHost(host) && port in 1..65535) ||
                    (host == "tauri.localhost" && port == -1)
                "https" -> host == "tauri.localhost" && port == -1
                "tauri" -> host == "localhost" && port == -1
                else -> false
            }
        }

        private fun isLoopbackHttpOrigin(rawUrl: String?): Boolean {
            if (rawUrl.isNullOrBlank()) return false
            val uri = runCatching { Uri.parse(rawUrl) }.getOrNull() ?: return false
            if (!uri.userInfo.isNullOrEmpty()) return false
            val scheme = uri.scheme?.lowercase() ?: return false
            val host = uri.host?.lowercase() ?: return false
            return scheme == "http" && isLoopbackHost(host) && uri.port in 1..65535
        }

        private fun isBlockedBackHistoryUrl(rawUrl: String?): Boolean {
            if (rawUrl.isNullOrBlank()) return true
            val uri = runCatching { Uri.parse(rawUrl) }.getOrNull() ?: return true
            val scheme = uri.scheme?.lowercase() ?: return true
            if (scheme == "about") return true
            val host = uri.host?.lowercase()
            if (host == "tauri.localhost" || (scheme == "tauri" && host == "localhost")) {
                return true
            }
            val path = uri.path?.trimEnd('/')?.lowercase() ?: ""
            return path == "/__desktop_session"
        }

        private fun isAllowedBlobUrl(rawUrl: String): Boolean {
            if (!rawUrl.startsWith("blob:", ignoreCase = true)) return false
            return isTrustedLocalOrigin(rawUrl.substring(5))
        }

        private fun resolveDownloadFileName(
            url: String,
            contentDisposition: String?,
            mimetype: String?,
        ): String {
            val fromHeader = extractFileNameFromContentDisposition(contentDisposition)
            if (!fromHeader.isNullOrBlank()) {
                return sanitizeFileName(fromHeader)
            }
            return sanitizeFileName(URLUtil.guessFileName(url, contentDisposition, mimetype))
        }

        private fun extractFileNameFromContentDisposition(contentDisposition: String?): String? {
            if (contentDisposition.isNullOrBlank()) return null

            val extMatch = RFC5987_FILENAME_REGEX.find(contentDisposition)
            if (extMatch != null) {
                val rawValue = (extMatch.groupValues[1].ifEmpty { extMatch.groupValues[2] }).trim()
                val firstQuote = rawValue.indexOf('\'')
                val secondQuote = if (firstQuote >= 0) rawValue.indexOf('\'', firstQuote + 1) else -1
                val encoded = if (secondQuote >= 0) rawValue.substring(secondQuote + 1) else rawValue
                val decoded = percentDecodeUtf8(encoded).trim()
                if (decoded.isNotEmpty()) {
                    return decoded
                }
            }

            val quotedMatch = QUOTED_FILENAME_REGEX.find(contentDisposition)
            if (quotedMatch != null) {
                val candidate = quotedMatch.groupValues[1].trim()
                if (candidate.isNotEmpty()) return candidate
            }

            val unquotedMatch = UNQUOTED_FILENAME_REGEX.find(contentDisposition)
            if (unquotedMatch != null) {
                val candidate = unquotedMatch.groupValues[1].trim()
                if (candidate.isNotEmpty()) return candidate
            }

            return null
        }

        private fun percentDecodeUtf8(input: String): String {
            val out = ByteArrayOutputStream(input.length)
            var i = 0
            while (i < input.length) {
                val ch = input[i]
                if (ch == '%' && i + 2 < input.length) {
                    val hi = Character.digit(input[i + 1], 16)
                    val lo = Character.digit(input[i + 2], 16)
                    if (hi >= 0 && lo >= 0) {
                        out.write((hi shl 4) or lo)
                        i += 3
                        continue
                    }
                }
                val codePoint = input.codePointAt(i)
                val bytes = String(Character.toChars(codePoint)).toByteArray(StandardCharsets.UTF_8)
                out.write(bytes)
                i += Character.charCount(codePoint)
            }
            return String(out.toByteArray(), StandardCharsets.UTF_8)
        }

        private fun isSameOrigin(rawA: String?, rawB: String?): Boolean {
            if (rawA.isNullOrBlank() || rawB.isNullOrBlank()) return false
            val uriA = runCatching { Uri.parse(rawA) }.getOrNull() ?: return false
            val uriB = runCatching { Uri.parse(rawB) }.getOrNull() ?: return false
            val schemeA = uriA.scheme?.lowercase() ?: return false
            val schemeB = uriB.scheme?.lowercase() ?: return false
            val hostA = uriA.host?.let(::normalizeHost) ?: return false
            val hostB = uriB.host?.let(::normalizeHost) ?: return false
            return schemeA == schemeB &&
                hostA == hostB &&
                effectivePort(schemeA, uriA.port) == effectivePort(schemeB, uriB.port)
        }

        private fun isSameOrigin(a: URL, b: URL): Boolean {
            val portA = if (a.port != -1) a.port else a.defaultPort
            val portB = if (b.port != -1) b.port else b.defaultPort
            return a.protocol.equals(b.protocol, ignoreCase = true) &&
                normalizeHost(a.host) == normalizeHost(b.host) &&
                portA == portB
        }

        private fun truncateUtf8Bytes(input: String, maxBytes: Int): String {
            if (maxBytes <= 0 || input.isEmpty()) return ""
            if (input.toByteArray(StandardCharsets.UTF_8).size <= maxBytes) return input
            val out = StringBuilder(input.length)
            var byteCount = 0
            var i = 0
            while (i < input.length) {
                val codePoint = input.codePointAt(i)
                val charCount = Character.charCount(codePoint)
                val cpBytes = when {
                    codePoint <= 0x7F -> 1
                    codePoint <= 0x7FF -> 2
                    codePoint <= 0xFFFF -> 3
                    else -> 4
                }
                if (byteCount + cpBytes > maxBytes) break
                out.append(input, i, i + charCount)
                byteCount += cpBytes
                i += charCount
            }
            return out.toString()
        }

        private fun sanitizeFileName(raw: String): String {
            val sb = StringBuilder(raw.length)
            for (ch in raw) {
                when {
                    ch == '/' || ch == '\\' -> sb.append('_')
                    ch == '\u0000' || ch in '\u0001'..'\u001F' || ch == '\u007F' -> {}
                    else -> sb.append(ch)
                }
            }
            val cleaned = sb.toString().trim().trimStart('.')
            if (cleaned.isEmpty()) return "download.bin"
            if (cleaned.toByteArray(StandardCharsets.UTF_8).size <= MAX_FILENAME_UTF8_BYTES) {
                return cleaned
            }
            val dot = cleaned.lastIndexOf('.')
            if (dot > 0 && dot < cleaned.length - 1) {
                val ext = cleaned.substring(dot)
                val extBytes = ext.toByteArray(StandardCharsets.UTF_8).size
                if (extBytes in 1..32 && extBytes < MAX_FILENAME_UTF8_BYTES) {
                    val truncatedBase = truncateUtf8Bytes(
                        cleaned.substring(0, dot),
                        MAX_FILENAME_UTF8_BYTES - extBytes,
                    ).trimEnd().trimStart('.')
                    if (truncatedBase.isNotEmpty()) {
                        return "$truncatedBase$ext"
                    }
                }
            }
            val fallback = truncateUtf8Bytes(cleaned, MAX_FILENAME_UTF8_BYTES).trim().trimStart('.')
            return fallback.ifEmpty { "download.bin" }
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
