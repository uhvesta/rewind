package dev.rewind.gradle

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File

class RewindCcAuditorHonestyTest {

    @Test
    fun `serializedTaskGraphDetectsWriteWriteAndReadAfterWriteOverlaps`(@TempDir tempDir: File) {
        val rootDir = tempDir.canonicalFile
        val sharedOut = rootDir.resolve("build/shared/out.txt").apply {
            parentFile.mkdirs()
            writeText("shared")
        }
        val orderedArtifact = rootDir.resolve("build/ordered/artifact.txt").apply {
            parentFile.mkdirs()
            writeText("ordered")
        }
        val unorderedArtifact = rootDir.resolve("build/unordered/data.txt").apply {
            parentFile.mkdirs()
            writeText("unordered")
        }

        val nodes = listOf(
            RewindHermeticityAuditor.SerializedTaskMetadata(
                taskPath = ":writerA",
                hasActions = true,
                isTest = false,
                isExcludedBuiltin = false,
                predecessors = emptyList(),
                declaredInputs = emptyList(),
                declaredOutputs = listOf(sharedOut.absolutePath),
                classpathRoots = emptyList(),
                tempDirPath = null,
                inputPropKeys = emptyList()
            ),
            RewindHermeticityAuditor.SerializedTaskMetadata(
                taskPath = ":writerB",
                hasActions = true,
                isTest = false,
                isExcludedBuiltin = false,
                predecessors = emptyList(),
                declaredInputs = emptyList(),
                declaredOutputs = listOf(sharedOut.absolutePath),
                classpathRoots = emptyList(),
                tempDirPath = null,
                inputPropKeys = emptyList()
            ),
            RewindHermeticityAuditor.SerializedTaskMetadata(
                taskPath = ":orderedProducer",
                hasActions = true,
                isTest = false,
                isExcludedBuiltin = false,
                predecessors = emptyList(),
                declaredInputs = emptyList(),
                declaredOutputs = listOf(orderedArtifact.absolutePath),
                classpathRoots = emptyList(),
                tempDirPath = null,
                inputPropKeys = emptyList()
            ),
            RewindHermeticityAuditor.SerializedTaskMetadata(
                taskPath = ":orderedConsumer",
                hasActions = true,
                isTest = false,
                isExcludedBuiltin = false,
                predecessors = listOf(":orderedProducer"),
                declaredInputs = listOf(orderedArtifact.absolutePath),
                declaredOutputs = emptyList(),
                classpathRoots = emptyList(),
                tempDirPath = null,
                inputPropKeys = emptyList()
            ),
            RewindHermeticityAuditor.SerializedTaskMetadata(
                taskPath = ":unorderedWriter",
                hasActions = true,
                isTest = false,
                isExcludedBuiltin = false,
                predecessors = emptyList(),
                declaredInputs = emptyList(),
                declaredOutputs = listOf(unorderedArtifact.absolutePath),
                classpathRoots = emptyList(),
                tempDirPath = null,
                inputPropKeys = emptyList()
            ),
            RewindHermeticityAuditor.SerializedTaskMetadata(
                taskPath = ":unorderedReader",
                hasActions = true,
                isTest = false,
                isExcludedBuiltin = false,
                predecessors = emptyList(),
                declaredInputs = emptyList(),
                declaredOutputs = emptyList(),
                classpathRoots = emptyList(),
                tempDirPath = null,
                inputPropKeys = emptyList()
            )
        )

        val json = RewindHermeticityAuditor.serializeSerializedTaskGraph(nodes)
        val roundTripped = RewindHermeticityAuditor.parseSerializedTaskGraph(json)
        assertEquals(nodes, roundTripped)

        val findings = RewindHermeticityAuditor.analyzeSerializedTaskGraphOverlaps(
            nodes = roundTripped,
            rootDir = rootDir,
            observedInputs = mapOf(":unorderedReader" to setOf(unorderedArtifact.toPath())),
            observedOutputs = emptyMap()
        )

        assertTrue(
            findings.any {
                it.kind == "write_write_overlap" &&
                    it.taskA == ":writerA" &&
                    it.taskB == ":writerB" &&
                    it.overlappingPath == "build/shared/out.txt"
            },
            "Expected write_write_overlap, got: $findings"
        )
        assertTrue(
            findings.any {
                it.kind == "read_write_unordered_overlap" &&
                    it.taskA == ":unorderedReader" &&
                    it.taskB == ":unorderedWriter" &&
                    it.overlappingPath == "build/unordered/data.txt"
            },
            "Expected read_write_unordered_overlap for observed read-after-write, got: $findings"
        )
        assertFalse(
            findings.any {
                it.taskA == ":orderedConsumer" || it.taskB == ":orderedProducer"
            },
            "Hard-ordered producer -> consumer pair must not be flagged, got: $findings"
        )
    }

