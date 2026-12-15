package dev.rewind.gradle

import dev.rewind.gradle.tracer.RewindTaskIoFileSystemProvider
import org.gradle.api.tasks.JavaExec
import org.gradle.api.tasks.TaskAction
import org.gradle.api.tasks.compile.JavaCompile
import org.gradle.process.CommandLineArgumentProvider
import org.gradle.testfixtures.ProjectBuilder
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.assertTimeoutPreemptively
import org.junit.jupiter.api.io.TempDir
import java.io.BufferedReader
import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.OutputStreamWriter
import java.io.PrintStream
import java.io.PrintWriter
import java.io.StringReader
import java.io.StringWriter
import java.nio.charset.StandardCharsets
import java.nio.file.AccessMode
import java.nio.file.DirectoryStream
import java.nio.file.FileSystems
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.Paths
import java.nio.file.StandardOpenOption
import java.nio.file.attribute.BasicFileAttributes
import java.time.Duration
import java.util.Locale
import javax.tools.DiagnosticCollector
import javax.tools.JavaFileObject
import javax.tools.ToolProvider

class RewindTaskIoAndWorkerRedactionTest {

    private fun <T> withTaskIoTracing(tempDir: File, block: (RewindTaskIoFileSystemProvider) -> T): T {
        val prevManifest = System.getProperty("rewind.taskIoManifest")
        val manifestPath = tempDir.toPath().resolve("task-io-manifest.json").toAbsolutePath().normalize().toString()
        System.setProperty("rewind.taskIoManifest", manifestPath)
        RewindTaskIoFileSystemProvider.clearRecordedStateForTesting()
        try {
            val provider = RewindTaskIoFileSystemProvider(FileSystems.getDefault().provider())
            return block(provider)
        } finally {
            RewindTaskIoFileSystemProvider.clearRecordedStateForTesting()
            if (prevManifest == null) {
                System.clearProperty("rewind.taskIoManifest")
            } else {
                System.setProperty("rewind.taskIoManifest", prevManifest)
            }
        }
    }

    private fun normalizedPath(path: Path): String = path.toAbsolutePath().normalize().toString()

    // -------------------------------------------------------------------------
    // 1. RewindTaskIoFileSystemProvider read hooks (G-05)
    // -------------------------------------------------------------------------

    @Test
    fun `newDirectoryStream records directory path`(@TempDir tempDir: File) {
        withTaskIoTracing(tempDir) { provider ->
            val dir = Files.createDirectory(tempDir.toPath().resolve("sub-dir"))
            Files.write(dir.resolve("child.txt"), "data".toByteArray(StandardCharsets.UTF_8))

            val tracingDir = provider.getPath(dir.toUri())
            provider.newDirectoryStream(tracingDir, DirectoryStream.Filter<Path> { true }).use { stream ->
                stream.toList()
            }

            val reads = RewindTaskIoFileSystemProvider.snapshotRecordedReadsForTesting()
            assertTrue(reads.contains(normalizedPath(dir)), "Expected directory in recordedReads: $reads")
        }
    }

    @Test
    fun `checkAccess records existence and read modes but ignores write-only access`(@TempDir tempDir: File) {
        withTaskIoTracing(tempDir) { provider ->
            val existsFile = tempDir.toPath().resolve("exists.txt")
            val readFile = tempDir.toPath().resolve("read.txt")
            val readWriteFile = tempDir.toPath().resolve("rw.txt")
            val writeOnlyFile = tempDir.toPath().resolve("write-only.txt")
            for (f in listOf(existsFile, readFile, readWriteFile, writeOnlyFile)) {
                Files.write(f, "ok".toByteArray(StandardCharsets.UTF_8))
            }

            provider.checkAccess(provider.getPath(existsFile.toUri()))
            provider.checkAccess(provider.getPath(readFile.toUri()), AccessMode.READ)
            provider.checkAccess(provider.getPath(readWriteFile.toUri()), AccessMode.READ, AccessMode.WRITE)
            provider.checkAccess(provider.getPath(writeOnlyFile.toUri()), AccessMode.WRITE)

            val reads = RewindTaskIoFileSystemProvider.snapshotRecordedReadsForTesting()
            assertTrue(reads.contains(normalizedPath(existsFile)), "Expected checkAccess() to record $existsFile: $reads")
            assertTrue(reads.contains(normalizedPath(readFile)), "Expected READ checkAccess to record $readFile: $reads")
            assertTrue(
                reads.contains(normalizedPath(readWriteFile)),
                "Expected READ+WRITE checkAccess to record $readWriteFile: $reads"
            )
            assertFalse(
                reads.contains(normalizedPath(writeOnlyFile)),
                "Write-only checkAccess must not record $writeOnlyFile: $reads"
            )
        }
    }

    @Test
    fun `readAttributes overloads record file path`(@TempDir tempDir: File) {
        withTaskIoTracing(tempDir) { provider ->
            val file1 = tempDir.toPath().resolve("attrs-class.txt")
            val file2 = tempDir.toPath().resolve("attrs-string.txt")
            Files.write(file1, "a".toByteArray(StandardCharsets.UTF_8))
            Files.write(file2, "b".toByteArray(StandardCharsets.UTF_8))

            provider.readAttributes(provider.getPath(file1.toUri()), BasicFileAttributes::class.java)
            provider.readAttributes(provider.getPath(file2.toUri()), "basic:size,isRegularFile")

            val reads = RewindTaskIoFileSystemProvider.snapshotRecordedReadsForTesting()
            assertTrue(reads.contains(normalizedPath(file1)), "Expected typed readAttributes to record $file1: $reads")
            assertTrue(reads.contains(normalizedPath(file2)), "Expected string readAttributes to record $file2: $reads")
        }
    }

    @Test
    fun `readSymbolicLink records link and copy records source without destination`(@TempDir tempDir: File) {
        withTaskIoTracing(tempDir) { provider ->
            val target = tempDir.toPath().resolve("target.txt")
            Files.write(target, "target-content".toByteArray(StandardCharsets.UTF_8))
            val link = tempDir.toPath().resolve("link.txt")
            Files.createSymbolicLink(link, target)

            val resolvedTarget = provider.readSymbolicLink(provider.getPath(link.toUri()))
            assertEquals(target.toString(), resolvedTarget.toString())

            val src = tempDir.toPath().resolve("copy-src.txt")
            val dst = tempDir.toPath().resolve("copy-dst.txt")
            Files.write(src, "copy-body".toByteArray(StandardCharsets.UTF_8))
            provider.copy(provider.getPath(src.toUri()), provider.getPath(dst.toUri()))

            val reads = RewindTaskIoFileSystemProvider.snapshotRecordedReadsForTesting()
            assertTrue(reads.contains(normalizedPath(link)), "Expected readSymbolicLink to record $link: $reads")
            assertTrue(reads.contains(normalizedPath(src)), "Expected copy to record source $src: $reads")
            assertFalse(reads.contains(normalizedPath(dst)), "copy must not record destination $dst: $reads")
        }
    }

    @Test
    fun `isHidden records path and toRealPath records both link and canonical target`(@TempDir tempDir: File) {
        withTaskIoTracing(tempDir) { provider ->
            val hiddenProbe = tempDir.toPath().resolve(".hidden-probe")
            Files.write(hiddenProbe, "h".toByteArray(StandardCharsets.UTF_8))
            provider.isHidden(provider.getPath(hiddenProbe.toUri()))

            val target = tempDir.toPath().resolve("real-target.txt")
            Files.write(target, "real".toByteArray(StandardCharsets.UTF_8))
            val link = tempDir.toPath().resolve("real-link.txt")
            Files.createSymbolicLink(link, target)

            val tracingLink = provider.getPath(link.toUri())
            val resolved = tracingLink.toRealPath()

            val reads = RewindTaskIoFileSystemProvider.snapshotRecordedReadsForTesting()
            assertTrue(reads.contains(normalizedPath(hiddenProbe)), "Expected isHidden to record $hiddenProbe: $reads")
            assertTrue(reads.contains(normalizedPath(link)), "Expected toRealPath to record link $link: $reads")
            assertTrue(
                reads.contains(normalizedPath(target.toRealPath())),
                "Expected toRealPath to record canonical target ${target.toRealPath()}: $reads"
            )
            assertTrue(
                reads.contains(normalizedPath(resolved)),
                "Expected toRealPath to record returned path $resolved: $reads"
            )
        }
    }

    // -------------------------------------------------------------------------
    // 2. RewindGradleTaskWorker redaction and allJvmArgs capture (G-WRK-01)
    // -------------------------------------------------------------------------

    @Test
    fun `redaction helpers classify sensitive keys and scrub URL userinfo across all patterns`() {
        val sensitiveKeys = listOf(
            "API_TOKEN",
            "github.token",
            "aws.secret",
            "MY_SECRET_VALUE",
            "db.password",
            "passwd",
            "service.pwd",
            "signing.key",
            "oauth.credential",
            "http.auth",
            "Authorization"
        )
        for (key in sensitiveKeys) {
            assertTrue(RewindGradleTaskWorker.isSensitivePropertyKey(key), "Expected sensitive key: $key")
            assertEquals(
                RewindGradleTaskWorker.REDACTED_PLACEHOLDER,
                RewindGradleTaskWorker.redactSystemPropertyValue(key, "raw-secret-123"),
                "Expected [REDACTED] for $key"
            )
            assertEquals(
                "-D$key=[REDACTED]",
                RewindGradleTaskWorker.redactSensitiveJvmArg("-D$key=raw-secret-123"),
                "Expected redacted -D arg for $key"
            )
        }

        val benignKeys = listOf("app.mode", "java.version", "proxy.url", "user.name", "", "   ")
        for (key in benignKeys) {
            assertFalse(RewindGradleTaskWorker.isSensitivePropertyKey(key), "Expected non-sensitive key: '$key'")
        }

        assertEquals("prod", RewindGradleTaskWorker.redactSystemPropertyValue("app.mode", "prod"))
        assertEquals(
            "https://[REDACTED]@repo.example.com/m2",
            RewindGradleTaskWorker.scrubUrlUserinfo("https://alice:hunter2@repo.example.com/m2")
        )
        assertEquals(
            "-Drepo.url=https://[REDACTED]@repo.example.com/m2",
            RewindGradleTaskWorker.redactSensitiveJvmArg("-Drepo.url=https://alice:hunter2@repo.example.com/m2")
        )
        assertEquals(
            "-Dapp.mode=prod",
            RewindGradleTaskWorker.redactSensitiveJvmArg("-Dapp.mode=prod")
        )
        assertEquals(
            "-Xmx128m",
            RewindGradleTaskWorker.redactSensitiveJvmArg("-Xmx128m")
        )
        assertEquals(
            "https://repo.example.com/m2",
            RewindGradleTaskWorker.scrubUrlUserinfo("https://repo.example.com/m2")
        )
    }

