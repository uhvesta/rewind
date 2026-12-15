package dev.rewind.gradle

import dev.rewind.gradle.tracer.RewindTaskIoFileSystemProvider
import org.gradle.api.tasks.JavaExec
import org.gradle.process.CommandLineArgumentProvider
import org.gradle.testfixtures.ProjectBuilder
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.BufferedReader
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.OutputStreamWriter
import java.io.PrintStream
import java.io.PrintWriter
import java.io.StringReader
import java.nio.charset.StandardCharsets
import java.nio.file.AccessMode
import java.nio.file.DirectoryStream
import java.nio.file.FileSystems
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.StandardOpenOption
import java.nio.file.attribute.BasicFileAttributes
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
}
