package dev.rewind.diagnose

import dev.rewind.diagnose.RewindCacheExplainAnalyzer as Cache
import dev.rewind.diagnose.RewindDiagnoseConfigLeakAnalyzer as Config
import dev.rewind.diagnose.RewindDiagnoseService as Service
import org.gradle.testkit.runner.GradleRunner
import org.junit.jupiter.api.Assertions.*
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.util.Properties

class RewindDiagnoseWave1Test {
    @Test fun urlBoundaries() {
        val root = File("/Users/alice")
        val leaks = Cache.detectAbsolutePathLeaksForValues(false, mapOf(
            "file" to "file:///Users/alice/project/foo",
            "jar" to "jar:file:///Users/alice/project/app.jar!/x",
            "other" to "/tmp/other/Users/alice"
        ), root, root)
        assertEquals(setOf("file", "jar"), leaks.filter { it.matchedKind == "project_dir" }.map { it.propertyKey }.toSet())
    }

    @Test fun onlyJvmIdentitiesAreNormalized() {
        val packages = "pkg@deadbeef my-lib@a1b2c3d4"
        assertEquals(packages, Cache.normalizeIdentityHashes(packages))
        for (name in listOf("com.example.MyObj", "[Ljava.lang.String;", "Foo\$Bar")) {
            assertEquals("$name@<id>", Cache.normalizeIdentityHashes("$name@1a2b3c4d"))
        }
    }

    private fun record(path: String, time: Long) = Cache.TaskFingerprintRecord(
        path, true, "EXECUTED", emptyList(),
        listOf(Cache.InputFileFingerprint("Main.java", 10, time, "sha256:same")), emptyMap(), emptyList()
    )

    @Test fun metadataOnlyChangesRemainVisibleWithoutBlamingInputs() {
        val previous = mapOf(":compile" to record(":compile", 1))
        val current = record(":compile", 2)
        val misses = Cache.diffAgainstPrevious(previous, listOf(current))
        assertEquals("metadata_only_changed", misses.single().changedInputFiles.single().changeKind)
        assertEquals("execution_reason_only", misses.single().missKind)
        val forced = current.copy(executionReasons = listOf("--rerun-tasks"))
        assertEquals("forced_rerun", Cache.diffAgainstPrevious(previous, listOf(forced)).single().missKind)
        val report = Cache.parseJsonValue(Cache.formatCacheExplainJson(null, null, listOf(current), misses)) as Map<*, *>
        val miss = (report["cacheMisses"] as List<*>).single() as Map<*, *>
        assertTrue((miss["summary"] as String).contains("Main.java"))
    }

    @Test fun pruneHistory() {
        val old = listOf(record(":gone", 1), record(":keep", 1)).associateBy { it.taskPath }
        assertEquals(":keep", Cache.mergeFingerprints(old, emptyList(), setOf(":keep")).single().taskPath)
        val deps = mapOf("gone" to "old", "keep" to "hash")
        assertEquals(setOf("keep"), Cache.mergeDependencyHashes(deps, emptyMap(), setOf("keep")).keys)
        assertEquals(mapOf("new" to "hash"), Cache.mergeDependencyHashes(deps, mapOf("new" to "hash"), maxEntries = 1))
    }

    private val failure = Service.FailedTestRecord(
        ":test", "Example", "test", "java.lang.AssertionError",
        "expected OutOfMemoryError SIGSEGV daemon disappeared exit code 137", emptyList(), null
    )

    @Test fun crashEvidence(@TempDir home: File) {
        fun crash(test: Service.FailedTestRecord, tasks: List<Service.FailedTaskRecord> = emptyList()) =
            Service.harvestCrashDiagnostics(tasks, listOf(test), null, home, "wave1", 0)?.crashKind
        assertNull(crash(failure))
        assertEquals("oom_kill", crash(failure.copy(exceptionClass = "java.lang.OutOfMemoryError")))
        val detail = Service.FailureDetail("Process finished with non-zero exit value 137", null, emptyList())
        assertEquals("oom_kill", crash(failure, listOf(Service.FailedTaskRecord(":test", 1, listOf(detail)))))
        val log = home.resolve("daemon/wave1/daemon-123.out.log")
        log.parentFile.mkdirs()
        log.writeText("java.lang.OutOfMemoryError: Java heap space")
        assertEquals("oom_kill", crash(failure))
    }

    @Test fun timeoutWithoutCapturedDump() {
        assertNull(Service.harvestHangAnalysis(emptyList(), listOf(failure.copy(message = "timed out")), null, null, null, 0))
    }