    @Test
    fun `captureTaskBundle captures allJvmArgs including jvmArgumentProviders and redacts secrets`(@TempDir tempDir: File) {
        val project = ProjectBuilder.builder().withProjectDir(tempDir).build()
        val task = project.tasks.register("runApp", JavaExec::class.java).get()
        task.mainClass.set("demo.App")
        task.jvmArgs(
            "-Xmx128m",
            "-Dapi.token=tok-plain-123",
            "-Drepo.url=https://alice:hunter2@repo.example.com/m2"
        )
        task.jvmArgumentProviders.add(
            CommandLineArgumentProvider {
                listOf("-Dprovider.secret=prov-sec-456", "-Dprovider.flag=visible")
            }
        )
        task.systemProperties(
            mapOf(
                "API_TOKEN" to "sys-tok-val",
                "db.password" to "sys-pw-val",
                "aws.secret" to "sys-sec-val",
                "signing.key" to "sys-key-val",
                "oauth.credential" to "sys-cred-val",
                "http.auth" to "sys-auth-val",
                "app.mode" to "prod",
                "proxy.url" to "http://bob:pw789@proxy.internal:8080"
            )
        )
        task.environment("GITHUB_TOKEN", "ghp_raw")
        task.environment("APP_ENV", "ci")
        task.environment("ARTIFACT_URL", "https://ci:pass999@art.example.com/pkg")

        val bundleDir = File(tempDir, "bundles")
        val bundleFile = RewindGradleTaskWorker.captureTaskBundle(task, bundleDir)
        assertNotNull(bundleFile)

        val rawJson = bundleFile!!.readText(StandardCharsets.UTF_8)
        val parsed = RewindJson.asObject(RewindJson.parse(rawJson))

        val jvmArgs = RewindJson.asStringList(parsed["jvmArgs"])
        assertTrue(jvmArgs.contains("-Dprovider.flag=visible"), "Missing provider arg in $jvmArgs")
        assertTrue(jvmArgs.contains("-Xmx128m"), "Missing -Xmx128m in $jvmArgs")
        assertTrue(jvmArgs.contains("-Dapi.token=[REDACTED]"), "Expected redacted -Dapi.token in $jvmArgs")
        assertTrue(jvmArgs.contains("-Dprovider.secret=[REDACTED]"), "Expected redacted -Dprovider.secret in $jvmArgs")
        assertTrue(
            jvmArgs.contains("-Drepo.url=https://[REDACTED]@repo.example.com/m2"),
            "Expected scrubbed repo.url in $jvmArgs"
        )

        val sysProps = RewindJson.asStringMap(parsed["systemProperties"])
        for (sensitiveKey in listOf("API_TOKEN", "db.password", "aws.secret", "signing.key", "oauth.credential", "http.auth")) {
            assertEquals("[REDACTED]", sysProps[sensitiveKey], "Expected [REDACTED] for $sensitiveKey in $sysProps")
        }
        assertEquals("prod", sysProps["app.mode"])
        assertEquals("http://[REDACTED]@proxy.internal:8080", sysProps["proxy.url"])

        val env = RewindJson.asStringMap(parsed["environment"])
        assertFalse(env.containsKey("GITHUB_TOKEN"), "Sensitive env GITHUB_TOKEN must be omitted: $env")
        assertEquals("ci", env["APP_ENV"])
        assertEquals("https://[REDACTED]@art.example.com/pkg", env["ARTIFACT_URL"])

        val leakedSecrets = listOf(
            "tok-plain-123",
            "hunter2",
            "prov-sec-456",
            "pw789",
            "ghp_raw",
            "pass999",
            "sys-tok-val",
            "sys-pw-val",
            "sys-sec-val",
            "sys-key-val",
            "sys-cred-val",
            "sys-auth-val"
        )
        for (secret in leakedSecrets) {
            assertFalse(rawJson.contains(secret), "Raw bundle JSON leaked secret '$secret':\n$rawJson")
        }
    }

    @Test
    fun `writeJavaExecBundle and writeCustomActionBundle redact sensitive fields`(@TempDir tempDir: File) {
        val execBundleFile = File(tempDir, "java-exec.json")
        RewindGradleTaskWorker.writeJavaExecBundle(
            bundleFile = execBundleFile,
            taskPath = ":runDemo",
            projectDir = tempDir,
            workingDir = tempDir,
            mainClass = "demo.App",
            args = listOf("--flag"),
            classpath = listOf("/tmp/app.jar"),
            environment = mapOf(
                "NPM_TOKEN" to "npm-raw-secret",
                "APP_ENV" to "staging",
                "MIRROR_URL" to "https://user:envpass@mirror.example.com/repo"
            ),
            systemProperties = mapOf(
                "db.password" to "db-raw-pass",
                "service.key" to "key-raw-val",
                "app.mode" to "fast",
                "endpoint.url" to "http://svc:urlpass@svc.internal:9000"
            ),
            jvmArgs = listOf(
                "-Xmx64m",
                "-Dauth.secret=jvm-raw-secret",
                "-Dproxy=https://puser:ppass@proxy.example.com:3128"
            )
        )

        val execRaw = execBundleFile.readText(StandardCharsets.UTF_8)
        val execJson = RewindJson.asObject(RewindJson.parse(execRaw))
        val execJvmArgs = RewindJson.asStringList(execJson["jvmArgs"])
        assertTrue(execJvmArgs.contains("-Xmx64m"))
        assertTrue(execJvmArgs.contains("-Dauth.secret=[REDACTED]"), "$execJvmArgs")
        assertTrue(execJvmArgs.contains("-Dproxy=https://[REDACTED]@proxy.example.com:3128"), "$execJvmArgs")

        val execSysProps = RewindJson.asStringMap(execJson["systemProperties"])
        assertEquals("[REDACTED]", execSysProps["db.password"])
        assertEquals("[REDACTED]", execSysProps["service.key"])
        assertEquals("fast", execSysProps["app.mode"])
        assertEquals("http://[REDACTED]@svc.internal:9000", execSysProps["endpoint.url"])

        val execEnv = RewindJson.asStringMap(execJson["environment"])
        assertFalse(execEnv.containsKey("NPM_TOKEN"))
        assertEquals("staging", execEnv["APP_ENV"])
        assertEquals("https://[REDACTED]@mirror.example.com/repo", execEnv["MIRROR_URL"])

        for (secret in listOf("npm-raw-secret", "envpass", "db-raw-pass", "key-raw-val", "urlpass", "jvm-raw-secret", "ppass")) {
            assertFalse(execRaw.contains(secret), "writeJavaExecBundle leaked '$secret'")
        }

        val customBundleFile = File(tempDir, "custom-action.json")
        RewindGradleTaskWorker.writeCustomActionBundle(
            bundleFile = customBundleFile,
            taskPath = ":customTask",
            projectDir = tempDir,
            actionClass = "demo.CustomAction",
            actionMethod = "run",
            actionClasspath = listOf("/tmp/custom.jar"),
            inputProperties = mapOf(
                "signing.credential" to "custom-cred-raw",
                "api.token" to "custom-tok-raw",
                "feed.url" to "https://bot:botpass@feed.example.com/items",
                "flavor" to "release"
            )
        )

        val customRaw = customBundleFile.readText(StandardCharsets.UTF_8)
        val customJson = RewindJson.asObject(RewindJson.parse(customRaw))
        val inputProps = RewindJson.asStringMap(customJson["inputProperties"])
        assertEquals("[REDACTED]", inputProps["signing.credential"])
        assertEquals("[REDACTED]", inputProps["api.token"])
        assertEquals("https://[REDACTED]@feed.example.com/items", inputProps["feed.url"])
        assertEquals("release", inputProps["flavor"])

        for (secret in listOf("custom-cred-raw", "custom-tok-raw", "botpass")) {
            assertFalse(customRaw.contains(secret), "writeCustomActionBundle leaked '$secret'")
        }
    }

    // -------------------------------------------------------------------------
    // 3. RewindStateMatrixTask orthogonal cell & axis verification (G-MAT-01)
    // -------------------------------------------------------------------------

    private fun buildSyntheticResults(
        overrides: Map<String, Pair<Boolean, String>> = emptyMap()
    ): List<RewindStateMatrixTask.MatrixCellResult> {
        return RewindStateMatrixTask.defaultCellSpecs().map { spec ->
            val (passed, sig) = overrides[spec.cellId] ?: (true to "sha-baseline")
            RewindStateMatrixTask.MatrixCellResult(
                spec = spec,
                passed = passed,
                exitCode = if (passed) 0 else 1,
                durationMs = 10L,
                outputsSignatureSha256 = sig,
                outputFilesMap = mapOf("build/libs/app.jar" to sig),
                ccOutcome = if (spec.configurationCache) "stored" else "disabled",
                cacheHitTasks = emptyList(),
                errorSummary = null
            )
        }
    }

    @Test
    fun `defaultCellSpecs defines 7 cells and orthogonal clean axis flips`() {
        val specs = RewindStateMatrixTask.defaultCellSpecs()
        assertEquals(7, specs.size)

        val specById = specs.associateBy { it.cellId }
        val daemonBaseline = specById["clean_nocache_daemon_nocc"]
        assertNotNull(daemonBaseline, "Expected clean_nocache_daemon_nocc in $specs")
        assertTrue(daemonBaseline!!.clean)
        assertFalse(daemonBaseline.buildCache)
        assertTrue(daemonBaseline.daemon)
        assertFalse(daemonBaseline.configurationCache)
        assertFalse(daemonBaseline.clearConfigurationCache)

        val cleanFlips = RewindStateMatrixTask.computeAxisFlips(buildSyntheticResults())
        assertEquals(4, cleanFlips.size)
        for (flip in cleanFlips) {
            assertFalse(flip.passFailFlipped, "Unexpected passFailFlipped on ${flip.axis}")
            assertFalse(flip.outputHashFlipped, "Unexpected outputHashFlipped on ${flip.axis}")
            val baseSpec = specById.getValue(flip.baselineCell)
            val compSpec = specById.getValue(flip.comparedCell)
            val diffs = listOf(
                baseSpec.clean != compSpec.clean,
                baseSpec.buildCache != compSpec.buildCache,
                baseSpec.daemon != compSpec.daemon,
                baseSpec.configurationCache != compSpec.configurationCache
            ).count { it }
            assertEquals(
                1,
                diffs,
                "Axis ${flip.axis} must compare cells differing in exactly 1 boolean axis: $baseSpec vs $compSpec"
            )
            when (flip.axis) {
                "clean_vs_incremental" -> assertTrue(baseSpec.clean != compSpec.clean)
                "build_cache" -> assertTrue(baseSpec.buildCache != compSpec.buildCache)
                "daemon" -> assertTrue(baseSpec.daemon != compSpec.daemon)
                "configuration_cache" -> assertTrue(baseSpec.configurationCache != compSpec.configurationCache)
            }
        }
    }

    @Test
    fun `computeAxisFlips isolates single-axis drift cleanly`() {
        // 1. Daemon-only drift (all daemon=true cells produce sha-daemon; daemon=false cells produce sha-baseline)
        val daemonOverrides = RewindStateMatrixTask.defaultCellSpecs()
            .filter { it.daemon }
            .associate { it.cellId to (true to "sha-daemon") }
        val daemonFlips = RewindStateMatrixTask.computeAxisFlips(buildSyntheticResults(daemonOverrides))
            .associateBy { it.axis }
        assertTrue(daemonFlips.getValue("daemon").outputHashFlipped)
        assertFalse(daemonFlips.getValue("clean_vs_incremental").outputHashFlipped)
        assertFalse(daemonFlips.getValue("build_cache").outputHashFlipped)
        assertFalse(daemonFlips.getValue("configuration_cache").outputHashFlipped)

        // 2. Build-cache-store-only drift
        val cacheStoreFlips = RewindStateMatrixTask.computeAxisFlips(
            buildSyntheticResults(mapOf("clean_cache_store_daemon_nocc" to (true to "sha-cache-store")))
        ).associateBy { it.axis }
        assertTrue(cacheStoreFlips.getValue("build_cache").outputHashFlipped)
        assertFalse(cacheStoreFlips.getValue("daemon").outputHashFlipped)
        assertFalse(cacheStoreFlips.getValue("configuration_cache").outputHashFlipped)
        assertFalse(cacheStoreFlips.getValue("clean_vs_incremental").outputHashFlipped)

        // 3. Build-cache-hit-only drift (compares clean_cache_store_daemon_nocc -> clean_cache_hit_daemon_nocc)
        val cacheHitFlips = RewindStateMatrixTask.computeAxisFlips(
            buildSyntheticResults(mapOf("clean_cache_hit_daemon_nocc" to (true to "sha-cache-hit")))
        ).associateBy { it.axis }
        val cacheHitAxis = cacheHitFlips.getValue("build_cache")
        assertTrue(cacheHitAxis.outputHashFlipped)
        assertEquals("clean_cache_store_daemon_nocc", cacheHitAxis.baselineCell)
        assertEquals("clean_cache_hit_daemon_nocc", cacheHitAxis.comparedCell)
        assertFalse(cacheHitFlips.getValue("daemon").outputHashFlipped)
        assertFalse(cacheHitFlips.getValue("configuration_cache").outputHashFlipped)
        assertFalse(cacheHitFlips.getValue("clean_vs_incremental").outputHashFlipped)

        // 4. Config-cache-store-only drift
        val ccStoreFlips = RewindStateMatrixTask.computeAxisFlips(
            buildSyntheticResults(mapOf("clean_nocache_daemon_cc_store" to (true to "sha-cc-store")))
        ).associateBy { it.axis }
        assertTrue(ccStoreFlips.getValue("configuration_cache").outputHashFlipped)
        assertFalse(ccStoreFlips.getValue("build_cache").outputHashFlipped)
        assertFalse(ccStoreFlips.getValue("daemon").outputHashFlipped)
        assertFalse(ccStoreFlips.getValue("clean_vs_incremental").outputHashFlipped)
    }

