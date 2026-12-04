package com.kitty.pro

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.Settings
import java.io.File

/**
 * Hands a verified update APK to Android's package installer.
 *
 * The core downloads and checks the APK but cannot raise an intent, so the Rust
 * half (`packages/singbox/src/android.rs`) calls [install] through JNI. NSH's
 * generic `openPath` would label an `.apk` as `application/octet-stream`, which
 * the package installer does not reliably take; this sets the APK MIME type
 * itself and serves the file through NSH's own `FilesProvider`, whose authority
 * (`<applicationId>.files`) the manifest declares.
 *
 * Returns a status the core reads: `installed` once the system installer is
 * showing, `settings` when the user must first allow installs from this app, or
 * `error: …` with the reason. Nothing here installs silently — Android's package
 * manager owns the upgrade and asks the user to confirm it.
 */
object KittyUpdateBridge {
    private const val APK_MIME = "application/vnd.android.package-archive"
    private const val FILES_PROVIDER = "com.longbridge.nsh.FilesProvider"

    @JvmStatic
    fun install(context: Context, path: String): String {
        val app = context.applicationContext
        val apk = File(path)
        if (!apk.isFile) {
            return "error: 安装包不存在"
        }
        // Android 8+ gates sideloading behind a per-source switch. When it is off,
        // open this app's "install unknown apps" page rather than firing an intent
        // the system would refuse; the user returns and presses install again.
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O &&
            !app.packageManager.canRequestPackageInstalls()
        ) {
            val settings = Intent(
                Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                Uri.parse("package:" + app.packageName),
            ).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            return try {
                app.startActivity(settings)
                "settings"
            } catch (error: Exception) {
                "error: " + (error.message ?: "无法打开安装权限设置")
            }
        }
        val uri = filesProviderUri(app, apk)
            ?: return "error: 无法为安装包生成共享地址"
        val intent = Intent(Intent.ACTION_VIEW)
            .setDataAndType(uri, APK_MIME)
            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
        return try {
            app.startActivity(intent)
            "installed"
        } catch (error: Exception) {
            "error: " + (error.message ?: "系统安装程序拒绝启动")
        }
    }

    /**
     * Calls `FilesProvider.uriFor(Context, File)` without naming the class at
     * compile time. NSH's runtime is a dex file that d8 merges into this APK;
     * it is not on the Kotlin compiler's classpath, so an `import` here would
     * fail the build. The class and its public static method are present in the
     * final dex, which is where reflection finds them.
     */
    private fun filesProviderUri(context: Context, file: File): Uri? = try {
        val provider = Class.forName(FILES_PROVIDER)
        provider.getMethod("uriFor", Context::class.java, File::class.java)
            .invoke(null, context, file) as? Uri
    } catch (_: Exception) {
        null
    }
}
