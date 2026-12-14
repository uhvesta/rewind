package dev.rewind.gradle

import org.gradle.api.GradleException
import org.gradle.testfixtures.ProjectBuilder
import org.gradle.testkit.runner.GradleRunner
import org.gradle.testkit.runner.TaskOutcome
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotEquals
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertThrows
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.nio.charset.StandardCharsets
import java.util.Collections
import java.util.Locale
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import java.util.jar.JarEntry
import java.util.jar.JarFile
import java.util.jar.JarOutputStream

class Wave3IsolatedOrderGateTest {

    private fun readResourceText(name: String): String {
        val stream = javaClass.classLoader.getResourceAsStream(name)
        if (stream != null) {
            return stream.bufferedReader(StandardCharsets.UTF_8).use { it.readText() }
        }
        return File("src/main/resources/$name").readText(StandardCharsets.UTF_8)
    }

    private fun buildPluginJar(target: File): File {
        val pluginClasspath = GradleRunner.create().withPluginClasspath().pluginClasspath
        JarOutputStream(target.outputStream()).use { out ->
            val seen = HashSet<String>()
            if (seen.add("META-INF/MANIFEST.MF")) {
                out.putNextEntry(JarEntry("META-INF/MANIFEST.MF"))
                out.write("Manifest-Version: 1.0\n".toByteArray(StandardCharsets.UTF_8))
                out.closeEntry()
            }
            fun copyDir(base: File) {
                if (!base.isDirectory) return
                base.walkTopDown().filter { it.isFile }.forEach { f ->
                    val rel = f.relativeTo(base).invariantSeparatorsPath
                    if (!rel.equals("META-INF/MANIFEST.MF", ignoreCase = true) && seen.add(rel)) {
                        out.putNextEntry(JarEntry(rel))
                        f.inputStream().use { it.copyTo(out) }
                        out.closeEntry()
                    }
                }
            }
            for (entry in pluginClasspath) {
                if (entry.isDirectory) {
                    copyDir(entry)
                } else if (entry.isFile && entry.name.endsWith(".jar")) {
                    JarFile(entry).use { src ->
                        val entries = src.entries()
                        while (entries.hasMoreElements()) {
                            val e = entries.nextElement()
                            if (e.isDirectory) continue
                            val upper = e.name.uppercase(Locale.ROOT)
                            if (upper == "META-INF/MANIFEST.MF" ||
                                upper == "META-INF/INDEX.LIST" ||
                                upper == "MODULE-INFO.CLASS" ||
                                upper.endsWith("/MODULE-INFO.CLASS") ||
                                (upper.startsWith("META-INF/") && (
                                    upper.endsWith(".SF") || upper.endsWith(".DSA") ||
                                        upper.endsWith(".RSA") || upper.endsWith(".EC") ||
                                        upper.startsWith("META-INF/SIG-")
                                    ))
                            ) {
                                continue
                            }
                            if (seen.add(e.name)) {
                                out.putNextEntry(JarEntry(e.name))
                                src.getInputStream(e).use { it.copyTo(out) }
                                out.closeEntry()
                            }
                        }
                    }
                }
            }
            if ("dev/rewind/gradle/RewindProfilePlugin.class" !in seen) {
                copyDir(File("build/classes/kotlin/main"))
            }
            check("dev/rewind/gradle/RewindProfilePlugin.class" in seen) {
                "Incomplete plugin JAR built at ${target.absolutePath}"
            }
        }
        return target
    }

    private fun parseTaskOrderPaths(orderFile: File): List<String> {
        assertTrue(orderFile.isFile, "Expected task-order.txt at ${orderFile.absolutePath}")
        return orderFile.readLines()
            .map { it.trim() }
            .filter { it.isNotEmpty() && !it.startsWith("#") }
            .mapNotNull { line -> line.split('\t').firstOrNull()?.trim() }
    }

