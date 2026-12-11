"""Starlark macro for packaging Gradle plugin JARs deterministically in Bazel."""

load("@rules_java//java:defs.bzl", "java_test")
load("//bazel/java:mrjar.bzl", "mrjar_shadow")

def _plugin_descriptor_impl(ctx):
    out = ctx.actions.declare_file(ctx.attr.name + ".properties")
    ctx.actions.write(
        output = out,
        content = "implementation-class={}\n".format(ctx.attr.implementation_class),
    )
    return [DefaultInfo(files = depset([out]))]

_plugin_descriptor = rule(
    implementation = _plugin_descriptor_impl,
    attrs = {
        "implementation_class": attr.string(mandatory = True),
    },
)

def gradle_plugin_jar(
        name,
        out,
        plugin_id,
        implementation_class,
        lib,
        extra_files = {},
        visibility = None):
    """Packages a compiled Gradle plugin library + plugin descriptor + embedded resources into a JAR."""
    desc_name = name + "_descriptor"
    _plugin_descriptor(
        name = desc_name,
        implementation_class = implementation_class,
    )
    merged_extra = dict(extra_files)
    merged_extra["META-INF/gradle-plugins/{}.properties".format(plugin_id)] = ":" + desc_name

    mrjar_shadow(
        name = name,
        out = out,
        base = [lib],
        extra_files = merged_extra,
        visibility = visibility,
    )

def gradle_testkit_test(
        name,
        test_class,
        plugin_jar,
        runtime_deps = [],
        data = [],
        size = "enormous",
        tags = [],
        **kwargs):
    """Runs a Gradle TestKit JUnit 5 test class hermetically against Bazel's pinned Gradle 8.12."""
    java_test(
        name = name,
        main_class = "dev.rewind.build.GradleTestKitLauncher",
        use_testrunner = False,
        args = [
            "execute",
            "--select-class=" + test_class,
            "--details=summary",
            "--fail-if-no-tests",
        ],
        jvm_flags = [
            "-Drewind.testkit.pluginJar=$(rootpath %s)" % plugin_jar,
        ],
        data = [
            plugin_jar,
            "@gradle_dist//:gradle_zip",
            "@gradle_dist//:gradle_home",
        ] + data,
        runtime_deps = runtime_deps + [
            "//bazel/gradle:testkit_launcher",
            "@gradle_dist//:gradle_testkit",
            "@maven//:org_junit_jupiter_junit_jupiter_engine",
            "@maven//:org_junit_platform_junit_platform_console",
        ],
        size = size,
        tags = tags,
        **kwargs
    )
