"""Public macros for rules_rewind: rewind_java_test, rewind_java_binary, rewind_py_test, rewind_py_binary."""

load("@rules_java//java:defs.bzl", "java_library")
load("@rules_python//python:defs.bzl", "py_library")
load("@rules_shell//shell:sh_binary.bzl", "sh_binary")
load("@rules_shell//shell:sh_test.bzl", "sh_test")
load("//rewind/private:rules.bzl", "rewind_java_runner", "rewind_py_runner")

def _with_cache_tags(raw_tags, no_cache):
    """Return test tags, disabling Bazel caching unless no_cache = False is explicit."""
    tags = list(raw_tags)
    # Build flags (e.g. --@rules_rewind//rewind/config:seeds=100) can raise
    # effective seeds above the static `seeds` attribute during analysis, so
    # caching must stay disabled whenever `no_cache` is omitted (`None`).
    effective_no_cache = True if no_cache == None else no_cache
    if effective_no_cache:
        for tag in ("external", "no-cache"):
            if tag not in tags:
                tags.append(tag)
    return tags

def rewind_java_test(
        name,
        srcs,
        target,
        deps = [],
        data = [],
        seeds = 50,
        seed = 0,
        strategy = "pct",
        depth = 3,
        max_steps = 100000,
        timeout_virtual = "30s",
        keep_passing = 1,
        debug = False,
        junit = False,
        jvm_args = [],
        no_cache = None,
        **kwargs):
    """Deterministic JVM concurrency test driven by rewindjvm."""
    lib_name = name + "_lib"
    runner_name = name + "_runner"

    java_library(
        name = lib_name,
        srcs = srcs,
        deps = deps,
        data = data,
        testonly = True,
        visibility = ["//visibility:private"],
    )

    rewind_java_runner(
        name = runner_name,
        java_target = ":" + lib_name,
        target = target,
        seeds = seeds,
        seed = seed,
        strategy = strategy,
        depth = depth,
        max_steps = max_steps,
        timeout_virtual = timeout_virtual,
        keep_passing = keep_passing,
        debug = debug,
        junit = junit,
        jvm_args = jvm_args,
        is_test = True,
        data = data,
        testonly = True,
        visibility = ["//visibility:private"],
    )

    tags = _with_cache_tags(kwargs.pop("tags", []), no_cache)

    sh_test(
        name = name,
        srcs = [":" + runner_name],
        data = [":" + runner_name] + data,
        tags = tags,
        **kwargs
    )

def rewind_java_binary(
        name,
        srcs,
        target,
        deps = [],
        data = [],
        seed = 0,
        strategy = "pct",
        depth = 3,
        max_steps = 100000,
        timeout_virtual = "30s",
        debug = False,
        junit = False,
        jvm_args = [],
        **kwargs):
    """Deterministic single-seed JVM binary driven by rewindjvm."""
    lib_name = name + "_lib"
    runner_name = name + "_runner"

    java_library(
        name = lib_name,
        srcs = srcs,
        deps = deps,
        data = data,
        visibility = ["//visibility:private"],
    )

    rewind_java_runner(
        name = runner_name,
        java_target = ":" + lib_name,
        target = target,
        seeds = 1,
        seed = seed,
        strategy = strategy,
        depth = depth,
        max_steps = max_steps,
        timeout_virtual = timeout_virtual,
        keep_passing = 1,
        debug = debug,
        junit = junit,
        jvm_args = jvm_args,
        is_test = False,
        data = data,
        visibility = ["//visibility:private"],
    )

    sh_binary(
        name = name,
        srcs = [":" + runner_name],
        data = [":" + runner_name] + data,
        **kwargs
    )

def rewind_py_test(
        name,
        srcs,
        target,
        deps = [],
        data = [],
        imports = ["."],
        seeds = 50,
        seed = 0,
        strategy = "pct",
        depth = 3,
        max_steps = 100000,
        timeout_virtual = "30s",
        keep_passing = 1,
        runner = "auto",
        preempt_on = "line",
        debug = False,
        no_cache = None,
        **kwargs):
    """Deterministic Python concurrency test driven by rewindpy."""
    lib_name = name + "_lib"
    runner_name = name + "_runner"

    py_library(
        name = lib_name,
        srcs = srcs,
        deps = deps,
        data = data,
        imports = imports,
        testonly = True,
        visibility = ["//visibility:private"],
    )

    rewind_py_runner(
        name = runner_name,
        py_target = ":" + lib_name,
        target = target,
        pkg_name = native.package_name(),
        seeds = seeds,
        seed = seed,
        strategy = strategy,
        depth = depth,
        max_steps = max_steps,
        timeout_virtual = timeout_virtual,
        keep_passing = keep_passing,
        runner = runner,
        preempt_on = preempt_on,
        debug = debug,
        is_test = True,
        data = data,
        testonly = True,
        visibility = ["//visibility:private"],
    )

    tags = _with_cache_tags(kwargs.pop("tags", []), no_cache)

    sh_test(
        name = name,
        srcs = [":" + runner_name],
        data = [":" + runner_name] + data,
        tags = tags,
        **kwargs
    )

def rewind_py_binary(
        name,
        srcs,
        target,
        deps = [],
        data = [],
        imports = ["."],
        seed = 0,
        strategy = "pct",
        depth = 3,
        max_steps = 100000,
        timeout_virtual = "30s",
        runner = "auto",
        preempt_on = "line",
        debug = False,
        **kwargs):
    """Deterministic single-seed Python binary driven by rewindpy."""
    lib_name = name + "_lib"
    runner_name = name + "_runner"

    py_library(
        name = lib_name,
        srcs = srcs,
        deps = deps,
        data = data,
        imports = imports,
        visibility = ["//visibility:private"],
    )

    rewind_py_runner(
        name = runner_name,
        py_target = ":" + lib_name,
        target = target,
        pkg_name = native.package_name(),
        seeds = 1,
        seed = seed,
        strategy = strategy,
        depth = depth,
        max_steps = max_steps,
        timeout_virtual = timeout_virtual,
        keep_passing = 1,
        runner = runner,
        preempt_on = preempt_on,
        debug = debug,
        is_test = False,
        data = data,
        visibility = ["//visibility:private"],
    )

    sh_binary(
        name = name,
        srcs = [":" + runner_name],
        data = [":" + runner_name] + data,
        **kwargs
    )
