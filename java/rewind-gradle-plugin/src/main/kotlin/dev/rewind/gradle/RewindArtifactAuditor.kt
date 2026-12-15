package dev.rewind.gradle

import java.io.ByteArrayOutputStream
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.attribute.PosixFilePermission
import java.nio.file.attribute.PosixFilePermissions
import java.security.MessageDigest
import java.util.zip.ZipEntry
import java.util.zip.ZipFile
import kotlin.math.abs

/**
 * Pure-JVM entry-by-entry archive and file auditor for diagnosing non-reproducible build artifacts.
 */
internal object RewindArtifactAuditor {
    private const val STREAM_BUFFER_SIZE = 8192
    private const val MAX_TEXT_DIFF_BYTES = 256 * 1024
    private const val MAX_ORDER_DIFF_ENTRIES = 50
    private const val EXTRA_HEADER_EXTENDED_TIMESTAMP = 0x5455
    private const val EXTRA_HEADER_NTFS_TIMESTAMP = 0x000A

    private val ZIP_EXTENSIONS = setOf("jar", "zip", "war", "ear", "aar", "jmod", "apk")
    private val TEXT_EXTENSIONS = setOf(
        "mf", "properties", "xml", "json", "txt", "yaml", "yml",
        "pom", "cfg", "conf", "kts", "java", "kt", "csv", "md"
    )

    internal data class ArtifactEntryDiff(
        val kind: String,
        val entryName: String,
        val occurrenceIndex: Int = 0,
        val detail: String,
        val baselineSha256: String? = null,
        val comparedSha256: String? = null,
        val baselineSize: Long? = null,
        val comparedSize: Long? = null,
        val baselineTimeMillis: Long? = null,
        val comparedTimeMillis: Long? = null,
        val baselineIndex: Int? = null,
        val comparedIndex: Int? = null
    )

    internal data class NonReproducibleArtifactReport(
        val artifactPath: String,
        val taskPath: String? = null,
        val kind: String,
        val baselineLabel: String,
        val comparedLabel: String,
        val baselineSha256: String? = null,
        val comparedSha256: String? = null,
        val baselineSize: Long? = null,
        val comparedSize: Long? = null,
        val summaryKinds: List<String>,
        val entryDiffs: List<ArtifactEntryDiff> = emptyList(),
        val remediation: String
    )

    internal data class DirectoryDiffResult(
        val examinedArtifacts: Int,
        val differences: List<NonReproducibleArtifactReport>
    )

    private data class EntryKey(val name: String, val occurrenceIndex: Int)

    private class ZipEntrySnapshot(
        val key: EntryKey,
        val index: Int,
        val zipEntry: ZipEntry,
        val name: String,
        val isDirectory: Boolean,
        val size: Long,
        val compressedSize: Long,
        val method: Int,
        val crc: Long,
        val timeMillis: Long,
        val extra: ByteArray,
        val nonTimestampExtraHex: String,
        val contentSha256: String?
    )

    fun sha256(file: File): String {
        return file.inputStream().buffered().use { sha256(it) }
    }

    fun sha256(stream: InputStream): String {
        val digest = MessageDigest.getInstance("SHA-256")
        val buffer = ByteArray(STREAM_BUFFER_SIZE)
        while (true) {
            val read = stream.read(buffer)
            if (read <= 0) break
            digest.update(buffer, 0, read)
        }
        return "sha256:" + toLowerHex(digest.digest())
    }

    internal fun executableSignature(file: File): String {
        val path = file.toPath()
        val posix = runCatching { Files.getPosixFilePermissions(path) }.getOrNull()
        if (posix != null) {
            val owner = if (PosixFilePermission.OWNER_EXECUTE in posix) 'x' else '-'
            val group = if (PosixFilePermission.GROUP_EXECUTE in posix) 'x' else '-'
            val other = if (PosixFilePermission.OTHERS_EXECUTE in posix) 'x' else '-'
            return "exec:$owner$group$other"
        }
        return if (Files.isExecutable(path)) "exec:x" else "exec:-"
    }

    internal fun artifactSignature(file: File): String {
        return "${sha256(file)}|${executableSignature(file)}"
    }

    private fun describeExecutablePermission(file: File): String {
        val path = file.toPath()
        val posix = runCatching { Files.getPosixFilePermissions(path) }.getOrNull()
        if (posix != null) {
            var mode = 0
            if (PosixFilePermission.OWNER_READ in posix) mode = mode or 0b100_000_000
            if (PosixFilePermission.OWNER_WRITE in posix) mode = mode or 0b010_000_000
            if (PosixFilePermission.OWNER_EXECUTE in posix) mode = mode or 0b001_000_000
            if (PosixFilePermission.GROUP_READ in posix) mode = mode or 0b000_100_000
            if (PosixFilePermission.GROUP_WRITE in posix) mode = mode or 0b000_010_000
            if (PosixFilePermission.GROUP_EXECUTE in posix) mode = mode or 0b000_001_000
            if (PosixFilePermission.OTHERS_READ in posix) mode = mode or 0b000_000_100
            if (PosixFilePermission.OTHERS_WRITE in posix) mode = mode or 0b000_000_010
            if (PosixFilePermission.OTHERS_EXECUTE in posix) mode = mode or 0b000_000_001
            return "0${mode.toString(8).padStart(3, '0')} (${PosixFilePermissions.toString(posix)}, executable=${Files.isExecutable(path)})"
        }
        return "executable=${Files.isExecutable(path)}"
    }

