package com.bilibilidown.rust

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.AtomicFile
import java.io.ByteArrayOutputStream
import java.io.DataOutputStream
import java.io.File
import java.io.FileNotFoundException
import java.io.IOException
import java.security.GeneralSecurityException
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

class SessionVault(context: Context, name: String = "session") {
    private val file = AtomicFile(File(context.noBackupFilesDir, "$name.vault"))
    private val keyAlias = "${context.packageName}.$name-vault.v1"

    @Synchronized
    fun load(): String? {
        val bytes = try {
            file.openRead().use { it.readBytes() }
        } catch (e: FileNotFoundException) {
            return null
        }
        val (iv, ciphertext) = parse(bytes)
        val cipher = Cipher.getInstance(TRANSFORMATION)
        cipher.init(Cipher.DECRYPT_MODE, existingKey(), GCMParameterSpec(TAG_BITS, iv))
        return String(cipher.doFinal(ciphertext), Charsets.UTF_8)
    }

    @Synchronized
    fun save(value: String) {
        val cipher = Cipher.getInstance(TRANSFORMATION)
        cipher.init(Cipher.ENCRYPT_MODE, getOrCreateKey())
        val iv = cipher.iv
        if (iv == null || iv.size != IV_BYTES) {
            throw GeneralSecurityException("Unexpected IV")
        }
        val ciphertext = cipher.doFinal(value.toByteArray(Charsets.UTF_8))
        val payload = ByteArrayOutputStream().also { buffer ->
            DataOutputStream(buffer).use { out ->
                out.write(MAGIC)
                out.writeByte(VERSION.toInt())
                out.writeByte(iv.size)
                out.write(iv)
                out.write(ciphertext)
            }
        }.toByteArray()
        val out = file.startWrite()
        try {
            out.write(payload)
            file.finishWrite(out)
            if (!file.readFully().contentEquals(payload)) throw IOException("Session write failed")
        } catch (e: IOException) {
            file.failWrite(out)
            throw e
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

    private fun existingKey(): SecretKey =
        (keyStore().getEntry(keyAlias, null) as? KeyStore.SecretKeyEntry)?.secretKey
            ?: throw GeneralSecurityException("Session key is missing")

    private fun getOrCreateKey(): SecretKey {
        val keyStore = keyStore()
        if (keyStore.containsAlias(keyAlias)) {
            return existingKey()
        }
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

    private fun parse(bytes: ByteArray): Pair<ByteArray, ByteArray> {
        val header = MAGIC.size + 2
        if (bytes.size < header + IV_BYTES + TAG_BYTES) throw GeneralSecurityException("Corrupt session")
        for (i in MAGIC.indices) {
            if (bytes[i] != MAGIC[i]) throw GeneralSecurityException("Corrupt session")
        }
        if (bytes[MAGIC.size] != VERSION) throw GeneralSecurityException("Unsupported session version")
        val ivSize = bytes[MAGIC.size + 1].toInt() and 0xff
        if (ivSize != IV_BYTES || bytes.size < header + ivSize + TAG_BYTES) {
            throw GeneralSecurityException("Corrupt session")
        }
        return bytes.copyOfRange(header, header + ivSize) to
            bytes.copyOfRange(header + ivSize, bytes.size)
    }

    private companion object {
        const val PROVIDER = "AndroidKeyStore"
        const val TRANSFORMATION = "AES/GCM/NoPadding"
        const val KEY_BITS = 256
        const val TAG_BITS = 128
        const val TAG_BYTES = TAG_BITS / 8
        const val IV_BYTES = 12
        const val VERSION: Byte = 1
        val MAGIC = "SVLT".toByteArray(Charsets.US_ASCII)
    }
}
