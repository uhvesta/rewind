"""Private Starlark runner rules for rules_rewind."""

load("@bazel_skylib//rules:common_settings.bzl", "BuildSettingInfo")
load("@rules_java//java:defs.bzl", "JavaInfo", "java_common")
load("@rules_python//python:defs.bzl", "PyInfo")

def _sh_quote(s):
    return "'" + s.replace("'", "'\"'\"'") + "'"

def _rlocation_path(f, workspace_name):
    if f.short_path.startswith("../"):
        return f.short_path[3:]
    return workspace_name + "/" + f.short_path

def _resolve_effective_config(ctx):
    enabled = ctx.attr._rewind_enabled[BuildSettingInfo].value
    flag_seeds = ctx.attr._flag_seeds[BuildSettingInfo].value
    flag_strategy = ctx.attr._flag_strategy[BuildSettingInfo].value
    flag_depth = ctx.attr._flag_depth[BuildSettingInfo].value

    if flag_seeds < 0:
        fail("--@rules_rewind//rewind/config:seeds must be >= 0 (got {})".format(flag_seeds))
    if ctx.attr.seeds <= 0:
        fail("seeds on {} must be > 0 (got {})".format(ctx.label, ctx.attr.seeds))

    if flag_seeds > 0:
        effective_seeds = flag_seeds
    elif ctx.attr.is_test and not enabled:
        effective_seeds = 1
    else:
        effective_seeds = ctx.attr.seeds

    if effective_seeds <= 0:
        fail("effective seeds on {} must be > 0 (got {})".format(ctx.label, effective_seeds))

    effective_strategy = flag_strategy if flag_strategy else ctx.attr.strategy
    effective_depth = flag_depth if flag_depth > 0 else ctx.attr.depth

    return struct(
        seeds = effective_seeds,
        strategy = effective_strategy,
        depth = effective_depth,
    )

def _resolve_java_runtime_executable(ctx, java_runtime):
    if java_runtime == None:
        fail("Unable to resolve Java runtime from toolchain @bazel_tools//tools/jdk:runtime_toolchain_type on {}".format(ctx.label))

    java_bin_rloc = ""
    java_bin_abs = ""
    for f in java_runtime.files.to_list():
        if f.basename in ("java", "java.exe") and (f.dirname.endswith("/bin") or f.dirname == "bin"):
            java_bin_rloc = _rlocation_path(f, ctx.workspace_name)
            break

    if not java_bin_rloc:
        exec_path = getattr(java_runtime, "java_executable_exec_path", "") or ""
        runfiles_path = getattr(java_runtime, "java_executable_runfiles_path", "") or ""
        if exec_path.startswith("/"):
            java_bin_abs = exec_path
        elif runfiles_path.startswith("/"):
            java_bin_abs = runfiles_path
        elif runfiles_path.startswith("../"):
            java_bin_rloc = runfiles_path[3:]
        elif runfiles_path:
            java_bin_rloc = ctx.workspace_name + "/" + runfiles_path
        elif exec_path:
            fail("Java runtime on {} provides exec path '{}' without runfiles or absolute path".format(ctx.label, exec_path))

    if not java_bin_rloc and not java_bin_abs:
        fail("Unable to resolve Java runtime executable from toolchain on {}".format(ctx.label))

    return java_bin_rloc, java_bin_abs