    @Test fun boundedTail(@TempDir dir: File) {
        val log = dir.resolve("large.log")
        log.writeText("x".repeat(150000) + "\nfirst\n\nsecond\nlast\n")
        assertEquals(listOf("first", "second", "last"), Service.readTailLines(log, maxLines = 10))
        assertEquals(listOf("second", "last"), Service.readTailLines(log, maxLines = 2))
    }

    open class Base
    open class Base_Decorated : Base()
    class `Base_Decorated$Subclass` : Base_Decorated()

    @Test fun generatedClasses() {
        assertEquals(Base::class.java, Config.unwrapDecoratedClass(`Base_Decorated$Subclass`::class.java))
    }

    @Test fun liveDelegate() {
        val delegate = Properties()
        val wrapper = Config.TrackingPropertiesWrapper(delegate) {}
        delegate["x"] = "a"
        assertEquals("a", wrapper.getOrDefault("x", "missing"))
        assertEquals("a", wrapper.putIfAbsent("x", "b"))
        assertEquals("a", wrapper.replace("x", "b"))
        wrapper.computeIfAbsent("y") { "c" }
        wrapper.merge("x", "d") { a, b -> "$a$b" }
        val seen = mutableMapOf<Any, Any>()
        wrapper.forEach { k, v -> seen[k] = v }
        assertEquals(mapOf("x" to "bd", "y" to "c"), seen)
        assertEquals(delegate, seen)
        assertEquals(delegate, wrapper.clone())
        assertNotSame(delegate, wrapper.clone())
    }

    @Test fun uninstallOutOfOrder() {
        val original = System.getProperties()
        val reads = mutableListOf<String>()
        val first = requireNotNull(Config.installPropertiesWrapper { reads.add(it) })
        try {
            val second = requireNotNull(Config.installPropertiesWrapper {})
            assertTrue(first.active)
            Config.uninstallPropertiesWrapper(first)
            assertFalse(first.active)
            first.getOrDefault("wave1.disabled", "")
            assertFalse("wave1.disabled" in reads)
            assertSame(original, second.unwrap())
            Config.uninstallPropertiesWrapper(second)
            assertSame(original, System.getProperties())
        } finally {
            System.setProperties(original)
        }
    }

    @Test fun tracerArgumentsOnScheduledForks(@TempDir dir: File) {
        dir.resolve("settings.gradle").writeText("rootProject.name = 'tracer-test'")
        dir.resolve("tracer.jar").createNewFile()
        val expectedUnitSlug = RewindDiagnosePlugin.sanitizeTaskPathForFile(":unit")
        val expectedAppSlug = RewindDiagnosePlugin.sanitizeTaskPathForFile(":app")
        dir.resolve("build.gradle").writeText(
            """
            plugins { id 'dev.rewind.diagnose' }
            tasks.register('unit', Test) {
                enabled = false
                testClassesDirs = files()
                classpath = files()
            }
            tasks.register('app', JavaExec) { enabled = false }
            tasks.register('custom', JavaExec) {
                enabled = false
                systemProperty 'java.nio.file.spi.DefaultFileSystemProvider', 'custom.Provider'
            }
            gradle.taskGraph.whenReady {
                def key = 'java.nio.file.spi.DefaultFileSystemProvider'
                def expectedSlugs = [':unit': '$expectedUnitSlug', ':app': '$expectedAppSlug']
                [tasks.unit, tasks.app].each { fork ->
                    assert fork.systemProperties[key] == 'dev.rewind.gradle.tracer.RewindTaskIoFileSystemProvider'
                    assert fork.systemProperties['rewind.taskIoTaskPath'] == fork.path
                    assert fork.systemProperties['rewind.taskIoManifest'].endsWith('/task-io/' + expectedSlugs[fork.path] + '.json')
                    assert fork.jvmArgs.count { it == '-Xbootclasspath/a:' + file('tracer.jar').absolutePath } == 1
                }
                assert tasks.custom.systemProperties[key] == 'custom.Provider'
                assert !tasks.custom.systemProperties.containsKey('rewind.taskIoManifest')
            }
            """.trimIndent()
        )
        GradleRunner.create().withProjectDir(dir).withPluginClasspath()
            .withArguments("unit", "app", "custom", "-Prewind.traceTaskIo=true", "-Prewind.ioTracerJar=tracer.jar")
            .build()
    }
}
