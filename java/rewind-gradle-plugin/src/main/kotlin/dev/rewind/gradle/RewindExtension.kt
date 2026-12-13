package dev.rewind.gradle

import org.gradle.api.GradleException
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.model.ObjectFactory
import org.gradle.api.provider.Property
import javax.inject.Inject

internal data class RewindTierPreset(
    val granularity: String,
    val reuseForks: Boolean,
    val preserveCache: Boolean,
    val autoSeed: Boolean,
    val recordEvents: String
) {
    companion object {
        val FAST = RewindTierPreset(
            granularity = "sync",
            reuseForks = true,
            preserveCache = true,
            autoSeed = true,
            recordEvents = "onFailure"
        )
        val BALANCED = RewindTierPreset(
            granularity = "full",
            reuseForks = true,
            preserveCache = false,
            autoSeed = true,
            recordEvents = "onFailure"
        )
        val COMPREHENSIVE = RewindTierPreset(
            granularity = "full",
            reuseForks = false,
            preserveCache = false,
            autoSeed = false,
            recordEvents = "always"
        )

        fun fromName(name: String): RewindTierPreset = when (name.trim().lowercase()) {
            "fast" -> FAST
            "balanced" -> BALANCED
            "comprehensive" -> COMPREHENSIVE
            else -> throw GradleException(
                "Unknown rewind.tier '$name' (expected 'fast', 'balanced', or 'comprehensive')."
            )
        }
    }
}

internal data class RewindEffectiveSettings(
    val granularity: String,
    val recordEvents: String,
    val reuseForks: Boolean,
    val preserveCache: Boolean,
    val autoSeed: Boolean
)

/**
 * Configuration DSL for `rewind { ... }` in Gradle builds.
 */
abstract class RewindExtension @Inject constructor(objects: ObjectFactory) {
    val seeds: Property<Int> = objects.property(Int::class.java).convention(50)
    /** Parallel `rewindjvm check` worker JVMs (`--jobs`); unset = Gradle's `--max-workers`. */
    val jobs: Property<Int> = objects.property(Int::class.java)
    val strategy: Property<String> = objects.property(String::class.java).convention("pct")
    val depth: Property<Int> = objects.property(Int::class.java).convention(3)
    val maxSteps: Property<Long> = objects.property(Long::class.java).convention(100_000L)
    val timeoutVirtual: Property<String> = objects.property(String::class.java).convention("30s")
    val debug: Property<Boolean> = objects.property(Boolean::class.java).convention(false)
    val keepPassing: Property<Boolean> = objects.property(Boolean::class.java).convention(false)
    val rewindBinary: Property<String> = objects.property(String::class.java).convention("rewindjvm")
    val agentJar: RegularFileProperty = objects.fileProperty()
    val taskOrderSeed: Property<Long> = objects.property(Long::class.java)

    val tier: Property<String> = objects.property(String::class.java)
    val granularity: Property<String> = objects.property(String::class.java).convention(
        tier.map { RewindTierPreset.fromName(it).granularity }.orElse("full")
    )
    val recordEvents: Property<String> = objects.property(String::class.java).convention(
        tier.map { RewindTierPreset.fromName(it).recordEvents }.orElse("always")
    )
    val reuseForks: Property<Boolean> = objects.property(Boolean::class.java).convention(
        tier.map { RewindTierPreset.fromName(it).reuseForks }.orElse(false)
    )
    val preserveCache: Property<Boolean> = objects.property(Boolean::class.java).convention(
        tier.map { RewindTierPreset.fromName(it).preserveCache }.orElse(false)
    )
    val autoSeed: Property<Boolean> = objects.property(Boolean::class.java).convention(
        tier.map { RewindTierPreset.fromName(it).autoSeed }.orElse(false)
    )

    val auditTaskOverlap: Property<Boolean> = objects.property(Boolean::class.java).convention(false)
    val auditOutputs: Property<Boolean> = objects.property(Boolean::class.java).convention(false)
    val auditCache: Property<Boolean> = objects.property(Boolean::class.java).convention(false)
    val auditConfigLeaks: Property<Boolean> = objects.property(Boolean::class.java).convention(false)
    val auditConfigIo: Property<Boolean> = objects.property(Boolean::class.java).convention(false)
    val traceTaskIo: Property<Boolean> = objects.property(Boolean::class.java).convention(false)
    val workerSeed: Property<Long> = objects.property(Long::class.java)
    val explainCache: Property<Boolean> = objects.property(Boolean::class.java).convention(false)
    val failOnHermeticityViolation: Property<Boolean> = objects.property(Boolean::class.java).convention(false)
    val collectionShuffle: Property<Boolean> = objects.property(Boolean::class.java).convention(false)
    val checkStaticMutation: Property<Boolean> = objects.property(Boolean::class.java).convention(false)
    val detectPortLeaks: Property<Boolean> = objects.property(Boolean::class.java).convention(false)
    val detectCheckThenAct: Property<Boolean> = objects.property(Boolean::class.java).convention(false)
    val detectFragileAsserts: Property<Boolean> = objects.property(Boolean::class.java).convention(false)
    val shuffleClasspath: Property<Boolean> = objects.property(Boolean::class.java).convention(false)
    val overlapGateSeed: Property<Long> = objects.property(Long::class.java)
    val offlineTrap: Property<Boolean> = objects.property(Boolean::class.java).convention(false)
    val auditWarmLeaks: Property<Boolean> = objects.property(Boolean::class.java).convention(false)
    val testTask: Property<String> = objects.property(String::class.java)
}