def _rewind_java_runner_impl(ctx):
    cfg = _resolve_effective_config(ctx)
    java_info = ctx.attr.java_target[JavaInfo]
    jars = java_info.transitive_runtime_jars.to_list()
    cp_rlocations = [_rlocation_path(j, ctx.workspace_name) for j in jars]

    java_runtime = ctx.toolchains["@bazel_tools//tools/jdk:runtime_toolchain_type"].java_runtime
    java_bin_rloc, java_bin_abs = _resolve_java_runtime_executable(ctx, java_runtime)

    out_sh = ctx.actions.declare_file(ctx.label.name + ".sh")
    ctx.actions.expand_template(
        template = ctx.file._template,
        output = out_sh,
        is_executable = True,
        substitutions = {
            "%%REWINDJVM_RLOCATION%%": _sh_quote(_rlocation_path(ctx.file._rewindjvm, ctx.workspace_name)),
            "%%AGENT_JAR_RLOCATION%%": _sh_quote(_rlocation_path(ctx.file._agent_jar, ctx.workspace_name)),
            "%%JAVA_BIN_RLOCATION%%": _sh_quote(java_bin_rloc),
            "%%JAVA_BIN_ABS%%": _sh_quote(java_bin_abs),
            "%%CLASSPATH_RLOCATIONS%%": " ".join([_sh_quote(p) for p in cp_rlocations]),
            "%%TARGET%%": _sh_quote(ctx.attr.target),
            "%%SEEDS%%": str(cfg.seeds),
            "%%SEED%%": str(ctx.attr.seed),
            "%%STRATEGY%%": _sh_quote(cfg.strategy),
            "%%DEPTH%%": str(cfg.depth),
            "%%MAX_STEPS%%": str(ctx.attr.max_steps),
            "%%TIMEOUT_VIRTUAL%%": _sh_quote(ctx.attr.timeout_virtual),
            "%%KEEP_PASSING%%": str(ctx.attr.keep_passing),
            "%%DEBUG%%": "true" if ctx.attr.debug else "false",
            "%%JUNIT%%": "true" if ctx.attr.junit else "false",
            "%%JVM_ARGS%%": " ".join([_sh_quote(a) for a in ctx.attr.jvm_args]),
        },
    )

    runfiles = ctx.runfiles(
        files = [out_sh, ctx.file._rewindjvm, ctx.file._agent_jar] + jars,
        transitive_files = java_runtime.files,
    )
    runfiles = runfiles.merge(ctx.attr.java_target[DefaultInfo].default_runfiles)
    for d in ctx.attr.data:
        runfiles = runfiles.merge(d[DefaultInfo].default_runfiles)
        runfiles = runfiles.merge(ctx.runfiles(transitive_files = d[DefaultInfo].files))

    return [DefaultInfo(
        files = depset([out_sh]),
        executable = out_sh,
        runfiles = runfiles,
    )]

rewind_java_runner = rule(
    implementation = _rewind_java_runner_impl,
    attrs = {
        "java_target": attr.label(mandatory = True, providers = [JavaInfo]),
        "target": attr.string(mandatory = True),
        "seeds": attr.int(default = 50),
        "seed": attr.int(default = 0),
        "strategy": attr.string(default = "pct"),
        "depth": attr.int(default = 3),
        "max_steps": attr.int(default = 100000),
        "timeout_virtual": attr.string(default = "30s"),
        "keep_passing": attr.int(default = 1),
        "debug": attr.bool(default = False),
        "junit": attr.bool(default = False),
        "jvm_args": attr.string_list(default = []),
        "is_test": attr.bool(default = True),
        "data": attr.label_list(allow_files = True, default = []),
        "_template": attr.label(
            default = Label("//rewind/private:java_runner.sh.tpl"),
            allow_single_file = True,
        ),
        "_rewindjvm": attr.label(
            default = Label("@rewind_tools//:rewindjvm"),
            allow_single_file = True,
            executable = True,
            cfg = "exec",
        ),
        "_agent_jar": attr.label(
            default = Label("@rewind_tools//:rewind-agent-all.jar"),
            allow_single_file = True,
        ),
        "_rewind_enabled": attr.label(default = Label("//rewind/config:enabled")),
        "_flag_seeds": attr.label(default = Label("//rewind/config:seeds")),
        "_flag_strategy": attr.label(default = Label("//rewind/config:strategy")),
        "_flag_depth": attr.label(default = Label("//rewind/config:depth")),
    },
    toolchains = ["@bazel_tools//tools/jdk:runtime_toolchain_type"],
)