    fun isZipArchive(file: File): Boolean {
        if (!file.isFile) return false
        val ext = file.name.substringAfterLast('.', "").lowercase()
        if (ext in ZIP_EXTENSIONS) return true
        if (file.length() < 4) return false
        return runCatching {
            file.inputStream().use { input ->
                val header = ByteArray(4)
                val read = input.read(header)
                read == 4 &&
                    header[0] == 0x50.toByte() &&
                    header[1] == 0x4B.toByte() &&
                    ((header[2] == 0x03.toByte() && header[3] == 0x04.toByte()) ||
                        (header[2] == 0x05.toByte() && header[3] == 0x06.toByte()))
            }
        }.getOrDefault(false)
    }

    fun isExcludedArtifactPath(relPath: String, includeTestReports: Boolean): Boolean {
        val norm = normalizeRelPath(relPath)
        if (norm.isEmpty()) return true
        val top = norm.substringBefore('/')
        if (top == ".gradle" || top == ".git" || top == ".rewind" || top == ".rewind-rt") {
            return true
        }
        if (hasSegmentPrefix(norm, "build/tmp") ||
            hasSegmentPrefix(norm, "build/kotlin") ||
            hasSegmentPrefix(norm, "build/reports/rewind") ||
            hasSegmentPrefix(norm, "build/reports/configuration-cache") ||
            hasSegmentPrefix(norm, "build/reports/problems")
        ) {
            return true
        }
        if (!includeTestReports) {
            if (hasSegmentPrefix(norm, "build/test-results") ||
                hasSegmentPrefix(norm, "build/reports/tests")
            ) {
                return true
            }
        }
        return false
    }

    fun diffRoots(
        baseline: File,
        compared: File,
        baselineLabel: String,
        comparedLabel: String,
        includeTestReports: Boolean = false,
        taskByPath: Map<String, String> = emptyMap()
    ): DirectoryDiffResult {
        val baseExists = baseline.exists()
        val cmpExists = compared.exists()
        if (!baseExists && !cmpExists) {
            return DirectoryDiffResult(examinedArtifacts = 0, differences = emptyList())
        }

        val baseIsDir = baseline.isDirectory
        val cmpIsDir = compared.isDirectory
        val baseIsFile = baseline.isFile
        val cmpIsFile = compared.isFile

        if ((baseIsDir && cmpIsFile) || (baseIsFile && cmpIsDir)) {
            val dirSide = if (baseIsDir) baselineLabel else comparedLabel
            val fileSide = if (baseIsDir) comparedLabel else baselineLabel
            return DirectoryDiffResult(
                examinedArtifacts = 1,
                differences = listOf(
                    NonReproducibleArtifactReport(
                        artifactPath = normalizeRelPath(compared.name.ifEmpty { baseline.name }),
                        taskPath = null,
                        kind = "type_mismatch",
                        baselineLabel = baselineLabel,
                        comparedLabel = comparedLabel,
                        baselineSha256 = if (baseIsFile) sha256(baseline) else null,
                        comparedSha256 = if (cmpIsFile) sha256(compared) else null,
                        baselineSize = if (baseIsFile) baseline.length() else null,
                        comparedSize = if (cmpIsFile) compared.length() else null,
                        summaryKinds = listOf("type_mismatch"),
                        entryDiffs = emptyList(),
                        remediation = "Artifact type mismatch: '$dirSide' is a directory while '$fileSide' is a regular file."
                    )
                )
            )
        }

        if (baseIsDir || cmpIsDir) {
            val dirResult = diffDirectories(
                baselineDir = baseline,
                comparedDir = compared,
                baselineLabel = baselineLabel,
                comparedLabel = comparedLabel,
                includeTestReports = includeTestReports,
                taskByPath = taskByPath
            )
            if (!baseExists || !cmpExists) {
                if (dirResult.differences.isNotEmpty()) {
                    return dirResult
                }
                val presentLabel = if (baseExists) baselineLabel else comparedLabel
                val missingLabel = if (baseExists) comparedLabel else baselineLabel
                val presentName = if (baseExists) baseline.name else compared.name
                return DirectoryDiffResult(
                    examinedArtifacts = maxOf(dirResult.examinedArtifacts, 1),
                    differences = listOf(
                        NonReproducibleArtifactReport(
                            artifactPath = normalizeRelPath(presentName.ifEmpty { "." }),
                            taskPath = null,
                            kind = "missing_artifact",
                            baselineLabel = baselineLabel,
                            comparedLabel = comparedLabel,
                            summaryKinds = listOf("missing_artifact"),
                            entryDiffs = emptyList(),
                            remediation = "Directory '$presentName' exists in $presentLabel but is missing in $missingLabel."
                        )
                    )
                )
            }
            return dirResult
        }

        val single = diffArtifacts(
            baselineFile = baseline,
            comparedFile = compared,
            artifactPath = compared.name.ifEmpty { baseline.name },
            taskPath = null,
            baselineLabel = baselineLabel,
            comparedLabel = comparedLabel
        )
        return DirectoryDiffResult(
            examinedArtifacts = 1,
            differences = listOfNotNull(single)
        )
    }

