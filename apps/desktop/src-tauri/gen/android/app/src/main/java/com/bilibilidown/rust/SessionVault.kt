package com.bilibilidown.rust

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyPermanentlyInvalidatedException
import android.security.keystore.KeyProperties
import android.util.AtomicFile
import java.io.ByteArrayOutputStream
import java.io.DataOutputStream
import java.io.File
import java.io.FileNotFoundException
import java.io.IOException
import java.security.GeneralSecurityException
import java.security.InvalidKeyException
import java.security.KeyStore
import java.security.KeyStoreException
import java.security.ProviderException
import java.security.UnrecoverableEntryException
import java.security.UnrecoverableKeyException
import java.util.Collections
import java.util.IdentityHashMap
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

data class SessionLoadResult(
    val value: String?,
    val recovered: Boolean = false,
    val notice: String? = null
)

internal data class ParsedVaultPayload(
    val version: Byte,
    val iv: ByteArray,
    val ciphertext: ByteArray
)

class SessionVault(context: Context, name: String = "session") {
    private val file = AtomicFile(File(context.noBackupFilesDir, "$name.vault"))
    private val keyAlias = "${context.packageName}.$name-vault.v1"

    @Synchronized
    fun load(): String? = loadWithStatus().value

    @Synchronized
    fun loadWithStatus(): SessionLoadResult {
        val bytes = try {
            file.openRead().use { it.readBytes() }
        } catch (_: FileNotFoundException) {
            return SessionLoadResult(null)
        }
        return try {
            val parsed = parse(bytes)
            val plaintext = decryptWithKey(parsed, existingKey(), keyAlias)
            SessionLoadResult(String(plaintext, Charsets.UTF_8))
        } catch (e: Exception) {
            if (!shouldResetOnLoadError(e)) throw e
            // Corrupt ciphertext, mismatched AAD, missing/invalidated key, or TEE/Keystore
            // ProviderException: clean up so the app falls back cleanly to a logged-out state.
            cleanupCorruptVault()
            SessionLoadResult(
                value = null,
                recovered = true,
                notice = "登录凭证已损坏或密钥失效，已自动重置，请重新登录"
            )
        }
    }

    @Synchronized
    fun save(value: String) {
        val plaintext = value.toByteArray(Charsets.UTF_8)
        val payload = encryptWithSelfHealing(plaintext)
        val out = file.startWrite()
        try {
            out.write(payload)
            file.finishWrite(out)
        } catch (e: IOException) {
            file.failWrite(out)
            throw e
        }
        // Verify after finishWrite() succeeds so failWrite() is never invoked on a finished stream.
        if (!file.readFully().contentEquals(payload)) {
            throw IOException("Session write failed")
        }
    }

    @Synchronized
    fun clear() {
        val keyStore = keyStore()
        if (keyStore.containsAlias(keyAlias)) {
            keyStore.deleteEntry(keyAlias)
        }
        file.delete()
    }

    private fun cleanupCorruptVault() {
        runCatching { file.delete() }
        runCatching {
            val ks = keyStore()
            if (ks.containsAlias(keyAlias)) {
                ks.deleteEntry(keyAlias)
            }
        }
    }

    private fun encryptWithSelfHealing(plaintext: ByteArray): ByteArray {
        return try {
            encryptWithKey(plaintext, getOrCreateKey(), keyAlias)
        } catch (e: Exception) {
            if (!isRecoverableKeyException(e)) throw e
            deleteKeyAliasQuietly()
            encryptWithKey(plaintext, generateFreshKey(), keyAlias)
        }
    }

    private fun deleteKeyAliasQuietly() {
        runCatching {
            val ks = keyStore()
            if (ks.containsAlias(keyAlias)) {
                ks.deleteEntry(keyAlias)
            }
        }
    }

    private fun existingKey(): SecretKey {
        val entry = keyStore().getEntry(keyAlias, null)
        return (entry as? KeyStore.SecretKeyEntry)?.secretKey
            ?: throw GeneralSecurityException("Session key is missing")
    }

    private fun getOrCreateKey(): SecretKey {
        val ks = keyStore()
        if (ks.containsAlias(keyAlias)) {
            return try {
                (ks.getEntry(keyAlias, null) as? KeyStore.SecretKeyEntry)?.secretKey
                    ?: throw UnrecoverableKeyException("Session key entry is invalid")
            } catch (e: Exception) {
                if (!isRecoverableKeyException(e)) throw e
                runCatching { ks.deleteEntry(keyAlias) }
                generateFreshKey()
            }
        }
        return generateFreshKey()
    }