def _strip_curdir_prefix(path):
    p = path
    for _ in range(16):
        if p.startswith("./"):
            p = p[2:]
            for _ in range(16):
                if p.startswith("/"):
                    p = p[1:]
                else:
                    break
        else:
            break
    return p

def _resolve_py_target(ctx, pkg_name, py_info):
    raw_target = ctx.attr.target
    if raw_target.startswith("//"):
        stripped = raw_target[2:]
        if stripped.startswith(":"):
            stripped = stripped[1:]
        return struct(
            target = stripped,
            workspace_qualified = True,
            pre_resolved = True,
        )
    if raw_target.startswith("/"):
        return struct(
            target = raw_target,
            workspace_qualified = True,
            pre_resolved = True,
        )

    if "::" in raw_target:
        idx = raw_target.find("::")
        raw_file = raw_target[:idx]
        suffix = raw_target[idx:]
    else:
        raw_file = raw_target
        suffix = ""

    target_file = _strip_curdir_prefix(raw_file)
    if not pkg_name:
        return struct(
            target = target_file + suffix,
            workspace_qualified = False,
            pre_resolved = True,
        )

    known_paths = {}
    for f in py_info.transitive_sources.to_list():
        known_paths[f.short_path] = True
    for f in ctx.attr.py_target[DefaultInfo].files.to_list():
        known_paths[f.short_path] = True
    for f in ctx.files.data:
        known_paths[f.short_path] = True

    pkg_candidate = pkg_name + "/" + target_file
    if pkg_candidate in known_paths:
        return struct(
            target = pkg_candidate + suffix,
            workspace_qualified = False,
            pre_resolved = True,
        )
    if target_file in known_paths:
        return struct(
            target = target_file + suffix,
            workspace_qualified = False,
            pre_resolved = True,
        )
    return struct(
        target = target_file + suffix,
        workspace_qualified = False,
        pre_resolved = False,
    )

