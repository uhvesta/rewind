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
        classpath = sourceSets.main.get().output.classesDirs + sourceSets.main.get().compileClasspath
    } else if (name == "compileJava11Java") {
        dependsOn(tasks.compileJava)
        options.release.set(11)
        classpath = sourceSets.main.get().output.classesDirs + sourceSets.main.get().compileClasspath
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
    testImplementation("org.jacoco:org.jacoco.agent:0.8.12")
    testImplementation("org.jacoco:org.jacoco.core:0.8.12")
    testImplementation("org.mockito:mockito-core:5.16.1")
    testImplementation("org.apache.logging.log4j:log4j-api:2.26.1")
    testImplementation("org.apache.logging.log4j:log4j-core:2.26.1")
    testImplementation("org.apache.logging.log4j:log4j-slf4j2-impl:2.26.1")
}

val rewindRtClassListDir = layout.buildDirectory.dir("generated/rewind-rt-resources")

val generateRewindRtClassList by tasks.registering {
    dependsOn(tasks.compileJava, tasks.named("compileJava9Java"), tasks.named("compileJava11Java"))
    val classDirs = listOf(
        sourceSets.main.get().output.classesDirs,
        java9.output.classesDirs,
        java11.output.classesDirs
    )
    inputs.files(classDirs)
    outputs.dir(rewindRtClassListDir)
    doLast {
        val outDir = rewindRtClassListDir.get().asFile
        val outFile = outDir.resolve("META-INF/rewind-rt-classes.txt")
        outFile.parentFile.mkdirs()
        val classNames = sortedSetOf<String>()
        for (dirs in classDirs) {
            for (root in dirs.files) {
                val rtRoot = root.resolve("dev/rewind/rt")
                if (!rtRoot.exists()) continue
                rtRoot.walkTopDown()
                    .filter { it.isFile && it.name.endsWith(".class") && it.name != "module-info.class" }
                    .forEach { file ->
                        val rel = file.relativeTo(root).invariantSeparatorsPath
                        if (rel.startsWith("dev/rewind/rt/") && rel.endsWith(".class")) {
                            classNames.add(rel.removeSuffix(".class").replace('/', '.'))
                        }
                    }
            }
        }
        outFile.writeText(
            if (classNames.isEmpty()) "" else classNames.joinToString("\n") + "\n",
            Charsets.UTF_8
        )
    }
}

tasks.processResources {
    from(generateRewindRtClassList)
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
    // RewindExtension ships in the agent (without its service file) so the Jupiter auto-session hook can
    // register it under agent-only launches (rewind bazel-wrap). The profile listener stays out: the Gradle
    // plugin probes the system class loader for it to decide whether rewind-junit.jar must be appended.
    exclude("dev/rewind/junit/RewindProfileTestExecutionListener*")
    exclude("META-INF/services/org.junit.jupiter.api.extension.Extension")
    exclude("META-INF/services/org.junit.platform.launcher.TestExecutionListener")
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
        include("META-INF/services/org.junit.platform.launcher.TestExecutionListener")
    }
}

tasks.build {
    dependsOn(tasks.shadowJar, junitJar)
}

tasks.test {
    dependsOn(tasks.shadowJar, junitJar)
    useJUnitPlatform()
    systemProperty("junit.jupiter.execution.timeout.default", "90 s")
    testLogging {
        events("started", "failed", "skipped")
        exceptionFormat = org.gradle.api.tasks.testing.logging.TestExceptionFormat.FULL
    }
}
