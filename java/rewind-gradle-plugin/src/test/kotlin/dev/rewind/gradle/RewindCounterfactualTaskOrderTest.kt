package dev.rewind.gradle

import org.gradle.testkit.runner.GradleRunner
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File

class RewindCounterfactualTaskOrderTest {

    private fun parseTaskOrderFile(orderFile: File): List<String> {
        assertTrue(orderFile.isFile, "Expected task-order.txt at ${orderFile.absolutePath}")
        return orderFile.readLines()
            .map { it.trim() }
            .filter { it.isNotEmpty() && !it.startsWith("#") }
            .mapNotNull { line -> line.split(Regex("\\s+")).firstOrNull() }
    }

    private fun writeFiveTaskBuild(projectDir: File, withPlugin: Boolean, flakeMarkerCheck: Boolean = false) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"counterfactual-order-test\"\n")
        val pluginBlock = if (withPlugin) {
            """
            plugins {
                id("dev.rewind.jvm")
            }
            """.trimIndent()
        } else {
            ""
        }
        val taskABody = if (flakeMarkerCheck) {
            """
            val marker = layout.buildDirectory.file("marker.txt").get().asFile
            marker.parentFile.mkdirs()
            marker.writeText("ready")
            println("RAN :tA")
            """.trimIndent()
        } else {
            """println("RAN :tA")"""
        }
        val taskBBody = if (flakeMarkerCheck) {
            """
            val marker = layout.buildDirectory.file("marker.txt").get().asFile
            if (!marker.isFile) {
                throw GradleException("Missing marker")
            }
            println("RAN :tB")
            """.trimIndent()
        } else {
            """println("RAN :tB")"""
        }
        File(projectDir, "build.gradle.kts").writeText(
            """
            $pluginBlock

            tasks.register("t0") {
                doLast { println("RAN :t0") }
            }
            tasks.register("tA") {
                doLast {
                    $taskABody
                }
            }
            tasks.register("tMiddle") {
                doLast { println("RAN :tMiddle") }
            }
            tasks.register("tB") {
                doLast {
                    $taskBBody
                }
            }
            tasks.register("tEnd") {
                doLast { println("RAN :tEnd") }
            }
            """.trimIndent()
        )
    }

    @Test
    fun `parseTaskListProp and parseSwapTaskPairProp normalize and validate inputs`() {
        assertEquals(emptyList<String>(), RewindTaskOrderService.parseTaskListProp(null))
        assertEquals(emptyList<String>(), RewindTaskOrderService.parseTaskListProp("  , , "))
        assertEquals(
            listOf(":tEnd", ":tB", ":tA", ":t0"),
            RewindTaskOrderService.parseTaskListProp(" :tEnd , :tB, ,:tA , :t0 ")
        )

        assertNull(RewindTaskOrderService.parseSwapTaskPairProp(null))
        assertNull(RewindTaskOrderService.parseSwapTaskPairProp(":tA"))
        assertNull(RewindTaskOrderService.parseSwapTaskPairProp(":tA,:tB,:tC"))
        assertNull(RewindTaskOrderService.parseSwapTaskPairProp(":tA, :tA"))
        assertEquals(
            ":tA" to ":tB",
            RewindTaskOrderService.parseSwapTaskPairProp(" :tA , :tB ")
        )
    }

    @Test
    fun `resolveTaskPath handles exact normalized and unique suffix matches`() {
        val available = setOf(":t0", ":app:tA", ":lib1:shared", ":lib2:shared")
        assertEquals(":t0", RewindTaskOrderService.resolveTaskPath(":t0", available))
        assertEquals(":t0", RewindTaskOrderService.resolveTaskPath("t0", available))
        assertEquals(":app:tA", RewindTaskOrderService.resolveTaskPath("app:tA", available))
        assertEquals(":app:tA", RewindTaskOrderService.resolveTaskPath("tA", available))
        assertNull(RewindTaskOrderService.resolveTaskPath("shared", available))
        assertNull(RewindTaskOrderService.resolveTaskPath(":missing", available))
    }

    @Test
    fun `reorderWithForceTaskOrder enforces custom order while respecting DAG predecessors`() {
        val base = listOf(":t0", ":tA", ":tMiddle", ":tB", ":tEnd")
        val noDeps = emptyMap<String, Set<String>>()
        assertEquals(
            listOf(":tMiddle", ":tEnd", ":tB", ":tA", ":t0"),
            RewindTaskOrderService.reorderWithForceTaskOrder(
                base,
                listOf(":tEnd", ":tB", ":tA", ":t0"),
                noDeps
            )
        )

        // Transitive DAG edge :t0 -> :hidden -> :tEnd prevents cycle when forcing :tEnd -> :t0.
        val transitiveDeps = mapOf(
            ":hidden" to setOf(":t0"),
            ":tEnd" to setOf(":hidden")
        )
        val reordered = RewindTaskOrderService.reorderWithForceTaskOrder(
            base,
            listOf(":tEnd", ":tB", ":tA", ":t0"),
            transitiveDeps
        )
        assertTrue(reordered.indexOf(":t0") < reordered.indexOf(":tEnd"), "DAG edge :t0 -> :tEnd must hold: $reordered")
        assertTrue(reordered.indexOf(":tEnd") < reordered.indexOf(":tB"), "Forced :tEnd -> :tB must hold: $reordered")
        assertTrue(reordered.indexOf(":tB") < reordered.indexOf(":tA"), "Forced :tB -> :tA must hold: $reordered")
    }

    @Test
    fun `reorderWithSwapTaskPair produces single adjacent swap at canonical symmetric anchor`() {
        val base = listOf(":t0", ":tA", ":tMiddle", ":tB", ":tEnd")
        val ab = RewindTaskOrderService.reorderWithSwapTaskPair(base, ":tA", ":tB", emptyMap())
        val ba = RewindTaskOrderService.reorderWithSwapTaskPair(base, ":tB", ":tA", emptyMap())
        assertEquals(listOf(":t0", ":tA", ":tB", ":tMiddle", ":tEnd"), ab)
        assertEquals(listOf(":t0", ":tB", ":tA", ":tMiddle", ":tEnd"), ba)

        // With DAG ancestor :tMiddle -> :tB and descendant :tA -> :tEnd, pair shifts to [minSlot=2, maxSlot=2].
        val dag = mapOf(
            ":tB" to setOf(":tMiddle"),
            ":tEnd" to setOf(":tA")
        )
        val abDag = RewindTaskOrderService.reorderWithSwapTaskPair(base, ":tA", ":tB", dag)
        val baDag = RewindTaskOrderService.reorderWithSwapTaskPair(base, ":tB", ":tA", dag)
        assertEquals(listOf(":t0", ":tMiddle", ":tA", ":tB", ":tEnd"), abDag)
        assertEquals(listOf(":t0", ":tMiddle", ":tB", ":tA", ":tEnd"), baDag)

        // When an intermediate node sits strictly between :tA and :tB in DAG (:tA -> :tMiddle -> :tB),
        // minSlot > maxSlot triggers cycle-safe fallback to reorderWithForceTaskOrder.
        val chainDag = mapOf(
            ":tMiddle" to setOf(":tA"),
            ":tB" to setOf(":tMiddle")
        )
        val chainOrder = RewindTaskOrderService.reorderWithSwapTaskPair(base, ":tA", ":tB", chainDag)
        assertTrue(chainOrder.indexOf(":tA") < chainOrder.indexOf(":tMiddle"))
        assertTrue(chainOrder.indexOf(":tMiddle") < chainOrder.indexOf(":tB"))
    }

    @Test
    fun `swapTaskPair differs by only one adjacent swap under max-workers=2`(@TempDir projectDir: File) {
        writeFiveTaskBuild(projectDir, withPlugin = true)

        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("t0", "tA", "tMiddle", "tB", "tEnd", "--max-workers=2", "-Prewind.swapTaskPair=:tA,:tB")
            .build()
        val orderFile = File(projectDir, "build/reports/rewind/task-order.txt")
        val header1 = orderFile.readLines().filter { it.startsWith("#") }
        assertTrue(header1.any { it == "# rewind swapTaskPair=:tA,:tB" }, "Expected swapTaskPair header: $header1")
        val order1 = parseTaskOrderFile(orderFile)

        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("t0", "tA", "tMiddle", "tB", "tEnd", "--max-workers=2", "-Prewind.swapTaskPair=:tB,:tA")
            .build()
        val header2 = orderFile.readLines().filter { it.startsWith("#") }
        assertTrue(header2.any { it == "# rewind swapTaskPair=:tB,:tA" }, "Expected swapTaskPair header: $header2")
        val order2 = parseTaskOrderFile(orderFile)

        assertEquals(5, order1.size, "Expected 5 executed tasks: $order1")
        assertEquals(5, order2.size, "Expected 5 executed tasks: $order2")

        val idxA1 = order1.indexOf(":tA")
        val idxB1 = order1.indexOf(":tB")
        assertEquals(idxA1 + 1, idxB1, "Run 1 must run :tA immediately before :tB: $order1")

        val idxB2 = order2.indexOf(":tB")
        val idxA2 = order2.indexOf(":tA")
        assertEquals(idxB2 + 1, idxA2, "Run 2 must run :tB immediately before :tA: $order2")

        assertEquals(idxA1, idxB2, "Canonical anchor index must match between (A,B) and (B,A): $order1 vs $order2")
        val others1 = order1.filter { it != ":tA" && it != ":tB" }
        val others2 = order2.filter { it != ":tA" && it != ":tB" }
        assertEquals(others1, others2, "All other tasks must keep identical relative order: $order1 vs $order2")
    }

    @Test
    fun `swapTaskPair proves necessity and sufficiency of task-order flake`(@TempDir projectDir: File) {
        writeFiveTaskBuild(projectDir, withPlugin = true, flakeMarkerCheck = true)

        val passResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("t0", "tA", "tMiddle", "tB", "tEnd", "--max-workers=2", "-Prewind.swapTaskPair=:tA,:tB")
            .build()
        assertTrue(passResult.output.contains("RAN :tA"))
        assertTrue(passResult.output.contains("RAN :tB"))

        // Clean marker so only :tA creating it satisfies :tB.
        File(projectDir, "build/marker.txt").delete()

        val failResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("t0", "tA", "tMiddle", "tB", "tEnd", "--max-workers=2", "-Prewind.swapTaskPair=:tB,:tA")
            .buildAndFail()
        assertTrue(failResult.output.contains("Missing marker"), "Expected :tB to fail before :tA: ${failResult.output}")
        assertFalse(File(projectDir, "build/marker.txt").isFile)
    }

    @Test
    fun `forceTaskOrder enforces exact custom order`(@TempDir projectDir: File) {
        writeFiveTaskBuild(projectDir, withPlugin = true)

        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "t0", "tA", "tMiddle", "tB", "tEnd",
                "--max-workers=2",
                "-Prewind.forceTaskOrder=:tEnd,:tB,:tA,:t0"
            )
            .build()

        val orderFile = File(projectDir, "build/reports/rewind/task-order.txt")
        val header = orderFile.readLines().filter { it.startsWith("#") }
        assertTrue(header.any { it == "# rewind forceTaskOrder=:tEnd,:tB,:tA,:t0" }, "Expected forceTaskOrder header: $header")
        val executed = parseTaskOrderFile(orderFile)
        assertTrue(executed.indexOf(":tEnd") < executed.indexOf(":tB"), "Executed order: $executed")
        assertTrue(executed.indexOf(":tB") < executed.indexOf(":tA"), "Executed order: $executed")
        assertTrue(executed.indexOf(":tA") < executed.indexOf(":t0"), "Executed order: $executed")
    }

    @Test
    fun `rewind-init fallback without plugin jar supports swapTaskPair and forceTaskOrder`(@TempDir tempDir: File) {
        val projectDir = File(tempDir, "project").apply { mkdirs() }
        writeFiveTaskBuild(projectDir, withPlugin = false)

        val initScriptText = checkNotNull(
            javaClass.classLoader.getResource("rewind-init.gradle.kts")
        ) { "rewind-init.gradle.kts resource missing" }.readText()
        val initScriptFile = File(tempDir, "init/rewind-init.gradle.kts").apply {
            parentFile.mkdirs()
            writeText(initScriptText)
        }
        val isolatedHome = File(tempDir, "empty-rewind-home").apply { mkdirs() }
        val env = System.getenv().toMutableMap().apply {
            put("REWIND_HOME", isolatedHome.absolutePath)
            remove("REWIND_PLUGIN_JAR")
        }

        GradleRunner.create()
            .withProjectDir(projectDir)
            .withEnvironment(env)
            .withArguments(
                "-I", initScriptFile.absolutePath,
                "t0", "tA", "tMiddle", "tB", "tEnd",
                "--max-workers=2",
                "-Prewind.swapTaskPair=:tA,:tB"
            )
            .build()
        val orderFile = File(projectDir, "build/reports/rewind/task-order.txt")
        val swapOrder1 = parseTaskOrderFile(orderFile)
        assertEquals(swapOrder1.indexOf(":tA") + 1, swapOrder1.indexOf(":tB"), "Fallback Run 1: $swapOrder1")

        GradleRunner.create()
            .withProjectDir(projectDir)
            .withEnvironment(env)
            .withArguments(
                "-I", initScriptFile.absolutePath,
                "t0", "tA", "tMiddle", "tB", "tEnd",
                "--max-workers=2",
                "-Prewind.swapTaskPair=:tB,:tA"
            )
            .build()
        val swapOrder2 = parseTaskOrderFile(orderFile)
        assertEquals(swapOrder2.indexOf(":tB") + 1, swapOrder2.indexOf(":tA"), "Fallback Run 2: $swapOrder2")
        assertEquals(
            swapOrder1.filter { it != ":tA" && it != ":tB" },
            swapOrder2.filter { it != ":tA" && it != ":tB" },
            "Fallback other tasks order must match: $swapOrder1 vs $swapOrder2"
        )

        GradleRunner.create()
            .withProjectDir(projectDir)
            .withEnvironment(env)
            .withArguments(
                "-I", initScriptFile.absolutePath,
                "t0", "tA", "tMiddle", "tB", "tEnd",
                "--max-workers=2",
                "-Prewind.forceTaskOrder=:tEnd,:tB,:tA,:t0"
            )
            .build()
        val forced = parseTaskOrderFile(orderFile)
        assertTrue(forced.indexOf(":tEnd") < forced.indexOf(":tB"), "Fallback forced: $forced")
        assertTrue(forced.indexOf(":tB") < forced.indexOf(":tA"), "Fallback forced: $forced")
        assertTrue(forced.indexOf(":tA") < forced.indexOf(":t0"), "Fallback forced: $forced")
    }

    @Test
    fun `addFinalizedByPredecessors and synthesizeSafeMustRunAfterPairs prevent cycles and redundant finalizedBy edges`() {
        val predecessors = mutableMapOf<String, MutableSet<String>>(
            ":compileJava" to linkedSetOf(),
            ":jar" to linkedSetOf(":compileJava"),
            ":shadowJar" to linkedSetOf(),
            ":preDoc" to linkedSetOf(),
            ":javadoc" to linkedSetOf(":preDoc"),
            ":postDoc" to linkedSetOf(":javadoc"),
            ":other" to linkedSetOf()
        )
        RewindTaskOrderService.addFinalizedByPredecessors(
            predecessors = predecessors,
            finalizedByByTask = mapOf(":jar" to listOf(":shadowJar"))
        )
        assertTrue(":jar" in predecessors.getValue(":shadowJar"))

        // Ordered list puts :jar, :other, :shadowJar; :jar -> :shadowJar is already enforced via finalizedBy.
        val emitted = mutableListOf<Pair<String, String>>()
        RewindTaskOrderService.synthesizeSafeMustRunAfterPairs(
            orderedPaths = listOf(":jar", ":other", ":shadowJar"),
            basePredecessors = predecessors
        ) { prev, next ->
            emitted.add(prev to next)
        }
        assertFalse((":jar" to ":shadowJar") in emitted, "Must not emit redundant finalizedBy mustRunAfter: $emitted")
        assertTrue((":jar" to ":other") in emitted, "Expected :jar -> :other in $emitted")
        assertTrue((":other" to ":shadowJar") in emitted, "Expected :other -> :shadowJar in $emitted")

        // Suppose :postDoc appears before :preDoc in a faulty input list while :preDoc -> :javadoc -> :postDoc exists.
        // Adding :postDoc -> :other and then checking (:other, :preDoc) must detect the transitive cycle via :postDoc!
        val cycleSafeEmitted = mutableListOf<Pair<String, String>>()
        RewindTaskOrderService.synthesizeSafeMustRunAfterPairs(
            orderedPaths = listOf(":postDoc", ":other", ":preDoc"),
            basePredecessors = predecessors
        ) { prev, next ->
            cycleSafeEmitted.add(prev to next)
        }
        assertTrue((":postDoc" to ":other") in cycleSafeEmitted)
        assertFalse((":postDoc" to ":preDoc") in cycleSafeEmitted, "Must block direct reversal: $cycleSafeEmitted")
        assertFalse(
            (":other" to ":preDoc") in cycleSafeEmitted,
            "Must track :postDoc -> :other in effectivePredecessors to block transitive cycle :preDoc -> :javadoc -> :postDoc -> :other -> :preDoc: $cycleSafeEmitted"
        )
    }

    @Test
    fun `finalizedBy and transitive skipped tasks do not cause Gradle cycles under swapTaskPair and forceTaskOrder`(@TempDir tempDir: File) {
        fun setupProject(dir: File, withPlugin: Boolean) {
            dir.mkdirs()
            File(dir, "settings.gradle.kts").writeText("rootProject.name = \"finalized-by-cycle-test\"\n")
            val pluginDecl = if (withPlugin) """id("dev.rewind.jvm")""" else ""
            File(dir, "build.gradle.kts").writeText(
                """
                plugins {
                    java
                    $pluginDecl
                }

                tasks.register("shadowJar") {
                    doLast { println("RAN :shadowJar") }
                }
                tasks.named("jar") {
                    finalizedBy("shadowJar")
                }

                tasks.register("preDoc") {
                    doLast { println("RAN :preDoc") }
                }
                tasks.named("javadoc") {
                    dependsOn("preDoc")
                }
                tasks.register("postDoc") {
                    dependsOn("javadoc")
                    doLast { println("RAN :postDoc") }
                }

                tasks.register("tA") {
                    doLast { println("RAN :tA") }
                }
                tasks.register("tB") {
                    doLast { println("RAN :tB") }
                }
                """.trimIndent()
            )
            File(dir, "src/main/java/demo/Sample.java").apply {
                parentFile.mkdirs()
                writeText("package demo; public class Sample { public int x() { return 1; } }\n")
            }
        }

        // 1. Plugin path
        val pluginProjectDir = File(tempDir, "plugin-proj")
        setupProject(pluginProjectDir, withPlugin = true)

        val swapResult = GradleRunner.create()
            .withProjectDir(pluginProjectDir)
            .withPluginClasspath()
            .withArguments("jar", "postDoc", "tA", "tB", "--max-workers=2", "-Prewind.swapTaskPair=:tA,:tB")
            .build()
        assertTrue(swapResult.output.contains("RAN :shadowJar"), swapResult.output)
        assertTrue(swapResult.output.contains("RAN :postDoc"), swapResult.output)

        // Force conflicting order against jar.finalizedBy(shadowJar) and preDoc -> javadoc -> postDoc
        val forceResult = GradleRunner.create()
            .withProjectDir(pluginProjectDir)
            .withPluginClasspath()
            .withArguments(
                "jar", "postDoc", "tA", "tB",
                "--max-workers=2",
                "-Prewind.forceTaskOrder=:shadowJar,:jar,:postDoc,:preDoc"
            )
            .build()
        assertTrue(forceResult.output.contains("RAN :shadowJar"), forceResult.output)
        assertTrue(forceResult.output.contains("RAN :postDoc"), forceResult.output)
        val orderFile = File(pluginProjectDir, "build/reports/rewind/task-order.txt")
        val executed = parseTaskOrderFile(orderFile)
        assertTrue(executed.indexOf(":jar") < executed.indexOf(":shadowJar"), "jar must precede shadowJar: $executed")
        assertTrue(executed.indexOf(":preDoc") < executed.indexOf(":postDoc"), "preDoc must precede postDoc via javadoc: $executed")

        // 2. Init-script fallback path (no plugin jar)
        val fallbackProjectDir = File(tempDir, "fallback-proj")
        setupProject(fallbackProjectDir, withPlugin = false)
        val initScriptText = checkNotNull(
            javaClass.classLoader.getResource("rewind-init.gradle.kts")
        ) { "rewind-init.gradle.kts resource missing" }.readText()
        val initScriptFile = File(tempDir, "init/rewind-init.gradle.kts").apply {
            parentFile.mkdirs()
            writeText(initScriptText)
        }
        val isolatedHome = File(tempDir, "empty-rewind-home").apply { mkdirs() }
        val env = System.getenv().toMutableMap().apply {
            put("REWIND_HOME", isolatedHome.absolutePath)
            remove("REWIND_PLUGIN_JAR")
        }

        val fallbackForceResult = GradleRunner.create()
            .withProjectDir(fallbackProjectDir)
            .withEnvironment(env)
            .withArguments(
                "-I", initScriptFile.absolutePath,
                "jar", "postDoc", "tA", "tB",
                "--max-workers=2",
                "-Prewind.forceTaskOrder=:shadowJar,:jar,:postDoc,:preDoc"
            )
            .build()
        assertTrue(fallbackForceResult.output.contains("RAN :shadowJar"), fallbackForceResult.output)
        assertTrue(fallbackForceResult.output.contains("RAN :postDoc"), fallbackForceResult.output)
        val fallbackExecuted = parseTaskOrderFile(File(fallbackProjectDir, "build/reports/rewind/task-order.txt"))
        assertTrue(
            fallbackExecuted.indexOf(":preDoc") < fallbackExecuted.indexOf(":postDoc"),
            "Fallback must preserve transitive preDoc -> javadoc -> postDoc: $fallbackExecuted"
        )
    }
}
