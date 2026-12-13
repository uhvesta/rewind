package dev.rewind.gradle

import org.gradle.testkit.runner.GradleRunner
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File

/**
 * F-BUILD-23: Filters Rewind-origin configuration-cache findings and ignores stale CC reports
 * written before the current Gradle build started.
 */
class RewindConfigIoSelfFilterAndStaleReportTest {

    private fun wrapCcHtml(diagnosticsJson: String): String =
        """
        <html><body>
        <script>
        // begin-report-data
        {
          "diagnostics": $diagnosticsJson
        }
        // end-report-data
        </script>
        </body></html>
        """.trimIndent()

    @Test
    fun `isRewindOriginCcTrace and ingestConfigurationCacheReports exclude Rewind findings and keep user findings`(@TempDir rootDir: File) {
        assertTrue(
            RewindHermeticityAuditor.isRewindOriginCcTrace(
                listOf(mapOf("kind" to "InitScript", "location" to "/tmp/rewind-init.gradle.kts"))
            )
        )
        assertTrue(
            RewindHermeticityAuditor.isRewindOriginCcTrace(
                listOf(mapOf("kind" to "InitScript", "location" to "rewind-diagnose-init.gradle.kts"))
            )
        )
        assertTrue(
            RewindHermeticityAuditor.isRewindOriginCcTrace(
                listOf(mapOf("kind" to "InitScript", "path" to "/tmp/rewind-profile-init.gradle"))
            )
        )
        assertTrue(
            RewindHermeticityAuditor.isRewindOriginCcTrace(
                listOf(mapOf("kind" to "Plugin", "type" to "dev.rewind.gradle.RewindPlugin"))
            )
        )
        assertTrue(
            RewindHermeticityAuditor.isRewindOriginCcTrace(
                listOf(mapOf("kind" to "Plugin", "class" to "dev.rewind.gradle.RewindPlugin"))
            )
        )
        assertFalse(
            RewindHermeticityAuditor.isRewindOriginCcTrace(
                listOf(mapOf("kind" to "BuildLogic", "location" to "build.gradle.kts"))
            )
        )
        assertFalse(
            RewindHermeticityAuditor.isRewindOriginCcTrace(
                listOf(mapOf("kind" to "BuildLogic", "location" to "settings.gradle.kts"))
            )
        )
        assertFalse(
            RewindHermeticityAuditor.isRewindOriginCcTrace(
                listOf(mapOf("kind" to "Plugin", "type" to "com.acme.CustomPlugin"))
            )
        )

        val reportFile = File(rootDir, "build/reports/configuration-cache/current/configuration-cache-report.html")
        reportFile.parentFile.mkdirs()
        reportFile.writeText(
            wrapCcHtml(
                """
                [
                  {
                    "input": [{"text": "environment variable 'REWIND_HOST_A'"}],
                    "trace": [{"kind": "InitScript", "location": "/tmp/rewind-init.gradle.kts"}]
                  },
                  {
                    "problem": [{"text": "init script problem"}],
                    "trace": [{"kind": "InitScript", "location": "rewind-diagnose-init.gradle.kts"}]
                  },
                  {
                    "input": [{"text": "environment variable 'PROFILE_VAR'"}],
                    "trace": [{"kind": "InitScript", "location": "/var/tmp/rewind-profile-init.gradle"}]
                  },
                  {
                    "problem": [{"text": "plugin problem via type"}],
                    "trace": [{"kind": "Plugin", "type": "dev.rewind.gradle.RewindPlugin"}]
                  },
                  {
                    "input": [{"text": "system property 'custom.prop'"}],
                    "trace": [{"kind": "Plugin", "class": "dev.rewind.gradle.RewindPlugin"}]
                  },
                  {
                    "input": [{"text": "environment variable 'USER_BUILD_VAR'"}],
                    "trace": [{"kind": "BuildLogic", "location": "build.gradle.kts"}]
                  },
                  {
                    "problem": [{"text": "user plugin violation"}],
                    "trace": [{"kind": "Plugin", "type": "com.acme.CustomPlugin"}]
                  }
                ]
                """.trimIndent()
            )
        )

        val findings = RewindHermeticityAuditor.ingestConfigurationCacheReports(rootDir, 0L)
        assertEquals(2, findings.size, "Expected only user findings, got: $findings")
        assertTrue(findings.any { it.kind == "cc_report_host_input" && it.detail.contains("USER_BUILD_VAR") }, findings.toString())
        assertTrue(findings.any { it.kind == "cc_report_problem" && it.detail.contains("com.acme.CustomPlugin") }, findings.toString())
        assertFalse(findings.any { it.detail.contains("REWIND_HOST_A") || it.detail.contains("PROFILE_VAR") || it.detail.contains("dev.rewind.gradle") }, findings.toString())
    }

