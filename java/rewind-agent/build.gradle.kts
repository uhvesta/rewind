plugins {
    `java-library`
    id("com.gradleup.shadow") version "8.3.6"
}

java {
    toolchain {
        languageVersion.set(JavaLanguageVersion.of(17))
    }
}

tasks.withType<JavaCompile>().configureEach {
    if (name == "compileJava") {
        options.release.set(11)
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
    manifest {
        attributes(
            "Premain-Class" to "dev.rewind.agent.RewindAgent",
            "Can-Redefine-Classes" to "false",
            "Can-Retransform-Classes" to "false"
        )
    }
}

tasks.shadowJar {
    archiveBaseName.set("rewind-agent")
    archiveVersion.set("")
    archiveClassifier.set("all")
    exclude("dev/rewind/junit/**")
    exclude("META-INF/services/org.junit.jupiter.api.extension.Extension")
    relocate("org.objectweb.asm", "dev.rewind.shaded.asm")
    manifest {
        attributes(
            "Premain-Class" to "dev.rewind.agent.RewindAgent",
            "Can-Redefine-Classes" to "false",
            "Can-Retransform-Classes" to "false"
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
    useJUnitPlatform()
}