    // -------------------------------------------------------------------------
    // 4. U-GBN-01 & U-GBN-03 regression tests
    // -------------------------------------------------------------------------

    @Test
    fun `U-GBN-01 replayBundle validates bundleKind before resetOutputDirs and guards output symlinks`(@TempDir tempDir: File) {
        val projectDir = File(tempDir, "proj").apply { mkdirs() }
        val declaredOut = File(projectDir, "build/declared-out").apply { mkdirs() }
        val outKeep = File(declaredOut, "keep.txt").apply { writeText("must-survive") }

        val badBundle = File(tempDir, "bad-bundle.json")
        badBundle.writeText(
            RewindJson.write(
                mapOf(
                    "bundleKind" to "evil_unknown_kind",
                    "projectDir" to projectDir.absolutePath,
                    "outputDirs" to listOf(declaredOut.absolutePath)
                )
            ),
            StandardCharsets.UTF_8
        )
        val badResult = RewindGradleTaskWorker.replayBundle(badBundle)
        assertFalse(badResult.ok)
        assertEquals("IllegalArgumentException", badResult.failureClass)
        assertTrue(outKeep.isFile, "Unsupported bundleKind must fail before resetting outputDirs")

        val outsideTarget = File(tempDir, "outside-target").apply { mkdirs() }
        val outsideKeep = File(outsideTarget, "victim.txt").apply { writeText("do-not-delete") }

        // 1. Output dir itself is a symlink inside projectDir pointing outside: only unlink symlink.
        val buildDir = File(projectDir, "build").apply { mkdirs() }
        val symOut = buildDir.toPath().resolve("sym-out")
        Files.createSymbolicLink(symOut, outsideTarget.toPath())

        // 2. Output dir traverses through a symlink parent inside projectDir.
        val outsideParent = File(tempDir, "outside-parent").apply { mkdirs() }
        val nestedKeep = File(outsideParent, "nested/precious.txt").apply {
            parentFile.mkdirs()
            writeText("parent-symlink-victim")
        }
        val parentSym = buildDir.toPath().resolve("parent-sym")
        Files.createSymbolicLink(parentSym, outsideParent.toPath())

        // 3. Output dir is a symlink outside projectDir pointing outside.
        val externalSym = tempDir.toPath().resolve("ext-sym")
        Files.createSymbolicLink(externalSym, outsideTarget.toPath())

        RewindGradleTaskWorker.resetOutputDirs(
            listOf(
                symOut.toAbsolutePath().toString(),
                parentSym.resolve("nested").toAbsolutePath().toString(),
                parentSym.resolve("../outside-target").toAbsolutePath().toString(),
                externalSym.toAbsolutePath().toString()
            ),
            projectDir.absolutePath
        )

        assertTrue(outsideKeep.isFile, "Target of output symlink must never be deleted: $outsideKeep")
        assertTrue(nestedKeep.isFile, "Target reached through parent symlink must never be deleted: $nestedKeep")
        assertFalse(Files.isSymbolicLink(symOut), "In-project symlink output should be replaced, not followed")
        assertTrue(Files.isDirectory(symOut), "In-project output path should be recreated as an empty real dir")
        assertTrue(Files.isSymbolicLink(externalSym), "Out-of-project symlink output should be refused untouched")
    }

    @Test
    fun `U-GBN-03 tracer does not lexically collapse parent traversal across symlinks`(@TempDir tempDir: File) {
        withTaskIoTracing(tempDir) { provider ->
            val rootPath = tempDir.toPath()
            val declaredData = rootPath.resolve("data")
            val hiddenDir = Files.createDirectories(rootPath.resolve("hidden"))
            val hiddenSub = Files.createDirectories(hiddenDir.resolve("sub"))
            val hiddenData = hiddenDir.resolve("data")
            Files.write(declaredData, "declared".toByteArray(StandardCharsets.UTF_8))
            Files.write(hiddenData, "secret".toByteArray(StandardCharsets.UTF_8))

            val symLink = rootPath.resolve("link")
            Files.createSymbolicLink(symLink, hiddenSub)

            val traversedPath = symLink.resolve("..").resolve("data")
            provider.newInputStream(provider.getPath(traversedPath.toUri())).use { it.readBytes() }
            provider.newByteChannel(
                provider.getPath(traversedPath.toUri()),
                setOf(StandardOpenOption.READ)
            ).use { }
            provider.getPath(traversedPath.toUri()).toRealPath()

            // Also probe a nonexistent file through link/../missing.txt so target resolution fails.
            val missingTraversed = symLink.resolve("..").resolve("missing.txt")
            runCatching { provider.checkAccess(provider.getPath(missingTraversed.toUri())) }

            val reads = RewindTaskIoFileSystemProvider.snapshotRecordedReadsForTesting()
            assertTrue(
                reads.contains(hiddenData.toRealPath().toString()),
                "Expected real target hidden/data in recordedReads: $reads"
            )
            assertFalse(
                reads.contains(normalizedPath(declaredData)),
                "Symlink traversal must NOT collapse lexically to declared data: $reads"
            )
            assertFalse(
                reads.contains(declaredData.toRealPath().toString()),
                "Symlink traversal must NOT collapse canonically to declared data: $reads"
            )
            assertFalse(
                reads.contains(normalizedPath(rootPath.resolve("missing.txt"))),
                "Unresolved link/../missing.txt must NOT collapse lexically to missing.txt: $reads"
            )
        }
    }

    // -------------------------------------------------------------------------
    // 5. V-GBN-01 & V-GBN-06 regression tests
    // -------------------------------------------------------------------------

    @Test
    fun `V-GBN-01 resetOutputDirs preserves significant leading and trailing spaces in paths`(@TempDir tempDir: File) {
        val projectDir = File(tempDir, "proj ").apply { mkdirs() }
        val unrelatedProject = File(tempDir, "proj").apply { mkdirs() }
        val unrelatedProjectKeep = File(unrelatedProject, "build/keep.txt").apply {
            parentFile.mkdirs()
            writeText("unrelated-proj-must-survive")
        }

        val spaceOutDir = File(projectDir, "build/out ").apply { mkdirs() }
        val spaceOutStale = File(spaceOutDir, "stale.txt").apply { writeText("stale") }
        val trimmedOutDir = File(projectDir, "build/out").apply { mkdirs() }
        val trimmedOutKeep = File(trimmedOutDir, "keep.txt").apply { writeText("must-survive") }

        val leadingSpaceRel = " leading-out"
        val leadingOutDir = File(projectDir, leadingSpaceRel).apply { mkdirs() }
        val leadingStale = File(leadingOutDir, "stale-leading.txt").apply { writeText("stale") }
        val untrimmedSibling = File(projectDir, "leading-out").apply { mkdirs() }
        val untrimmedSiblingKeep = File(untrimmedSibling, "keep-sibling.txt").apply { writeText("must-survive") }

        // Refusing projectDir with trailing space must refuse projectDir itself, not unrelated trimmed projectDir
        RewindGradleTaskWorker.resetOutputDirs(
            listOf(
                projectDir.absolutePath,
                spaceOutDir.absolutePath,
                leadingSpaceRel,
                ""
            ),
            projectDir.absolutePath
        )

        assertFalse(spaceOutStale.exists(), "Target output dir with trailing space should be cleaned")
        assertTrue(spaceOutDir.isDirectory, "Target output dir with trailing space should still exist")
        assertTrue(trimmedOutKeep.isFile, "Unrelated dir without trailing space must NOT be deleted")
        assertFalse(leadingStale.exists(), "Relative output dir with leading space should be cleaned")
        assertTrue(untrimmedSiblingKeep.isFile, "Unrelated sibling dir without leading space must NOT be deleted")
        assertTrue(unrelatedProjectKeep.isFile, "Unrelated project without trailing space must NOT be touched")
    }