    @Test
    fun `ingestConfigurationCacheReports skips stale report files and ingests fresh ones`(@TempDir rootDir: File) {
        val now = System.currentTimeMillis()
        val staleFile = File(rootDir, "build/reports/configuration-cache/stale/configuration-cache-report.html")
        staleFile.parentFile.mkdirs()
        staleFile.writeText(
            wrapCcHtml(
                """
                [
                  {
                    "input": [{"text": "environment variable 'STALE_HOST_VAR'"}],
                    "trace": [{"kind": "BuildLogic", "location": "build.gradle.kts"}]
                  }
                ]
                """.trimIndent()
            )
        )
        assertTrue(staleFile.setLastModified(now - 60_000L))

        val freshFile = File(rootDir, "build/reports/configuration-cache/fresh/configuration-cache-report.html")
        freshFile.parentFile.mkdirs()
        freshFile.writeText(
            wrapCcHtml(
                """
                [
                  {
                    "input": [{"text": "environment variable 'FRESH_HOST_VAR'"}],
                    "trace": [{"kind": "BuildLogic", "location": "build.gradle.kts"}]
                  }
                ]
                """.trimIndent()
            )
        )
        assertTrue(freshFile.setLastModified(now))

        val findings = RewindHermeticityAuditor.ingestConfigurationCacheReports(rootDir, now - 1_000L)
        assertEquals(1, findings.size, "Expected only fresh finding, got: $findings")
        assertTrue(findings.single().detail.contains("FRESH_HOST_VAR"), findings.toString())
    }