    @Test
    fun `binary control file round-trip and text fallback and corrupt file safety`(@TempDir tempDir: File) {
        val binFile = File(tempDir, ".rewind/active-task-order.bin")
        val spec = ActiveTaskOrderSpec(
            seed = 42L,
            orderedTasks = listOf(":subA:step", ":subB:step", ":subC:step"),
            swapTaskPair = ":subA:step" to ":subB:step",
            flags = 3
        )
        RewindIsolatedOrderGateService.writeControlFileBinary(binFile, spec)
        assertTrue(binFile.isFile)
        val rawHeader = binFile.readBytes().copyOfRange(0, 4).toString(Charsets.UTF_8)
        assertEquals("RWTO", rawHeader)
        assertEquals(spec, RewindIsolatedOrderGateService.readControlFile(binFile))

        val noSwapSpec = ActiveTaskOrderSpec(
            seed = 77L,
            orderedTasks = listOf(":only:a", ":only:b"),
            swapTaskPair = null,
            flags = 0
        )
        RewindIsolatedOrderGateService.writeControlFileBinary(binFile, noSwapSpec)
        assertEquals(noSwapSpec, RewindIsolatedOrderGateService.readControlFile(binFile))

        val textFile = File(tempDir, ".rewind/active-task-order.txt")
        textFile.writeText("# comment\nseed=99\nswap=:a,:b\n:a\n:b\n")
        assertEquals(
            ActiveTaskOrderSpec(
                seed = 99L,
                orderedTasks = listOf(":a", ":b"),
                swapTaskPair = ":a" to ":b"
            ),
            RewindIsolatedOrderGateService.readControlFile(textFile)
        )

        val corruptFile = File(tempDir, ".rewind/corrupt.bin")
        corruptFile.writeBytes(byteArrayOf(0x52, 0x57, 0x54, 0x4F, 0x00, 0x01, 0x00))
        assertNull(RewindIsolatedOrderGateService.readControlFile(corruptFile))

        val emptyFile = File(tempDir, ".rewind/empty.bin")
        emptyFile.writeBytes(ByteArray(0))
        assertNull(RewindIsolatedOrderGateService.readControlFile(emptyFile))
        assertNull(RewindIsolatedOrderGateService.readControlFile(File(tempDir, ".rewind/missing.bin")))
    }

    @Test
    fun `computeSeededPriority is deterministic and varies across seeds`() {
        val tasks = (0 until 10).map { ":sub$it:work" }
        for (t in tasks) {
            assertEquals(
                RewindIsolatedOrderGateService.computeSeededPriority(12345L, t),
                RewindIsolatedOrderGateService.computeSeededPriority(12345L, t)
            )
        }

        val orderSeed1 = tasks.sortedBy { RewindIsolatedOrderGateService.computeSeededPriority(1L, it) }
        val orderSeed2 = tasks.sortedBy { RewindIsolatedOrderGateService.computeSeededPriority(2L, it) }
        val orderSeed99 = tasks.sortedBy { RewindIsolatedOrderGateService.computeSeededPriority(99L, it) }
        assertNotEquals(orderSeed1, orderSeed2)
        assertNotEquals(orderSeed1, orderSeed99)
    }

    @Test
    fun `concurrent barrier enforces active task order across parallel threads`(@TempDir tempDir: File) {
        val controlFile = File(tempDir, ".rewind/active-task-order.bin")
        val outputFile = File(tempDir, "build/reports/rewind/task-order.txt")
        RewindIsolatedOrderGateService.writeControlFileBinary(
            controlFile,
            ActiveTaskOrderSpec(seed = 7L, orderedTasks = listOf(":a", ":b", ":c"))
        )

        val project = ProjectBuilder.builder().withProjectDir(tempDir).build()
        val service = RewindIsolatedOrderGateService.registerService(
            project = project,
            seed = 7L,
            controlFile = controlFile,
            outputFile = outputFile,
            gateTimeoutMs = 5_000L
        ).get()
        service.registerPlannedTasks(listOf(":a", ":b", ":c"))

        val observed = Collections.synchronizedList(mutableListOf<String>())
        val startGate = CountDownLatch(1)
        val okA = AtomicBoolean(false)
        val okB = AtomicBoolean(false)
        val okC = AtomicBoolean(false)

        val threadC = Thread {
            startGate.await()
            okC.set(service.awaitTurn(":c"))
            observed.add(":c")
            service.markCompleted(":c")
        }
        val threadB = Thread {
            startGate.await()
            okB.set(service.awaitTurn(":b"))
            observed.add(":b")
            service.markCompleted(":b")
        }
        val threadA = Thread {
            startGate.await()
            Thread.sleep(30L)
            okA.set(service.awaitTurn(":a"))
            observed.add(":a")
            service.markCompleted(":a")
        }

        threadC.start()
        threadB.start()
        threadA.start()
        startGate.countDown()

        threadA.join(5_000L)
        threadB.join(5_000L)
        threadC.join(5_000L)

        assertTrue(okA.get() && okB.get() && okC.get())
        assertEquals(listOf(":a", ":b", ":c"), observed)
        assertEquals(listOf(":a", ":b", ":c"), service.recordedOrder())

        service.close()
        val lines = outputFile.readLines()
        assertTrue(lines.contains("# rewind task order seed=7"), "Lines: $lines")
        val entries = lines.filter { it.isNotBlank() && !it.startsWith("#") }
        assertEquals(listOf(":a\tExecuted", ":b\tExecuted", ":c\tExecuted"), entries)
    }

