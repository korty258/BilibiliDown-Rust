package com.bilibilidown.rust

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.security.GeneralSecurityException
import java.security.InvalidKeyException
import java.security.KeyStoreException
import java.security.ProviderException
import java.security.UnrecoverableKeyException
import javax.crypto.AEADBadTagException
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey

class SessionVaultFormatTest {
    private val alias = "com.bilibilidown.rust.session-vault.v1"
    private val secretPayload = "SESSDATA=synthetic-cookie; bili_jct=synthetic-csrf\nrefresh-123"

    private fun testKey(): SecretKey =
        KeyGenerator.getInstance("AES").apply { init(256) }.generateKey()

    @Test
    fun v2RoundTripBindsAadAndRejectsTamperingOrAliasMismatch() {
        val key = testKey()
        val payload = SessionVault.encryptWithKey(
            plaintext = secretPayload.toByteArray(Charsets.UTF_8),
            key = key,
            keyAlias = alias,
            version = SessionVault.VERSION_V2
        )
        val parsed = SessionVault.parse(payload)
        assertEquals(SessionVault.VERSION_V2, parsed.version)

        val decrypted = SessionVault.decryptWithKey(parsed, key, alias)
        assertEquals(secretPayload, String(decrypted, Charsets.UTF_8))

        // Different keyAlias must fail GCM authentication because AAD includes keyAlias.
        val aliasMismatch = runCatching {
            SessionVault.decryptWithKey(parsed, key, "com.bilibilidown.rust.other-vault.v1")
        }
        assertTrue(aliasMismatch.exceptionOrNull() is AEADBadTagException)

        // Flipping a ciphertext byte must fail authentication.
        val tampered = payload.copyOf()
        tampered[tampered.lastIndex] = (tampered.last().toInt() xor 1).toByte()
        val parsedTampered = SessionVault.parse(tampered)
        assertTrue(runCatching {
            SessionVault.decryptWithKey(parsedTampered, key, alias)
        }.isFailure)
    }

    @Test
    fun v1LegacyPayloadRemainsReadable() {
        val key = testKey()
        val legacyPayload = SessionVault.encryptWithKey(
            plaintext = secretPayload.toByteArray(Charsets.UTF_8),
            key = key,
            keyAlias = alias,
            version = SessionVault.VERSION_V1
        )
        val parsed = SessionVault.parse(legacyPayload)
        assertEquals(SessionVault.VERSION_V1, parsed.version)

        val decrypted = SessionVault.decryptWithKey(parsed, key, alias)
        assertEquals(secretPayload, String(decrypted, Charsets.UTF_8))
    }

    @Test
    fun parseRejectsCorruptMagicVersionAndShortPayload() {
        assertTrue(runCatching { SessionVault.parse(ByteArray(4)) }.isFailure)

        val key = testKey()
        val valid = SessionVault.encryptWithKey(
            plaintext = "hello".toByteArray(Charsets.UTF_8),
            key = key,
            keyAlias = alias,
            version = SessionVault.VERSION_V2
        )

        val badMagic = valid.copyOf().also { it[0] = 'X'.code.toByte() }
        assertTrue(runCatching { SessionVault.parse(badMagic) }.exceptionOrNull() is GeneralSecurityException)

        val badVersion = valid.copyOf().also { it[4] = 99 }
        assertTrue(runCatching { SessionVault.parse(badVersion) }.exceptionOrNull() is GeneralSecurityException)
    }

    @Test
    fun recoverableKeyExceptionClassification() {
        assertTrue(SessionVault.isRecoverableKeyException(UnrecoverableKeyException("lost")))
        assertTrue(SessionVault.isRecoverableKeyException(InvalidKeyException("invalid")))
        assertTrue(SessionVault.isRecoverableKeyException(KeyStoreException("corrupt")))
        assertTrue(SessionVault.isRecoverableKeyException(ProviderException("keystore error")))
        assertTrue(
            SessionVault.isRecoverableKeyException(
                RuntimeException("wrapped", ProviderException("tee failure"))
            )
        )
        assertTrue(SessionVault.shouldResetOnLoadError(ProviderException("tee failure")))
        assertTrue(
            SessionVault.shouldResetOnLoadError(
                IllegalStateException("outer", ProviderException("inner"))
            )
        )
        assertFalse(SessionVault.isRecoverableKeyException(IllegalArgumentException("other")))
        assertFalse(SessionVault.shouldResetOnLoadError(IllegalArgumentException("other")))

        // Cyclic cause chain must terminate cleanly.
        val a = RuntimeException("a")
        val b = RuntimeException("b", a)
        a.initCause(b)
        assertFalse(SessionVault.isRecoverableKeyException(a))
    }
}
