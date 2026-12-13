package dev.rewind.gradle

import org.gradle.testfixtures.ProjectBuilder
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertNotSame
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.lang.reflect.Proxy
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger

class RewindOrderGateAndSnapshotLifecycleTest {

    @Test
    fun taskOrderServicePartialGraphDoesNotStallFullTimeout(@TempDir tempDir: File) {
        val controlFile = File(tempDir, ".rewind/active-task-order.bin").apply {
            parentFile.mkdirs()
            writeBytes(
                RewindTaskOrderService.encodeActiveTaskOrderBin(
                    seed = 1L,
                    taskOrder = listOf(":missing", ":present")
                )
            )
        }

        // Case 1: without registerPlannedTasks, idle-frontier grace releases well before 10,000ms timeout.
        val dir1 = File(tempDir, "unplanned").apply { mkdirs() }
        val project1 = ProjectBuilder.builder().withProjectDir(dir1).build()
        val service1 = project1.gradle.sharedServices.registerIfAbsent(
            "rewindTaskOrderUnplanned",
            RewindTaskOrderService::class.java
        ) {
            parameters.outputFile.set(File(dir1, "build/task-order.txt"))
            parameters.projectDirPath.set(tempDir.absolutePath)
            parameters.controlFilePath.set(controlFile.absolutePath)
            parameters.maxWorkers.set(4)
            parameters.controlTimeoutMs.set(10_000L)
        }.get()

        val startUnplannedNs = System.nanoTime()
        service1.awaitTurn(":present")
        val unplannedElapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - startUnplannedNs)
        assertTrue(
            unplannedElapsedMs < 1_500L,
            "Expected partial-graph awaitTurn without plannedTasks to unblock < 1500ms, took ${unplannedElapsedMs}ms"
        )
        service1.markTaskFinished(":present")

        // Case 2: with registerPlannedTasks, skips missing predecessor immediately (< 100ms).
        val dir2 = File(tempDir, "planned").apply { mkdirs() }
        val project2 = ProjectBuilder.builder().withProjectDir(dir2).build()
        val service2 = project2.gradle.sharedServices.registerIfAbsent(
            "rewindTaskOrderPlanned",
            RewindTaskOrderService::class.java
        ) {
            parameters.outputFile.set(File(dir2, "build/task-order.txt"))
            parameters.projectDirPath.set(tempDir.absolutePath)
            parameters.controlFilePath.set(controlFile.absolutePath)
            parameters.maxWorkers.set(4)
            parameters.controlTimeoutMs.set(10_000L)
        }.get()
        service2.registerPlannedTasks(listOf(":present"))