    @Test
    fun `failed predecessor unblocks downstream task without waiting for timeout`(@TempDir tempDir: File) {
        val controlFile = File(tempDir, ".rewind/active-task-order.bin")
        RewindIsolatedOrderGateService.writeControlFileBinary(
            controlFile,
            ActiveTaskOrderSpec(seed = 13L, orderedTasks = listOf(":a", ":b"))
        )

        val project = ProjectBuilder.builder().withProjectDir(tempDir).build()
        val service = RewindIsolatedOrderGateService.registerService(
            project = project,
            seed = 13L,
            controlFile = controlFile,
            outputFile = File(tempDir, "build/reports/rewind/task-order.txt"),
            gateTimeoutMs = 10_000L
        ).get()
        service.registerPlannedTasks(listOf(":a", ":b"))

        val resultB = AtomicBoolean(true)
        val elapsedMs = AtomicLong(-1L)
        val enteredWait = CountDownLatch(1)
        val waiter = Thread {
            val startNs = System.nanoTime()
            enteredWait.countDown()
            resultB.set(service.awaitTurn(":b"))
            elapsedMs.set(TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - startNs))
        }
        waiter.start()
        assertTrue(enteredWait.await(2_000L, TimeUnit.MILLISECONDS))
        Thread.sleep(20L)
        service.markCompleted(":a", "Failed", failed = true)

