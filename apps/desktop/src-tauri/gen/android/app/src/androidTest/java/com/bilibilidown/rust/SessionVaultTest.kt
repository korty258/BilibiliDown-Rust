package com.bilibilidown.rust

import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File
import java.security.KeyStore

@RunWith(AndroidJUnit4::class)
class SessionVaultTest {
    private val context = InstrumentationRegistry.getInstrumentation().targetContext
    private val name = "vault-test"
    private val vault = SessionVault(context, name)
    private val file = File(context.noBackupFilesDir, "$name.vault")
    private val alias = "${context.packageName}.$name-vault.v1"
    private val fixture = "SESSDATA=synthetic-session; bili_jct=synthetic-csrf\nsynthetic-token"

    @Test fun roundTripAndTampering() {
        vault.clear()
        try {
            assertNull(vault.load())
            vault.save(fixture)
            val first = file.readBytes()
            assertFalse(first.toString(Charsets.ISO_8859_1).contains("synthetic"))
            assertEquals(fixture, SessionVault(context, name).load())
            val ks = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
            assertNull(ks.getKey(alias, null).encoded)
            vault.save(fixture)
            val second = file.readBytes()
            assertFalse(first.contentEquals(second))
            second[second.lastIndex] = (second.last().toInt() xor 1).toByte()
            file.writeBytes(second)
            val tamperedResult = vault.loadWithStatus()
            assertNull(tamperedResult.value)
            assertTrue(tamperedResult.recovered)
            assertFalse(tamperedResult.notice.isNullOrBlank())
            assertFalse(file.exists())
            assertFalse(ks.containsAlias(alias))
            val afterTamperReset = vault.loadWithStatus()
            assertNull(afterTamperReset.value)
            assertFalse(afterTamperReset.recovered)

            vault.save("replacement")
            assertEquals("replacement", vault.load())
            ks.deleteEntry(alias)
            val missingKeyResult = vault.loadWithStatus()
            assertNull(missingKeyResult.value)
            assertTrue(missingKeyResult.recovered)
            assertFalse(missingKeyResult.notice.isNullOrBlank())
            assertFalse(file.exists())
            vault.save(fixture)
            vault.clear()
            assertNull(vault.load())
            assertFalse(file.exists())
            assertFalse(ks.containsAlias(alias))
        } finally {
            vault.clear()
        }
    }
}
