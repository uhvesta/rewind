import org.gradle.api.attributes.java.TargetJvmVersion

plugins {
    `java-library`
    id("com.gradleup.shadow") version "8.3.6"
}

java {
    toolchain {
        languageVersion.set(JavaLanguageVersion.of(17))
    }
}

val java9 by sourceSets.creating {
    java.srcDir("src/main/java9")
}

val java11 by sourceSets.creating {
    java.srcDir("src/main/java11")
}

sourceSets.named("test") {
    compileClasspath = java11.output + java9.output + compileClasspath
    runtimeClasspath = java11.output + java9.output + runtimeClasspath
}

tasks.withType<JavaCompile>().configureEach {
    if (name == "compileJava") {
        options.release.set(8)
    } else if (name == "compileJava9Java") {
        dependsOn(tasks.compileJava)
        options.release.set(9)
        classpath = sourceSets.main.get().output + sourceSets.main.get().compileClasspath
    } else if (name == "compileJava11Java") {
        dependsOn(tasks.compileJava)
        options.release.set(11)
        classpath = sourceSets.main.get().output + sourceSets.main.get().compileClasspath
    }
}

configurations.named("compileClasspath") {
    attributes {
        attribute(TargetJvmVersion.TARGET_JVM_VERSION_ATTRIBUTE, 11)
    }
}

dependencies {
    implementation("org.ow2.asm:asm:9.8")
    implementation("org.ow2.asm:asm-commons:9.8")
    implementation("org.ow2.asm:asm-tree:9.8")

    compileOnly("org.junit.jupiter:junit-jupiter-api:5.11.3")
    compileOnly("org.junit.platform:junit-platform-launcher:1.11.3")
    compileOnly("junit:junit:4.13.2")
    compileOnly("org.testng:testng:7.10.2")

    testImplementation("org.junit.jupiter:junit-jupiter:5.11.3")
    testImplementation("junit:junit:4.13.2")
    testImplementation("org.testng:testng:7.10.2")
    testImplementation("org.junit.platform:junit-platform-launcher:1.11.3")
}

tasks.jar {
    into("META-INF/versions/9") {
        from(java9.output)
    }
    into("META-INF/versions/11") {
        from(java11.output)
    }
    manifest {
        attributes(
            "Premain-Class" to "dev.rewind.agent.RewindAgent",
            "Can-Redefine-Classes" to "false",
            "Can-Retransform-Classes" to "false",
            "Multi-Release" to "true"
        )
    }
}

tasks.shadowJar {
    archiveBaseName.set("rewind-agent")
    archiveVersion.set("")
    archiveClassifier.set("all")
    into("META-INF/versions/9") {
        from(java9.output)
    }
    into("META-INF/versions/11") {
        from(java11.output)
    }
    exclude("dev/rewind/junit/**")
    exclude("META-INF/services/org.junit.jupiter.api.extension.Extension")
    relocate("org.objectweb.asm", "dev.rewind.shaded.asm")
    manifest {
        attributes(
            "Premain-Class" to "dev.rewind.agent.RewindAgent",
            "Can-Redefine-Classes" to "false",
            "Can-Retransform-Classes" to "false",
            "Multi-Release" to "true"
        )
    }
}

val junitJar by tasks.registering(Jar::class) {
    dependsOn(tasks.classes)
    archiveBaseName.set("rewind-junit")
    archiveVersion.set("")
    archiveClassifier.set("")
    from(sourceSets.main.get().output) {
        include("dev/rewind/junit/**")
        include("dev/rewind/junit4/**")
        include("META-INF/services/org.junit.jupiter.api.extension.Extension")
    }
}

tasks.build {
    dependsOn(tasks.shadowJar, junitJar)
}

tasks.test {
    dependsOn(tasks.shadowJar)
    useJUnitPlatform()
}