    @Test
    fun `V-GBN-06 in-process JavaExec stdout and stderr do not corrupt persistent worker NDJSON protocol`(
        @TempDir tempDir: File
    ) {
        val projectDir = File(tempDir, "proj").apply { mkdirs() }
        val srcFile = File(projectDir, "src/demo/NoisyMain.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package demo;

                public class NoisyMain {
                    static {
                        System.out.println("{\"corrupted_clinit\":true}");
                    }

                    public static void main(String[] args) {
                        System.out.println("NOT_JSON_LINE_1");
                        System.out.println("{\"spoofed_response\":true}");
                        System.err.println("STDERR_NOISE");
                        if (args.length > 0 && "fail".equals(args[0])) {
                            throw new IllegalStateException("noisy-boom");
                        }
                    }
                }
                """.trimIndent()
            )
        }
        val classesDir = File(projectDir, "classes").apply { mkdirs() }
        val compiler = ToolProvider.getSystemJavaCompiler()
        assertNotNull(compiler, "JDK compiler must be available")
        val diagnostics = DiagnosticCollector<JavaFileObject>()
        val compiled = compiler!!.getStandardFileManager(diagnostics, Locale.ROOT, StandardCharsets.UTF_8).use { fm ->
            val units = fm.getJavaFileObjectsFromFiles(listOf(srcFile))
            compiler.getTask(null, fm, diagnostics, listOf("-d", classesDir.absolutePath), null, units).call() == true
        }
        assertTrue(compiled) { diagnostics.diagnostics.joinToString("\n") }

        val passBundle = RewindGradleTaskWorker.writeJavaExecBundle(
            bundleFile = File(projectDir, "bundles/pass.json"),
            taskPath = ":runNoisyPass",
            projectDir = projectDir,
            workingDir = projectDir,
            mainClass = "demo.NoisyMain",
            args = listOf("pass"),
            classpath = listOf(classesDir.absolutePath)
        )
        val failBundle = RewindGradleTaskWorker.writeJavaExecBundle(
            bundleFile = File(projectDir, "bundles/fail.json"),
            taskPath = ":runNoisyFail",
            projectDir = projectDir,
            workingDir = projectDir,
            mainClass = "demo.NoisyMain",
            args = listOf("fail"),
            classpath = listOf(classesDir.absolutePath)
        )

        val ndjsonInput = listOf(
            """{"cmd":"ping"}""",
            """{"bundlePath":${RewindJson.quote(passBundle.absolutePath)}}""",
            """{"bundlePath":${RewindJson.quote(failBundle.absolutePath)}}""",
            """{"cmd":"shutdown"}"""
        ).joinToString("\n", postfix = "\n")

        val protocolBytes = ByteArrayOutputStream()
        val protocolPrintStream = PrintStream(protocolBytes, true, StandardCharsets.UTF_8.name())
        val savedOut = System.out
        val savedErr = System.err
        val errSink = PrintStream(ByteArrayOutputStream(), true, StandardCharsets.UTF_8.name())
        try {
            // Simulate main()'s exact setup where System.out IS the NDJSON protocol PrintStream.
            System.setOut(protocolPrintStream)
            System.setErr(errSink)
            val writer = PrintWriter(OutputStreamWriter(System.out, StandardCharsets.UTF_8), true)
            RewindGradleTaskWorker.serve(
                BufferedReader(StringReader(ndjsonInput)),
                writer
            )
            assertEquals(protocolPrintStream, System.out, "System.out must be restored after serve()")
            assertEquals(errSink, System.err, "System.err must be restored after serve()")
        } finally {
            System.setOut(savedOut)
            System.setErr(savedErr)
            protocolPrintStream.close()
            errSink.close()
        }

        val protocolText = protocolBytes.toString(StandardCharsets.UTF_8)
        assertFalse(protocolText.contains("NOT_JSON_LINE_1"), "Application stdout leaked into NDJSON:\n$protocolText")
        assertFalse(protocolText.contains("spoofed_response"), "Application JSON leaked into NDJSON:\n$protocolText")
        assertFalse(protocolText.contains("corrupted_clinit"), "Static initializer stdout leaked into NDJSON:\n$protocolText")
        assertFalse(protocolText.contains("STDERR_NOISE"), "Application stderr leaked into NDJSON:\n$protocolText")

        val lines = protocolText.lines().filter { it.isNotBlank() }
        assertEquals(4, lines.size, "Expected exactly 4 clean NDJSON responses, got:\n$protocolText")
        val parsed = lines.map { RewindJson.asObject(RewindJson.parse(it)) }
        assertEquals("pong", RewindJson.asString(parsed[0]["status"]))
        assertEquals("pass", RewindJson.asString(parsed[1]["status"]))
        assertEquals(true, RewindJson.asBoolean(parsed[1]["ok"]))
        assertEquals("fail", RewindJson.asString(parsed[2]["status"]))
        assertEquals(false, RewindJson.asBoolean(parsed[2]["ok"]))
        assertEquals("noisy-boom", RewindJson.asString(parsed[2]["failureMessage"]))
        assertEquals("shutdown", RewindJson.asString(parsed[3]["status"]))
    }

    // -------------------------------------------------------------------------
    // 6. Wave X Carbon regression tests (X-GBN-01 through X-GBN-05)
    // -------------------------------------------------------------------------

    private fun compileJavaSources(
        classesDir: File,
        sources: List<File>,
        extraClasspath: List<String> = emptyList()
    ) {
        classesDir.mkdirs()
        val compiler = ToolProvider.getSystemJavaCompiler()
        assertNotNull(compiler, "JDK compiler must be available")
        val diagnostics = DiagnosticCollector<JavaFileObject>()
        val opts = buildList {
            add("-d")
            add(classesDir.absolutePath)
            if (extraClasspath.isNotEmpty()) {
                add("-cp")
                add(extraClasspath.joinToString(File.pathSeparator))
            }
        }
        val ok = compiler!!.getStandardFileManager(diagnostics, Locale.ROOT, StandardCharsets.UTF_8).use { fm ->
            val units = fm.getJavaFileObjectsFromFiles(sources)
            compiler.getTask(null, fm, diagnostics, opts, null, units).call() == true
        }
        assertTrue(ok) { diagnostics.diagnostics.joinToString("\n") { it.getMessage(Locale.ROOT) } }
    }

    private fun workerJvmClasspath(): String {
        val cp = LinkedHashSet<String>()
        fun addJarAndManifestClassPath(file: File) {
            val absFile = file.absoluteFile
            cp.add(absFile.absolutePath)
            if (absFile.isFile && absFile.name.endsWith(".jar")) {
                runCatching {
                    java.util.jar.JarFile(absFile).use { jar ->
                        val manifestCp = jar.manifest?.mainAttributes?.getValue("Class-Path")
                        if (!manifestCp.isNullOrBlank()) {
                            val baseUri = absFile.toURI()
                            for (rel in manifestCp.split(' ').filter { it.isNotBlank() }) {
                                runCatching {
                                    cp.add(File(baseUri.resolve(rel)).absolutePath)
                                }
                            }
                        }
                    }
                }
            }
        }
        System.getProperty("java.class.path")
            ?.split(File.pathSeparatorChar)
            ?.filter { it.isNotBlank() }
            ?.forEach { addJarAndManifestClassPath(File(it)) }
        var loader: ClassLoader? = RewindGradleTaskWorker::class.java.classLoader
        while (loader != null) {
            if (loader is java.net.URLClassLoader) {
                for (url in loader.urLs) {
                    runCatching { addJarAndManifestClassPath(File(url.toURI())) }
                }
            }
            loader = loader.parent
        }
        for (cls in listOf(
            RewindGradleTaskWorker::class.java,
            RewindJson::class.java,
            Unit::class.java,
            org.gradle.api.Action::class.java
        )) {
            runCatching {
                addJarAndManifestClassPath(File(cls.protectionDomain.codeSource.location.toURI()))
            }
        }
        return cp.joinToString(File.pathSeparator)
    }

    private fun currentJavaExecutable(): String {
        val javaHome = System.getProperty("java.home")
        val isWin = System.getProperty("os.name").orEmpty().lowercase(Locale.ROOT).contains("win")
        val bin = if (isWin) "java.exe" else "java"
        return File(File(javaHome, "bin"), bin).absolutePath
    }

    @Test
    fun `X-GBN-01 validates required bundle fields before resetOutputDirs and guards missing projectDir and CWD`(
        @TempDir tempDir: File
    ) {
        val projectDir = File(tempDir, "proj").apply { mkdirs() }
        val declaredOut = File(projectDir, "build/out").apply { mkdirs() }
        val keepOut = File(declaredOut, "keep.txt").apply { writeText("must-survive") }

        // 1. Bundle-specific required fields fail BEFORE resetOutputDirs()
        val missingMainBundle = File(tempDir, "missing-main.json").apply {
            writeText(
                RewindJson.write(
                    mapOf(
                        "bundleKind" to RewindGradleTaskWorker.KIND_JAVA_EXEC,
                        "projectDir" to projectDir.absolutePath,
                        "outputDirs" to listOf(declaredOut.absolutePath)
                    )
                ),
                StandardCharsets.UTF_8
            )
        }
        val missingMainRes = RewindGradleTaskWorker.replayBundle(missingMainBundle)
        assertFalse(missingMainRes.ok)
        assertEquals("IllegalArgumentException", missingMainRes.failureClass)
        assertTrue(keepOut.isFile, "java_exec missing mainClass must fail before resetOutputDirs")

        val missingActionBundle = File(tempDir, "missing-action.json").apply {
            writeText(
                RewindJson.write(
                    mapOf(
                        "bundleKind" to RewindGradleTaskWorker.KIND_CUSTOM_TASK_ACTION,
                        "projectDir" to projectDir.absolutePath,
                        "outputDirs" to listOf(declaredOut.absolutePath)
                    )
                ),
                StandardCharsets.UTF_8
            )
        }
        val missingActionRes = RewindGradleTaskWorker.replayBundle(missingActionBundle)
        assertFalse(missingActionRes.ok)
        assertEquals("IllegalArgumentException", missingActionRes.failureClass)
        assertTrue(keepOut.isFile, "custom_task_action missing actionClass must fail before resetOutputDirs")

        val missingSourcesBundle = File(tempDir, "missing-sources.json").apply {
            writeText(
                RewindJson.write(
                    mapOf(
                        "bundleKind" to RewindGradleTaskWorker.KIND_JAVA_COMPILE,
                        "projectDir" to projectDir.absolutePath,
                        "outputDirs" to listOf(declaredOut.absolutePath),
                        "sourceFiles" to emptyList<String>()
                    )
                ),
                StandardCharsets.UTF_8
            )
        }
        val missingSourcesRes = RewindGradleTaskWorker.replayBundle(missingSourcesBundle)
        assertFalse(missingSourcesRes.ok)
        assertEquals("IllegalArgumentException", missingSourcesRes.failureClass)
        assertTrue(keepOut.isFile, "java_compile missing sourceFiles must fail before resetOutputDirs")

        // 2. resetOutputDirs refuses missing/blank projectDir
        for (badProjDir in listOf<String?>(null, "", "   ")) {
            RewindGradleTaskWorker.resetOutputDirs(
                listOf(declaredOut.absolutePath, "."),
                badProjDir
            )
            assertTrue(keepOut.isFile, "resetOutputDirs must refuse deletion when projectDir='$badProjDir'")
        }

        // 3. resetOutputDirs refuses worker's CWD (in-process check + isolated subprocess CWD check)
        val workerCwd = Paths.get("").toAbsolutePath().normalize()
        val beforeCount = Files.list(workerCwd).use { it.count() }
        RewindGradleTaskWorker.resetOutputDirs(
            listOf(workerCwd.toString()),
            projectDir.absolutePath
        )
        val afterCount = Files.list(workerCwd).use { it.count() }
        assertEquals(beforeCount, afterCount, "Worker CWD must never be deleted")

        val fakeCwd = File(tempDir, "worker-cwd").apply { mkdirs() }
        val cwdSentinel = File(fakeCwd, "worker-sentinel.txt").apply { writeText("do-not-delete-cwd") }
        val classesDir = File(tempDir, "classes")
        val okSrc = File(tempDir, "src/demo/OkMain.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package demo;
                public class OkMain {
                    public static void main(String[] args) {}
                }
                """.trimIndent()
            )
        }
        compileJavaSources(classesDir, listOf(okSrc))

