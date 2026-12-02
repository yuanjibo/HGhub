#!/usr/bin/env node
/**
 * 在 `tauri android init` 生成的 Android 工程里注入原生相册导出桥接（window.HGAndroid）。
 *
 * 保留 Tauri 原生生成的 onCreate / enableEdgeToEdge 等代码，只安全插入
 * `onWebViewCreate` 与 `HGAndroidBridge`，避免破坏安全区或已有生命周期。
 */
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const ktDir = join(
  root,
  "src-tauri",
  "gen",
  "android",
  "app",
  "src",
  "main",
  "java",
  "com",
  "hghub",
  "huangguo",
);
const mainActivityPath = join(ktDir, "MainActivity.kt");

if (!existsSync(mainActivityPath)) {
  console.log("[android-export] 跳过：gen/android 尚未生成（先跑 tauri android init）");
  process.exit(0);
}

const orig = readFileSync(mainActivityPath, "utf8");
if (orig.includes("HGAndroidBridge")) {
  console.log("[android-export] MainActivity.kt 已包含 HGAndroidBridge，跳过重复注入");
  process.exit(0);
}

const extraImports = [
  "import android.content.ContentValues",
  "import android.content.Intent",
  "import android.media.MediaScannerConnection",
  "import android.net.Uri",
  "import android.os.Build",
  "import android.os.Environment",
  "import android.provider.MediaStore",
  "import android.webkit.JavascriptInterface",
  "import android.webkit.WebView",
  "import org.json.JSONObject",
  "import java.io.File",
  "import java.io.FileInputStream",
  "import java.io.FileOutputStream",
];

const missingImports = extraImports.filter((imp) => !orig.includes(imp)).join("\n");

const webViewHook = `
  override fun onWebViewCreate(webView: WebView) {
    super.onWebViewCreate(webView)
    webView.addJavascriptInterface(HGAndroidBridge(this), "HGAndroid")
  }
`;

const bridgeClass = `
class HGAndroidBridge(private val activity: MainActivity) {
  @JavascriptInterface
  fun isAvailable(): Boolean = true

  @JavascriptInterface
  fun exportVideo(srcPath: String, displayName: String): String {
    val res = JSONObject()
    try {
      val srcFile = File(srcPath)
      if (!srcFile.exists() || !srcFile.isFile) {
        res.put("ok", false)
        res.put("error", "源文件不存在: " + srcPath)
        return res.toString()
      }
      val safeName = displayName
        .replace(Regex("[\\\\\\\\/:*?\\"<>|]"), "_")
        .trim()
        .ifEmpty { srcFile.name }
      val mime = if (safeName.endsWith(".ts", ignoreCase = true)) "video/mp2t" else "video/mp4"

      if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
        val resolver = activity.contentResolver
        val values = ContentValues().apply {
          put(MediaStore.Video.Media.DISPLAY_NAME, safeName)
          put(MediaStore.Video.Media.MIME_TYPE, mime)
          put(MediaStore.Video.Media.RELATIVE_PATH, Environment.DIRECTORY_MOVIES + "/HGhub")
          put(MediaStore.Video.Media.IS_PENDING, 1)
        }
        val uri = resolver.insert(MediaStore.Video.Media.EXTERNAL_CONTENT_URI, values)
          ?: throw IllegalStateException("MediaStore 创建记录失败")
        try {
          resolver.openOutputStream(uri)?.use { out ->
            FileInputStream(srcFile).use { inp ->
              val buf = ByteArray(64 * 1024)
              while (true) {
                val n = inp.read(buf)
                if (n <= 0) break
                out.write(buf, 0, n)
              }
              out.flush()
            }
          } ?: throw IllegalStateException("无法打开 MediaStore 输出流")
          val done = ContentValues().apply {
            put(MediaStore.Video.Media.IS_PENDING, 0)
          }
          resolver.update(uri, done, null, null)
          res.put("ok", true)
          res.put("path", "Movies/HGhub/" + safeName)
          res.put("uri", uri.toString())
        } catch (e: Exception) {
          try { resolver.delete(uri, null, null) } catch (_: Exception) {}
          throw e
        }
      } else {
        @Suppress("DEPRECATION")
        val pubDir = File(
          Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_MOVIES),
          "HGhub",
        )
        if (!pubDir.exists()) pubDir.mkdirs()
        val dst = File(pubDir, safeName)
        FileInputStream(srcFile).use { inp ->
          FileOutputStream(dst).use { out ->
            val buf = ByteArray(64 * 1024)
            while (true) {
              val n = inp.read(buf)
              if (n <= 0) break
              out.write(buf, 0, n)
            }
            out.flush()
          }
        }
        MediaScannerConnection.scanFile(activity, arrayOf(dst.absolutePath), arrayOf(mime), null)
        res.put("ok", true)
        res.put("path", dst.absolutePath)
        res.put("uri", Uri.fromFile(dst).toString())
      }
    } catch (e: Exception) {
      res.put("ok", false)
      res.put("error", e.message ?: e.toString())
    }
    return res.toString()
  }

  @JavascriptInterface
  fun openVideo(uriStr: String): String {
    val res = JSONObject()
    try {
      val uri = Uri.parse(uriStr)
      val intent = Intent(Intent.ACTION_VIEW).apply {
        setDataAndType(uri, "video/*")
        addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
      }
      activity.runOnUiThread {
        try {
          activity.startActivity(Intent.createChooser(intent, "选择播放器打开"))
        } catch (_: Exception) {}
      }
      res.put("ok", true)
    } catch (e: Exception) {
      res.put("ok", false)
      res.put("error", e.message ?: e.toString())
    }
    return res.toString()
  }

  @JavascriptInterface
  fun shareVideo(uriStr: String): String {
    val res = JSONObject()
    try {
      val uri = Uri.parse(uriStr)
      val intent = Intent(Intent.ACTION_SEND).apply {
        type = "video/*"
        putExtra(Intent.EXTRA_STREAM, uri)
        addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
      }
      activity.runOnUiThread {
        try {
          activity.startActivity(Intent.createChooser(intent, "分享视频"))
        } catch (_: Exception) {}
      }
      res.put("ok", true)
    } catch (e: Exception) {
      res.put("ok", false)
      res.put("error", e.message ?: e.toString())
    }
    return res.toString()
  }
}
`;

// 在 package 行后插入缺失的 import
let next = orig.replace(/^(package\s+[\w.]+\r?\n)/m, `$1\n${missingImports}\n`);

// 在 MainActivity 类体里插入 onWebViewCreate
const classWithBody = /(class\s+MainActivity\s*:\s*TauriActivity\s*\(\s*\)\s*\{)/;
const classWithoutBody = /(class\s+MainActivity\s*:\s*TauriActivity\s*\(\s*\))(\s*)$/;

if (classWithBody.test(next)) {
  next = next.replace(classWithBody, `$1${webViewHook}`);
} else if (classWithoutBody.test(next)) {
  next = next.replace(classWithoutBody, `$1 {${webViewHook}}\n`);
} else {
  throw new Error("无法识别 MainActivity.kt 中的类定义:\n" + orig);
}

next = next.trimEnd() + "\n" + bridgeClass;
writeFileSync(mainActivityPath, next, "utf8");
console.log(`[android-export] 已注入 HGAndroidBridge → ${mainActivityPath}`);
