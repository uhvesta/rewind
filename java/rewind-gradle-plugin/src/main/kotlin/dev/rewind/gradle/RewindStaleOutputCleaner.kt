package dev.rewind.gradle

import org.gradle.api.Action
import org.gradle.api.GradleException
import org.gradle.api.Project
import org.gradle.api.Task
import org.gradle.api.execution.TaskExecutionGraph
import java.io.File
import java.io.IOException
import java.nio.file.FileVisitResult
import java.nio.file.Files
import java.nio.file.LinkOption
import java.nio.file.Path
import java.nio.file.SimpleFileVisitor
import java.nio.file.attribute.BasicFileAttributes
import java.util.concurrent.ConcurrentHashMap

/**
 * `-Prewind.cleanStaleOutputs=true` (F-BUILD-04): before a seeded / explicitly ordered run, delete the
 * declared outputs of every scheduled task that lie strictly inside its project's build directory, so a
 * consumer that runs before its (undeclared) producer cannot read the producer's output left over from a
 * previous seed and mask a missing task dependency.
 *
 * Configuration cache: the cleaning runs in `taskGraph.whenReady`, which Gradle does not run when a
 * configuration cache entry is reused, so on a cache hit nothing is cleaned and no
 * `cleanedStaleOutputs` header is written (the per-build [token] has no recorded count). With the
 * configuration cache off, or on the run that stores the entry, it works normally.
 */
internal object RewindStaleOutputCleaner {
    internal const val PROPERTY = "rewind.cleanStaleOutputs"

    private val cleanedCountByToken = ConcurrentHashMap<String, Int>()

    /** Count recorded for this build's [token] by [install]; removed on read. */
    internal fun takeCleanedCount(token: String): Int? = cleanedCountByToken.remove(token)

    internal fun install(rootProject: Project, token: String) {
        val logger = rootProject.logger
        if (!rootProject.gradle.startParameter.isRerunTasks) {
            logger.lifecycle(
                "[rewind] cleanStaleOutputs: skipped because --rerun-tasks is not set " +
                    "(deleting outputs without it would silently force tasks to re-execute)"
            )
            return
        }
        rootProject.gradle.taskGraph.whenReady(
            object : Action<TaskExecutionGraph> {
                override fun execute(graph: TaskExecutionGraph) {
                    val tasks = graph.allTasks.filter { !RewindPlugin.isRewindOwnTaskName(it.name) }
                    val protectedDir = rootProject.layout.buildDirectory.dir("reports/rewind").get().asFile
                    val removed = cleanDeclaredOutputs(tasks, protectedDir, rootProject.projectDir) { msg ->
                        logger.lifecycle(msg)
                    }
                    cleanedCountByToken[token] = removed
                    logger.lifecycle(
                        "[rewind] cleanStaleOutputs: removed $removed stale output path(s) of ${tasks.size} scheduled task(s)"
                    )
                }
            }
        )
    }

    /**
     * Deletes the safe declared outputs of [tasks]; returns how many existing output paths were removed.
     * Projects whose build directory fails [unsafeBuildDirReason] are skipped entirely and reported once
     * through [onSkippedProject].
     */
    internal fun cleanDeclaredOutputs(
        tasks: Collection<Task>,
        protectedDir: File,
        rootProjectDir: File,
        onSkippedProject: (String) -> Unit = {}
    ): Int {
        val protectedCanonical = canonicalPath(protectedDir) ?: return 0
        val rootCanonical = canonicalPath(rootProjectDir) ?: return 0
        val buildDirByProject = HashMap<String, Path?>()
        val seen = HashSet<Path>()
        var removed = 0
        for (task in tasks) {
            val projectPath = runCatching { task.project.path }.getOrNull() ?: continue
            // containsKey, not getOrPut: a skipped project is stored as null and must be reported only once.
            if (!buildDirByProject.containsKey(projectPath)) {
                val b = runCatching { canonicalPath(task.project.layout.buildDirectory.get().asFile) }.getOrNull()
                val p = runCatching { canonicalPath(task.project.projectDir) }.getOrNull()
                val reason = if (b == null || p == null) {
                    "its project or build directory could not be resolved"
                } else {
                    unsafeBuildDirReason(b, p, rootCanonical)
                }
                if (reason != null) {
                    onSkippedProject("[rewind] cleanStaleOutputs: skipped project '$projectPath': $reason")
                }
                buildDirByProject[projectPath] = if (reason == null) b else null
            }
            val buildDir = buildDirByProject[projectPath] ?: continue
            val rawProjectDir = runCatching { task.project.projectDir.toPath() }.getOrNull()
            val outputs = runCatching { task.outputs.files.files }.getOrDefault(emptySet())
            for (output in outputs) {
                val canonical = canonicalPath(output) ?: continue
                if (!isSafeToDelete(canonical, buildDir, protectedCanonical) || !seen.add(canonical)) continue
                if (runCatching { deleteWithoutFollowingLinks(output.absoluteFile.toPath(), rawProjectDir) }.getOrDefault(false)) {
                    removed++
                }
            }
        }
        return removed
    }

