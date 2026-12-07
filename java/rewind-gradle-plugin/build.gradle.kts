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

tasks.processResources {
    val shadowJarTask = project(":rewind-agent").tasks.named("shadowJar")
    val junitJarTask = project(":rewind-agent").tasks.named("junitJar")
    dependsOn(shadowJarTask, junitJarTask)
    from(shadowJarTask.map { it.outputs.files }) {
        into("")
        rename { "rewind-agent-all.jar" }
    }
    from(junitJarTask.map { it.outputs.files }) {
        into("")
        rename { "rewind-junit.jar" }
    }
}