        waiter.join(3_000L)
        assertFalse(waiter.isAlive)
        assertFalse(resultB.get())
        assertTrue(elapsedMs.get() in 0L until 2_000L, "Expected fast unblock, took ${elapsedMs.get()}ms")
    }

    @Test
    fun `plannedTasks subset avoids blocking on unscheduled predecessor`(@TempDir tempDir: File) {
        val controlFile = File(tempDir, ".rewind/active-task-order.bin")
        RewindIsolatedOrderGateService.writeControlFileBinary(
            controlFile,
            ActiveTaskOrderSpec(seed = 19L, orderedTasks = listOf(":a", ":b", ":c"))
        )

        val project = ProjectBuilder.builder().withProjectDir(tempDir).build()
        val service = RewindIsolatedOrderGateService.registerService(
            project = project,
            seed = 19L,
            controlFile = controlFile,
            outputFile = File(tempDir, "build/reports/rewind/task-order.txt"),
            gateTimeoutMs = 5_000L
        ).get()
        service.registerPlannedTasks(listOf(":b", ":c"))

        val cDone = CountDownLatch(1)
        val okC = AtomicBoolean(false)
        val threadC = Thread {
            okC.set(service.awaitTurn(":c"))
            service.markCompleted(":c")
            cDone.countDown()
        }
        threadC.start()

        assertTrue(service.awaitTurn(":b"))
        Thread.sleep(20L)
        assertEquals(1L, cDone.count, ":c must wait on scheduled :b before :b completes")
        service.markCompleted(":b")

        assertTrue(cDone.await(3_000L, TimeUnit.MILLISECONDS))
        assertTrue(okC.get())
        assertEquals(listOf(":b", ":c"), service.recordedOrder())
    }

    @Test
    fun `groovy init scripts exist, are valid Groovy syntax, and do not exclude nested builds`() {
        val initGroovy = readResourceText("rewind-init.gradle")
        val profileGroovy = readResourceText("rewind-profile-init.gradle")

        for ((name, text) in listOf(
            "rewind-init.gradle" to initGroovy,
            "rewind-profile-init.gradle" to profileGroovy
        )) {
            assertTrue(text.contains("initscript {"), "$name must declare initscript {")
            assertTrue(text.contains("gradle.beforeProject"), "$name must attach via gradle.beforeProject")
            assertFalse(text.contains("if (gradle.parent == null)"), "$name must not exclude nested builds")
            assertFalse(text.contains("gradle.parent == null"), "$name must not contain gradle.parent == null")
            assertFalse(text.contains("runCatching"), "$name must not use Kotlin runCatching")
            assertFalse(text.contains("listOfNotNull"), "$name must not use Kotlin listOfNotNull")
            assertFalse(text.contains("\nval "), "$name must not declare Kotlin val")
        }
    }

    @Test
    fun `Gradle TestKit end-to-end Groovy init scripts attach to root and includedBuild with configuration cache`(
        @TempDir tempDir: File
    ) {
        val projectDir = File(tempDir, "multi-build").apply { mkdirs() }
        File(projectDir, "settings.gradle").writeText(
            """
            rootProject.name = 'groovy-init-root'
            includeBuild('included-lib')
            """.trimIndent()
        )
        File(projectDir, "build.gradle").writeText(
            """
            tasks.register('rootTask') {
                doLast { println 'ROOT_OK' }
            }
            """.trimIndent()
        )
        val includedDir = File(projectDir, "included-lib").apply { mkdirs() }
        File(includedDir, "settings.gradle").writeText("rootProject.name = 'included-lib'\n")
        File(includedDir, "build.gradle").writeText(
            """
            tasks.register('greet') {
                doLast { println 'INCLUDED_OK' }
            }
            """.trimIndent()
        )

        val rewindInitFile = File(tempDir, "rewind-init.gradle").apply {
            writeText(readResourceText("rewind-init.gradle"))
        }
        val profileInitFile = File(tempDir, "rewind-profile-init.gradle").apply {
            writeText(readResourceText("rewind-profile-init.gradle"))
        }

        // Standalone mode (no pluginJar supplied): both init scripts must succeed cleanly under CC.
        val noJarInit = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "rootTask",
                ":included-lib:greet",
                "-I",
                rewindInitFile.absolutePath,
                "--configuration-cache",
                "--max-workers=2"
            )
            .build()
        assertEquals(TaskOutcome.SUCCESS, noJarInit.task(":rootTask")?.outcome)
        assertTrue(noJarInit.output.contains("ROOT_OK"))
        assertTrue(noJarInit.output.contains("INCLUDED_OK"))

        val noJarProfile = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "rootTask",
                ":included-lib:greet",
                "-I",
                profileInitFile.absolutePath,
                "--configuration-cache",
                "--max-workers=2"
            )
            .build()
        assertEquals(TaskOutcome.SUCCESS, noJarProfile.task(":rootTask")?.outcome)
        assertTrue(noJarProfile.output.contains("ROOT_OK"))
        assertTrue(noJarProfile.output.contains("INCLUDED_OK"))

        // With pluginJar supplied: both init scripts attach plugin classes cleanly under CC.
        val pluginJar = buildPluginJar(File(tempDir, "rewind-gradle-plugin.jar"))
        val withJarInit = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "rootTask",
                ":included-lib:greet",
                "-I",
                rewindInitFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "--configuration-cache",
                "--max-workers=2"
            )
            .build()
        assertEquals(TaskOutcome.SUCCESS, withJarInit.task(":rootTask")?.outcome)
        assertTrue(withJarInit.output.contains("ROOT_OK"))
        assertTrue(withJarInit.output.contains("INCLUDED_OK"))

        val withJarProfile = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "rootTask",
                ":included-lib:greet",
                "-I",
                profileInitFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "--configuration-cache",
                "--max-workers=2"
            )
            .build()
        assertEquals(TaskOutcome.SUCCESS, withJarProfile.task(":rootTask")?.outcome)
        assertTrue(withJarProfile.output.contains("ROOT_OK"))
        assertTrue(withJarProfile.output.contains("INCLUDED_OK"))
    }

    @Test
    fun `Gradle TestKit end-to-end RewindIsolatedOrderGateService works across subprojects under configuration cache without allprojects`(
        @TempDir projectDir: File
    ) {
        File(projectDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "isolated-order-gate-test"
            include(":subA", ":subB")
            """.trimIndent()
        )
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.jvm") apply false
            }
            """.trimIndent()
        )

        val subADir = File(projectDir, "subA").apply { mkdirs() }
        File(subADir, "build.gradle.kts").writeText(
            """
            val svc = dev.rewind.gradle.RewindIsolatedOrderGateService.registerService(project)
            tasks.register("work") {
                doLast {
                    println("EXECUTED :subA:work")
                }
            }
            dev.rewind.gradle.RewindIsolatedOrderGateService.configureProjectIsolated(project, svc)
            """.trimIndent()
        )

        val subBDir = File(projectDir, "subB").apply { mkdirs() }
        File(subBDir, "build.gradle.kts").writeText(
            """
            val svc = dev.rewind.gradle.RewindIsolatedOrderGateService.registerService(project)
            tasks.register("work") {
                doLast {
                    println("EXECUTED :subB:work")
                }
            }
            dev.rewind.gradle.RewindIsolatedOrderGateService.configureProjectIsolated(project, svc)
            """.trimIndent()
        )

        val controlFile = File(projectDir, ".rewind/active-task-order.bin")
        val orderReport = File(projectDir, "build/reports/rewind/task-order.txt")

        RewindIsolatedOrderGateService.writeControlFileBinary(
            controlFile,
            ActiveTaskOrderSpec(seed = 11L, orderedTasks = listOf(":subB:work", ":subA:work"))
        )
        val run1 = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("--configuration-cache", "--parallel", "--max-workers=2", ":subA:work", ":subB:work")
            .build()
        assertEquals(TaskOutcome.SUCCESS, run1.task(":subA:work")?.outcome)
        assertEquals(TaskOutcome.SUCCESS, run1.task(":subB:work")?.outcome)
        assertEquals(listOf(":subB:work", ":subA:work"), parseTaskOrderPaths(orderReport))

        // Flip active order without modifying any build script: CC must be reused and order reversed.
        RewindIsolatedOrderGateService.writeControlFileBinary(
            controlFile,
            ActiveTaskOrderSpec(seed = 22L, orderedTasks = listOf(":subA:work", ":subB:work"))
        )
        val run2 = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "--configuration-cache",
                "--parallel",
                "--max-workers=2",
                ":subA:work",
                ":subB:work"
            )
            .build()
        assertTrue(
            run2.output.contains("Reusing configuration cache."),
            "Expected configuration cache reuse in Run 2:\n${run2.output}"
        )
        assertEquals(TaskOutcome.SUCCESS, run2.task(":subA:work")?.outcome)
        assertEquals(TaskOutcome.SUCCESS, run2.task(":subB:work")?.outcome)
        assertEquals(listOf(":subA:work", ":subB:work"), parseTaskOrderPaths(orderReport))
    }

    @Test
    fun `effectiveOrderedTasks computes deterministic dependency-respecting seeded order and records unenforced when unplanned`(
        @TempDir tempDir: File
    ) {
        val tasks = listOf(":sub0:work", ":sub1:work", ":sub2:work", ":sub3:work", ":sub4:work")
        val predecessors = mapOf(":sub4:work" to setOf(":sub0:work"))

        val orderSeed1A = RewindIsolatedOrderGateService.effectiveOrderedTasks(
            spec = ActiveTaskOrderSpec(seed = 101L, orderedTasks = emptyList()),
            plannedTasks = tasks,
            predecessors = predecessors
        )
        val orderSeed1B = RewindIsolatedOrderGateService.effectiveOrderedTasks(
            spec = ActiveTaskOrderSpec(seed = 101L, orderedTasks = emptyList()),
            plannedTasks = tasks,
            predecessors = predecessors
        )
        val orderSeed2 = RewindIsolatedOrderGateService.effectiveOrderedTasks(
            spec = ActiveTaskOrderSpec(seed = 202L, orderedTasks = emptyList()),
            plannedTasks = tasks,
            predecessors = predecessors
        )
        assertEquals(orderSeed1A, orderSeed1B)
        assertEquals(tasks.toSet(), orderSeed1A.toSet())
        assertNotEquals(orderSeed1A, orderSeed2)
        assertTrue(
            orderSeed1A.indexOf(":sub0:work") < orderSeed1A.indexOf(":sub4:work"),
            "Dependency :sub0:work -> :sub4:work must be respected: $orderSeed1A"
        )
        assertTrue(
            orderSeed2.indexOf(":sub0:work") < orderSeed2.indexOf(":sub4:work"),
            "Dependency :sub0:work -> :sub4:work must be respected: $orderSeed2"
        )

        // When only a seed is configured and NO planned tasks are registered, mark seed ordering as not enforced
        val outFile = File(tempDir, "build/reports/rewind/task-order.txt")
        val project = ProjectBuilder.builder().withProjectDir(tempDir).build()
        val unenforcedService = RewindIsolatedOrderGateService.registerService(
            project = project,
            seed = 777L,
            outputFile = outFile,
            logSeedOnFailure = true,
            seedConfigured = true
        ).get()
        assertTrue(unenforcedService.effectiveOrderedTasks().isEmpty())
        assertTrue(unenforcedService.isSeedOrderNotEnforced())
        assertFalse(unenforcedService.isOrderEnforced())
        unenforcedService.close()
        val lines = outFile.readLines()
        assertTrue(lines.contains("# rewind taskOrderEnforced=false"), "Lines: $lines")
        assertTrue(
            lines.any { it.startsWith("# rewind seedOrderNotEnforced=") },
            "Expected seedOrderNotEnforced header in $lines"
        )
    }

    @Test
    fun `RewindIsolatedOrderGateEnterAction propagates enforcement failures and marks strict order not enforced`(
        @TempDir tempDir: File
    ) {
        // 1. Strict explicit ordering throws GradleException and records violation when awaitTurn returns false
        val strictProject = ProjectBuilder.builder().withProjectDir(File(tempDir, "strict")).build()
        val strictControl = File(tempDir, "strict/.rewind/active-task-order.bin")
        val strictOut = File(tempDir, "strict/build/reports/rewind/task-order.txt")
        RewindIsolatedOrderGateService.writeControlFileBinary(
            strictControl,
            ActiveTaskOrderSpec(seed = 5L, orderedTasks = listOf(":missing", ":target"))
        )
        val strictProvider = RewindIsolatedOrderGateService.registerService(
            project = strictProject,
            seed = 5L,
            controlFile = strictControl,
            outputFile = strictOut,
            gateTimeoutMs = 2_000L
        )
        val dummyTask = strictProject.tasks.register("target").get()
        assertThrows(GradleException::class.java) {
            RewindIsolatedOrderGateEnterAction(strictProvider, ":target").execute(dummyTask)
        }
        val strictService = strictProvider.get()
        assertFalse(strictService.isOrderEnforced())
        assertTrue(strictService.recordedViolations().isNotEmpty())
        strictService.close()
        val strictLines = strictOut.readLines()
        assertTrue(strictLines.contains("# rewind taskOrderEnforced=false"), "Lines: $strictLines")
        assertTrue(strictLines.any { it.startsWith("# rewind orderViolation=") }, "Lines: $strictLines")

        // 2. Non-strict mode records violation and taskOrderEnforced=false without throwing
        val relaxedProject = ProjectBuilder.builder().withProjectDir(File(tempDir, "relaxed")).build()
        val relaxedControl = File(tempDir, "relaxed/.rewind/active-task-order.bin")
        val relaxedOut = File(tempDir, "relaxed/build/reports/rewind/task-order.txt")
        RewindIsolatedOrderGateService.writeControlFileBinary(
            relaxedControl,
            ActiveTaskOrderSpec(seed = 6L, orderedTasks = listOf(":missing", ":target"))
        )
        val relaxedProvider = RewindIsolatedOrderGateService.registerService(
            project = relaxedProject,
            seed = 6L,
            controlFile = relaxedControl,
            outputFile = relaxedOut,
            gateTimeoutMs = 2_000L,
            strictOrdering = false
        )
        val relaxedTask = relaxedProject.tasks.register("target").get()
        RewindIsolatedOrderGateEnterAction(relaxedProvider, ":target").execute(relaxedTask)
        val relaxedService = relaxedProvider.get()
        assertFalse(relaxedService.isOrderEnforced())
        assertTrue(relaxedService.recordedViolations().isNotEmpty())
        relaxedService.close()
        val relaxedLines = relaxedOut.readLines()
        assertTrue(relaxedLines.contains("# rewind taskOrderEnforced=false"), "Lines: $relaxedLines")
        assertTrue(relaxedLines.any { it.startsWith("# rewind orderViolation=") }, "Lines: $relaxedLines")
    }

    @Test
    fun `Gradle TestKit isolatedOrderGate enforces seeded order under CC and rejects strict ordering timeout`(
        @TempDir projectDir: File
    ) {
        File(projectDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "isolated-seed-and-strict-test"
            include(":subA", ":subB", ":subC")
            """.trimIndent()
        )
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.jvm") apply false
            }
            """.trimIndent()
        )
        for (sub in listOf("subA", "subB", "subC")) {
            val subDir = File(projectDir, sub).apply { mkdirs() }
            File(subDir, "build.gradle.kts").writeText(
                """
                plugins {
                    id("dev.rewind.jvm")
                }
                tasks.register("work") {
                    doLast { println("EXECUTED :$sub:work") }
                }
                """.trimIndent()
            )
        }

        val orderReport = File(projectDir, "build/reports/rewind/task-order.txt")
        val tasksToRun = listOf(":subA:work", ":subB:work", ":subC:work")

        // Find two seeds that produce different computeSeededOrder results for tasksToRun
        val order1 = RewindIsolatedOrderGateService.computeSeededOrder(11L, tasksToRun)
        val seed2 = (12L..200L).first {
            RewindIsolatedOrderGateService.computeSeededOrder(it, tasksToRun) != order1
        }
        val order2 = RewindIsolatedOrderGateService.computeSeededOrder(seed2, tasksToRun)

        // Run 1 (seed=11, CC store)
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                ":subA:work", ":subB:work", ":subC:work",
                "-Prewind.isolatedOrderGate=true",
                "-Prewind.taskOrderSeed=11",
                "--configuration-cache",
                "--parallel",
                "--max-workers=3"
            )
            .build()
        assertEquals(order1, parseTaskOrderPaths(orderReport))
        assertTrue(orderReport.readLines().contains("# rewind taskOrderEnforced=true"))

        // Run 2 (seed=11, CC hit) must still enforce identical seeded order
        val warm = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                ":subA:work", ":subB:work", ":subC:work",
                "-Prewind.isolatedOrderGate=true",
                "-Prewind.taskOrderSeed=11",
                "--configuration-cache",
                "--parallel",
                "--max-workers=3"
            )
            .build()
        assertTrue(warm.output.contains("Reusing configuration cache."), warm.output)
        assertEquals(order1, parseTaskOrderPaths(orderReport))
        assertTrue(orderReport.readLines().contains("# rewind taskOrderEnforced=true"))

        // Run 3 (seed2) must enforce the distinct order2
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                ":subA:work", ":subB:work", ":subC:work",
                "-Prewind.isolatedOrderGate=true",
                "-Prewind.taskOrderSeed=$seed2",
                "--parallel",
                "--max-workers=3"
            )
            .build()
        assertEquals(order2, parseTaskOrderPaths(orderReport))

        // Run 4 (strict explicit order under isolated-projects where missing predecessor triggers idle-frontier release)
        val failRes = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                ":subB:work",
                "-Dorg.gradle.unsafe.isolated-projects=true",
                "-Prewind.forceTaskOrder=:subA:work,:subB:work"
            )
            .buildAndFail()
        assertTrue(
            failRes.output.contains("Strict task ordering could not be enforced"),
            "Expected strict ordering failure message:\n${failRes.output}"
        )
        assertTrue(orderReport.readLines().contains("# rewind taskOrderEnforced=false"), orderReport.readText())
    }

    @Test
    fun `awaitTurn records violation and fails strict seeded run when no planned tasks exist`(@TempDir tempDir: File) {
        // 1. Strict seeded service without planned tasks must return false from awaitTurn, record violation, and fail
        val strictProject = ProjectBuilder.builder().withProjectDir(File(tempDir, "strict-seed")).build()
        val strictOut = File(tempDir, "strict-seed/build/reports/rewind/task-order.txt")
        val strictProvider = RewindIsolatedOrderGateService.registerService(
            project = strictProject,
            seed = 42L,
            outputFile = strictOut,
            seedConfigured = true,
            strictOrdering = true
        )
        val strictService = strictProvider.get()
        assertFalse(
            strictService.awaitTurn(":subA:work"),
            "awaitTurn must not silently return true for seeded run when no planned tasks are available"
        )
        assertFalse(strictService.isOrderEnforced())
        assertTrue(strictService.isSeedOrderNotEnforced())
        assertTrue(
            strictService.recordedViolations().any {
                it.contains(":subA:work") && it.contains("no_planned_tasks_registered")
            },
            "Expected violation for :subA:work, got: ${strictService.recordedViolations()}"
        )
        val dummyTask = strictProject.tasks.register("work").get()
        val ex = assertThrows(GradleException::class.java) {
            RewindIsolatedOrderGateEnterAction(strictProvider, ":subA:work").execute(dummyTask)
        }
        assertTrue(ex.message?.contains("Strict task ordering could not be enforced") == true, ex.message)
        strictService.close()
        val strictLines = strictOut.readLines()
        assertTrue(strictLines.contains("# rewind taskOrderEnforced=false"), "Lines: $strictLines")
        assertTrue(strictLines.contains("# rewind seedOrderNotEnforced=no_planned_tasks_registered"), "Lines: $strictLines")
        assertTrue(strictLines.any { it.startsWith("# rewind orderViolation=") }, "Lines: $strictLines")

        // 2. Non-strict seeded service without planned tasks also returns false from awaitTurn and records violation, without throwing
        val relaxedProject = ProjectBuilder.builder().withProjectDir(File(tempDir, "relaxed-seed")).build()
        val relaxedOut = File(tempDir, "relaxed-seed/build/reports/rewind/task-order.txt")
        val relaxedProvider = RewindIsolatedOrderGateService.registerService(
            project = relaxedProject,
            seed = 42L,
            outputFile = relaxedOut,
            seedConfigured = true,
            strictOrdering = false
        )
        val relaxedTask = relaxedProject.tasks.register("work").get()
        RewindIsolatedOrderGateEnterAction(relaxedProvider, ":subA:work").execute(relaxedTask)
        val relaxedService = relaxedProvider.get()
        assertFalse(relaxedService.isOrderEnforced())
        assertTrue(relaxedService.recordedViolations().isNotEmpty())
        relaxedService.close()
        val relaxedLines = relaxedOut.readLines()
        assertTrue(relaxedLines.contains("# rewind taskOrderEnforced=false"), "Lines: $relaxedLines")
        assertTrue(relaxedLines.any { it.startsWith("# rewind orderViolation=") }, "Lines: $relaxedLines")
    }

    @Test
    fun `Gradle TestKit isolated-projects strict seeded run fails when no plan is available`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "ip-strict-seed-test"
            include(":subA", ":subB")
            """.trimIndent()
        )
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.jvm") apply false
            }
            """.trimIndent()
        )
        for (sub in listOf("subA", "subB")) {
            val subDir = File(projectDir, sub).apply { mkdirs() }
            File(subDir, "build.gradle.kts").writeText(
                """
                plugins {
                    id("dev.rewind.jvm")
                }
                tasks.register("work") {
                    doLast { println("EXECUTED :$sub:work") }
                }
                """.trimIndent()
            )
        }

        val orderReport = File(projectDir, "build/reports/rewind/task-order.txt")

        // Strict seeded run under isolated-projects=true must fail and record violation
        val strictFail = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                ":subA:work", ":subB:work",
                "-Dorg.gradle.unsafe.isolated-projects=true",
                "-Prewind.taskOrderSeed=11",
                "-Prewind.strictTaskOrder=true"
            )
            .buildAndFail()
        assertTrue(
            strictFail.output.contains("Strict task ordering could not be enforced"),
            "Expected strict ordering failure under isolated-projects:\n${strictFail.output}"
        )
        val strictReportLines = orderReport.readLines()
        assertTrue(strictReportLines.contains("# rewind taskOrderEnforced=false"), orderReport.readText())
        assertTrue(strictReportLines.contains("# rewind seedOrderNotEnforced=no_planned_tasks_registered"), orderReport.readText())
        assertTrue(strictReportLines.any { it.startsWith("# rewind orderViolation=") }, orderReport.readText())

        // Non-strict seeded run under isolated-projects=true succeeds but writes taskOrderEnforced=false + violation header
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                ":subA:work", ":subB:work",
                "-Dorg.gradle.unsafe.isolated-projects=true",
                "-Prewind.taskOrderSeed=11"
            )
            .build()
        val nonStrictLines = orderReport.readLines()
        assertTrue(nonStrictLines.contains("# rewind taskOrderEnforced=false"), orderReport.readText())
        assertTrue(nonStrictLines.contains("# rewind seedOrderNotEnforced=no_planned_tasks_registered"), orderReport.readText())
        assertTrue(nonStrictLines.any { it.startsWith("# rewind orderViolation=") }, orderReport.readText())
    }

    @Test
    fun `RewindIsolatedOrderGateService and rewindCheckBuild use layout buildDirectory consistently for task-order txt`(
        @TempDir projectDir: File
    ) {
        // 1. Unit check with ProjectBuilder: both root and subproject resolve root layout.buildDirectory
        val unitRoot = ProjectBuilder.builder().withProjectDir(File(projectDir, "unit")).build()
        unitRoot.layout.buildDirectory.set(unitRoot.layout.projectDirectory.dir("custom-out"))
        val unitSub = ProjectBuilder.builder().withName("sub").withParent(unitRoot).build()
        val unitService = RewindIsolatedOrderGateService.registerService(
            project = unitSub,
            seed = 7L,
            seedConfigured = true
        ).get()
        unitService.registerPlannedTasks(listOf(":sub:work"))
        unitService.markCompleted(":sub:work")
        unitService.close()
        val unitCustomOrder = File(projectDir, "unit/custom-out/reports/rewind/task-order.txt")
        assertTrue(unitCustomOrder.isFile, "Expected task-order.txt in custom-out: ${unitCustomOrder.absolutePath}")
        assertFalse(File(projectDir, "unit/build/reports/rewind/task-order.txt").exists())

        // 2. End-to-end TestKit: custom layout.buildDirectory with isolatedOrderGate and rewindCheckBuild
        val (initScriptFile, pluginJar) = RewindBuildOrchestratorsTestSupport.prepareInitAndPluginJar(projectDir)
        val wsDir = File(projectDir, "e2e-custom-build").apply { mkdirs() }
        File(wsDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "custom-build-order-gate"
            include(":subA", ":subB")
            """.trimIndent()
        )
        File(wsDir, "build.gradle.kts").writeText(
            """
            layout.buildDirectory.set(layout.projectDirectory.dir("custom-out"))
            tasks.register("allWork") {
                dependsOn(":subA:work", ":subB:work")
            }
            """.trimIndent()
        )
        for (sub in listOf("subA", "subB")) {
            val subDir = File(wsDir, sub).apply { mkdirs() }
            File(subDir, "build.gradle.kts").writeText(
                """
                tasks.register("work") {
                    doLast { println("EXECUTED :$sub:work") }
                }
                """.trimIndent()
            )
        }

        val orderFile = File(wsDir, "custom-out/reports/rewind/task-order.txt")
        val directRun = GradleRunner.create()
            .withProjectDir(wsDir)
            .withArguments(
                ":subA:work", ":subB:work",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.isolatedOrderGate=true",
                "-Prewind.taskOrderSeed=9",
                "--parallel",
                "--max-workers=2",
                "-Dorg.gradle.daemon=false"
            )
            .build()
        assertTrue(orderFile.isFile, "Expected custom-out task-order.txt:\n${directRun.output}")
        assertFalse(File(wsDir, "build/reports/rewind/task-order.txt").exists())
        assertTrue(orderFile.readLines().contains("# rewind taskOrderEnforced=true"), orderFile.readText())

        // Also run rewindCheckBuild forwarding -Prewind.isolatedOrderGate=true against custom-out
        val checkBuildRes = GradleRunner.create()
            .withProjectDir(wsDir)
            .withArguments(
                "rewindCheckBuild",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=allWork",
                "-Prewind.seeds=2",
                "-Prewind.isolatedOrderGate=true",
                "-Dorg.gradle.daemon=false"
            )
            .build()
        val flakinessFile = File(wsDir, "custom-out/reports/rewind/build-flakiness.json")
        assertTrue(flakinessFile.isFile, checkBuildRes.output)
        val flakiness = RewindJson.asObject(RewindJson.parse(flakinessFile.readText()))
        assertEquals("clean", RewindJson.asString(flakiness["status"]), flakinessFile.readText())
        assertEquals(2, RewindJson.asInt(flakiness["passed"]), flakinessFile.readText())
        assertEquals(0, RewindJson.asInt(flakiness["unenforced"]), flakinessFile.readText())
    }
}