        val startPlannedNs = System.nanoTime()
        service2.awaitTurn(":present")
        val plannedElapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - startPlannedNs)
        assertTrue(
            plannedElapsedMs < 100L,
            "Expected awaitTurn with registerPlannedTasks to unblock < 100ms, took ${plannedElapsedMs}ms"
        )
        service2.markTaskFinished(":present")
    }

    @Test
    fun isolatedOrderGateUnplannedSubsetReleasesWithout30sStall(@TempDir tempDir: File) {
        val controlFile = File(tempDir, ".rewind/active-task-order.bin")
        RewindIsolatedOrderGateService.writeControlFileBinary(
            controlFile,
            ActiveTaskOrderSpec(
                seed = 7L,
                orderedTasks = listOf(":missing", ":sub:test")
            )
        )

        val project = ProjectBuilder.builder().withProjectDir(tempDir).build()
        val service = RewindIsolatedOrderGateService.registerService(
            project = project,
            seed = 7L,
            controlFile = controlFile,
            outputFile = File(tempDir, "build/reports/rewind/task-order.txt"),
            gateTimeoutMs = 30_000L
        ).get()

        val startNs = System.nanoTime()
        val allPredecessorsRan = service.awaitTurn(":sub:test")
        val elapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - startNs)

        assertFalse(allPredecessorsRan, "Expected early release to report missing predecessor")
        assertTrue(
            elapsedMs < 1_500L,
            "Expected isolated order gate to release unplanned subset < 1500ms, took ${elapsedMs}ms"
        )
    }

    @Test
    fun snapshotInputsBuildServiceReattachesOnSecondBuildAfterClose(@TempDir tempDir: File) {
        val listenerManagerClass = Class.forName("org.gradle.internal.operations.BuildOperationListenerManager")
        val addedListeners = CopyOnWriteArrayList<Any>()
        val addCount = AtomicInteger(0)
        val removeCount = AtomicInteger(0)
        val mockManager = Proxy.newProxyInstance(
            listenerManagerClass.classLoader,
            arrayOf(listenerManagerClass)
        ) { _, method, args ->
            when (method.name) {
                "addListener" -> {
                    args?.getOrNull(0)?.let {
                        addedListeners.add(it)
                        addCount.incrementAndGet()
                    }
                    null
                }
                "removeListener" -> {
                    args?.getOrNull(0)?.let {
                        if (addedListeners.remove(it)) {
                            removeCount.incrementAndGet()
                        }
                    }
                    null
                }
                "listeners" -> addedListeners.toList()
                else -> null
            }
        }

        val token = "cc-reattach-token-${System.nanoTime()}"
        val prevManager = RewindSnapshotInputsListener.lastListenerManagerRef.getAndSet(mockManager)
        try {
            // Run 1: service attaches buffer + listener on instantiation, then releases on close.
            val run1Dir = File(tempDir, "run1").apply { mkdirs() }
            val run1Project = ProjectBuilder.builder().withProjectDir(run1Dir).build()
            val run1Service = run1Project.gradle.sharedServices.registerIfAbsent(
                "snapshotLifecycleRun1",
                RewindSnapshotInputsBuildService::class.java
            ) {
                parameters.alwaysOnMode.set(true)
                parameters.explainCacheMode.set(false)
                parameters.bufferToken.set(token)
                parameters.attributionFile.set(File(run1Dir, "build/attr.json"))
                parameters.baselineFile.set(File(run1Dir, "build/base.json"))
            }.get()

            val run1Buffer = RewindSnapshotInputsListener.peekBuffer(token)
            assertNotNull(run1Buffer, "Run 1 should attach an active buffer")
            assertEquals(1, addedListeners.size)
            assertEquals(1, addCount.get())

            (run1Service as AutoCloseable).close()
            assertNull(RewindSnapshotInputsListener.peekBuffer(token), "Run 1 close() should release buffer")
            assertEquals(0, addedListeners.size, "Run 1 close() should detach listener")
            assertEquals(1, removeCount.get())

            // Run 2 (CC hit): new BuildService instance with the same bufferToken recreates buffer and re-attaches.
            val run2Dir = File(tempDir, "run2").apply { mkdirs() }
            val run2Project = ProjectBuilder.builder().withProjectDir(run2Dir).build()
            val run2Service = run2Project.gradle.sharedServices.registerIfAbsent(
                "snapshotLifecycleRun2",
                RewindSnapshotInputsBuildService::class.java
            ) {
                parameters.alwaysOnMode.set(true)
                parameters.explainCacheMode.set(false)
                parameters.bufferToken.set(token)
                parameters.attributionFile.set(File(run2Dir, "build/attr.json"))
                parameters.baselineFile.set(File(run2Dir, "build/base.json"))
            }.get()

            val run2Buffer = RewindSnapshotInputsListener.peekBuffer(token)
            assertNotNull(run2Buffer, "Run 2 (CC hit) should recreate an active buffer")
            assertNotSame(run1Buffer, run2Buffer, "Run 2 should use a fresh buffer instance")
            assertEquals(1, addedListeners.size, "Run 2 should re-attach listener to daemon manager")
            assertEquals(2, addCount.get())

            val sampleRecord = TaskInputSnapshotRecord(
                taskPath = ":compileJava",
                buildCacheKeyHex = "abc123",
                classLoaderHashHex = "cl123",
                actionClassLoaderHashesHex = emptyList(),
                actionClassNames = listOf("JavaCompile"),
                inputValueHashesHex = emptyMap(),
                inputFileProperties = emptyMap(),
                unknownClassLoaderProperties = emptyList(),
                outputPropertyNames = emptyList()
            )
            run2Buffer!!.record(sampleRecord)
            assertEquals(mapOf(":compileJava" to sampleRecord), run2Service.capturedSnapshots())

            (run2Service as AutoCloseable).close()
            assertNull(RewindSnapshotInputsListener.peekBuffer(token), "Run 2 close() should release buffer")
            assertEquals(0, addedListeners.size, "Run 2 close() should detach listener cleanly")
            assertEquals(2, removeCount.get())
        } finally {
            RewindSnapshotInputsListener.releaseBuffer(token)
            RewindSnapshotInputsListener.lastListenerManagerRef.set(prevManager)
        }
    }

    @Test
    fun stripStateAxisArgsRemovesOuterStateAxisProperties() {
        val rawArgs = listOf(
            "-Dorg.gradle.daemon=false",
            "-Dorg.gradle.caching=true",
            "-Dorg.gradle.configuration-cache=true",
            "-Dorg.gradle.unsafe.isolated-projects=true",
            "--no-daemon",
            "--configuration-cache",
            "-Dfoo=bar",
            "-Penv=ci",
            "--offline"
        )
        val filtered = RewindNestedBuildSupport.stripStateAxisArgs(rawArgs)
        assertEquals(listOf("-Dfoo=bar", "-Penv=ci", "--offline"), filtered)
    }
}
