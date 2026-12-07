pluginManagement {
    includeBuild("../../java")
}

rootProject.name = "jvm-gradle-project"

include(":subproject-a", ":subproject-b")
