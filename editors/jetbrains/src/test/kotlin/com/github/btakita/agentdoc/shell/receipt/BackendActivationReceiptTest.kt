package com.github.btakita.agentdoc.shell.receipt

import java.io.ByteArrayOutputStream
import java.nio.file.Files
import java.nio.file.Path
import java.security.MessageDigest
import java.util.jar.Attributes
import java.util.jar.JarOutputStream
import java.util.jar.Manifest
import java.util.zip.ZipEntry
import java.util.zip.ZipOutputStream
import kotlin.io.path.writeBytes
import kotlin.io.path.writeText
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** GH #455: the backend shell receipt reports a verified handoff jar and otherwise stays shell-only. */
class BackendActivationReceiptTest {
    @Test
    fun `a verified handoff contributes its jar digest and a positive epoch`() {
        val shell = "b".repeat(64)
        val handoff = writeHandoff(shell = shell, epoch = 1795982817255L)
        val receipt = receipt(handoff.manifest, shell)

        assertEquals(handoff.digest, receipt.implSha256)
        assertEquals(1795982817255L, receipt.epoch)
        assertTrue(receipt.encode().contains("impl_sha256=${handoff.digest} "))
        assertTrue(receipt.encode().contains("epoch=1795982817255"))
        assertTrue(receipt.encode().contains("impl_version=0.2.1106"))
    }

    @Test
    fun `a missing handoff stays impl_sha256 none and epoch 0`() {
        val shell = "b".repeat(64)
        val missing = Files.createTempDirectory("agent-doc-missing-handoff").resolve("release.properties")
        val absent = receipt(null, shell)
        val gone = receipt(missing, shell)

        assertNull(absent.implSha256)
        assertEquals(0L, absent.epoch)
        assertNull(gone.implSha256)
        assertEquals(0L, gone.epoch)
        assertTrue(gone.encode().contains(" impl_sha256=none "))
        assertTrue(gone.encode().endsWith("epoch=0"))
    }

    @Test
    fun `a digest mismatch stays impl_sha256 none and epoch 0`() {
        val shell = "b".repeat(64)
        val handoff = writeHandoff(shell = shell, epoch = 42L, digestOverride = "c".repeat(64))
        val receipt = receipt(handoff.manifest, shell)

        assertNull(receipt.implSha256)
        assertEquals(0L, receipt.epoch)
    }

    @Test
    fun `a handoff whose epoch or shell does not verify stays impl_sha256 none and epoch 0`() {
        val shell = "b".repeat(64)
        val epoch = receipt(writeHandoff(shell = shell, epoch = 0L).manifest, shell)
        val otherShell = receipt(writeHandoff(shell = "d".repeat(64), epoch = 42L).manifest, shell)

        assertNull(epoch.implSha256)
        assertEquals(0L, epoch.epoch)
        assertNull(otherShell.implSha256)
        assertEquals(0L, otherShell.epoch)
    }

    private fun receipt(manifest: Path?, shell: String): ActivationReceipt =
        BackendActivationReceipt.forGeneration(
            manifest = manifest,
            implVersion = "0.2.1106",
            generation = 1,
            shellDigest = shell,
            spiVersion = SHELL_SPI_VERSION,
            jvmInstanceId = "11111111-2222-3333-4444-555555555555",
        )

    private fun writeHandoff(shell: String, epoch: Long, digestOverride: String? = null): Handoff {
        val directory = Files.createTempDirectory("agent-doc-backend-receipt")
        val jar = implJar()
        val digest = digestOverride ?: sha256(jar)
        val packageName = "plugin-$digest.zip"
        directory.resolve(packageName).writeBytes(zipWithJar(jar))
        directory.resolve("$packageName.sig").writeBytes(byteArrayOf(1))
        val manifest = directory.resolve("release.properties")
        manifest.writeText(
            """
            release_version=0.2.1106
            package_url=https://example.invalid/$packageName
            signature_url=https://example.invalid/$packageName.sig
            impl_entry=impl/agent-doc-frontend-impl-0.2.1106.jar
            impl_sha256=$digest
            shell_digest=$shell
            spi_version=$SHELL_SPI_VERSION
            epoch=$epoch
            package_file=$packageName
            signature_file=$packageName.sig

            """.trimIndent() + "\n",
        )
        return Handoff(manifest, sha256(jar))
    }

    private fun implJar(): ByteArray {
        val manifest = Manifest()
        manifest.mainAttributes[Attributes.Name.MANIFEST_VERSION] = "1.0"
        manifest.mainAttributes[Attributes.Name("Agent-Doc-Impl-Class")] =
            "com.github.btakita.agentdoc.impl.frontend.AgentDocFrontendImplementation"
        manifest.mainAttributes[Attributes.Name("Agent-Doc-Impl-Version")] = "0.2.1106"
        manifest.mainAttributes[Attributes.Name("Agent-Doc-Shell-Spi-Version")] = SHELL_SPI_VERSION.toString()
        val out = ByteArrayOutputStream()
        JarOutputStream(out, manifest).use { jar ->
            jar.putNextEntry(ZipEntry("com/github/btakita/agentdoc/impl/frontend/AgentDocFrontendImplementation.class"))
            jar.write(byteArrayOf(0xca.toByte(), 0xfe.toByte(), 0xba.toByte(), 0xbe.toByte()))
            jar.closeEntry()
        }
        return out.toByteArray()
    }

    private fun zipWithJar(jar: ByteArray): ByteArray {
        val out = ByteArrayOutputStream()
        ZipOutputStream(out).use { zip ->
            zip.putNextEntry(ZipEntry("impl/agent-doc-frontend-impl-0.2.1106.jar"))
            zip.write(jar)
            zip.closeEntry()
        }
        return out.toByteArray()
    }

    private fun sha256(bytes: ByteArray): String =
        MessageDigest.getInstance("SHA-256").digest(bytes).joinToString("") { "%02x".format(it) }

    private data class Handoff(val manifest: Path, val digest: String)
}
