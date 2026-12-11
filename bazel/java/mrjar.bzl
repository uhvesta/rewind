"""Deterministic multi-release JAR (MRJAR) + ASM shading and JUnit 5 test rules."""

load("@rules_java//java:defs.bzl", "JavaInfo", "java_test")

def _collect_jars(target):
    if JavaInfo in target:
        return target[JavaInfo].runtime_output_jars
    return target.files.to_list()

def _mrjar_shadow_impl(ctx):
    out = ctx.outputs.out
    args = ctx.actions.args()
    args.add("--output", out.path)

    inputs = []
    for t in ctx.attr.base:
        for f in _collect_jars(t):
            inputs.append(f)
            args.add("--base", f.path)

    for ver, t in ctx.attr.versioned_jars.items():
        for f in _collect_jars(t):
            inputs.append(f)
            args.add("--versioned", "{}={}".format(ver, f.path))

    for t in ctx.attr.merge_jars:
        for f in _collect_jars(t):
            inputs.append(f)
            args.add("--merge", f.path)

    for src, dst in ctx.attr.relocations.items():
        args.add("--relocate", "{}={}".format(src, dst))

    for exc in ctx.attr.excludes:
        args.add("--exclude", exc)

    for inc in ctx.attr.includes:
        args.add("--include", inc)

    for k, v in ctx.attr.manifest_entries.items():
        args.add("--manifest", "{}={}".format(k, v))

    for path_in_jar, t in ctx.attr.extra_files.items():
        files = t.files.to_list()
        if len(files) != 1:
            fail("extra_files entry {} must resolve to exactly 1 file, got {}".format(path_in_jar, len(files)))
        f = files[0]
        inputs.append(f)
        args.add("--extra-file", "{}={}".format(path_in_jar, f.path))

    if ctx.attr.rt_class_list_prefix:
        args.add("--rt-class-list-prefix", ctx.attr.rt_class_list_prefix)

    ctx.actions.run(
        outputs = [out],
        inputs = inputs,
        executable = ctx.executable._packager,
        arguments = [args],
        mnemonic = "MrjarShadow",
        progress_message = "Packaging MRJAR %s" % out.short_path,
    )

    return [
        DefaultInfo(files = depset([out])),
    ]

mrjar_shadow = rule(
    implementation = _mrjar_shadow_impl,
    attrs = {
        "out": attr.output(mandatory = True),
        "base": attr.label_list(allow_files = [".jar"]),
        "versioned_jars": attr.string_keyed_label_dict(allow_files = [".jar"]),
        "merge_jars": attr.label_list(allow_files = [".jar"]),
        "relocations": attr.string_dict(),
        "excludes": attr.string_list(),
        "includes": attr.string_list(),
        "manifest_entries": attr.string_dict(),
        "extra_files": attr.string_keyed_label_dict(allow_files = True),
        "rt_class_list_prefix": attr.string(),
        "_packager": attr.label(
            default = Label("//bazel/java:mrjar_packager"),
            executable = True,
            cfg = "exec",
        ),
    },
)

def junit5_test(
        name,
        test_class,
        runtime_deps = [],
        data = [],
        jvm_flags = [],
        env = {},
        size = "medium",
        timeout = None,
        tags = [],
        **kwargs):
    """Runs a JUnit 5 test class via ConsoleLauncher."""
    java_test(
        name = name,
        main_class = "org.junit.platform.console.ConsoleLauncher",
        use_testrunner = False,
        args = [
            "execute",
            "--select-class=" + test_class,
            "--details=summary",
            "--fail-if-no-tests",
        ],
        runtime_deps = runtime_deps + [
            "@maven//:org_junit_platform_junit_platform_console",
        ],
        data = data,
        jvm_flags = jvm_flags,
        env = env,
        size = size,
        timeout = timeout,
        tags = tags,
        **kwargs
    )
