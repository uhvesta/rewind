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

tasks.register("produceSharedArtifact") {
    dependsOn(":resetSharedHandoff")
    outputs.upToDateWhen { false }
    doLast {
        val tokenFile = rootProject.layout.buildDirectory.file("shared-handoff/token.txt").get().asFile
        tokenFile.parentFile.mkdirs()
        tokenFile.writeText("artifact-ready\n")
    }
}