    fun diffDirectories(
        baselineDir: File,
        comparedDir: File,
        baselineLabel: String,
        comparedLabel: String,
        includeTestReports: Boolean = false,
        taskByPath: Map<String, String> = emptyMap()
    ): DirectoryDiffResult {
        val filesA = collectRelativeRegularFiles(baselineDir, includeTestReports)
        val filesB = collectRelativeRegularFiles(comparedDir, includeTestReports)
        val allRelPaths = (filesA.keys + filesB.keys).toSortedSet()
        val reports = mutableListOf<NonReproducibleArtifactReport>()
        for (relPath in allRelPaths) {
            val fileA = filesA[relPath] ?: File(baselineDir, relPath)
            val fileB = filesB[relPath] ?: File(comparedDir, relPath)
            val report = diffArtifacts(
                baselineFile = fileA,
                comparedFile = fileB,
                artifactPath = relPath,
                taskPath = taskByPath[relPath],
                baselineLabel = baselineLabel,
                comparedLabel = comparedLabel
            )
            if (report != null) {
                reports.add(report)
            }
        }
        return DirectoryDiffResult(
            examinedArtifacts = allRelPaths.size,
            differences = reports
        )
    }

    fun diffArtifacts(
        baselineFile: File,
        comparedFile: File,
        artifactPath: String,
        taskPath: String?,
        baselineLabel: String,
        comparedLabel: String
    ): NonReproducibleArtifactReport? {
        val isDirA = baselineFile.isDirectory
        val isDirB = comparedFile.isDirectory
        val isFileA = baselineFile.isFile
        val isFileB = comparedFile.isFile
        if ((isDirA && isFileB) || (isFileA && isDirB)) {
            val dirLabel = if (isDirA) baselineLabel else comparedLabel
            val fileLabel = if (isDirA) comparedLabel else baselineLabel
            return NonReproducibleArtifactReport(
                artifactPath = normalizeRelPath(artifactPath),
                taskPath = taskPath,
                kind = "type_mismatch",
                baselineLabel = baselineLabel,
                comparedLabel = comparedLabel,
                baselineSha256 = if (isFileA) sha256(baselineFile) else null,
                comparedSha256 = if (isFileB) sha256(comparedFile) else null,
                baselineSize = if (isFileA) baselineFile.length() else null,
                comparedSize = if (isFileB) comparedFile.length() else null,
                summaryKinds = listOf("type_mismatch"),
                entryDiffs = emptyList(),
                remediation = "Artifact '$artifactPath' is a directory in $dirLabel but a file in $fileLabel."
            )
        }
        if ((isDirA && !comparedFile.exists()) || (isDirB && !baselineFile.exists())) {
            val presentLabel = if (isDirA) baselineLabel else comparedLabel
            val missingLabel = if (isDirA) comparedLabel else baselineLabel
            return NonReproducibleArtifactReport(
                artifactPath = normalizeRelPath(artifactPath),
                taskPath = taskPath,
                kind = "missing_artifact",
                baselineLabel = baselineLabel,
                comparedLabel = comparedLabel,
                summaryKinds = listOf("missing_artifact"),
                entryDiffs = emptyList(),
                remediation = "Directory '$artifactPath' exists in $presentLabel but is missing in $missingLabel."
            )
        }

        val existsA = isFileA
        val existsB = isFileB
        if (!existsA && !existsB) return null

        if (!existsA || !existsB) {
            val hashA = if (existsA) sha256(baselineFile) else null
            val hashB = if (existsB) sha256(comparedFile) else null
            val sizeA = if (existsA) baselineFile.length() else null
            val sizeB = if (existsB) comparedFile.length() else null
            val presentLabel = if (existsA) baselineLabel else comparedLabel
            val missingLabel = if (existsA) comparedLabel else baselineLabel
            return NonReproducibleArtifactReport(
                artifactPath = normalizeRelPath(artifactPath),
                taskPath = taskPath,
                kind = "missing_artifact",
                baselineLabel = baselineLabel,
                comparedLabel = comparedLabel,
                baselineSha256 = hashA,
                comparedSha256 = hashB,
                baselineSize = sizeA,
                comparedSize = sizeB,
                summaryKinds = listOf("missing_artifact"),
                entryDiffs = emptyList(),
                remediation = "Artifact '$artifactPath' exists in $presentLabel but is missing in $missingLabel. " +
                    "Ensure the producing task declares its outputs deterministically and executes consistently across task orders."
            )
        }

        val hashA = sha256(baselineFile)
        val hashB = sha256(comparedFile)
        val execSigA = executableSignature(baselineFile)
        val execSigB = executableSignature(comparedFile)
        val execDiffers = execSigA != execSigB
        if (hashA == hashB && !execDiffers) {
            return null
        }

        val normPath = normalizeRelPath(artifactPath)
        val permissionDiff = if (execDiffers) {
            ArtifactEntryDiff(
                kind = "permission_difference",
                entryName = normPath,
                detail = "File '$normPath' executable permissions differ: " +
                    "$baselineLabel=${describeExecutablePermission(baselineFile)} vs " +
                    "$comparedLabel=${describeExecutablePermission(comparedFile)}",
                baselineSha256 = hashA,
                comparedSha256 = hashB,
                baselineSize = baselineFile.length(),
                comparedSize = comparedFile.length()
            )
        } else {
            null
        }

        if (hashA == hashB && permissionDiff != null) {
            return NonReproducibleArtifactReport(
                artifactPath = normPath,
                taskPath = taskPath,
                kind = "file_permission_diff",
                baselineLabel = baselineLabel,
                comparedLabel = comparedLabel,
                baselineSha256 = hashA,
                comparedSha256 = hashB,
                baselineSize = baselineFile.length(),
                comparedSize = comparedFile.length(),
                summaryKinds = listOf("permission_difference"),
                entryDiffs = listOf(permissionDiff),
                remediation = "Preserve deterministic POSIX executable permissions on output '$normPath'" +
                    (taskPath?.let { " ($it)" } ?: "") + "."
            )
        }

        if (isZipArchive(baselineFile) && isZipArchive(comparedFile)) {
            val zipReport = tryDiffZipArchives(
                baselineFile = baselineFile,
                comparedFile = comparedFile,
                artifactPath = normPath,
                taskPath = taskPath,
                baselineLabel = baselineLabel,
                comparedLabel = comparedLabel,
                hashA = hashA,
                hashB = hashB
            )
            if (zipReport != null) {
                return if (permissionDiff != null) {
                    zipReport.copy(
                        summaryKinds = (zipReport.summaryKinds + "permission_difference").distinct(),
                        entryDiffs = zipReport.entryDiffs + permissionDiff
                    )
                } else {
                    zipReport
                }
            }
        }

        return diffRegularFiles(
            baselineFile = baselineFile,
            comparedFile = comparedFile,
            artifactPath = normPath,
            taskPath = taskPath,
            baselineLabel = baselineLabel,
            comparedLabel = comparedLabel,
            hashA = hashA,
            hashB = hashB,
            permissionDiff = permissionDiff
        )
    }

