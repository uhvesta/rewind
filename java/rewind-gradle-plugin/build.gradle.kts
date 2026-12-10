plugins {
    `kotlin-dsl`
}

java {
    toolchain {
        languageVersion.set(JavaLanguageVersion.of(17))
    }
}

dependencies {
    testImplementation("org.junit.jupiter:junit-jupiter:5.11.3")
    testRuntimeOnly("org.junit.platform:junit-platform-launcher")
}

tasks.test {
    useJUnitPlatform()
}

gradlePlugin {
    plugins {
        create("rewindJvm") {
            id = "dev.rewind.jvm"
            implementationClass = "dev.rewind.gradle.RewindPlugin"
            displayName = "RewindJVM Deterministic Concurrency Plugin"
            description = "Deterministic concurrency testing (Level 1) and task order randomization (Level 2)."
        }
    }
}

val tracerSourceSet by sourceSets.creating {
    java.srcDir("src/tracer/java")
}

val tracerJar by tasks.registering(Jar::class) {
    archiveFileName.set("rewind-io-tracer.jar")
    from(tracerSourceSet.output)
    isPreserveFileTimestamps = false
    isReproducibleFileOrder = true
}

tasks.processResources {
    val shadowJarTask = project(":rewind-agent").tasks.named("shadowJar")
    val junitJarTask = project(":rewind-agent").tasks.named("junitJar")
    dependsOn(shadowJarTask, junitJarTask, tracerJar)
    from(shadowJarTask.map { it.outputs.files }) {
        into("")
        rename { "rewind-agent-all.jar" }
    }
    from(junitJarTask.map { it.outputs.files }) {
        into("")
        rename { "rewind-junit.jar" }
    }
    from(tracerJar.map { it.archiveFile }) {
        into("")
        rename { "rewind-io-tracer.jar" }
    }
}
