plugins {
    java
    id("dev.rewind.jvm")
}

group = "dev.rewind.examples"
version = "0.1.0"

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

rewind {
    seeds.set(50)
    strategy.set("pct")
    depth.set(3)
}

tasks.test {
    useJUnitPlatform {
        if (!project.hasProperty("rewind.includeBuggy")) {
            excludeTags("buggy")
        }
    }
}

tasks.register("resetSharedHandoff") {
    outputs.upToDateWhen { false }
    doLast {
        val tokenFile = layout.buildDirectory.file("shared-handoff/token.txt").get().asFile
        if (tokenFile.exists()) {
            tokenFile.delete()
        }
    }
}
