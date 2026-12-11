"""Hermetic Gradle distribution repository rule for compiling and testing Gradle plugins in Bazel."""

def _gradle_dist_repo_impl(rctx):
    version = rctx.attr.version
    zip_name = "gradle-{}-bin.zip".format(version)
    url = "https://services.gradle.org/distributions/{}".format(zip_name)

    rctx.download(
        url = url,
        output = zip_name,
        sha256 = rctx.attr.sha256,
    )
    rctx.extract(
        archive = zip_name,
        output = "dist",
    )

    rctx.file(
        "BUILD.bazel",
        content = """load("@rules_java//java:defs.bzl", "java_import")

package(default_visibility = ["//visibility:public"])

exports_files(["{zip_name}"])

# Gradle API + core + plugin JARs for compiling Gradle plugins with rules_kotlin / rules_java.
# Excludes kotlin-stdlib/kotlin-reflect/kotlin-compiler so rules_kotlin's toolchain stdlib is used cleanly.
java_import(
    name = "gradle_api",
    jars = glob(
        [
            "dist/gradle-{version}/lib/*.jar",
            "dist/gradle-{version}/lib/plugins/*.jar",
        ],
        exclude = [
            "dist/gradle-{version}/lib/kotlin-stdlib*.jar",
            "dist/gradle-{version}/lib/kotlin-reflect*.jar",
            "dist/gradle-{version}/lib/kotlin-compiler*.jar",
            "dist/gradle-{version}/lib/kotlin-daemon*.jar",
            "dist/gradle-{version}/lib/kotlin-script*.jar",
            "dist/gradle-{version}/lib/kotlin-sam-with-receiver*.jar",
            "dist/gradle-{version}/lib/kotlin-assignment-compiler*.jar",
            "dist/gradle-{version}/lib/junit-*.jar",
            "dist/gradle-{version}/lib/plugins/junit-*.jar",
        ],
    ),
)

# Full Gradle distribution + TestKit JARs for running GradleRunner tests.
java_import(
    name = "gradle_testkit",
    jars = glob([
        "dist/gradle-{version}/lib/plugins/gradle-test-kit-*.jar",
        "dist/gradle-{version}/lib/gradle-tooling-api-*.jar",
    ]),
    deps = [":gradle_api"],
)

filegroup(
    name = "gradle_zip",
    srcs = ["{zip_name}"],
)

# Full extracted Gradle home (including bin/gradle) so TestKit child Gradle spawns work in Linux sandboxes.
filegroup(
    name = "gradle_home",
    srcs = glob(["dist/gradle-{version}/**"]),
)
""".format(version = version, zip_name = zip_name),
    )

_gradle_dist_repo = repository_rule(
    implementation = _gradle_dist_repo_impl,
    attrs = {
        "version": attr.string(mandatory = True),
        "sha256": attr.string(mandatory = True),
    },
)

_dist_tag = tag_class(
    attrs = {
        "name": attr.string(default = "gradle_dist"),
        "version": attr.string(mandatory = True),
        "sha256": attr.string(mandatory = True),
    },
)

def _gradle_dist_ext_impl(mctx):
    for mod in mctx.modules:
        for tag in mod.tags.distribution:
            _gradle_dist_repo(
                name = tag.name,
                version = tag.version,
                sha256 = tag.sha256,
            )

gradle_dist = module_extension(
    implementation = _gradle_dist_ext_impl,
    tag_classes = {"distribution": _dist_tag},
)