    private fun tryDiffZipArchives(
        baselineFile: File,
        comparedFile: File,
        artifactPath: String,
        taskPath: String?,
        baselineLabel: String,
        comparedLabel: String,
        hashA: String,
        hashB: String
    ): NonReproducibleArtifactReport? {
        return try {
            ZipFile(baselineFile).use { zipA ->
                ZipFile(comparedFile).use { zipB ->
                    val entriesA = snapshotZipEntries(zipA)
                    val entriesB = snapshotZipEntries(zipB)
                    val mapA = LinkedHashMap<EntryKey, ZipEntrySnapshot>(entriesA.size)
                    for (e in entriesA) mapA[e.key] = e
                    val mapB = LinkedHashMap<EntryKey, ZipEntrySnapshot>(entriesB.size)
                    for (e in entriesB) mapB[e.key] = e

                    val entryDiffs = mutableListOf<ArtifactEntryDiff>()

                    // 1. Missing entries (in baseline, absent in compared)
                    for (eA in entriesA) {
                        if (eA.key !in mapB) {
                            entryDiffs.add(
                                ArtifactEntryDiff(
                                    kind = "missing_entry",
                                    entryName = eA.name,
                                    occurrenceIndex = eA.key.occurrenceIndex,
                                    detail = "Entry '${eA.name}' present in $baselineLabel (index=${eA.index}, size=${eA.size}) but missing in $comparedLabel",
                                    baselineSha256 = eA.contentSha256,
                                    baselineSize = eA.size,
                                    baselineTimeMillis = eA.timeMillis,
                                    baselineIndex = eA.index
                                )
                            )
                        }
                    }

                    // 2. Extra entries (absent in baseline, present in compared)
                    for (eB in entriesB) {
                        if (eB.key !in mapA) {
                            entryDiffs.add(
                                ArtifactEntryDiff(
                                    kind = "extra_entry",
                                    entryName = eB.name,
                                    occurrenceIndex = eB.key.occurrenceIndex,
                                    detail = "Entry '${eB.name}' missing in $baselineLabel but present in $comparedLabel (index=${eB.index}, size=${eB.size})",
                                    comparedSha256 = eB.contentSha256,
                                    comparedSize = eB.size,
                                    comparedTimeMillis = eB.timeMillis,
                                    comparedIndex = eB.index
                                )
                            )
                        }
                    }

                    // 3. Common entries: content, timestamp, and metadata differences
                    val commonKeys = LinkedHashSet<EntryKey>()
                    for (eA in entriesA) {
                        val eB = mapB[eA.key] ?: continue
                        commonKeys.add(eA.key)

                        if (eA.isDirectory != eB.isDirectory || eA.contentSha256 != eB.contentSha256) {
                            val detail = describeZipContentDiff(
                                zipA = zipA,
                                zipB = zipB,
                                eA = eA,
                                eB = eB,
                                baselineLabel = baselineLabel,
                                comparedLabel = comparedLabel
                            )
                            entryDiffs.add(
                                ArtifactEntryDiff(
                                    kind = "content_difference",
                                    entryName = eA.name,
                                    occurrenceIndex = eA.key.occurrenceIndex,
                                    detail = detail,
                                    baselineSha256 = eA.contentSha256,
                                    comparedSha256 = eB.contentSha256,
                                    baselineSize = eA.size,
                                    comparedSize = eB.size,
                                    baselineTimeMillis = eA.timeMillis,
                                    comparedTimeMillis = eB.timeMillis,
                                    baselineIndex = eA.index,
                                    comparedIndex = eB.index
                                )
                            )
                        } else {
                            val extraDiffersOnlyInTimestamp = !eA.extra.contentEquals(eB.extra) &&
                                eA.nonTimestampExtraHex == eB.nonTimestampExtraHex
                            if (eA.timeMillis != eB.timeMillis || extraDiffersOnlyInTimestamp) {
                                entryDiffs.add(
                                    ArtifactEntryDiff(
                                        kind = "timestamp_difference",
                                        entryName = eA.name,
                                        occurrenceIndex = eA.key.occurrenceIndex,
                                        detail = "Entry '${eA.name}' content matches (${eA.contentSha256 ?: "dir"}), " +
                                            "but timestamp differs: $baselineLabel=${eA.timeMillis}ms vs $comparedLabel=${eB.timeMillis}ms" +
                                            if (extraDiffersOnlyInTimestamp) " (ZIP timestamp extra field 0x5455/0x000A differs)" else "",
                                        baselineSha256 = eA.contentSha256,
                                        comparedSha256 = eB.contentSha256,
                                        baselineSize = eA.size,
                                        comparedSize = eB.size,
                                        baselineTimeMillis = eA.timeMillis,
                                        comparedTimeMillis = eB.timeMillis,
                                        baselineIndex = eA.index,
                                        comparedIndex = eB.index
                                    )
                                )
                            }

                            if (eA.method != eB.method ||
                                eA.crc != eB.crc ||
                                eA.compressedSize != eB.compressedSize ||
                                eA.nonTimestampExtraHex != eB.nonTimestampExtraHex
                            ) {
                                val reasons = mutableListOf<String>()
                                if (eA.method != eB.method) reasons.add("method=${eA.method} vs ${eB.method}")
                                if (eA.crc != eB.crc) reasons.add("crc=${eA.crc} vs ${eB.crc}")
                                if (eA.compressedSize != eB.compressedSize) {
                                    reasons.add("compressedSize=${eA.compressedSize} vs ${eB.compressedSize}")
                                }
                                if (eA.nonTimestampExtraHex != eB.nonTimestampExtraHex) {
                                    reasons.add("nonTimestampExtra differs")
                                }
                                entryDiffs.add(
                                    ArtifactEntryDiff(
                                        kind = "metadata_difference",
                                        entryName = eA.name,
                                        occurrenceIndex = eA.key.occurrenceIndex,
                                        detail = "Entry '${eA.name}' content matches, but ZIP metadata differs (${reasons.joinToString(", ")})",
                                        baselineSha256 = eA.contentSha256,
                                        comparedSha256 = eB.contentSha256,
                                        baselineSize = eA.size,
                                        comparedSize = eB.size,
                                        baselineTimeMillis = eA.timeMillis,
                                        comparedTimeMillis = eB.timeMillis,
                                        baselineIndex = eA.index,
                                        comparedIndex = eB.index
                                    )
                                )
                            }
                        }
                    }

                    // 4. Entry order difference computed over commonKeys only
                    val seqA = entriesA.asSequence().filter { it.key in commonKeys }.map { it.key }.toList()
                    val seqB = entriesB.asSequence().filter { it.key in commonKeys }.map { it.key }.toList()
                    if (seqA != seqB) {
                        val posB = HashMap<EntryKey, Int>(seqB.size)
                        seqB.forEachIndexed { idx, key -> posB[key] = idx }
                        data class DisplacedEntry(
                            val displacement: Int,
                            val commonIdxA: Int,
                            val commonIdxB: Int,
                            val eA: ZipEntrySnapshot,
                            val eB: ZipEntrySnapshot
                        )
                        val displaced = mutableListOf<DisplacedEntry>()
                        seqA.forEachIndexed { idxA, key ->
                            val idxB = posB.getValue(key)
                            if (idxA != idxB) {
                                displaced.add(
                                    DisplacedEntry(
                                        displacement = abs(idxA - idxB),
                                        commonIdxA = idxA,
                                        commonIdxB = idxB,
                                        eA = mapA.getValue(key),
                                        eB = mapB.getValue(key)
                                    )
                                )
                            }
                        }
                        displaced.sortWith(
                            compareByDescending<DisplacedEntry> { it.displacement }
                                .thenBy { it.commonIdxA }
                                .thenBy { it.eA.name }
                        )
                        for (d in displaced.take(MAX_ORDER_DIFF_ENTRIES)) {
                            entryDiffs.add(
                                ArtifactEntryDiff(
                                    kind = "entry_order_difference",
                                    entryName = d.eA.name,
                                    occurrenceIndex = d.eA.key.occurrenceIndex,
                                    detail = "Common entry '${d.eA.name}' order shifted from position ${d.commonIdxA} in $baselineLabel " +
                                        "to ${d.commonIdxB} in $comparedLabel (central directory index ${d.eA.index} -> ${d.eB.index})",
                                    baselineSha256 = d.eA.contentSha256,
                                    comparedSha256 = d.eB.contentSha256,
                                    baselineSize = d.eA.size,
                                    comparedSize = d.eB.size,
                                    baselineIndex = d.eA.index,
                                    comparedIndex = d.eB.index
                                )
                            )
                        }
                    }

                    // 5. Fallback if outer archive bytes differ while every entry matches
                    if (entryDiffs.isEmpty()) {
                        entryDiffs.add(
                            ArtifactEntryDiff(
                                kind = "archive_container_difference",
                                entryName = "<archive>",
                                detail = "All entries match in content, timestamps, order, and metadata, " +
                                    "but outer archive bytes differ ($baselineLabel=${hashA.take(19)}, $comparedLabel=${hashB.take(19)}).",
                                baselineSha256 = hashA,
                                comparedSha256 = hashB,
                                baselineSize = baselineFile.length(),
                                comparedSize = comparedFile.length()
                            )
                        )
                    }

                    val summaryKinds = entryDiffs.map { it.kind }.distinct()
                    NonReproducibleArtifactReport(
                        artifactPath = artifactPath,
                        taskPath = taskPath,
                        kind = "zip_archive_diff",
                        baselineLabel = baselineLabel,
                        comparedLabel = comparedLabel,
                        baselineSha256 = hashA,
                        comparedSha256 = hashB,
                        baselineSize = baselineFile.length(),
                        comparedSize = comparedFile.length(),
                        summaryKinds = summaryKinds,
                        entryDiffs = entryDiffs,
                        remediation = buildZipRemediation(artifactPath, summaryKinds, entryDiffs)
                    )
                }
            }
        } catch (_: IOException) {
            null
        }
    }