    /**
     * True only for a canonical [path] strictly inside the canonical [buildDir] that is neither equal to,
     * an ancestor of, nor inside the rewind reports directory [protectedDir].
     */
    /**
     * Null when [buildDir] is strictly inside [projectDir] and is neither equal to nor an ancestor of
     * [projectDir] or [rootProjectDir] (all canonical). Otherwise the reason the project must be skipped:
     * a build with `buildDir = projectDir`, or one sharing an external/parent directory, must never have its
     * declared outputs deleted by rewind.
     */
    internal fun unsafeBuildDirReason(buildDir: Path, projectDir: Path, rootProjectDir: Path): String? = when {
        projectDir.startsWith(buildDir) ->
            "its build directory $buildDir is the project directory or one of its ancestors"
        rootProjectDir.startsWith(buildDir) ->
            "its build directory $buildDir is the root project directory or one of its ancestors"
        !buildDir.startsWith(projectDir) ->
            "its build directory $buildDir is outside the project directory $projectDir"
        else -> null
    }

    internal fun isSafeToDelete(path: Path, buildDir: Path, protectedDir: Path): Boolean {
        if (path == buildDir || !path.startsWith(buildDir)) return false
        if (protectedDir.startsWith(path) || path.startsWith(protectedDir)) return false
        return true
    }

    private fun canonicalPath(file: File): Path? = runCatching { file.canonicalFile.toPath() }.getOrNull()

    /**
     * Selects the trusted root for validating intermediate components of [buildRoot]:
     * returns [projectRoot] when [buildRoot] is strictly inside [projectRoot] so symlinked
     * `build/` or `build/tmp/` components are both caught, otherwise returns [buildRoot].
     */
    internal fun selectTrustedRoot(projectRoot: Path, buildRoot: Path): Path {
        val projAbs = projectRoot.toAbsolutePath().normalize()
        val buildAbs = buildRoot.toAbsolutePath().normalize()
        if (buildAbs != projAbs && buildAbs.startsWith(projAbs)) {
            return projAbs
        }
        if (!Files.isSymbolicLink(projAbs)) {
            val projReal = runCatching { projAbs.toRealPath() }.getOrNull()
            if (projReal != null && buildAbs != projReal && buildAbs.startsWith(projReal)) {
                return projReal
            }
        }
        return buildAbs
    }