    private fun generateFreshKey(): SecretKey {
        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, PROVIDER)
        generator.init(
            KeyGenParameterSpec.Builder(
                keyAlias,
                KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT
            )
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(KEY_BITS)
                .setUserAuthenticationRequired(false)
                .build()
        )
        return generator.generateKey()
    }

    private fun keyStore(): KeyStore =
        KeyStore.getInstance(PROVIDER).apply { load(null) }

    internal companion object {
        const val PROVIDER = "AndroidKeyStore"
        const val TRANSFORMATION = "AES/GCM/NoPadding"
        const val KEY_BITS = 256
        const val TAG_BITS = 128
        const val TAG_BYTES = TAG_BITS / 8
        const val IV_BYTES = 12
        const val VERSION_V1: Byte = 1
        const val VERSION_V2: Byte = 2
        val MAGIC = "SVLT".toByteArray(Charsets.US_ASCII)

        internal fun shouldResetOnLoadError(error: Throwable): Boolean =
            error is GeneralSecurityException || isRecoverableKeyException(error)

        fun isRecoverableKeyException(error: Throwable): Boolean {
            val visited = Collections.newSetFromMap(IdentityHashMap<Throwable, Boolean>())
            var current: Throwable? = error
            var depth = 0
            while (current != null && depth < 16 && visited.add(current)) {
                if (
                    current is UnrecoverableKeyException ||
                    current is UnrecoverableEntryException ||
                    current is KeyPermanentlyInvalidatedException ||
                    current is InvalidKeyException ||
                    current is KeyStoreException ||
                    current is ProviderException
                ) {
                    return true
                }
                current = current.cause
                depth++
            }
            return false
        }

        fun buildAad(version: Byte, keyAlias: String): ByteArray =
            ByteArrayOutputStream().also { buffer ->
                buffer.write(MAGIC)
                buffer.write(version.toInt())
                buffer.write(keyAlias.toByteArray(Charsets.UTF_8))
            }.toByteArray()

        fun encodePayload(version: Byte, iv: ByteArray, ciphertext: ByteArray): ByteArray =
            ByteArrayOutputStream().also { buffer ->
                DataOutputStream(buffer).use { out ->
                    out.write(MAGIC)
                    out.writeByte(version.toInt())
                    out.writeByte(iv.size)
                    out.write(iv)
                    out.write(ciphertext)
                }
            }.toByteArray()

        fun parse(bytes: ByteArray): ParsedVaultPayload {
            val header = MAGIC.size + 2
            if (bytes.size < header + IV_BYTES + TAG_BYTES) {
                throw GeneralSecurityException("Corrupt session")
            }
            for (i in MAGIC.indices) {
                if (bytes[i] != MAGIC[i]) throw GeneralSecurityException("Corrupt session")
            }
            val version = bytes[MAGIC.size]
            if (version != VERSION_V1 && version != VERSION_V2) {
                throw GeneralSecurityException("Unsupported session version")
            }
            val ivSize = bytes[MAGIC.size + 1].toInt() and 0xff
            if (ivSize != IV_BYTES || bytes.size < header + ivSize + TAG_BYTES) {
                throw GeneralSecurityException("Corrupt session")
            }
            return ParsedVaultPayload(
                version = version,
                iv = bytes.copyOfRange(header, header + ivSize),
                ciphertext = bytes.copyOfRange(header + ivSize, bytes.size)
            )
        }

        fun encryptWithKey(
            plaintext: ByteArray,
            key: SecretKey,
            keyAlias: String,
            version: Byte = VERSION_V2
        ): ByteArray {
            val cipher = Cipher.getInstance(TRANSFORMATION)
            cipher.init(Cipher.ENCRYPT_MODE, key)
            val iv = cipher.iv
            if (iv == null || iv.size != IV_BYTES) {
                throw GeneralSecurityException("Unexpected IV")
            }
            if (version == VERSION_V2) {
                cipher.updateAAD(buildAad(version, keyAlias))
            }
            val ciphertext = cipher.doFinal(plaintext)
            return encodePayload(version, iv, ciphertext)
        }

        fun decryptWithKey(
            parsed: ParsedVaultPayload,
            key: SecretKey,
            keyAlias: String
        ): ByteArray {
            val cipher = Cipher.getInstance(TRANSFORMATION)
            cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(TAG_BITS, parsed.iv))
            if (parsed.version == VERSION_V2) {
                cipher.updateAAD(buildAad(parsed.version, keyAlias))
            }
            return cipher.doFinal(parsed.ciphertext)
        }
    }
}
