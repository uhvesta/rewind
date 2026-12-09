package dev.rewind.diagnose

import org.gradle.api.Plugin
import org.gradle.api.Project
import org.gradle.api.file.Directory
import org.gradle.api.provider.Provider
import org.gradle.api.tasks.testing.Test
import org.gradle.api.tasks.testing.TestDescriptor
import org.gradle.api.tasks.testing.TestListener
import org.gradle.api.tasks.testing.TestResult
import org.gradle.build.event.BuildEventsListenerRegistry
import javax.inject.Inject

/**
 * Standalone, zero-overhead Gradle plugin `dev.rewind.diagnose` that captures task and test
 * failures into `build/reports/rewind/failure-report.json` without touching task caching,
 * JVM args, fork settings, or execution order.
 */
abstract class RewindDiagnosePlugin @Inject constructor(
    private val listenerRegistry: BuildEventsListenerRegistry
) : Plugin<Project> {

    override fun apply(project: Project) {
        val rootProjectDir = runCatching { project.isolated.rootProject.projectDirectory }
            .getOrElse { project.rootProject.layout.projectDirectory }
        val outputFile = rootProjectDir.file("build/reports/rewind/failure-report.json")
        val taskOrderSeedProvider = project.providers.gradleProperty("rewind.taskOrderSeed")
            .orElse(project.providers.systemProperty("rewind.taskOrderSeed"))
        val rewindSeedProvider = project.providers.gradleProperty("rewind.seed")
            .orElse(project.providers.systemProperty("rewind.seed"))

        val serviceProvider = project.gradle.sharedServices.registerIfAbsent(
            SERVICE_NAME,
            RewindDiagnoseService::class.java
        ) {
            parameters.outputFile.set(outputFile)
            parameters.gradleVersion.set(project.gradle.gradleVersion)
            parameters.javaVersion.set(System.getProperty("java.version").orEmpty())
            parameters.taskOrderSeed.set(taskOrderSeedProvider)
            parameters.rewindSeed.set(rewindSeedProvider)
        }

        listenerRegistry.onTaskCompletion(serviceProvider)

        project.tasks.withType(Test::class.java).configureEach {
            usesService(serviceProvider)
            val taskPath = path
            val junitXmlDirProvider = reports.junitXml.outputLocation
            addTestListener(DiagnoseTestListener(serviceProvider, taskPath, junitXmlDirProvider))
        }
    }

    private class DiagnoseTestListener(
        private val serviceProvider: Provider<RewindDiagnoseService>,
        private val taskPath: String,
        private val junitXmlDirProvider: Provider<Directory>
    ) : TestListener {
        override fun beforeSuite(suite: TestDescriptor) {}
        override fun afterSuite(suite: TestDescriptor, result: TestResult) {}
        override fun beforeTest(testDescriptor: TestDescriptor) {}

        override fun afterTest(testDescriptor: TestDescriptor, result: TestResult) {
            if (result.resultType != TestResult.ResultType.FAILURE) {
                return
            }
            val failure = result.failures.firstOrNull()
            val rawThrowable = failure?.rawFailure ?: result.exceptions.firstOrNull()
            val exceptionClass = failure?.details?.className?.takeIf { it.isNotBlank() }
                ?: extractExceptionClassName(rawThrowable)
            val message = failure?.details?.message ?: rawThrowable?.message
            val stackTraceTop = extractStackTraceTop(rawThrowable, failure?.details?.stacktrace)
            val methodName = testDescriptor.name.substringBefore('(').trim().ifEmpty { testDescriptor.name }
            val junitXmlDir = junitXmlDirProvider.orNull?.asFile

            serviceProvider.get().recordFailedTest(
                taskPath = taskPath,
                className = testDescriptor.className,
                methodName = methodName,
                exceptionClass = exceptionClass,
                message = message,
                stackTraceTop = stackTraceTop,
                junitXmlDir = junitXmlDir
            )
        }
    }

    internal companion object {
        internal const val SERVICE_NAME = "rewindDiagnoseService"
        private const val MAX_STACK_FRAMES = 20

        internal fun extractExceptionClassName(throwable: Throwable?): String? {
            if (throwable == null) return null
            val rawName = throwable.javaClass.name
            if (rawName.startsWith("org.gradle.internal.serialize.Placeholder")) {
                val original = runCatching {
                    throwable.javaClass.getMethod("getExceptionClassName").invoke(throwable) as? String
                }.getOrNull()
                if (!original.isNullOrBlank()) {
                    return original
                }
            }
            return rawName
        }

        internal fun extractStackTraceTop(throwable: Throwable?, formattedStacktrace: String?): List<String> {
            val frames = throwable?.stackTrace
            if (frames != null && frames.isNotEmpty()) {
                return frames.take(MAX_STACK_FRAMES).map { it.toString() }
            }
            if (formattedStacktrace.isNullOrBlank()) {
                return emptyList()
            }
            val parsed = formattedStacktrace
                .lineSequence()
                .map { it.trim() }
                .filter { it.startsWith("at ") }
                .map { it.removePrefix("at ").trim() }
                .take(MAX_STACK_FRAMES)
                .toList()
            if (parsed.isNotEmpty()) {
                return parsed
            }
            return formattedStacktrace
                .lineSequence()
                .map { it.trim() }
                .filter { it.isNotEmpty() }
                .take(MAX_STACK_FRAMES)
                .toList()
        }
    }
}
