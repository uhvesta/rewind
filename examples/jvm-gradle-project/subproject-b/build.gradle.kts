plugins {
    java
}

java {
    toolchain {
        languageVersion.set(JavaLanguageVersion.of(17))
    }
}

repositories {
    mavenCentral()
}

dependencies {
    testImplementation("org.junit.jupiter:junit-jupiter:5.11.3")
    testRuntimeOnly("org.junit.platform:junit-platform-launcher")
}

tasks.test {
    useJUnitPlatform()
}

tasks.register("consumeSharedArtifact") {
    dependsOn(":resetSharedHandoff")
    outputs.upToDateWhen { false }
    doLast {
        val tokenFile = rootProject.layout.buildDirectory.file("shared-handoff/token.txt").get().asFile
        if (!tokenFile.isFile) {
            throw GradleException("Missing shared-handoff/token.txt — undeclared dependency on :subproject-a:produceSharedArtifact!")
        }
        logger.lifecycle("Consumed shared handoff token: ${tokenFile.readText().trim()}")
    }
}

tasks.register("consumeSharedArtifactFixed") {
    dependsOn(":resetSharedHandoff", ":subproject-a:produceSharedArtifact")
    outputs.upToDateWhen { false }
    doLast {
        val tokenFile = rootProject.layout.buildDirectory.file("shared-handoff/token.txt").get().asFile
        if (!tokenFile.isFile) {
            throw GradleException("Missing shared-handoff/token.txt — undeclared dependency on :subproject-a:produceSharedArtifact!")
        }
        logger.lifecycle("Consumed shared handoff token (fixed): ${tokenFile.readText().trim()}")
    }
}
