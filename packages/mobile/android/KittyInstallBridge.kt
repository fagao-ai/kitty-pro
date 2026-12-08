package com.kitty.pro

import android.content.ContentProvider
import android.content.ContentValues
import android.database.Cursor
import android.net.Uri
import android.content.Context
import android.content.Intent
import android.os.Bundle
import android.os.Build
import android.util.Log
import java.io.File

/**
 * Hands a downloaded APK to Android's own installer.
 *
 * The update check downloads the release's APK and verifies its size and
 * SHA-256 in Rust (`packages/api/src/update.rs`); this is the last step — the
 * file is handed to the system installer, which is the only thing on Android
 * that may install a package. The app never installs anything itself.
 *
 * Two platform facts shape this class:
 *
 * - A `file://` URI cannot leave the app since Android 7 (the
 *   `FileUriExposedException` rule): the installer is a different process, so
 *   the file crosses through [KittyFileProvider], which mints a `content://`
 *   URL the installer can read. The provider's paths are scoped to the one
 *   subdirectory the download writes into.
 * - Since Android 8 an app may only install packages when the user has granted
 *   it that one-time permission (`REQUEST_INSTALL_PACKAGES`). When it is
 *   missing the install cannot proceed, and the answer is a message naming the
 *   setting, because the system shows no dialog of its own for a missing
 *   permission — the installer simply refuses.
 *
 * Reached from `packages/singbox/src/android.rs` through `ndk-context`, the
 * same application context [KittyVpnBridge] is handed; nothing here needs an
 * activity, and the installer runs in its own process either way.
 */
object KittyInstallBridge {
    private const val TAG = "KittyInstallBridge"

    /**
     * The provider's authority, derived from the package name rather than
     * hardcoded: a `--coexist` build installs as `com.kitty.pro.test`, and two
     * apps on one device may not declare the same provider authority even when
     * neither is exported. The manifest declares the release authority; the
     * build script rewrites it for a coexist package, and this reads whatever
     * the running package actually declared.
     */
    private fun authority(context: Context): String = "${context.packageName}.kittyfileprovider"

    /**
     * Offer [path] to the system installer. Returns null when the installer was
     * started, or a message saying why it was not — the same contract the VPN
     * bridge's `start` keeps, so the Rust side can report either.
     */
    @JvmStatic
    fun installApk(context: Context, path: String): String? {
        val file = File(path)
        if (!file.isFile || file.length() == 0L) {
            return "更新包不存在或为空"
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O &&
            !context.packageManager.canRequestPackageInstalls()
        ) {
            return "未授予「安装未知应用」权限，请在系统设置中允许 Kitty Pro 安装应用后重试"
        }
        // The provider resolves the path itself and refuses anything outside its
        // scoped directory, so a URL is minted for whatever the download wrote;
        // a failure here means the download wrote somewhere unexpected, which is
        // a bug in the download rather than something the user can fix.
        val uri = Uri.parse("content://${authority(context)}/update-downloads/${file.name}")
        val intent = Intent(Intent.ACTION_VIEW)
            .setDataAndType(uri, "application/vnd.android.package-archive")
            // The installer is another app: without the grant it cannot read the
            // content URL, and the system dialog would open on an empty file.
            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        return try {
            context.startActivity(intent)
            null
        } catch (error: Exception) {
            // No installer on the device, or the system refused the intent. Both
            // read the same to the user: the update could not be offered.
            Log.e(TAG, "the system installer could not be started", error)
            "无法打开系统安装器，请从发布页手动下载"
        }
    }
}

/**
 * The content provider behind [KittyInstallBridge]: hands one downloaded APK to
 * the system installer through a `content://` URL.
 *
 * Deliberately not androidx's `FileProvider`: this APK is assembled with aapt2
 * and d8 with no dependency to resolve, and androidx is exactly the kind of
 * dependency that would have to be. The platform's own provider base class is
 * enough for one read-only file type, and the scoping this needs — one
 * subdirectory of the private files directory, nothing else — is a few lines
 * here rather than a manifest XML the build would have to ship.
 *
 * Read-only by design: `query`, `insert`, `update`, `delete` and `call` all
 * refuse, so the only thing this provider can ever do is hand the installer a
 * file the update check already downloaded and verified.
 */
class KittyFileProvider : ContentProvider() {
    override fun onCreate(): Boolean = true

    override fun query(
        uri: Uri,
        projection: Array<out String>?,
        selection: String?,
        selectionArgs: Array<out String>?,
        sortOrder: String?,
    ): Cursor? = null

    override fun getType(uri: Uri): String = "application/vnd.android.package-archive"

    override fun insert(uri: Uri, values: ContentValues?): Uri? = null

    override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int = 0

    override fun update(
        uri: Uri,
        values: ContentValues?,
        selection: String?,
        selectionArgs: Array<out String>?,
    ): Int = 0

    override fun call(method: String, arg: String?, extras: Bundle?): Bundle? = null

    /**
     * The file the installer reads, as a plain read-only descriptor.
     *
     * `openAssetFile` is deliberately *not* overridden. The base implementation
     * wraps this descriptor in an `AssetFileDescriptor` that reports the whole
     * file, which is what `ContentResolver.openFileDescriptor` requires: an
     * override that hands back a length of its own made the resolver reject the
     * package with 「解析软件包时出现问题」 before the installer ever read a
     * byte. A whole file has no offset, so the descriptor is the file itself.
     */
    override fun openFile(uri: Uri, mode: String): android.os.ParcelFileDescriptor {
        val file = resolve(uri)
            ?: throw java.io.FileNotFoundException("更新包不存在：$uri")
        return android.os.ParcelFileDescriptor.open(
            file,
            android.os.ParcelFileDescriptor.MODE_READ_ONLY,
        )
    }

    /**
     * The one file a URL may name: inside the update-download subdirectory of
     * the private files directory, and nothing else. A path that escapes the
     * directory — by name or by `..` — resolves to null rather than to a file
     * outside it.
     */
    private fun resolve(uri: Uri): File? {
        val directory = context?.filesDir ?: return null
        val shared = File(directory, "update-downloads")
        val name = uri.lastPathSegment ?: return null
        val file = File(shared, name).canonicalFile
        val base = shared.canonicalFile
        if (!file.path.startsWith(base.path + File.separator)) {
            Log.e(TAG_PROVIDER, "refused a content URL outside the shared directory: $uri")
            return null
        }
        return file.takeIf { it.isFile }
    }

    private companion object {
        const val TAG_PROVIDER = "KittyFileProvider"
    }
}