def _rewind_py_runner_impl(ctx):
    cfg = _resolve_effective_config(ctx)
    py_info = ctx.attr.py_target[PyInfo]

    py_toolchain = ctx.toolchains["@rules_python//python:toolchain_type"]
    py_runtime = py_toolchain.py3_runtime

    py_bin_rloc = ""
    py_bin_abs = ""
    py_runtime_files = depset()
    if py_runtime != None:
        if py_runtime.interpreter != None:
            py_bin_rloc = _rlocation_path(py_runtime.interpreter, ctx.workspace_name)
            py_runtime_files = depset([py_runtime.interpreter], transitive = [py_runtime.files])
        elif py_runtime.interpreter_path:
            py_bin_abs = py_runtime.interpreter_path

    rewindpy_srcs = ctx.files._rewindpy_src
    init_rloc = ""
    for f in rewindpy_srcs:
        if f.short_path.endswith("/rewindpy/__init__.py") or f.short_path == "rewindpy/__init__.py":
            init_rloc = _rlocation_path(f, ctx.workspace_name)
            break
    if not init_rloc:
        for f in rewindpy_srcs:
            if f.basename == "__init__.py":
                init_rloc = _rlocation_path(f, ctx.workspace_name)
                break
    if not init_rloc and rewindpy_srcs:
        init_rloc = _rlocation_path(rewindpy_srcs[0], ctx.workspace_name)

    imports_list = py_info.imports.to_list()
    pkg_name = ctx.attr.pkg_name if ctx.attr.pkg_name else ctx.label.package
    resolved_target = _resolve_py_target(ctx, pkg_name, py_info)

    out_sh = ctx.actions.declare_file(ctx.label.name + ".sh")
    ctx.actions.expand_template(
        template = ctx.file._template,
        output = out_sh,
        is_executable = True,
        substitutions = {
            "%%REWINDPY_RLOCATION%%": _sh_quote(_rlocation_path(ctx.file._rewindpy, ctx.workspace_name)),
            "%%REWINDPY_INIT_RLOCATION%%": _sh_quote(init_rloc),
            "%%PYTHON_BIN_RLOCATION%%": _sh_quote(py_bin_rloc),
            "%%PYTHON_BIN_ABS%%": _sh_quote(py_bin_abs),
            "%%WORKSPACE_NAME%%": _sh_quote(ctx.workspace_name),
            "%%PACKAGE_NAME%%": _sh_quote(pkg_name),
            "%%IMPORTS_PATHS%%": " ".join([_sh_quote(p) for p in imports_list]),
            "%%TARGET%%": _sh_quote(resolved_target.target),
            "%%TARGET_WORKSPACE_QUALIFIED%%": "true" if resolved_target.workspace_qualified else "false",
            "%%TARGET_PRE_RESOLVED%%": "true" if resolved_target.pre_resolved else "false",
            "%%SEEDS%%": str(cfg.seeds),
            "%%SEED%%": str(ctx.attr.seed),
            "%%STRATEGY%%": _sh_quote(cfg.strategy),
            "%%DEPTH%%": str(cfg.depth),
            "%%MAX_STEPS%%": str(ctx.attr.max_steps),
            "%%TIMEOUT_VIRTUAL%%": _sh_quote(ctx.attr.timeout_virtual),
            "%%KEEP_PASSING%%": str(ctx.attr.keep_passing),
            "%%RUNNER_MODE%%": _sh_quote(ctx.attr.runner),
            "%%PREEMPT_ON%%": _sh_quote(ctx.attr.preempt_on),
            "%%DEBUG%%": "true" if ctx.attr.debug else "false",
        },
    )

    runfiles = ctx.runfiles(
        files = [out_sh, ctx.file._rewindpy] + rewindpy_srcs,
        transitive_files = depset(
            transitive = [py_info.transitive_sources, py_runtime_files],
        ),
    )
    runfiles = runfiles.merge(ctx.attr.py_target[DefaultInfo].default_runfiles)
    for d in ctx.attr.data:
        runfiles = runfiles.merge(d[DefaultInfo].default_runfiles)
        runfiles = runfiles.merge(ctx.runfiles(transitive_files = d[DefaultInfo].files))

    return [DefaultInfo(
        files = depset([out_sh]),
        executable = out_sh,
        runfiles = runfiles,
    )]

rewind_py_runner = rule(
    implementation = _rewind_py_runner_impl,
    attrs = {
        "py_target": attr.label(mandatory = True, providers = [PyInfo]),
        "target": attr.string(mandatory = True),
        "pkg_name": attr.string(default = ""),
        "seeds": attr.int(default = 50),
        "seed": attr.int(default = 0),
        "strategy": attr.string(default = "pct"),
        "depth": attr.int(default = 3),
        "max_steps": attr.int(default = 100000),
        "timeout_virtual": attr.string(default = "30s"),
        "keep_passing": attr.int(default = 1),
        "runner": attr.string(default = "auto"),
        "preempt_on": attr.string(default = "line"),
        "debug": attr.bool(default = False),
        "is_test": attr.bool(default = True),
        "data": attr.label_list(allow_files = True, default = []),
        "_template": attr.label(
            default = Label("//rewind/private:py_runner.sh.tpl"),
            allow_single_file = True,
        ),
        "_rewindpy": attr.label(
            default = Label("@rewind_tools//:rewindpy"),
            allow_single_file = True,
            executable = True,
            cfg = "exec",
        ),
        "_rewindpy_src": attr.label(
            default = Label("@rewind_tools//:rewindpy_src"),
            allow_files = True,
        ),
        "_rewind_enabled": attr.label(default = Label("//rewind/config:enabled")),
        "_flag_seeds": attr.label(default = Label("//rewind/config:seeds")),
        "_flag_strategy": attr.label(default = Label("//rewind/config:strategy")),
        "_flag_depth": attr.label(default = Label("//rewind/config:depth")),
    },
    toolchains = ["@rules_python//python:toolchain_type"],
)