    private fun snapshotZipEntries(zipFile: ZipFile): List<ZipEntrySnapshot> {
        val result = mutableListOf<ZipEntrySnapshot>()
        val occCounts = HashMap<String, Int>()
        val enum = zipFile.entries()
        var idx = 0
        while (enum.hasMoreElements()) {
            val entry = enum.nextElement()
            val occ = occCounts.getOrDefault(entry.name, 0)
            occCounts[entry.name] = occ + 1
            val extra = entry.extra ?: ByteArray(0)
            val nonTsExtraHex = stripTimestampExtraFieldsHex(extra)
            val timeMillis = entry.lastModifiedTime?.toMillis() ?: entry.time
            val contentSha = if (entry.isDirectory) {
                null
            } else {
                zipFile.getInputStream(entry).use { sha256(it) }
            }
            result.add(
                ZipEntrySnapshot(
                    key = EntryKey(entry.name, occ),
                    index = idx,
                    zipEntry = entry,
                    name = entry.name,
                    isDirectory = entry.isDirectory,
                    size = entry.size,
                    compressedSize = entry.compressedSize,
                    method = entry.method,
                    crc = entry.crc,
                    timeMillis = timeMillis,
                    extra = extra,
                    nonTimestampExtraHex = nonTsExtraHex,
                    contentSha256 = contentSha
                )
            )
            idx++
        }
        return result
    }