    @Test
    fun `serializedUndeclaredInputsFlagsUndeclaredReadsAndRespectsDeclaredInputs`(@TempDir tempDir: File) {
        val rootDir = tempDir.canonicalFile
        val declaredInput = rootDir.resolve("src/declared.txt").apply {
            parentFile.mkdirs()
            writeText("declared")
        }
        val unusedDeclared = rootDir.resolve("src/unused.txt").apply {
            parentFile.mkdirs()
            writeText("unused")
        }
        val undeclaredInput = rootDir.resolve("src/secret.txt").apply {
            parentFile.mkdirs()
            writeText("secret")
        }

        val nodes = listOf(
            RewindHermeticityAuditor.SerializedTaskMetadata(
                taskPath = ":customTask",
                hasActions = true,
                isTest = false,
                isExcludedBuiltin = false,
                predecessors = emptyList(),
                declaredInputs = listOf(declaredInput.absolutePath, unusedDeclared.absolutePath),
                declaredOutputs = emptyList(),
                classpathRoots = emptyList(),
                tempDirPath = null,
                inputPropKeys = listOf("DECLARED_ENV", "declared.prop")
            )
        )

        val findings = RewindHermeticityAuditor.analyzeSerializedUndeclaredInputs(
            nodes = nodes,
            rootDir = rootDir,
            tracedFiles = mapOf(
                ":customTask" to setOf(declaredInput.toPath(), undeclaredInput.toPath())
            ),
            tracedEnv = mapOf(":customTask" to setOf("DECLARED_ENV", "UNDECLARED_ENV")),
            tracedSysProps = mapOf(":customTask" to setOf("declared.prop", "undeclared.prop")),
            taskOutcomes = mapOf(
                ":customTask" to RewindHermeticityAuditor.CacheTaskOutcome(
                    taskPath = ":customTask",
                    outcome = "EXECUTED",
                    isIncremental = false,
                    executionReasons = emptyList()
                )
            )
        )

        assertTrue(
            findings.any { it.kind == "undeclared_file_input" && it.inputPath == "src/secret.txt" },
            "Expected undeclared_file_input for src/secret.txt, got: $findings"
        )
        assertFalse(
            findings.any { it.kind == "undeclared_file_input" && it.inputPath == "src/declared.txt" },
            "Declared input must not be flagged as undeclared: $findings"
        )
        assertTrue(
            findings.any { it.kind == "unused_declared_input" && it.inputPath == "src/unused.txt" },
            "Expected unused_declared_input for src/unused.txt, got: $findings"
        )
        assertTrue(
            findings.any { it.kind == "undeclared_env_input" && it.propertyKey == "UNDECLARED_ENV" },
            "Expected undeclared_env_input for UNDECLARED_ENV, got: $findings"
        )
        assertFalse(
            findings.any { it.kind == "undeclared_env_input" && it.propertyKey == "DECLARED_ENV" },
            "Declared env var must not be flagged: $findings"
        )
        assertTrue(
            findings.any { it.kind == "undeclared_sysprop_input" && it.propertyKey == "undeclared.prop" },
            "Expected undeclared_sysprop_input for undeclared.prop, got: $findings"
        )
        assertFalse(
            findings.any { it.kind == "undeclared_sysprop_input" && it.propertyKey == "declared.prop" },
            "Declared sysprop must not be flagged: $findings"
        )
    }

