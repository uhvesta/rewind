package dev.rewind.gradle

import org.gradle.api.file.RegularFileProperty
import org.gradle.api.model.ObjectFactory
import org.gradle.api.provider.Property
import javax.inject.Inject

/**
 * Configuration DSL for `rewind { ... }` in Gradle builds.
 */
abstract class RewindExtension @Inject constructor(objects: ObjectFactory) {
    val seeds: Property<Int> = objects.property(Int::class.java).convention(50)
    val strategy: Property<String> = objects.property(String::class.java).convention("pct")
    val depth: Property<Int> = objects.property(Int::class.java).convention(3)
    val maxSteps: Property<Long> = objects.property(Long::class.java).convention(100_000L)
    val timeoutVirtual: Property<String> = objects.property(String::class.java).convention("30s")
    val debug: Property<Boolean> = objects.property(Boolean::class.java).convention(false)
    val keepPassing: Property<Boolean> = objects.property(Boolean::class.java).convention(false)
    val rewindBinary: Property<String> = objects.property(String::class.java).convention("rewindjvm")
    val agentJar: RegularFileProperty = objects.fileProperty()
    val taskOrderSeed: Property<Long> = objects.property(Long::class.java)
}
