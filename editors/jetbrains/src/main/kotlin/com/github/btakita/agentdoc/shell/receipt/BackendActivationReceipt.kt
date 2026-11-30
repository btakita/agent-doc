package com.github.btakita.agentdoc.shell.receipt

import java.io.ByteArrayInputStream
import java.io.InputStream
import java.nio.file.Files
import java.nio.file.Path
import java.security.MessageDigest
import java.util.Properties
import java.util.jar.JarInputStream
import java.util.zip.ZipInputStream

/**
 * GH #455: the backend shell receipt reports the installer handoff's implementation jar.
 *
 * The handoff is the same `.agent-doc-frontend-release/release.properties` the frontend
 * release source reads. It selects bytes and an epoch and carries no client trust key.
 * A missing handoff, or one whose jar digest, shell, SPI, or epoch does not verify,
 * leaves the receipt at `impl_sha256=none` and `epoch=0`.
 */
object BackendActivationReceipt {
    const val MANIFEST_PROPERTY = "agent.doc.frontend.release.manifest"
    const val HANDOFF_DIRECTORY = ".agent-doc-frontend-release"
    const val HANDOFF_MANIFEST = "release.properties"

    private const val MAX_PACKAGE_BYTES = 128L * 1024 * 1024
    private val SHA_256 = Regex("[0-9a-f]{64}")

    /** The receipt [com.github.btakita.agentdoc.shell.ShellGenerationHost] publishes for one generation. */
    fun forGeneration(
        manifest: Path?,
        implVersion: String,
        generation: Long,
        shellDigest: String = ShellIdentity.shellDigest,
        spiVersion: Int = SHELL_SPI_VERSION,
        jvmInstanceId: String = ShellIdentity.jvmInstanceId,
    ): ActivationReceipt {
        val handoff = verified(manifest, shellDigest, spiVersion)
        return ActivationReceipt(
            role = ActivationReceipt.ROLE_BACKEND,
            jvmInstanceId = jvmInstanceId,
            shellDigest = shellDigest,
            spiVersion = spiVersion,
            implVersion = implVersion,
            implSha256 = handoff?.implSha256,
            generation = generation,
            epoch = handoff?.epoch ?: 0L,
        )
    }

    fun manifestPath(pluginsPath: Path): Path {
        val configured = System.getProperty(MANIFEST_PROPERTY)?.trim()?.takeIf { it.isNotEmpty() }
        return if (configured != null) Path.of(configured)
        else pluginsPath.resolve(HANDOFF_DIRECTORY).resolve(HANDOFF_MANIFEST)
    }

    /** Jar digest and epoch when the handoff verifies; null when it does not. */
    fun verified(manifest: Path?, expectedShellDigest: String, expectedSpi: Int): VerifiedHandoff? {
        if (manifest == null || !Files.isRegularFile(manifest)) return null
        return runCatching { read(manifest, expectedShellDigest, expectedSpi) }.getOrNull()
    }

    private fun read(manifest: Path, expectedShellDigest: String, expectedSpi: Int): VerifiedHandoff {
        val manifestPath = manifest.toAbsolutePath().normalize()
        val values = Properties().apply { Files.newInputStream(manifestPath).use(::load) }
        fun required(name: String): String =
            values.getProperty(name)?.trim()?.takeIf { it.isNotEmpty() }
                ?: error("frontend release manifest is missing $name")
        val shellDigest = required("shell_digest")
        val spiVersion = required("spi_version").toInt()
        val epoch = required("epoch").toLong()
        val implSha256 = required("impl_sha256")
        require(shellDigest == expectedShellDigest) { "handoff shell does not match this JVM" }
        require(spiVersion == expectedSpi) { "handoff SPI does not match this JVM" }
        require(epoch > 0L) { "handoff epoch must be positive" }
        require(SHA_256.matches(implSha256)) { "handoff impl_sha256 must be lowercase hex" }
        val packageFile = required("package_file")
        val packagePath = manifestPath.parent.resolve(packageFile).normalize()
        require(packagePath.parent == manifestPath.parent) { "package_file must name a manifest sibling" }
        val packageSize = Files.size(packagePath)
        require(packageSize in 1..MAX_PACKAGE_BYTES) { "package has invalid size $packageSize" }
        val implEntry = required("impl_entry")
        require(!implEntry.contains("..") && !implEntry.startsWith("/")) { "impl entry escapes the package" }
        val jarBytes = implJar(Files.readAllBytes(packagePath), implEntry)
        val digest = MessageDigest.getInstance("SHA-256").digest(jarBytes)
            .joinToString("") { "%02x".format(it) }
        require(digest == implSha256) { "implementation digest mismatch" }
        require(jarMatches(jarBytes, required("release_version"), spiVersion)) {
            "implementation jar manifest does not match the handoff"
        }
        return VerifiedHandoff(implSha256, epoch)
    }

    private fun implJar(packageBytes: ByteArray, implEntry: String): ByteArray {
        var jarBytes: ByteArray? = null
        ZipInputStream(ByteArrayInputStream(packageBytes)).use { zip ->
            while (true) {
                val entry = zip.nextEntry ?: break
                val name = entry.name.removePrefix("/")
                if (name == implEntry || name.endsWith("/$implEntry")) {
                    require(jarBytes == null) { "release repeats $implEntry" }
                    jarBytes = readLimited(zip, MAX_PACKAGE_BYTES)
                }
            }
        }
        return requireNotNull(jarBytes) { "release is missing $implEntry" }
    }

    private fun jarMatches(jarBytes: ByteArray, releaseVersion: String, spiVersion: Int): Boolean {
        JarInputStream(ByteArrayInputStream(jarBytes)).use { jar ->
            val attributes = jar.manifest?.mainAttributes ?: return false
            val entry = attributes.getValue("Agent-Doc-Impl-Class")?.trim().orEmpty()
            return entry.startsWith("com.github.btakita.agentdoc.impl.") &&
                attributes.getValue("Agent-Doc-Impl-Version") == releaseVersion &&
                attributes.getValue("Agent-Doc-Shell-Spi-Version") == spiVersion.toString()
        }
    }

    private fun readLimited(input: InputStream, limit: Long): ByteArray {
        val out = java.io.ByteArrayOutputStream()
        val buffer = ByteArray(8192)
        var total = 0L
        while (true) {
            val read = input.read(buffer)
            if (read < 0) break
            total += read
            require(total <= limit) { "impl entry exceeds $limit" }
            out.write(buffer, 0, read)
        }
        require(total > 0L) { "impl entry is empty" }
        return out.toByteArray()
    }

    data class VerifiedHandoff(val implSha256: String, val epoch: Long)
}