    @Test
    fun `buildHermeticityReportJsonReportsInconclusiveWhenAuditorsSkipped`() {
        val inconclusiveJson = RewindHermeticityAuditor.buildHermeticityReportJson(
            mode = "passive",
            buildTasks = listOf(":test"),
            seeds = 1,
            baseSeed = 0L,
            taskOverlaps = emptyList(),
            undeclaredOutputs = emptyList(),
            cachePoisoningRisks = emptyList(),
            cacheAudit = RewindHermeticityAuditor.emptyCacheAudit(),
            nonReproducibleArtifacts = emptyList(),
            orderDependentFailures = RewindHermeticityAuditor.emptyOrderSummary(),
            ioTraceSkippedReason = "configuration_cache",
            skippedAuditors = listOf("traceIo", "explainCache")
        )
        val inconclusiveObj = RewindJson.asObject(RewindJson.parse(inconclusiveJson))
        assertEquals("inconclusive", RewindJson.asString(inconclusiveObj["status"]))
        assertEquals(listOf("traceIo", "explainCache"), RewindJson.asStringList(inconclusiveObj["skippedAuditors"]))

        val violationsJson = RewindHermeticityAuditor.buildHermeticityReportJson(
            mode = "passive",
            buildTasks = listOf(":test"),
            seeds = 1,
            baseSeed = 0L,
            taskOverlaps = listOf(
                RewindHermeticityAuditor.TaskOverlapFinding(
                    kind = "write_write_overlap",
                    taskA = ":a",
                    taskB = ":b",
                    pathA = "build/out",
                    pathB = "build/out",
                    overlappingPath = "build/out",
                    severity = "error",
                    detail = "overlap",
                    remediation = "fix"
                )
            ),
            undeclaredOutputs = emptyList(),
            cachePoisoningRisks = emptyList(),
            cacheAudit = RewindHermeticityAuditor.emptyCacheAudit(),
            nonReproducibleArtifacts = emptyList(),
            orderDependentFailures = RewindHermeticityAuditor.emptyOrderSummary(),
            skippedAuditors = listOf("traceIo")
        )
        val violationsObj = RewindJson.asObject(RewindJson.parse(violationsJson))
        assertEquals("violations_found", RewindJson.asString(violationsObj["status"]))
        assertEquals(listOf("traceIo"), RewindJson.asStringList(violationsObj["skippedAuditors"]))

        val cleanJson = RewindHermeticityAuditor.buildHermeticityReportJson(
            mode = "passive",
            buildTasks = listOf(":test"),
            seeds = 1,
            baseSeed = 0L,
            taskOverlaps = emptyList(),
            undeclaredOutputs = emptyList(),
            cachePoisoningRisks = emptyList(),
            cacheAudit = RewindHermeticityAuditor.emptyCacheAudit(),
            nonReproducibleArtifacts = emptyList(),
            orderDependentFailures = RewindHermeticityAuditor.emptyOrderSummary()
        )
        val cleanObj = RewindJson.asObject(RewindJson.parse(cleanJson))
        assertEquals("clean", RewindJson.asString(cleanObj["status"]))
        assertNull(cleanObj["skippedAuditors"])
    }

    @Test
    fun `rewindOriginTraceFilterIncludesDiagnosePlugin`() {
        assertTrue(
            RewindHermeticityAuditor.isRewindOriginCcTrace(
                listOf(mapOf("kind" to "Plugin", "type" to "dev.rewind.diagnose.RewindDiagnosePlugin"))
            )
        )
        assertTrue(
            RewindHermeticityAuditor.isRewindOriginCcTrace(
                listOf(mapOf("kind" to "InitScript", "location" to "/tmp/rewind-diagnose-init.gradle.kts"))
            )
        )
        assertTrue(
            RewindHermeticityAuditor.isRewindOriginCcTrace(
                listOf(mapOf("kind" to "Class", "location" to "dev/rewind/diagnose/Helper.class"))
            )
        )
        assertTrue(
            RewindHermeticityAuditor.isRewindOriginCcTrace(
                listOf(mapOf("kind" to "Artifact", "name" to "rewind-diagnose-plugin-1.0.0.jar"))
            )
        )
        assertFalse(
            RewindHermeticityAuditor.isRewindOriginCcTrace(
                listOf(mapOf("kind" to "Plugin", "type" to "com.acme.UserPlugin"))
            )
        )
    }
}