    internal fun stripTimestampExtraFieldsHex(extra: ByteArray): String {
        if (extra.isEmpty()) return ""
        val out = ByteArrayOutputStream(extra.size)
        var offset = 0
        while (offset < extra.size) {
            if (offset + 4 > extra.size) {
                return toLowerHex(extra)
            }
            val headerId = (extra[offset].toInt() and 0xFF) or ((extra[offset + 1].toInt() and 0xFF) shl 8)
            val dataSize = (extra[offset + 2].toInt() and 0xFF) or ((extra[offset + 3].toInt() and 0xFF) shl 8)
            if (offset + 4 + dataSize > extra.size) {
                return toLowerHex(extra)
            }
            if (headerId != EXTRA_HEADER_EXTENDED_TIMESTAMP && headerId != EXTRA_HEADER_NTFS_TIMESTAMP) {
                out.write(extra, offset, 4 + dataSize)
            }
            offset += 4 + dataSize
        }
        return toLowerHex(out.toByteArray())
    }

    private fun describeZipContentDiff(
        zipA: ZipFile,
        zipB: ZipFile,
        eA: ZipEntrySnapshot,
        eB: ZipEntrySnapshot,
        baselineLabel: String,
        comparedLabel: String
    ): String {
        if (eA.isDirectory != eB.isDirectory) {
            return "Entry '${eA.name}' type mismatch: $baselineLabel is ${if (eA.isDirectory) "directory" else "file"} " +
                "vs $comparedLabel is ${if (eB.isDirectory) "directory" else "file"}"
        }
        if (isTextEntryName(eA.name)) {
            val bytesA = readBoundedBytes(zipA.getInputStream(eA.zipEntry), MAX_TEXT_DIFF_BYTES)
            val bytesB = readBoundedBytes(zipB.getInputStream(eB.zipEntry), MAX_TEXT_DIFF_BYTES)
            if (bytesA != null && bytesB != null && !containsNul(bytesA) && !containsNul(bytesB)) {
                val textA = String(bytesA, StandardCharsets.UTF_8)
                val textB = String(bytesB, StandardCharsets.UTF_8)
                val lineDiff = describeFirstLineDiff(textA, textB, baselineLabel, comparedLabel)
                if (lineDiff != null) {
                    return "Entry '${eA.name}' differs: $lineDiff"
                }
            }
        }
        return "Entry '${eA.name}' binary content differs: $baselineLabel (size=${eA.size}, ${eA.contentSha256?.take(19)}) " +
            "vs $comparedLabel (size=${eB.size}, ${eB.contentSha256?.take(19)})"
    }

