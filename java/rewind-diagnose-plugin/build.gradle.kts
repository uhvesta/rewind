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
        create("rewindDiagnose") {
            id = "dev.rewind.diagnose"
            implementationClass = "dev.rewind.diagnose.RewindDiagnosePlugin"
            displayName = "RewindJVM Build & Test Diagnose Plugin"
            description = "Zero-overhead structured failure report plugin for Gradle builds and tests."
        }
    }
}