    @Test
    fun `passive auditConfigIo ignores stale CC reports and Rewind-origin findings in GradleRunner`(@TempDir tempDir: File) {
        val cleanDir = File(tempDir, "stale-and-self-only").apply { mkdirs() }
        File(cleanDir, "settings.gradle.kts").writeText("rootProject.name = \"stale-and-self-only\"\n")
        File(cleanDir, "cc-fixture.html").writeText(
            wrapCcHtml(
                """
                [
                  {
                    "input": [{"text": "environment variable 'HOST_SECRET_REWIND'"}],
                    "trace": [{"kind": "InitScript", "location": "/tmp/rewind-init.gradle.kts"}]
                  },
                  {
                    "problem": [{"text": "diagnose init problem"}],
                    "trace": [{"kind": "InitScript", "location": "/tmp/rewind-diagnose-init.gradle.kts"}]
                  },
                  {
                    "problem": [{"text": "plugin internal problem"}],
                    "trace": [{"kind": "Plugin", "type": "dev.rewind.gradle.RewindPlugin"}]
                  }
                ]
                """.trimIndent()
            )
        )
        File(cleanDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            tasks.register("writeCcReport") {
                val fixture = layout.projectDirectory.file("cc-fixture.html")
                val ccReportFile = layout.buildDirectory.file("reports/configuration-cache/current/configuration-cache-report.html")
                doLast {
                    ccReportFile.get().asFile.apply {
                        parentFile.mkdirs()
                        writeText(fixture.asFile.readText())
                    }
                }
            }
            """.trimIndent()
        )
        val staleReport = File(cleanDir, "build/reports/configuration-cache/stale/configuration-cache-report.html")
        staleReport.parentFile.mkdirs()
        staleReport.writeText(
            wrapCcHtml(
                """
                [
                  {
                    "input": [{"text": "environment variable 'HOST_SECRET_STALE'"}],
                    "trace": [{"kind": "BuildLogic", "location": "build.gradle.kts"}]
                  }
                ]
                """.trimIndent()
            )
        )
        assertTrue(staleReport.setLastModified(System.currentTimeMillis() - 60_000L))

        try {
            GradleRunner.create()
                .withProjectDir(cleanDir)
                .withPluginClasspath()
                .withArguments(
                    "writeCcReport",
                    "-Prewind.auditConfigIo=true",
                    "-Prewind.failOnHermeticityViolation=true",
                    "-Dorg.gradle.daemon=false",
                    "--max-workers=2"
                )
                .build()
        } catch (e: Throwable) {
            val reportFile = File(cleanDir, "build/reports/rewind/hermeticity-report.json")
            val body = if (reportFile.isFile) reportFile.readText() else "<missing>"
            throw AssertionError("Expected clean build, report=$body", e)
        }

        val cleanReportText = File(cleanDir, "build/reports/rewind/hermeticity-report.json").readText()
        val cleanReport = RewindJson.asObject(RewindJson.parse(cleanReportText))
        assertEquals("clean", RewindJson.asString(cleanReport["status"]), cleanReportText)
        assertTrue(RewindJson.asArray(cleanReport["configIoFindings"]).isEmpty(), cleanReportText)

        // Now verify a current-invocation report with both Rewind-origin and user findings reports ONLY the user finding.
        val mixedDir = File(tempDir, "mixed-findings").apply { mkdirs() }
        File(mixedDir, "settings.gradle.kts").writeText("rootProject.name = \"mixed-findings\"\n")
        File(mixedDir, "cc-fixture.html").writeText(
            wrapCcHtml(
                """
                [
                  {
                    "input": [{"text": "environment variable 'HOST_SECRET_REWIND'"}],
                    "trace": [{"kind": "InitScript", "location": "/tmp/rewind-init.gradle.kts"}]
                  },
                  {
                    "problem": [{"text": "plugin internal problem"}],
                    "trace": [{"kind": "Plugin", "class": "dev.rewind.gradle.RewindPlugin"}]
                  },
                  {
                    "input": [{"text": "environment variable 'DEPLOY_REGION'"}],
                    "trace": [{"kind": "BuildLogic", "location": "build.gradle.kts"}]
                  }
                ]
                """.trimIndent()
            )
        )
        File(mixedDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            tasks.register("writeCcReport") {
                val fixture = layout.projectDirectory.file("cc-fixture.html")
                val ccReportFile = layout.buildDirectory.file("reports/configuration-cache/current/configuration-cache-report.html")
                doLast {
                    ccReportFile.get().asFile.apply {
                        parentFile.mkdirs()
                        writeText(fixture.asFile.readText())
                    }
                }
            }
            """.trimIndent()
        )

        GradleRunner.create()
            .withProjectDir(mixedDir)
            .withPluginClasspath()
            .withArguments(
                "writeCcReport",
                "-Prewind.auditConfigIo=true",
                "-Prewind.failOnHermeticityViolation=true",
                "-Dorg.gradle.daemon=false",
                "--max-workers=2"
            )
            .buildAndFail()

        val mixedReportText = File(mixedDir, "build/reports/rewind/hermeticity-report.json").readText()
        val mixedReport = RewindJson.asObject(RewindJson.parse(mixedReportText))
        assertEquals("violations_found", RewindJson.asString(mixedReport["status"]), mixedReportText)
        val findings = RewindJson.asArray(mixedReport["configIoFindings"]).map { RewindJson.asObject(it) }
        assertEquals(1, findings.size, mixedReportText)
        val detail = RewindJson.asString(findings.single()["detail"]) ?: ""
        assertTrue(detail.contains("DEPLOY_REGION"), mixedReportText)
    }
}