    /**
     * Returns `null` when [path] is strictly inside [trustedRoot] with no `..` traversal,
     * [trustedRoot] itself is not a symbolic link, and every intermediate path component strictly
     * between [trustedRoot] and [path] is a non-symlink directory (or absent).
     */
    internal fun unsafeIntermediatePathReason(path: Path, trustedRoot: Path): String? {
        for (i in 0 until path.nameCount) {
            if (path.getName(i).toString() == "..") {
                return "path '$path' contains '..' traversal"
            }
        }
        val targetAbs = path.toAbsolutePath().normalize()
        val rootAbs = trustedRoot.toAbsolutePath().normalize()
        if (Files.isSymbolicLink(rootAbs)) {
            return "trusted root '$rootAbs' is a symbolic link"
        }
        val rootReal = runCatching { rootAbs.toRealPath() }.getOrNull()

        val base: Path
        val rel: Path
        if (targetAbs.startsWith(rootAbs)) {
            if (targetAbs == rootAbs) {
                return "target path '$targetAbs' equals trusted root '$rootAbs'"
            }
            base = rootAbs
            rel = rootAbs.relativize(targetAbs)
        } else if (rootReal != null && targetAbs.startsWith(rootReal)) {
            if (targetAbs == rootReal) {
                return "target path '$targetAbs' equals trusted root '$rootReal'"
            }
            base = rootReal
            rel = rootReal.relativize(targetAbs)
        } else if (rootReal != null) {
            // Handle OS ancestor symlinks above trustedRoot (e.g. macOS /var -> /private/var)
            // when trustedRoot is canonical and targetAbs is uncanonical.
            var matchedAncestor: Path? = null
            for (i in 1 until targetAbs.nameCount) {
                val prefix = targetAbs.root?.resolve(targetAbs.subpath(0, i)) ?: continue
                if (!Files.isSymbolicLink(prefix) && runCatching { prefix.toRealPath() }.getOrNull() == rootReal) {
                    matchedAncestor = prefix
                    break
                }
            }
            if (matchedAncestor == null) {
                return "target path '$targetAbs' is outside trusted root '$rootAbs'"
            }
            base = matchedAncestor
            rel = matchedAncestor.relativize(targetAbs)
        } else {
            return "target path '$targetAbs' is outside trusted root '$rootAbs'"
        }

        if (Files.isSymbolicLink(base)) {
            return "trusted root '$base' is a symbolic link"
        }

        var current = base
        for (i in 0 until rel.nameCount - 1) {
            current = current.resolve(rel.getName(i))
            if (Files.isSymbolicLink(current)) {
                return "intermediate path component '$current' is a symbolic link"
            }
            if (Files.exists(current, LinkOption.NOFOLLOW_LINKS) &&
                !Files.isDirectory(current, LinkOption.NOFOLLOW_LINKS)
            ) {
                return "intermediate path component '$current' is not a directory"
            }
        }
        return null
    }

    /**
     * Deletes [path] (recursively for a directory) without following symbolic links; false if absent
     * or rejected by [trustedRoot] intermediate-component validation.
     */
    internal fun deleteWithoutFollowingLinks(path: Path, trustedRoot: Path? = null): Boolean {
        if (trustedRoot != null && unsafeIntermediatePathReason(path, trustedRoot) != null) {
            return false
        }
        if (!Files.exists(path, LinkOption.NOFOLLOW_LINKS)) return false
        if (!Files.isDirectory(path, LinkOption.NOFOLLOW_LINKS)) {
            Files.delete(path)
            return true
        }
        // walkFileTree without FOLLOW_LINKS reports symlinks through visitFile, so only the link is removed.
        Files.walkFileTree(
            path,
            object : SimpleFileVisitor<Path>() {
                override fun preVisitDirectory(dir: Path, attrs: BasicFileAttributes): FileVisitResult {
                    if (attrs.isSymbolicLink || Files.isSymbolicLink(dir)) {
                        return FileVisitResult.SKIP_SUBTREE
                    }
                    return FileVisitResult.CONTINUE
                }

                override fun visitFile(file: Path, attrs: BasicFileAttributes): FileVisitResult {
                    Files.delete(file)
                    return FileVisitResult.CONTINUE
                }

                override fun postVisitDirectory(dir: Path, exc: IOException?): FileVisitResult {
                    if (exc != null) throw exc
                    Files.delete(dir)
                    return FileVisitResult.CONTINUE
                }
            }
        )
        return true
    }

    /**
     * Validates all intermediate components from [trustedRoot] down to [dir], removes any existing
     * content at [dir] without following links, and recreates [dir] safely.
     */
    internal fun prepareCleanDirectoryWithoutFollowingLinks(dir: Path, trustedRoot: Path) {
        val reason = unsafeIntermediatePathReason(dir, trustedRoot)
        if (reason != null) {
            throw GradleException("Refusing to clean or create directory '$dir': $reason.")
        }
        deleteWithoutFollowingLinks(dir, trustedRoot)
        val postDeleteReason = unsafeIntermediatePathReason(dir, trustedRoot)
        if (postDeleteReason != null) {
            throw GradleException("Refusing to create directory '$dir': $postDeleteReason.")
        }
        Files.createDirectories(dir)
    }
}
