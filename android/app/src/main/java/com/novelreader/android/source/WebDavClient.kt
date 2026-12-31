package com.novelreader.android.source

import com.novelreader.android.reader.WebDavConfig
import okhttp3.Credentials
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import java.io.IOException
import java.util.concurrent.TimeUnit

/**
 * 极简 WebDAV 客户端（阶段 1）：PROPFIND / GET / PUT / HEAD / MKCOL。
 *
 * 为什么用 OkHttp：Android 的 `HttpURLConnection.setRequestMethod` 只接受
 * OPTIONS/GET/HEAD/POST/PUT/DELETE/TRACE/PATCH，MKCOL/PROPFIND 会直接抛
 * `Expected one of [...] but was MKCOL`；OkHttp 允许 WebDAV 自定义方法。
 *
 * - 只接受 HTTPS（拒绝明文 HTTP）；
 * - 只访问用户配置的同步根目录；
 * - 只搬运同步包文件，不解析正文。
 */
class WebDavClient(private val config: WebDavConfig) {

    private val base = config.baseUrl.trim().trimEnd('/') + "/"
    private val client = OkHttpClient.Builder()
        .connectTimeout(15, TimeUnit.SECONDS)
        .readTimeout(60, TimeUnit.SECONDS)
        .writeTimeout(60, TimeUnit.SECONDS)
        .followRedirects(true)
        .followSslRedirects(true)
        .build()

    init {
        if (!base.regionMatches(0, "https://", 0, "https://".length)) {
            throw IOException("WebDAV 地址必须以 https:// 开头（拒绝明文 HTTP）")
        }
        if (config.username.isBlank()) {
            throw IOException("WebDAV 用户名不能为空")
        }
    }

    /** 只读连通/认证检查：PROPFIND Depth 0。 */
    fun checkConnection() {
        val request = requestBuilder("")
            .header("Depth", "0")
            .method("PROPFIND", null)
            .build()
        client.newCall(request).execute().use { response ->
            if (response.code !in 200..299) throw failure("PROPFIND", "", response)
        }
    }

    fun ensureDir(path: String) {
        val request = requestBuilder(path).method("MKCOL", null).build()
        client.newCall(request).execute().use { response ->
            val code = response.code
            if (code in 200..299) return
            // 目录已存在：405 Method Not Allowed / 409 Conflict 视为成功。
            if (code == 405 || code == 409) return
            // 坚果云等对 WebDAV 根集合的 MKCOL 返回 403
            // （OperationNotAllowed: collection resource of this location）；
            // 根集合由用户配置的地址本身提供，无需创建。仅对根放宽，子目录 403 仍报错。
            if (path.isBlank() && code == 403) return
            throw failure("MKCOL", path, response)
        }
    }

    fun listNames(path: String): List<String> {
        // 空 PROPFIND body 即可；Depth: 1 表示列下一层。
        val request = requestBuilder(path)
            .header("Depth", "1")
            .method("PROPFIND", null)
            .build()
        client.newCall(request).execute().use { response ->
            if (response.code !in 200..299) throw failure("PROPFIND", path, response)
            val xml = response.body?.string().orEmpty()
            return parseWebDavHrefs(xml)
                .map { percentDecode(it).trimEnd('/').substringAfterLast('/') }
                .filter { it.isNotEmpty() && it != "." && it != ".." }
                .distinct()
                .sorted()
        }
    }

    fun get(path: String): ByteArray {
        val request = requestBuilder(path).get().build()
        client.newCall(request).execute().use { response ->
            if (response.code !in 200..299) throw failure("GET", path, response)
            return response.body?.bytes() ?: ByteArray(0)
        }
    }

    fun put(path: String, bytes: ByteArray) {
        val request = requestBuilder(path)
            .put(bytes.toRequestBody("application/octet-stream".toMediaType()))
            .build()
        client.newCall(request).execute().use { response ->
            if (response.code !in 200..299) throw failure("PUT", path, response)
        }
    }

    fun exists(path: String): Boolean {
        val request = requestBuilder(path).head().build()
        client.newCall(request).execute().use { response ->
            return when (val code = response.code) {
                in 200..299 -> true
                404 -> false
                405 -> {
                    val parent = path.substringBeforeLast('/', "")
                    val name = path.substringAfterLast('/')
                    listNames(parent).any { it == name }
                }
                else -> throw failure("HEAD", path, response)
            }
        }
    }

    private fun requestBuilder(path: String): Request.Builder {
        val url = if (path.isBlank()) base else base + path.trimStart('/')
        return Request.Builder()
            .url(url)
            .header("Authorization", Credentials.basic(config.username, config.password))
            .header("Accept-Encoding", "identity")
    }

    private fun failure(method: String, path: String, response: okhttp3.Response): IOException {
        if (response.code == 401) {
            return IOException(
                "WebDAV $method ${if (path.isBlank()) "/" else path} 认证失败（HTTP 401）：" +
                    "请确认使用 WebDAV 应用密码（不是登录密码）、用户名/邮箱正确，" +
                    "且地址是该服务的 WebDAV 根地址（例如坚果云 https://dav.jianguoyun.com/dav/）",
            )
        }
        val detail = runCatching { response.body?.string()?.trim() }.getOrNull().orEmpty()
        val suffix = if (detail.isEmpty()) "" else "（$detail）"
        return IOException(
            "WebDAV $method ${if (path.isBlank()) "/" else path} 失败：HTTP ${response.code}$suffix",
        )
    }

    private fun percentDecode(input: String): String {
        val bytes = input.toByteArray(Charsets.UTF_8)
        val out = java.io.ByteArrayOutputStream()
        var index = 0
        while (index < bytes.size) {
            if (bytes[index] == '%'.code.toByte() && index + 2 < bytes.size) {
                val hex = String(bytes, index + 1, 2, Charsets.US_ASCII)
                val value = hex.toIntOrNull(16)
                if (value != null) {
                    out.write(value)
                    index += 3
                    continue
                }
            }
            out.write(bytes[index].toInt())
            index += 1
        }
        return out.toByteArray().toString(Charsets.UTF_8)
    }
}

/** 解析 WebDAV PROPFIND 响应中的 href（大小写/命名空间前缀兼容；不引入正则）。 */
internal fun parseWebDavHrefs(xml: String): List<String> {
    val lower = xml.lowercase()
    val out = mutableListOf<String>()
    val tags = listOf("<d:href>" to "</d:href>", "<href>" to "</href>")
    for ((open, close) in tags) {
        var cursor = 0
        while (true) {
            val start = lower.indexOf(open, cursor)
            if (start < 0) break
            val contentStart = start + open.length
            val end = lower.indexOf(close, contentStart)
            if (end < 0) break
            out += xml.substring(contentStart, end).trim()
            cursor = end + close.length
        }
        if (out.isNotEmpty()) return out
    }
    return out
}