    private fun diffRegularFiles(
        baselineFile: File,
        comparedFile: File,
        artifactPath: String,
        taskPath: String?,
        baselineLabel: String,
        comparedLabel: String,
        hashA: String,
        hashB: String,
        permissionDiff: ArtifactEntryDiff? = null
    ): NonReproducibleArtifactReport {
        val sizeA = baselineFile.length()
        val sizeB = comparedFile.length()
        var detail = "File '$artifactPath' differs: $baselineLabel (size=$sizeA, ${hashA.take(19)}) " +
            "vs $comparedLabel (size=$sizeB, ${hashB.take(19)})"
        if (sizeA <= MAX_TEXT_DIFF_BYTES && sizeB <= MAX_TEXT_DIFF_BYTES && isTextEntryName(artifactPath)) {
            val bytesA = baselineFile.readBytes()
            val bytesB = comparedFile.readBytes()
            if (!containsNul(bytesA) && !containsNul(bytesB)) {
                val lineDiff = describeFirstLineDiff(
                    String(bytesA, StandardCharsets.UTF_8),
                    String(bytesB, StandardCharsets.UTF_8),
                    baselineLabel,
                    comparedLabel
                )
                if (lineDiff != null) {
                    detail = "File '$artifactPath' differs: $lineDiff"
                }
            }
        }
        val entryDiff = ArtifactEntryDiff(
            kind = "file_content_difference",
            entryName = artifactPath,
            detail = detail,
            baselineSha256 = hashA,
            comparedSha256 = hashB,
            baselineSize = sizeA,
            comparedSize = sizeB
        )
        val entryDiffs = if (permissionDiff != null) listOf(entryDiff, permissionDiff) else listOf(entryDiff)
        val summaryKinds = entryDiffs.map { it.kind }.distinct()
        return NonReproducibleArtifactReport(
            artifactPath = artifactPath,
            taskPath = taskPath,
            kind = "file_content_diff",
            baselineLabel = baselineLabel,
            comparedLabel = comparedLabel,
            baselineSha256 = hashA,
            comparedSha256 = hashB,
            baselineSize = sizeA,
            comparedSize = sizeB,
            summaryKinds = summaryKinds,
            entryDiffs = entryDiffs,
            remediation = "Output file '$artifactPath' has non-deterministic contents across runs. " +
                "Remove wall-clock timestamps, unsorted map/set iteration, or random identifiers from the producing task" +
                (taskPath?.let { " ($it)" } ?: "") + "."
        )
    }

    private fun buildZipRemediation(
        artifactPath: String,
        summaryKinds: List<String>,
        entryDiffs: List<ArtifactEntryDiff>
    ): String {
        val hints = mutableListOf<String>()
        if ("timestamp_difference" in summaryKinds) {
            hints.add(
                "Enable reproducible timestamps on archive tasks: " +
                    "`tasks.withType<AbstractArchiveTask>().configureEach { isPreserveFileTimestamps = false }`"
            )
        }
        if ("entry_order_difference" in summaryKinds) {
            hints.add(
                "Enable reproducible entry ordering on archive tasks: " +
                    "`tasks.withType<AbstractArchiveTask>().configureEach { isReproducibleFileOrder = true }`"
            )
        }
        if ("content_difference" in summaryKinds) {
            val sampleNames = entryDiffs
                .asSequence()
                .filter { it.kind == "content_difference" }
                .map { it.entryName }
                .distinct()
                .take(5)
                .toList()
            hints.add(
                "Stabilize non-deterministic content in entries ${sampleNames.joinToString(", ") { "'$it'" }} " +
                    "(avoid embedding build timestamps, host paths, or unsorted iteration)."
            )
        }
        if ("missing_entry" in summaryKinds || "extra_entry" in summaryKinds) {
            val sampleNames = entryDiffs
                .asSequence()
                .filter { it.kind == "missing_entry" || it.kind == "extra_entry" }
                .map { it.entryName }
                .distinct()
                .take(5)
                .toList()
            hints.add(
                "Entries ${sampleNames.joinToString(", ") { "'$it'" }} appeared conditionally or out of task order; " +
                    "check missing `dependsOn`/`mustRunAfter` edges or conditional archive inputs."
            )
        }
        if ("metadata_difference" in summaryKinds) {
            hints.add(
                "Normalize archive entry metadata (compression method/level and file/dir permissions) for '$artifactPath'."
            )
        }
        if ("archive_container_difference" in summaryKinds) {
            hints.add(
                "Ensure deterministic archive container settings (`isPreserveFileTimestamps = false`, `isReproducibleFileOrder = true`)."
            )
        }
        return hints.joinToString(" ")
    }