        val nullProjBundle = File(tempDir, "null-proj-dot-out.json").apply {
            writeText(
                RewindJson.write(
                    mapOf(
                        "bundleKind" to RewindGradleTaskWorker.KIND_JAVA_EXEC,
                        "projectDir" to null,
                        "mainClass" to "demo.OkMain",
                        "classpath" to listOf(classesDir.absolutePath),
                        "outputDirs" to listOf(".", fakeCwd.absolutePath)
                    )
                ),
                StandardCharsets.UTF_8
            )
        }
        val cwdTargetBundle = File(tempDir, "cwd-target-out.json").apply {
            writeText(
                RewindJson.write(
                    mapOf(
                        "bundleKind" to RewindGradleTaskWorker.KIND_JAVA_EXEC,
                        "projectDir" to projectDir.absolutePath,
                        "mainClass" to "demo.OkMain",
                        "classpath" to listOf(classesDir.absolutePath),
                        "outputDirs" to listOf(fakeCwd.absolutePath)
                    )
                ),
                StandardCharsets.UTF_8
            )
        }
        for (bundle in listOf(nullProjBundle, cwdTargetBundle)) {
            val pb = ProcessBuilder(
                currentJavaExecutable(),
                "-cp",
                workerJvmClasspath(),
                RewindGradleTaskWorker::class.java.name,
                "--once",
                bundle.absolutePath
            )
            pb.directory(fakeCwd)
            pb.redirectErrorStream(true)
            val proc = pb.start()
            val out = proc.inputStream.bufferedReader(StandardCharsets.UTF_8).readText()
            val exit = proc.waitFor()
            assertEquals(0, exit, "Worker --once failed for ${bundle.name}: $out")
            assertTrue(cwdSentinel.isFile, "Worker CWD sentinel deleted by ${bundle.name}!")
        }
    }

    @Test
    fun `X-GBN-02 JavaExec forks and honors environment overrideEnv workingDir executable and jvmArgs`(
        @TempDir tempDir: File
    ) {
        val projectDir = File(tempDir, "proj").apply { mkdirs() }
        val customWd = File(tempDir, "custom-wd").apply { mkdirs() }
        File(customWd, "wd-marker.txt").writeText("here")

        val srcFile = File(projectDir, "src/demo/EnvProbeMain.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package demo;

                import java.io.File;
                import java.nio.charset.StandardCharsets;
                import java.nio.file.Files;

                public class EnvProbeMain {
                    public static void main(String[] args) throws Exception {
                        String bundleEnv = System.getenv("BUNDLE_ENV");
                        String overrideEnv = System.getenv("OVERRIDE_ENV");
                        boolean wdOk = new File("wd-marker.txt").isFile();
                        String jvmProp = System.getProperty("custom.jvm.prop");
                        String outPath = args[0];
                        String summary = bundleEnv + "|" + overrideEnv + "|" + wdOk + "|" + jvmProp;
                        Files.write(new File(outPath).toPath(), summary.getBytes(StandardCharsets.UTF_8));
                    }
                }
                """.trimIndent()
            )
        }
        val classesDir = File(projectDir, "classes")
        compileJavaSources(classesDir, listOf(srcFile))

        val reportFile = File(tempDir, "env-probe-report.txt")
        val fullBundle = RewindGradleTaskWorker.writeJavaExecBundle(
            bundleFile = File(tempDir, "bundles/env-full.json"),
            taskPath = ":runEnvProbe",
            projectDir = projectDir,
            workingDir = customWd,
            mainClass = "demo.EnvProbeMain",
            args = listOf(reportFile.absolutePath),
            classpath = listOf(classesDir.absolutePath),
            environment = mapOf("BUNDLE_ENV" to "from-bundle", "OVERRIDE_ENV" to "stale-env"),
            jvmArgs = listOf("-Dcustom.jvm.prop=from-jvm-arg")
        )

        // Default call (fork omitted -> defaults to true)
        val defaultRes = RewindGradleTaskWorker.replayBundle(
            bundleFile = fullBundle,
            overrideEnv = mapOf("OVERRIDE_ENV" to "from-override")
        )
        assertTrue(defaultRes.ok, "Expected pass: $defaultRes")
        assertEquals("from-bundle|from-override|true|from-jvm-arg", reportFile.readText(StandardCharsets.UTF_8))

        // Even when fork=false is explicitly requested, custom env/workingDir/jvmArgs force fork=true
        reportFile.delete()
        val forcedForkRes = RewindGradleTaskWorker.replayBundle(
            bundleFile = fullBundle,
            overrideEnv = mapOf("OVERRIDE_ENV" to "from-override-2"),
            fork = false
        )
        assertTrue(forcedForkRes.ok, "Expected auto-fork pass: $forcedForkRes")
        assertEquals("from-bundle|from-override-2|true|from-jvm-arg", reportFile.readText(StandardCharsets.UTF_8))

        // Individual triggers with serve(..., "fork": false)
        val wdOnlyBundle = RewindGradleTaskWorker.writeJavaExecBundle(
            bundleFile = File(tempDir, "bundles/wd-only.json"),
            taskPath = ":runWdOnly",
            projectDir = projectDir,
            workingDir = customWd,
            mainClass = "demo.EnvProbeMain",
            args = listOf(reportFile.absolutePath),
            classpath = listOf(classesDir.absolutePath)
        )
        val execBundleFile = File(tempDir, "bundles/exe-only.json").apply {
            writeText(
                RewindJson.write(
                    mapOf(
                        "schemaVersion" to RewindGradleTaskWorker.BUNDLE_SCHEMA_VERSION,
                        "bundleKind" to RewindGradleTaskWorker.KIND_JAVA_EXEC,
                        "taskPath" to ":runExeOnly",
                        "projectDir" to projectDir.absolutePath,
                        "workingDir" to projectDir.absolutePath,
                        "outputDirs" to emptyList<String>(),
                        "mainClass" to "demo.EnvProbeMain",
                        "args" to listOf(reportFile.absolutePath),
                        "jvmArgs" to emptyList<String>(),
                        "classpath" to listOf(classesDir.absolutePath),
                        "executable" to currentJavaExecutable(),
                        "environment" to emptyMap<String, String>(),
                        "systemProperties" to emptyMap<String, String>()
                    )
                ),
                StandardCharsets.UTF_8
            )
        }
        val overrideEnvBundle = RewindGradleTaskWorker.writeJavaExecBundle(
            bundleFile = File(tempDir, "bundles/override-only.json"),
            taskPath = ":runOverrideOnly",
            projectDir = projectDir,
            workingDir = projectDir,
            mainClass = "demo.EnvProbeMain",
            args = listOf(reportFile.absolutePath),
            classpath = listOf(classesDir.absolutePath)
        )

        val ndjson = listOf(
            """{"bundlePath":${RewindJson.quote(wdOnlyBundle.absolutePath)},"fork":false}""",
            """{"bundlePath":${RewindJson.quote(execBundleFile.absolutePath)},"fork":false}""",
            """{"bundlePath":${RewindJson.quote(overrideEnvBundle.absolutePath)},"overrideEnv":{"OVERRIDE_ENV":"serve-override"},"fork":false}""",
            """{"cmd":"shutdown"}"""
        ).joinToString("\n", postfix = "\n")

        val outWriter = StringWriter()
        RewindGradleTaskWorker.serve(BufferedReader(StringReader(ndjson)), PrintWriter(outWriter, true))
        val responses = outWriter.toString().lines().filter { it.isNotBlank() }.map {
            RewindJson.asObject(RewindJson.parse(it))
        }
        assertEquals(4, responses.size, outWriter.toString())
        for (i in 0..2) {
            assertEquals(true, RewindJson.asBoolean(responses[i]["ok"]), "Failed response $i: ${responses[i]}")
        }
        assertEquals("null|serve-override|false|null", reportFile.readText(StandardCharsets.UTF_8))
    }

    @Test
    fun `X-GBN-03 JavaExec defaults to forked JVM so System_exit cannot kill persistent worker`(
        @TempDir tempDir: File
    ) {
        val projectDir = File(tempDir, "proj").apply { mkdirs() }
        val srcFile = File(projectDir, "src/demo/ExitMain.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package demo;
                public class ExitMain {
                    public static void main(String[] args) {
                        if (args.length > 0 && "zero".equals(args[0])) {
                            System.out.println("bye-zero");
                            System.exit(0);
                        }
                        System.err.println("bye-42");
                        System.exit(42);
                    }
                }
                """.trimIndent()
            )
        }
        val classesDir = File(projectDir, "classes")
        compileJavaSources(classesDir, listOf(srcFile))

        val zeroBundle = RewindGradleTaskWorker.writeJavaExecBundle(
            bundleFile = File(projectDir, "bundles/exit-zero.json"),
            taskPath = ":exitZero",
            projectDir = projectDir,
            workingDir = projectDir,
            mainClass = "demo.ExitMain",
            args = listOf("zero"),
            classpath = listOf(classesDir.absolutePath)
        )
        val nonZeroBundle = RewindGradleTaskWorker.writeJavaExecBundle(
            bundleFile = File(projectDir, "bundles/exit-nonzero.json"),
            taskPath = ":exitNonZero",
            projectDir = projectDir,
            workingDir = projectDir,
            mainClass = "demo.ExitMain",
            args = listOf("nonzero"),
            classpath = listOf(classesDir.absolutePath)
        )

        val ndjsonInput = listOf(
            """{"cmd":"ping"}""",
            """{"bundlePath":${RewindJson.quote(zeroBundle.absolutePath)}}""",
            """{"bundlePath":${RewindJson.quote(nonZeroBundle.absolutePath)}}""",
            """{"cmd":"ping"}""",
            """{"cmd":"shutdown"}"""
        ).joinToString("\n", postfix = "\n")

        val outWriter = StringWriter()
        RewindGradleTaskWorker.serve(
            BufferedReader(StringReader(ndjsonInput)),
            PrintWriter(outWriter, true)
        )
        val lines = outWriter.toString().lines().filter { it.isNotBlank() }
        assertEquals(5, lines.size, "Worker must survive System.exit() calls:\n$outWriter")
        val parsed = lines.map { RewindJson.asObject(RewindJson.parse(it)) }
        assertEquals("pong", RewindJson.asString(parsed[0]["status"]))
        assertEquals("pass", RewindJson.asString(parsed[1]["status"]))
        assertEquals(0, RewindJson.asInt(parsed[1]["exitCode"]))
        assertEquals("fail", RewindJson.asString(parsed[2]["status"]))
        assertEquals(42, RewindJson.asInt(parsed[2]["exitCode"]))
        assertEquals("ProcessExitException", RewindJson.asString(parsed[2]["failureClass"]))
        assertTrue(RewindJson.asString(parsed[2]["failureMessage"])?.contains("bye-42") == true)
        assertEquals("pong", RewindJson.asString(parsed[3]["status"]))
        assertEquals("shutdown", RewindJson.asString(parsed[4]["status"]))
    }

    @Test
    fun `X-GBN-04 JavaExec stdin receives immediate EOF in both forked and in-process modes`(
        @TempDir tempDir: File
    ) {
        val projectDir = File(tempDir, "proj").apply { mkdirs() }
        val srcFile = File(projectDir, "src/demo/StdinProbeMain.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package demo;

                import java.io.File;
                import java.nio.charset.StandardCharsets;
                import java.nio.file.Files;

                public class StdinProbeMain {
                    public static void main(String[] args) throws Exception {
                        int ch = System.in.read();
                        if (ch != -1) {
                            throw new IllegalStateException("Expected EOF (-1), got " + ch);
                        }
                        Files.write(new File(args[0]).toPath(), "eof-ok".getBytes(StandardCharsets.UTF_8));
                    }
                }
                """.trimIndent()
            )
        }
        val classesDir = File(projectDir, "classes")
        compileJavaSources(classesDir, listOf(srcFile))

        val forkedOut = File(projectDir, "forked-eof.txt")
        val inProcessOut = File(projectDir, "inproc-eof.txt")
        val forkedBundle = RewindGradleTaskWorker.writeJavaExecBundle(
            bundleFile = File(projectDir, "bundles/stdin-fork.json"),
            taskPath = ":stdinFork",
            projectDir = projectDir,
            workingDir = projectDir,
            mainClass = "demo.StdinProbeMain",
            args = listOf(forkedOut.absolutePath),
            classpath = listOf(classesDir.absolutePath)
        )
        val inProcessBundle = RewindGradleTaskWorker.writeJavaExecBundle(
            bundleFile = File(projectDir, "bundles/stdin-inproc.json"),
            taskPath = ":stdinInproc",
            projectDir = projectDir,
            workingDir = projectDir,
            mainClass = "demo.StdinProbeMain",
            args = listOf(inProcessOut.absolutePath),
            classpath = listOf(classesDir.absolutePath)
        )

        // 1. Forked mode must not block on inherited/open stdin
        val forkedRes = assertTimeoutPreemptively(Duration.ofSeconds(15)) {
            RewindGradleTaskWorker.replayBundle(forkedBundle)
        }
        assertTrue(forkedRes.ok, "Expected forked stdin EOF pass: $forkedRes")
        assertEquals("eof-ok", forkedOut.readText(StandardCharsets.UTF_8))

        // 2. In-process mode (fork=false) redirects System.in to empty stream and restores it
        val sentinelIn = ByteArrayInputStream("DO_NOT_CONSUME".toByteArray(StandardCharsets.UTF_8))
        val savedIn = System.`in`
        val ndjson = listOf(
            """{"bundlePath":${RewindJson.quote(inProcessBundle.absolutePath)},"fork":false}""",
            """{"cmd":"shutdown"}"""
        ).joinToString("\n", postfix = "\n")
        val outWriter = StringWriter()
        try {
            System.setIn(sentinelIn)
            assertTimeoutPreemptively(Duration.ofSeconds(15)) {
                RewindGradleTaskWorker.serve(
                    BufferedReader(StringReader(ndjson)),
                    PrintWriter(outWriter, true)
                )
            }
            assertEquals(sentinelIn, System.`in`, "System.in must be restored after serve()")
            assertEquals('D'.code, sentinelIn.read(), "In-process replay must not read original System.in")
        } finally {
            System.setIn(savedIn)
        }
        val lines = outWriter.toString().lines().filter { it.isNotBlank() }
        assertEquals(2, lines.size, outWriter.toString())
        val firstResp = RewindJson.asObject(RewindJson.parse(lines[0]))
        val secondResp = RewindJson.asObject(RewindJson.parse(lines[1]))
        assertEquals(true, RewindJson.asBoolean(firstResp["ok"]), "In-process stdin probe failed: $firstResp")
        assertEquals("shutdown", RewindJson.asString(secondResp["status"]))
        assertEquals("eof-ok", inProcessOut.readText(StandardCharsets.UTF_8))
    }

    @Test
    fun `X-GBN-05 custom_task_action fails on unresolved explicit actionMethod without fallback`(
        @TempDir tempDir: File
    ) {
        val projectDir = File(tempDir, "proj").apply { mkdirs() }
        val markerFile = File(projectDir, "action-marker.txt")
        val srcFile = File(projectDir, "src/demo/MultiMethodTask.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package demo;

                import org.gradle.api.tasks.TaskAction;
                import java.io.File;
                import java.nio.charset.StandardCharsets;
                import java.nio.file.Files;

                public class MultiMethodTask {
                    private String markerPath;

                    public void setMarkerPath(String markerPath) {
                        this.markerPath = markerPath;
                    }

                    @TaskAction
                    public void execute() throws Exception {
                        Files.write(new File(markerPath).toPath(), "EXECUTE".getBytes(StandardCharsets.UTF_8));
                    }

                    public void run() throws Exception {
                        Files.write(new File(markerPath).toPath(), "RUN".getBytes(StandardCharsets.UTF_8));
                    }

                    public void targeted() throws Exception {
                        Files.write(new File(markerPath).toPath(), "TARGETED".getBytes(StandardCharsets.UTF_8));
                    }

                    public void withArg(String ignored) throws Exception {
                        Files.write(new File(markerPath).toPath(), "WITH_ARG".getBytes(StandardCharsets.UTF_8));
                    }
                }
                """.trimIndent()
            )
        }
        val classesDir = File(projectDir, "classes")
        val gradleApiCp = File(TaskAction::class.java.protectionDomain.codeSource.location.toURI()).absolutePath
        compileJavaSources(classesDir, listOf(srcFile), listOf(gradleApiCp))

        // 1. Missing explicit method name must fail instead of calling @TaskAction execute() or run()
        val missingMethodBundle = RewindGradleTaskWorker.writeCustomActionBundle(
            bundleFile = File(projectDir, "bundles/missing-method.json"),
            taskPath = ":missingMethod",
            projectDir = projectDir,
            actionClass = "demo.MultiMethodTask",
            actionMethod = "nonExistentMethod",
            actionClasspath = listOf(classesDir.absolutePath),
            inputProperties = mapOf("markerPath" to markerFile.absolutePath)
        )
        val missingRes = RewindGradleTaskWorker.replayBundle(missingMethodBundle)
        assertFalse(missingRes.ok, "Missing explicit actionMethod must fail: $missingRes")
        assertEquals("error", missingRes.status)
        assertEquals("NoSuchMethodException", missingRes.failureClass)
        assertTrue(missingRes.failureMessage?.contains("nonExistentMethod") == true, "${missingRes.failureMessage}")
        assertFalse(markerFile.exists(), "Fallback method must NOT have been invoked")

        // 2. Non-zero-arg method name must fail instead of falling back
        val argMethodBundle = RewindGradleTaskWorker.writeCustomActionBundle(
            bundleFile = File(projectDir, "bundles/arg-method.json"),
            taskPath = ":argMethod",
            projectDir = projectDir,
            actionClass = "demo.MultiMethodTask",
            actionMethod = "withArg",
            actionClasspath = listOf(classesDir.absolutePath),
            inputProperties = mapOf("markerPath" to markerFile.absolutePath)
        )
        val argRes = RewindGradleTaskWorker.replayBundle(argMethodBundle)
        assertFalse(argRes.ok, "Non-0-arg explicit actionMethod must fail: $argRes")
        assertEquals("NoSuchMethodException", argRes.failureClass)
        assertFalse(markerFile.exists(), "Fallback method must NOT have been invoked")

        // 3. Explicit blank actionMethod must fail instead of falling back
        val blankMethodBundle = RewindGradleTaskWorker.writeCustomActionBundle(
            bundleFile = File(projectDir, "bundles/blank-method.json"),
            taskPath = ":blankMethod",
            projectDir = projectDir,
            actionClass = "demo.MultiMethodTask",
            actionMethod = "",
            actionClasspath = listOf(classesDir.absolutePath),
            inputProperties = mapOf("markerPath" to markerFile.absolutePath)
        )
        val blankRes = RewindGradleTaskWorker.replayBundle(blankMethodBundle)
        assertFalse(blankRes.ok, "Blank explicit actionMethod must fail: $blankRes")
        assertEquals("IllegalArgumentException", blankRes.failureClass)
        assertFalse(markerFile.exists(), "Fallback method must NOT have been invoked")

        // 4. Explicit valid actionMethod invokes that exact method
        val targetedBundle = RewindGradleTaskWorker.writeCustomActionBundle(
            bundleFile = File(projectDir, "bundles/targeted.json"),
            taskPath = ":targeted",
            projectDir = projectDir,
            actionClass = "demo.MultiMethodTask",
            actionMethod = "targeted",
            actionClasspath = listOf(classesDir.absolutePath),
            inputProperties = mapOf("markerPath" to markerFile.absolutePath)
        )
        val targetedRes = RewindGradleTaskWorker.replayBundle(targetedBundle)
        assertTrue(targetedRes.ok, "Targeted method should pass: $targetedRes")
        assertEquals("TARGETED", markerFile.readText(StandardCharsets.UTF_8))

        // 5. Omitted (null) actionMethod still discovers @TaskAction execute()
        markerFile.delete()
        val omittedMethodBundle = File(projectDir, "bundles/omitted.json").apply {
            writeText(
                RewindJson.write(
                    mapOf(
                        "schemaVersion" to RewindGradleTaskWorker.BUNDLE_SCHEMA_VERSION,
                        "bundleKind" to RewindGradleTaskWorker.KIND_CUSTOM_TASK_ACTION,
                        "taskPath" to ":omitted",
                        "projectDir" to projectDir.absolutePath,
                        "outputDirs" to emptyList<String>(),
                        "actionClass" to "demo.MultiMethodTask",
                        "actionMethod" to null,
                        "actionClasspath" to listOf(classesDir.absolutePath),
                        "inputProperties" to mapOf("markerPath" to markerFile.absolutePath)
                    )
                ),
                StandardCharsets.UTF_8
            )
        }
        val omittedRes = RewindGradleTaskWorker.replayBundle(omittedMethodBundle)
        assertTrue(omittedRes.ok, "Omitted actionMethod should discover @TaskAction: $omittedRes")
        assertEquals("EXECUTE", markerFile.readText(StandardCharsets.UTF_8))
    }

    // -------------------------------------------------------------------------
    // 7. Wave Y Carbon regression tests (Y-GBN-02 through Y-GBN-04)
    // -------------------------------------------------------------------------

    private fun readClassMajorVersion(classFile: File): Int {
        val bytes = classFile.readBytes()
        assertTrue(bytes.size >= 8, "Invalid class file ${classFile.absolutePath}: ${bytes.size} bytes")
        return ((bytes[6].toInt() and 0xFF) shl 8) or (bytes[7].toInt() and 0xFF)
    }

    @Test
    fun `Y-GBN-02 replayJavaCompile honors sourceCompatibility and targetCompatibility when release and compilerArgs omit them`(
        @TempDir tempDir: File
    ) {
        val projectDir = File(tempDir, "proj").apply { mkdirs() }
        val srcDir = File(projectDir, "src/main/java/demo").apply { mkdirs() }

        // 1. Java 10+ `var` must FAIL when captured sourceCompatibility/targetCompatibility is 8.
        val varSrc = File(srcDir, "UsesVar.java").apply {
            writeText(
                """
                package demo;
                public class UsesVar {
                    public String greet() {
                        var msg = "hello";
                        return msg;
                    }
                }
                """.trimIndent()
            )
        }
        val dest8 = File(projectDir, "build/classes8")
        val fail8Bundle = RewindGradleTaskWorker.writeJavaCompileBundle(
            bundleFile = File(projectDir, "bundles/compile8-fail.json"),
            taskPath = ":compileJava",
            projectDir = projectDir,
            destinationDir = dest8,
            classpath = emptyList(),
            sourceFiles = listOf(varSrc.absolutePath),
            sourceCompatibility = "8",
            targetCompatibility = "8"
        )
        val fail8Res = RewindGradleTaskWorker.replayBundle(fail8Bundle)
        assertFalse(fail8Res.ok, "Java 10 `var` must fail under -source 8 -target 8: $fail8Res")
        assertEquals("fail", fail8Res.status)
        assertEquals("CompilationFailedException", fail8Res.failureClass)

        // 2. Valid Java 8 source compiles to classfile major version 52 (Java 8) and emits -source/-target in argfile.
        val java8Src = File(srcDir, "Java8Ok.java").apply {
            writeText(
                """
                package demo;
                public class Java8Ok {
                    public String greet() {
                        return "java8";
                    }
                }
                """.trimIndent()
            )
        }
        val ok8Bundle = RewindGradleTaskWorker.writeJavaCompileBundle(
            bundleFile = File(projectDir, "bundles/compile8-ok.json"),
            taskPath = ":compileJava",
            projectDir = projectDir,
            destinationDir = dest8,
            classpath = emptyList(),
            sourceFiles = listOf(java8Src.absolutePath),
            sourceCompatibility = "8",
            targetCompatibility = "8"
        )
        val argfileText = File(projectDir, "bundles/compile8-ok.argfile").readText(StandardCharsets.UTF_8)
        assertTrue(argfileText.contains("-source\n8\n"), "Expected -source 8 in argfile:\n$argfileText")
        assertTrue(argfileText.contains("-target\n8\n"), "Expected -target 8 in argfile:\n$argfileText")

        val ok8Res = RewindGradleTaskWorker.replayBundle(ok8Bundle)
        assertTrue(ok8Res.ok, "Java 8 source should pass under -source 8 -target 8: $ok8Res")
        assertEquals(52, readClassMajorVersion(File(dest8, "demo/Java8Ok.class")))

        // 3. Real Gradle JavaCompile capture with sourceCompatibility=11, targetCompatibility=11.
        val project = ProjectBuilder.builder().withProjectDir(projectDir).build()
        val compileTask = project.tasks.register("compileJava", JavaCompile::class.java).get()
        compileTask.sourceCompatibility = "11"
        compileTask.targetCompatibility = "11"
        compileTask.destinationDirectory.set(File(projectDir, "build/classes11"))
        compileTask.source(varSrc)

        val captured11Bundle = RewindGradleTaskWorker.captureTaskBundle(compileTask, File(projectDir, "bundles11"))
        assertNotNull(captured11Bundle)
        val cap11Res = RewindGradleTaskWorker.replayBundle(captured11Bundle!!)
        assertTrue(cap11Res.ok, "Java 11 `var` should compile under captured compat=11: $cap11Res")
        assertEquals(55, readClassMajorVersion(File(projectDir, "build/classes11/demo/UsesVar.class")))

        // 4. Explicit --release or compilerArgs --release / -source / -target must NOT clash with sourceCompatibility=8.
        val recordSrc = File(srcDir, "Java17Record.java").apply {
            writeText(
                """
                package demo;
                public record Java17Record(String value) {}
                """.trimIndent()
            )
        }
        val release17Bundle = RewindGradleTaskWorker.writeJavaCompileBundle(
            bundleFile = File(projectDir, "bundles/release17.json"),
            taskPath = ":compileJava",
            projectDir = projectDir,
            destinationDir = File(projectDir, "build/classes17a"),
            classpath = emptyList(),
            sourceFiles = listOf(recordSrc.absolutePath),
            release = 17,
            sourceCompatibility = "8",
            targetCompatibility = "8"
        )
        val rel17Res = RewindGradleTaskWorker.replayBundle(release17Bundle)
        assertTrue(rel17Res.ok, "Explicit release=17 must override source/targetCompatibility=8: $rel17Res")
        assertEquals(61, readClassMajorVersion(File(projectDir, "build/classes17a/demo/Java17Record.class")))

        val compilerArgsReleaseBundle = RewindGradleTaskWorker.writeJavaCompileBundle(
            bundleFile = File(projectDir, "bundles/args-release17.json"),
            taskPath = ":compileJava",
            projectDir = projectDir,
            destinationDir = File(projectDir, "build/classes17b"),
            classpath = emptyList(),
            sourceFiles = listOf(recordSrc.absolutePath),
            compilerArgs = listOf("--release", "17"),
            sourceCompatibility = "8",
            targetCompatibility = "8"
        )
        val argsRel17Res = RewindGradleTaskWorker.replayBundle(compilerArgsReleaseBundle)
        assertTrue(argsRel17Res.ok, "compilerArgs --release 17 must not collide with source/targetCompatibility=8: $argsRel17Res")
        assertEquals(61, readClassMajorVersion(File(projectDir, "build/classes17b/demo/Java17Record.class")))

        val compilerArgsSourceTargetBundle = RewindGradleTaskWorker.writeJavaCompileBundle(
            bundleFile = File(projectDir, "bundles/args-src17.json"),
            taskPath = ":compileJava",
            projectDir = projectDir,
            destinationDir = File(projectDir, "build/classes17c"),
            classpath = emptyList(),
            sourceFiles = listOf(recordSrc.absolutePath),
            compilerArgs = listOf("-source", "17", "-target", "17"),
            sourceCompatibility = "8",
            targetCompatibility = "8"
        )
        val argsSrc17Res = RewindGradleTaskWorker.replayBundle(compilerArgsSourceTargetBundle)
        assertTrue(argsSrc17Res.ok, "compilerArgs -source/-target 17 must take precedence: $argsSrc17Res")
        assertEquals(61, readClassMajorVersion(File(projectDir, "build/classes17c/demo/Java17Record.class")))
    }

    @Test
    fun `Y-GBN-03 replayJavaCompile with empty classpath does not inherit worker JVM classpath or CWD`(
        @TempDir tempDir: File
    ) {
        val projectDir = File(tempDir, "proj").apply { mkdirs() }
        val srcDir = File(projectDir, "src/main/java/demo").apply { mkdirs() }

        // Compile a decoy dependency class directly into worker CWD and a separate jar/dir for CLASSPATH env.
        val cwdDir = File(tempDir, "decoy-cwd").apply { mkdirs() }
        val cwdDepSrc = File(tempDir, "decoy-src/decoy/CwdDecoyDep.java").apply {
            parentFile.mkdirs()
            writeText("package decoy;\npublic class CwdDecoyDep {}\n")
        }
        compileJavaSources(cwdDir, listOf(cwdDepSrc))

        val envCpDir = File(tempDir, "env-cp").apply { mkdirs() }
        val envDepSrc = File(tempDir, "env-src/decoy/EnvDecoyDep.java").apply {
            parentFile.mkdirs()
            writeText("package decoy;\npublic class EnvDecoyDep {}\n")
        }
        compileJavaSources(envCpDir, listOf(envDepSrc))

        // Source referencing kotlin.Unit (present on worker JVM classpath) AND RewindJson.
        val usesWorkerDep = File(srcDir, "UsesWorkerDep.java").apply {
            writeText(
                """
                package demo;
                import kotlin.Unit;
                public class UsesWorkerDep {
                    public Unit u() { return Unit.INSTANCE; }
                }
                """.trimIndent()
            )
        }
        val usesCwdDep = File(srcDir, "UsesCwdDep.java").apply {
            writeText(
                """
                package demo;
                import decoy.CwdDecoyDep;
                public class UsesCwdDep {
                    CwdDecoyDep d;
                }
                """.trimIndent()
            )
        }
        val usesEnvDep = File(srcDir, "UsesEnvDep.java").apply {
            writeText(
                """
                package demo;
                import decoy.EnvDecoyDep;
                public class UsesEnvDep {
                    EnvDecoyDep d;
                }
                """.trimIndent()
            )
        }

        val workerEmptyCpBundle = RewindGradleTaskWorker.writeJavaCompileBundle(
            bundleFile = File(projectDir, "bundles/empty-cp-worker.json"),
            taskPath = ":compileJava",
            projectDir = projectDir,
            destinationDir = File(projectDir, "build/classes-worker"),
            classpath = emptyList(),
            sourceFiles = listOf(usesWorkerDep.absolutePath)
        )
        val cwdEmptyCpBundle = RewindGradleTaskWorker.writeJavaCompileBundle(
            bundleFile = File(projectDir, "bundles/empty-cp-cwd.json"),
            taskPath = ":compileJava",
            projectDir = projectDir,
            destinationDir = File(projectDir, "build/classes-cwd"),
            classpath = emptyList(),
            sourceFiles = listOf(usesCwdDep.absolutePath)
        )
        val envEmptyCpBundle = RewindGradleTaskWorker.writeJavaCompileBundle(
            bundleFile = File(projectDir, "bundles/empty-cp-env.json"),
            taskPath = ":compileJava",
            projectDir = projectDir,
            destinationDir = File(projectDir, "build/classes-env"),
            classpath = emptyList(),
            sourceFiles = listOf(usesEnvDep.absolutePath)
        )

        // 1. In-process check: kotlin.Unit is on current worker classpath, yet empty bundle classpath must fail.
        val inProcRes = RewindGradleTaskWorker.replayBundle(workerEmptyCpBundle)
        assertFalse(inProcRes.ok, "Empty classpath must NOT inherit kotlin.Unit from worker JVM: $inProcRes")
        assertEquals("CompilationFailedException", inProcRes.failureClass)

        // 2. Subprocess worker `--once` check with explicit `-cp <workerJvmClasspath>`, decoy CWD, and CLASSPATH env.
        for (bundle in listOf(workerEmptyCpBundle, cwdEmptyCpBundle, envEmptyCpBundle)) {
            val pb = ProcessBuilder(
                currentJavaExecutable(),
                "-cp",
                workerJvmClasspath(),
                RewindGradleTaskWorker::class.java.name,
                "--once",
                bundle.absolutePath
            )
            pb.directory(cwdDir)
            pb.environment()["CLASSPATH"] = envCpDir.absolutePath
            pb.redirectErrorStream(true)
            val proc = pb.start()
            val out = proc.inputStream.bufferedReader(StandardCharsets.UTF_8).readText()
            val exit = proc.waitFor()
            assertEquals(1, exit, "Expected compile failure for ${bundle.name}, output:\n$out")
            val parsed = RewindJson.asObject(RewindJson.parse(out.trim().lines().last()))
            assertEquals(false, RewindJson.asBoolean(parsed["ok"]))
            assertEquals("CompilationFailedException", RewindJson.asString(parsed["failureClass"]))
        }

        // 3. Explicit kotlin stdlib on bundle classpath (or compilerArgs -cp) still compiles cleanly.
        val kotlinJar = File(Unit::class.java.protectionDomain.codeSource.location.toURI()).absolutePath
        val explicitCpBundle = RewindGradleTaskWorker.writeJavaCompileBundle(
            bundleFile = File(projectDir, "bundles/explicit-cp.json"),
            taskPath = ":compileJava",
            projectDir = projectDir,
            destinationDir = File(projectDir, "build/classes-explicit"),
            classpath = listOf(kotlinJar),
            sourceFiles = listOf(usesWorkerDep.absolutePath)
        )
        val explicitRes = RewindGradleTaskWorker.replayBundle(explicitCpBundle)
        assertTrue(explicitRes.ok, "Declared kotlin classpath should compile: $explicitRes")

        val compilerArgsCpBundle = RewindGradleTaskWorker.writeJavaCompileBundle(
            bundleFile = File(projectDir, "bundles/args-cp.json"),
            taskPath = ":compileJava",
            projectDir = projectDir,
            destinationDir = File(projectDir, "build/classes-args-cp"),
            classpath = emptyList(),
            sourceFiles = listOf(usesCwdDep.absolutePath),
            compilerArgs = listOf("-cp", cwdDir.absolutePath)
        )
        val argsCpRes = RewindGradleTaskWorker.replayBundle(compilerArgsCpBundle)
        assertTrue(argsCpRes.ok, "Explicit compilerArgs -cp should be honored: $argsCpRes")
    }

    @Test
    fun `Y-GBN-04 JavaExec clears ambient environment when bundle environment is explicitly captured`(
        @TempDir tempDir: File
    ) {
        val projectDir = File(tempDir, "proj").apply { mkdirs() }
        val srcFile = File(projectDir, "src/demo/EnvDumpMain.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package demo;

                import java.io.File;
                import java.nio.charset.StandardCharsets;
                import java.nio.file.Files;

                public class EnvDumpMain {
                    public static void main(String[] args) throws Exception {
                        String removed = System.getenv("AMBIENT_REMOVED");
                        String kept = System.getenv("KEPT_ENV");
                        String over = System.getenv("OVERRIDE_TARGET");
                        String out = removed + "|" + kept + "|" + over;
                        Files.write(new File(args[0]).toPath(), out.getBytes(StandardCharsets.UTF_8));
                    }
                }
                """.trimIndent()
            )
        }
        val classesDir = File(projectDir, "classes")
        compileJavaSources(classesDir, listOf(srcFile))

        val outFile = File(projectDir, "env-out.txt")

        fun runWorkerWithAmbientEnv(bundle: File, ndjsonOverrideLine: String? = null): String {
            outFile.delete()
            val pb = if (ndjsonOverrideLine == null) {
                ProcessBuilder(
                    currentJavaExecutable(),
                    "-cp",
                    workerJvmClasspath(),
                    RewindGradleTaskWorker::class.java.name,
                    "--once",
                    bundle.absolutePath
                )
            } else {
                ProcessBuilder(
                    currentJavaExecutable(),
                    "-cp",
                    workerJvmClasspath(),
                    RewindGradleTaskWorker::class.java.name
                )
            }
            pb.environment()["AMBIENT_REMOVED"] = "leaked-from-worker"
            pb.environment()["KEPT_ENV"] = "worker-kept"
            pb.environment()["OVERRIDE_TARGET"] = "worker-over"
            pb.redirectErrorStream(true)
            val proc = pb.start()
            if (ndjsonOverrideLine != null) {
                proc.outputStream.bufferedWriter(StandardCharsets.UTF_8).use { w ->
                    w.write(ndjsonOverrideLine)
                    w.newLine()
                    w.write("""{"cmd":"shutdown"}""")
                    w.newLine()
                }
            } else {
                proc.outputStream.close()
            }
            val output = proc.inputStream.bufferedReader(StandardCharsets.UTF_8).readText()
            val exit = proc.waitFor()
            assertEquals(0, exit, "Worker failed for ${bundle.name}:\n$output")
            assertTrue(outFile.isFile, "Expected output file from EnvDumpMain")
            return outFile.readText(StandardCharsets.UTF_8)
        }

        // 1. Bundle with explicit environment omitting AMBIENT_REMOVED must NOT inherit AMBIENT_REMOVED.
        val capturedFilteredBundle = RewindGradleTaskWorker.writeJavaExecBundle(
            bundleFile = File(projectDir, "bundles/explicit-env.json"),
            taskPath = ":runFiltered",
            projectDir = projectDir,
            workingDir = projectDir,
            mainClass = "demo.EnvDumpMain",
            args = listOf(outFile.absolutePath),
            classpath = listOf(classesDir.absolutePath),
            environment = mapOf("KEPT_ENV" to "from-bundle", "OVERRIDE_TARGET" to "from-bundle")
        )
        assertEquals(
            "null|from-bundle|from-bundle",
            runWorkerWithAmbientEnv(capturedFilteredBundle)
        )

        // 2. overrideEnv applies on top of cleared explicit environment without restoring removed ambient vars.
        assertEquals(
            "null|from-bundle|from-override",
            runWorkerWithAmbientEnv(
                capturedFilteredBundle,
                """{"bundlePath":${RewindJson.quote(capturedFilteredBundle.absolutePath)},"overrideEnv":{"OVERRIDE_TARGET":"from-override"}}"""
            )
        )

        // 3. Explicit empty environment ({}) clears ALL ambient vars (even when fork=false is passed).
        val emptyEnvBundle = RewindGradleTaskWorker.writeJavaExecBundle(
            bundleFile = File(projectDir, "bundles/empty-env.json"),
            taskPath = ":runEmptyEnv",
            projectDir = projectDir,
            workingDir = projectDir,
            mainClass = "demo.EnvDumpMain",
            args = listOf(outFile.absolutePath),
            classpath = listOf(classesDir.absolutePath),
            environment = emptyMap()
        )
        assertEquals(
            "null|null|null",
            runWorkerWithAmbientEnv(
                emptyEnvBundle,
                """{"bundlePath":${RewindJson.quote(emptyEnvBundle.absolutePath)},"fork":false}"""
            )
        )

        // 4. Real Gradle ProjectBuilder JavaExec capture where an ambient variable is removed from task.environment.
        val ambientEntry = System.getenv().entries.firstOrNull { (k, v) ->
            k != "PATH" &&
                k != "JAVA_HOME" &&
                k != "TMPDIR" &&
                !RewindGradleTaskWorker.isSensitivePropertyKey(k) &&
                v.isNotEmpty()
        }
        if (ambientEntry != null) {
            val probeKey = ambientEntry.key
            val probeOut = File(projectDir, "probe-removed-key.txt")
            val probeSrc = File(projectDir, "src/demo/ProbeKeyMain.java").apply {
                parentFile.mkdirs()
                writeText(
                    """
                    package demo;
                    import java.io.File;
                    import java.nio.charset.StandardCharsets;
                    import java.nio.file.Files;
                    public class ProbeKeyMain {
                        public static void main(String[] args) throws Exception {
                            String v = System.getenv(${RewindJson.quote(probeKey)});
                            Files.write(new File(args[0]).toPath(), String.valueOf(v).getBytes(StandardCharsets.UTF_8));
                        }
                    }
                    """.trimIndent()
                )
            }
            val probeClasses = File(projectDir, "probe-classes")
            compileJavaSources(probeClasses, listOf(probeSrc))

            val gradleProj = ProjectBuilder.builder().withProjectDir(projectDir).build()
            val execTask = gradleProj.tasks.register("runProbe", JavaExec::class.java).get()
            execTask.mainClass.set("demo.ProbeKeyMain")
            execTask.args(probeOut.absolutePath)
            execTask.classpath(probeClasses)
            execTask.environment.remove(probeKey)

            val capturedExec = RewindGradleTaskWorker.captureTaskBundle(execTask, File(projectDir, "bundles-cap"))
            assertNotNull(capturedExec)
            val replayRes = RewindGradleTaskWorker.replayBundle(capturedExec!!)
            assertTrue(replayRes.ok, "Captured JavaExec replay failed: $replayRes")
            assertEquals("null", probeOut.readText(StandardCharsets.UTF_8))
        }

        // 5. Legacy bundle with environment=null (omitted) preserves ambient environment.
        val omittedEnvBundle = RewindGradleTaskWorker.writeJavaExecBundle(
            bundleFile = File(projectDir, "bundles/omitted-env.json"),
            taskPath = ":runOmittedEnv",
            projectDir = projectDir,
            workingDir = projectDir,
            mainClass = "demo.EnvDumpMain",
            args = listOf(outFile.absolutePath),
            classpath = listOf(classesDir.absolutePath)
        )
        assertEquals(
            "leaked-from-worker|worker-kept|worker-over",
            runWorkerWithAmbientEnv(omittedEnvBundle)
        )
    }

    // -------------------------------------------------------------------------
    // 8. Wave Z Carbon regression tests (Z-GBN-01, Z-GBN-03)
    // -------------------------------------------------------------------------

    @Test
    fun `Z-GBN-01 resetOutputDirs resolves symlinked projectDir canonically and rejects escaping output paths`(
        @TempDir tempDir: File
    ) {
        val realDir = File(tempDir, "real").apply { mkdirs() }
        val realProject = File(realDir, "project").apply { mkdirs() }
        val realOut = File(realDir, "out").apply { mkdirs() }
        val realOutKeep = File(realOut, "keep-real.txt").apply { writeText("real-out-must-survive") }

        val aliasDir = File(tempDir, "alias").apply { mkdirs() }
        val aliasProject = aliasDir.toPath().resolve("project")
        Files.createSymbolicLink(aliasProject, realProject.toPath())
        val aliasOut = File(aliasDir, "out").apply { mkdirs() }
        val aliasOutKeep = File(aliasOut, "keep-alias.txt").apply { writeText("alias-out-must-survive") }

        val validRelOut = File(realProject, "build/rel-out").apply { mkdirs() }
        val validRelStale = File(validRelOut, "stale-rel.txt").apply { writeText("stale") }
        val validAbsOut = File(realProject, "build/abs-out").apply { mkdirs() }
        val validAbsStale = File(validAbsOut, "stale-abs.txt").apply { writeText("stale") }

        RewindGradleTaskWorker.resetOutputDirs(
            listOf(
                "../out",
                "${aliasProject.toAbsolutePath()}/../out",
                "${realProject.absolutePath}/../out",
                aliasOut.absolutePath,
                realOut.absolutePath,
                "${aliasProject.toAbsolutePath()}/build/../../out",
                "build/rel-out",
                "${aliasProject.toAbsolutePath()}/build/abs-out"
            ),
            aliasProject.toAbsolutePath().toString()
        )

        assertTrue(aliasOutKeep.isFile, "Unrelated alias/out file must NEVER be deleted: $aliasOutKeep")
        assertTrue(realOutKeep.isFile, "Unrelated real/out file must NEVER be deleted: $realOutKeep")
        assertFalse(validRelStale.exists(), "Valid relative output inside real project should be cleaned")
        assertTrue(validRelOut.isDirectory, "Valid relative output dir should still exist")
        assertFalse(validAbsStale.exists(), "Valid absolute output via projectDir symlink should be cleaned")
        assertTrue(validAbsOut.isDirectory, "Valid absolute output dir should still exist")

        // Ancestor symlink case: ancAlias -> realDir, projectDir = ancAlias/project
        val ancAlias = tempDir.toPath().resolve("anc-alias")
        Files.createSymbolicLink(ancAlias, realDir.toPath())
        val ancProject = ancAlias.resolve("project")
        val tempRootOut = File(tempDir, "out").apply { mkdirs() }
        val tempRootKeep = File(tempRootOut, "keep-temp-out.txt").apply { writeText("temp-out-must-survive") }

        RewindGradleTaskWorker.resetOutputDirs(
            listOf(
                "../out",
                ancAlias.resolve("../out").toAbsolutePath().toString(),
                ancProject.resolve("../../out").toAbsolutePath().toString()
            ),
            ancProject.toAbsolutePath().toString()
        )

        assertTrue(realOutKeep.isFile, "real/out must survive ancestor symlink traversal")
        assertTrue(tempRootKeep.isFile, "tempDir/out must survive ancestor symlink traversal")
    }

    @Test
    fun `Z-GBN-03 JavaExec replay fails cleanly when workingDir does not exist without falling back to worker CWD`(
        @TempDir tempDir: File
    ) {
        val projectDir = File(tempDir, "proj").apply { mkdirs() }
        val srcFile = File(projectDir, "src/demo/RelWriterMain.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package demo;

                import java.io.File;
                import java.nio.charset.StandardCharsets;
                import java.nio.file.Files;

                public class RelWriterMain {
                    public static void main(String[] args) throws Exception {
                        Files.write(new File("marker.txt").toPath(), "overwritten".getBytes(StandardCharsets.UTF_8));
                    }
                }
                """.trimIndent()
            )
        }
        val classesDir = File(projectDir, "classes")
        compileJavaSources(classesDir, listOf(srcFile))

        val workerCwd = File(tempDir, "worker-cwd").apply { mkdirs() }
        val workerMarker = File(workerCwd, "marker.txt").apply { writeText("worker-original") }

        val missingAbsWd = File(tempDir, "missing-abs-wd")
        assertFalse(missingAbsWd.exists())
        val missingAbsBundle = RewindGradleTaskWorker.writeJavaExecBundle(
            bundleFile = File(projectDir, "bundles/missing-abs-wd.json"),
            taskPath = ":execMissingAbsWd",
            projectDir = projectDir,
            workingDir = missingAbsWd,
            mainClass = "demo.RelWriterMain",
            args = emptyList(),
            classpath = listOf(classesDir.absolutePath)
        )

        val missingRelBundle = File(projectDir, "bundles/missing-rel-wd.json").apply {
            writeText(
                RewindJson.write(
                    mapOf(
                        "schemaVersion" to RewindGradleTaskWorker.BUNDLE_SCHEMA_VERSION,
                        "bundleKind" to RewindGradleTaskWorker.KIND_JAVA_EXEC,
                        "taskPath" to ":execMissingRelWd",
                        "projectDir" to projectDir.absolutePath,
                        "workingDir" to "missing-rel-wd",
                        "outputDirs" to emptyList<String>(),
                        "mainClass" to "demo.RelWriterMain",
                        "args" to emptyList<String>(),
                        "jvmArgs" to emptyList<String>(),
                        "classpath" to listOf(classesDir.absolutePath)
                    )
                ),
                StandardCharsets.UTF_8
            )
        }

        val regularFileWd = File(tempDir, "not-a-dir.txt").apply { writeText("file") }
        val fileWdBundle = RewindGradleTaskWorker.writeJavaExecBundle(
            bundleFile = File(projectDir, "bundles/file-wd.json"),
            taskPath = ":execFileWd",
            projectDir = projectDir,
            workingDir = regularFileWd,
            mainClass = "demo.RelWriterMain",
            args = emptyList(),
            classpath = listOf(classesDir.absolutePath)
        )

        val emptyWdBundle = File(projectDir, "bundles/empty-wd.json").apply {
            writeText(
                RewindJson.write(
                    mapOf(
                        "schemaVersion" to RewindGradleTaskWorker.BUNDLE_SCHEMA_VERSION,
                        "bundleKind" to RewindGradleTaskWorker.KIND_JAVA_EXEC,
                        "taskPath" to ":execEmptyWd",
                        "projectDir" to projectDir.absolutePath,
                        "workingDir" to "",
                        "outputDirs" to emptyList<String>(),
                        "mainClass" to "demo.RelWriterMain",
                        "args" to emptyList<String>(),
                        "jvmArgs" to emptyList<String>(),
                        "classpath" to listOf(classesDir.absolutePath)
                    )
                ),
                StandardCharsets.UTF_8
            )
        }

        // 1. Subprocess worker `--once` with explicit CWD must fail cleanly and never touch workerMarker
        for (bundle in listOf(missingAbsBundle, missingRelBundle, fileWdBundle, emptyWdBundle)) {
            val pb = ProcessBuilder(
                currentJavaExecutable(),
                "-cp",
                workerJvmClasspath(),
                RewindGradleTaskWorker::class.java.name,
                "--once",
                bundle.absolutePath
            )
            pb.directory(workerCwd)
            pb.redirectErrorStream(true)
            val proc = pb.start()
            val out = proc.inputStream.bufferedReader(StandardCharsets.UTF_8).readText()
            val exit = proc.waitFor()
            assertEquals(2, exit, "Expected exitCode=2 for ${bundle.name}, output:\n$out")
            val resp = RewindJson.asObject(RewindJson.parse(out.trim().lines().last()))
            assertEquals(false, RewindJson.asBoolean(resp["ok"]))
            assertEquals("error", RewindJson.asString(resp["status"]))
            assertEquals("IllegalArgumentException", RewindJson.asString(resp["failureClass"]))
            assertTrue(
                RewindJson.asString(resp["failureMessage"])?.contains("workingDir") == true,
                "Expected clear workingDir error in $resp"
            )
            assertEquals(
                "worker-original",
                workerMarker.readText(StandardCharsets.UTF_8),
                "JavaExec with missing workingDir overwrote worker CWD for ${bundle.name}"
            )
        }

        // 2. Also verify in-process / serve() with fork=false fails cleanly
        val ndjson = listOf(
            """{"bundlePath":${RewindJson.quote(missingAbsBundle.absolutePath)},"fork":false}""",
            """{"cmd":"shutdown"}"""
        ).joinToString("\n", postfix = "\n")
        val outWriter = StringWriter()
        RewindGradleTaskWorker.serve(BufferedReader(StringReader(ndjson)), PrintWriter(outWriter, true))
        val lines = outWriter.toString().lines().filter { it.isNotBlank() }
        assertEquals(2, lines.size, outWriter.toString())
        val resp = RewindJson.asObject(RewindJson.parse(lines[0]))
        assertEquals(false, RewindJson.asBoolean(resp["ok"]))
        assertEquals("error", RewindJson.asString(resp["status"]))
        assertEquals(2, RewindJson.asInt(resp["exitCode"]))
        assertTrue(RewindJson.asString(resp["failureMessage"])?.contains("workingDir") == true)

        // 3. Valid existing workingDir executes cleanly in that directory without touching workerCwd
        val validWd = File(tempDir, "valid-wd").apply { mkdirs() }
        val validBundle = RewindGradleTaskWorker.writeJavaExecBundle(
            bundleFile = File(projectDir, "bundles/valid-wd.json"),
            taskPath = ":execValidWd",
            projectDir = projectDir,
            workingDir = validWd,
            mainClass = "demo.RelWriterMain",
            args = emptyList(),
            classpath = listOf(classesDir.absolutePath)
        )
        val validRes = RewindGradleTaskWorker.replayBundle(validBundle)
        assertTrue(validRes.ok, "Expected pass for existing workingDir: $validRes")
        assertEquals("overwritten", File(validWd, "marker.txt").readText(StandardCharsets.UTF_8))
        assertEquals("worker-original", workerMarker.readText(StandardCharsets.UTF_8))
    }
}