    private fun isTextEntryName(name: String): Boolean {
        val norm = normalizeRelPath(name)
        if (norm.contains("META-INF/services/")) return true
        val ext = norm.substringAfterLast('/', norm).substringAfterLast('.', "").lowercase()
        return ext in TEXT_EXTENSIONS
    }

    private fun readBoundedBytes(stream: InputStream, maxBytes: Int): ByteArray? {
        stream.use { input ->
            val out = ByteArrayOutputStream()
            val buf = ByteArray(STREAM_BUFFER_SIZE)
            var total = 0
            while (true) {
                val read = input.read(buf)
                if (read <= 0) break
                total += read
                if (total > maxBytes) return null
                out.write(buf, 0, read)
            }
            return out.toByteArray()
        }
    }

    private fun containsNul(bytes: ByteArray): Boolean {
        for (b in bytes) {
            if (b.toInt() == 0) return true
        }
        return false
    }

    private fun describeFirstLineDiff(
        textA: String,
        textB: String,
        baselineLabel: String,
        comparedLabel: String
    ): String? {
        val linesA = textA.split('\n')
        val linesB = textB.split('\n')
        val maxLen = maxOf(linesA.size, linesB.size)
        for (i in 0 until maxLen) {
            val a = linesA.getOrNull(i)
            val b = linesB.getOrNull(i)
            if (a != b) {
                val snippetA = a?.let { "'${formatSnippet(it)}'" } ?: "<EOF>"
                val snippetB = b?.let { "'${formatSnippet(it)}'" } ?: "<EOF>"
                return "first difference at line ${i + 1}: $baselineLabel=$snippetA vs $comparedLabel=$snippetB"
            }
        }
        return null
    }

    private fun formatSnippet(line: String): String {
        val escaped = line.replace("\r", "\\r").replace("\t", "\\t")
        return if (escaped.length > 160) escaped.take(160) + "..." else escaped
    }

    private fun collectRelativeRegularFiles(dir: File, includeTestReports: Boolean): Map<String, File> {
        if (!dir.isDirectory) return emptyMap()
        val rootPath = dir.canonicalFile.toPath().normalize()
        val out = LinkedHashMap<String, File>()
        Files.walk(rootPath).use { stream ->
            stream.filter { Files.isRegularFile(it) }.forEach { path ->
                val rel = rootPath.relativize(path).toString().replace(File.separatorChar, '/')
                if (!isExcludedArtifactPath(rel, includeTestReports)) {
                    out[rel] = path.toFile()
                }
            }
        }
        return out
    }

    internal fun normalizeRelPath(path: String): String {
        return path.replace('\\', '/').trimStart('/').removePrefix("./")
    }

    private fun hasSegmentPrefix(normPath: String, segmentPath: String): Boolean {
        return normPath == segmentPath ||
            normPath.startsWith("$segmentPath/") ||
            normPath.contains("/$segmentPath/") ||
            normPath.endsWith("/$segmentPath")
    }

    private fun toLowerHex(bytes: ByteArray): String {
        val hexChars = CharArray(bytes.size * 2)
        val digits = "0123456789abcdef"
        for (i in bytes.indices) {
            val v = bytes[i].toInt() and 0xFF
            hexChars[i * 2] = digits[v ushr 4]
            hexChars[i * 2 + 1] = digits[v and 0x0F]
        }
        return String(hexChars)
    }

    internal fun matchesAnyPattern(relPath: String, patterns: List<String>): Boolean {
        val norm = normalizeRelPath(relPath)
        val fileName = norm.substringAfterLast('/')
        for (raw in patterns) {
            val pat = normalizeRelPath(raw)
            if (pat.isEmpty()) continue
            if (norm == pat || fileName == pat || norm.endsWith("/$pat")) return true
            if (pat.contains('*')) {
                val regexStr = buildString {
                    append('^')
                    var idx = 0
                    while (idx < pat.length) {
                        if (pat.startsWith("**/", idx)) {
                            append("(?:.*/)?")
                            idx += 3
                        } else if (pat.startsWith("**", idx)) {
                            append(".*")
                            idx += 2
                        } else {
                            when (val c = pat[idx]) {
                                '*' -> append("[^/]*")
                                '?' -> append("[^/]")
                                '.', '+', '(', ')', '[', ']', '{', '}', '^', '$', '|', '\\' -> {
                                    append('\\').append(c)
                                }
                                else -> append(c)
                            }
                            idx++
                        }
                    }
                    append('$')
                }
                if (Regex(regexStr).matches(norm)) return true
            }
        }
        return false
    }

    internal fun canonicalNormalizedPath(file: File): Path = file.canonicalFile.toPath().normalize()
}
