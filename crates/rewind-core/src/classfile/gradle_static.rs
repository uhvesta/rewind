//! Zero-execution static Gradle bytecode auditor.
//!
//! Scans compiled `buildSrc`, `build-logic`, Gradle plugin JARs, and
//! Kotlin-DSL `Build_gradle*.class` scripts to detect cache-breaking and
//! non-hermetic patterns reachable from Gradle entry points (`@TaskAction`,
//! `WorkAction.execute`, `Plugin.apply`, and Kotlin-DSL script bodies).

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use walkdir::{DirEntry, WalkDir};

use super::cha_summary::{ClasspathSummary, FLAG_HAS_ENV_OR_CLOCK};
use super::parser::{
    parse_class, AnnotationInfo, ClassView, CodeView, MethodView, Operand, ACC_STATIC,
    ACC_SYNTHETIC,
};
use super::zip_scan::scan_classpath;

const TASK_ACTION_DESC: &str = "Lorg/gradle/api/tasks/TaskAction;";
const INTERNAL_DESC: &str = "Lorg/gradle/api/tasks/Internal;";
const INPUT_FILE_DESCS: &[&str] = &[
    "Lorg/gradle/api/tasks/InputFile;",
    "Lorg/gradle/api/tasks/InputDirectory;",
    "Lorg/gradle/api/tasks/InputFiles;",
];
const OTHER_DECLARED_IO_DESCS: &[&str] = &[
    "Lorg/gradle/api/tasks/Input;",
    "Lorg/gradle/api/tasks/OutputFile;",
    "Lorg/gradle/api/tasks/OutputFiles;",
    "Lorg/gradle/api/tasks/OutputDirectory;",
    "Lorg/gradle/api/tasks/OutputDirectories;",
    "Lorg/gradle/api/tasks/Classpath;",
    "Lorg/gradle/api/tasks/CompileClasspath;",
    "Lorg/gradle/api/tasks/Nested;",
    "Lorg/gradle/api/tasks/Console;",
    "Lorg/gradle/api/tasks/Destroys;",
    "Lorg/gradle/api/tasks/LocalState;",
];

const GRADLE_TASK_MARKERS: &[&[u8]] = &[
    b"org/gradle/api/tasks/TaskAction",
    b"org/gradle/api/Plugin",
    b"org/gradle/workers/WorkAction",
    b"org/gradle/kotlin/dsl/KotlinBuildScript",
    b"org/gradle/api/Script",
    b"org/gradle/api/DefaultTask",
    b"org/gradle/api/Task",
    b"Build_gradle",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GradleStaticFindingKind {
    UncapturedEnvVar,
    UncapturedSystemProperty,
    UntrackedFileRead,
    ExternalProcessExecution,
    HostIdentityRead,
    InternalPropertyReadInTaskAction,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GradleStaticFinding {
    pub kind: GradleStaticFindingKind,
    pub severity: String,
    pub class_name: String,
    pub method_name: String,
    pub source_file: Option<String>,
    pub line: Option<u16>,
    pub bci: u32,
    pub target_api_or_property: String,
    pub task_entry_point: String,
    pub origin: String,
    pub description: String,
    pub remediation: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GradleStaticAuditReport {
    pub scanned_roots: Vec<String>,
    pub classes_scanned: usize,
    pub task_classes_found: usize,
    pub findings: Vec<GradleStaticFinding>,
}

#[derive(Clone, Debug)]
struct EntryPoint {
    class_idx: usize,
    method_idx: usize,
    is_task_action: bool,
    label: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum StackVal {
    Other,
    ClassLiteral(String),
    TrackedInputFile,
    Uninitialized(u32),
}

#[derive(Clone, Debug, Default)]
struct ClassPropertyMeta {
    /// Normalized property names annotated with `@Internal` (and without any declared I/O annotation).
    internal_props: HashSet<String>,
    /// Getter method names corresponding to `internal_props`.
    internal_getters: HashMap<String, String>,
    /// Normalized property names annotated with `@InputFile`/`@InputDirectory`/`@InputFiles`.
    input_file_props: HashSet<String>,
    /// Getter method names corresponding to `input_file_props`.
    input_file_getters: HashSet<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct VisitState {
    class_idx: usize,
    method_idx: usize,
    tracked_param_mask: u64,
    from_task_action: bool,
}

fn is_skipped_walk_dir(entry: &DirEntry) -> bool {
    if !entry.file_type().is_dir() {
        return false;
    }
    matches!(
        entry.file_name().to_string_lossy().as_ref(),
        ".git" | ".gradle" | "node_modules"
    )
}

fn collect_jar_files(dir: &Path, out: &mut BTreeSet<PathBuf>) {
    if !dir.is_dir() {
        return;
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("jar"))
            {
                out.insert(path);
            }
        }
    }
}

fn dir_contains_gradle_bytecode(classes_dir: &Path) -> bool {
    for entry in WalkDir::new(classes_dir)
        .max_depth(8)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("class"))
        {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if stem.starts_with("Build_gradle") {
                    return true;
                }
            }
            if let Ok(bytes) = fs::read(path) {
                if GRADLE_TASK_MARKERS
                    .iter()
                    .any(|marker| bytes.windows(marker.len()).any(|w| w == *marker))
                {
                    return true;
                }
            }
        }
    }
    false
}

fn dir_has_class_files(dir: &Path) -> bool {
    WalkDir::new(dir)
        .max_depth(8)
        .into_iter()
        .filter_map(|e| e.ok())
        .any(|e| {
            e.file_type().is_file()
                && e.path()
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("class"))
        })
}

/// Discover compiled Gradle bytecode roots (`buildSrc`, `build-logic`, plugin JARs,
/// Kotlin-DSL script classes, and relevant `build/classes` directories) under `project_dir`.
pub fn discover_gradle_bytecode_roots(project_dir: &Path) -> Vec<PathBuf> {
    let mut roots = BTreeSet::new();

    // 1. buildSrc/build/classes (plus buildSrc/build/libs/*.jar only if classes dir has no .class files)
    let build_src_classes = project_dir.join("buildSrc/build/classes");
    if build_src_classes.is_dir() {
        roots.insert(build_src_classes.clone());
    }
    if !build_src_classes.is_dir() || !dir_has_class_files(&build_src_classes) {
        collect_jar_files(&project_dir.join("buildSrc/build/libs"), &mut roots);
    }

    // 2. build-logic/**/build/classes (plus libs/*.jar only if classes dir has no .class files)
    let build_logic = project_dir.join("build-logic");
    if build_logic.is_dir() {
        for entry in WalkDir::new(&build_logic)
            .max_depth(4)
            .into_iter()
            .filter_entry(|e| !is_skipped_walk_dir(e))
            .filter_map(|e| e.ok())
        {
            if !entry.file_type().is_dir() {
                continue;
            }
            let p = entry.path();
            if p.file_name().and_then(|n| n.to_str()) == Some("build") {
                let classes = p.join("classes");
                if classes.is_dir() {
                    roots.insert(classes.clone());
                }
                if !classes.is_dir() || !dir_has_class_files(&classes) {
                    collect_jar_files(&p.join("libs"), &mut roots);
                }
            }
        }
    }

    // 3. Root build/classes and subproject build/classes containing Gradle task/plugin/script bytecode
    let root_build_classes = project_dir.join("build/classes");
    if root_build_classes.is_dir() {
        roots.insert(root_build_classes);
    }
    let mut all_subproject_classes = Vec::new();
    for entry in WalkDir::new(project_dir)
        .max_depth(4)
        .into_iter()
        .filter_entry(|e| {
            if is_skipped_walk_dir(e) {
                return false;
            }
            let name = e.file_name().to_string_lossy();
            !matches!(name.as_ref(), "buildSrc" | "build-logic")
        })
        .filter_map(|e| e.ok())
    {
        if !entry.file_type().is_dir() {
            continue;
        }
        let p = entry.path();
        if p.file_name().and_then(|n| n.to_str()) == Some("classes")
            && p.parent()
                .and_then(|par| par.file_name())
                .and_then(|n| n.to_str())
                == Some("build")
            && !roots.contains(p)
        {
            all_subproject_classes.push(p.to_path_buf());
            if dir_contains_gradle_bytecode(p) {
                roots.insert(p.to_path_buf());
            }
        }
    }
    // Include compiled subproject classes dirs when no dedicated Gradle task classes were found
    // (or in multi-module repos so `audit-bytecode --project-dir .` audits subproject bytecode).
    if roots.is_empty() {
        for p in all_subproject_classes {
            roots.insert(p);
        }
    }

    // 4. .gradle/kotlin-dsl and local kotlin-dsl/scripts/*/classes
    let dot_gradle_kdsl = project_dir.join(".gradle/kotlin-dsl");
    if dot_gradle_kdsl.is_dir() {
        for entry in WalkDir::new(&dot_gradle_kdsl)
            .max_depth(4)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            let p = entry.path();
            if entry.file_type().is_dir()
                && p.file_name().and_then(|n| n.to_str()) == Some("classes")
            {
                roots.insert(p.to_path_buf());
            } else if entry.file_type().is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("jar"))
            {
                roots.insert(p.to_path_buf());
            }
        }
    }

    let local_kdsl_scripts = project_dir.join("kotlin-dsl/scripts");
    if local_kdsl_scripts.is_dir() {
        for entry in WalkDir::new(&local_kdsl_scripts)
            .max_depth(3)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            let p = entry.path();
            if entry.file_type().is_dir()
                && p.file_name().and_then(|n| n.to_str()) == Some("classes")
            {
                roots.insert(p.to_path_buf());
            }
        }
    }

    roots.into_iter().collect()
}

fn lower_first_char(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => {
            let mut out = first.to_lowercase().to_string();
            out.push_str(chars.as_str());
            out
        }
        None => String::new(),
    }
}

fn upper_first_char(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => {
            let mut out = first.to_uppercase().to_string();
            out.push_str(chars.as_str());
            out
        }
        None => String::new(),
    }
}

/// Normalize a getter or Kotlin `$annotations` method name into `(property_name, getter_name)`.
fn normalize_property_from_method(method_name: &str) -> Option<(String, String)> {
    let base = method_name.strip_suffix("$annotations").unwrap_or(method_name);
    if let Some(rest) = base.strip_prefix("get") {
        if !rest.is_empty() {
            return Some((lower_first_char(rest), base.to_string()));
        }
    }
    if let Some(rest) = base.strip_prefix("is") {
        if !rest.is_empty() {
            return Some((lower_first_char(rest), base.to_string()));
        }
    }
    if method_name.ends_with("$annotations") && !base.is_empty() {
        let prop = lower_first_char(base);
        let getter = format!("get{}", upper_first_char(&prop));
        return Some((prop, getter));
    }
    None
}

fn has_annotation(anns: &[AnnotationInfo], desc: &str) -> bool {
    anns.iter().any(|a| a.descriptor == desc)
}

fn has_any_annotation(anns: &[AnnotationInfo], descs: &[&str]) -> bool {
    anns.iter()
        .any(|a| descs.iter().any(|d| a.descriptor == *d))
}

fn collect_property_metadata(classes: &[ClassView<'_>]) -> Vec<ClassPropertyMeta> {
    classes
        .iter()
        .map(|cv| {
            let mut internal_props = HashSet::new();
            let mut input_file_props = HashSet::new();
            let mut declared_io_props = HashSet::new();
            let mut prop_to_getters: HashMap<String, Vec<String>> = HashMap::new();

            for field in &cv.fields {
                let prop = field.name.to_string();
                let getters = prop_to_getters.entry(prop.clone()).or_default();
                getters.push(format!("get{}", upper_first_char(&prop)));
                if field.descriptor == "Z" || field.descriptor == "Ljava/lang/Boolean;" {
                    getters.push(format!("is{}", upper_first_char(&prop)));
                }

                if has_any_annotation(&field.annotations, INPUT_FILE_DESCS) {
                    input_file_props.insert(prop.clone());
                    declared_io_props.insert(prop.clone());
                } else if has_any_annotation(&field.annotations, OTHER_DECLARED_IO_DESCS) {
                    declared_io_props.insert(prop.clone());
                }
                if has_annotation(&field.annotations, INTERNAL_DESC) {
                    internal_props.insert(prop);
                }
            }

            for method in &cv.methods {
                let name = method.name.as_ref();
                let is_annotations_holder = name.ends_with("$annotations")
                    && method.descriptor == "()V"
                    && (method.access_flags & ACC_STATIC) != 0;
                let is_getter = !name.ends_with("$annotations")
                    && method.descriptor.starts_with("()")
                    && !method.descriptor.ends_with(")V")
                    && (method.access_flags & ACC_STATIC) == 0;

                if !is_annotations_holder && !is_getter {
                    continue;
                }

                if let Some((prop, getter)) = normalize_property_from_method(name) {
                    prop_to_getters.entry(prop.clone()).or_default().push(getter);

                    if has_any_annotation(&method.annotations, INPUT_FILE_DESCS) {
                        input_file_props.insert(prop.clone());
                        declared_io_props.insert(prop.clone());
                    } else if has_any_annotation(&method.annotations, OTHER_DECLARED_IO_DESCS) {
                        declared_io_props.insert(prop.clone());
                    }
                    if has_annotation(&method.annotations, INTERNAL_DESC) {
                        internal_props.insert(prop);
                    }
                }
            }

            // Exclude properties that also declare an input/output annotation.
            internal_props.retain(|p| !declared_io_props.contains(p));

            let mut internal_getters = HashMap::new();
            for prop in &internal_props {
                if let Some(getters) = prop_to_getters.get(prop) {
                    for g in getters {
                        internal_getters.insert(g.clone(), prop.clone());
                    }
                } else {
                    internal_getters.insert(format!("get{}", upper_first_char(prop)), prop.clone());
                }
            }

            let mut input_file_getters = HashSet::new();
            for prop in &input_file_props {
                if let Some(getters) = prop_to_getters.get(prop) {
                    for g in getters {
                        input_file_getters.insert(g.clone());
                    }
                } else {
                    input_file_getters.insert(format!("get{}", upper_first_char(prop)));
                }
            }

            ClassPropertyMeta {
                internal_props,
                internal_getters,
                input_file_props,
                input_file_getters,
            }
        })
        .collect()
}

fn class_inherits_or_implements(
    start_name: &str,
    target_internal: &str,
    class_index: &HashMap<&str, usize>,
    classes: &[ClassView<'_>],
) -> bool {
    let mut visited: HashSet<&str> = HashSet::new();
    let mut queue: VecDeque<&str> = VecDeque::new();
    queue.push_back(start_name);

    while let Some(curr) = queue.pop_front() {
        if curr == target_internal {
            return true;
        }
        if !visited.insert(curr) {
            continue;
        }
        if let Some(&idx) = class_index.get(curr) {
            let cv = &classes[idx];
            if let Some(super_cls) = cv.super_class.as_deref() {
                if super_cls == target_internal {
                    return true;
                }
                queue.push_back(super_cls);
            }
            for iface in &cv.interfaces {
                if iface.as_ref() == target_internal {
                    return true;
                }
                queue.push_back(iface.as_ref());
            }
        }
    }
    false
}

fn is_kotlin_dsl_script_class(
    cv: &ClassView<'_>,
    class_index: &HashMap<&str, usize>,
    classes: &[ClassView<'_>],
) -> bool {
    let this_cls = cv.this_class.as_ref();
    let simple = this_cls.rsplit('/').next().unwrap_or(this_cls);
    if simple == "Build_gradle" || simple.starts_with("Build_gradle") {
        return true;
    }
    class_inherits_or_implements(
        this_cls,
        "org/gradle/kotlin/dsl/KotlinBuildScript",
        class_index,
        classes,
    ) || class_inherits_or_implements(this_cls, "org/gradle/api/Script", class_index, classes)
}

fn find_internal_property_for_field(
    owner: &str,
    field_name: &str,
    class_index: &HashMap<&str, usize>,
    classes: &[ClassView<'_>],
    prop_meta: &[ClassPropertyMeta],
) -> Option<String> {
    let mut visited: HashSet<&str> = HashSet::new();
    let mut queue: VecDeque<&str> = VecDeque::new();
    queue.push_back(owner);

    while let Some(curr) = queue.pop_front() {
        if !visited.insert(curr) {
            continue;
        }
        if let Some(&idx) = class_index.get(curr) {
            if prop_meta[idx].internal_props.contains(field_name) {
                return Some(field_name.to_string());
            }
            if let Some(sup) = classes[idx].super_class.as_deref() {
                queue.push_back(sup);
            }
        }
    }
    None
}

fn find_internal_property_for_getter(
    owner: &str,
    getter_name: &str,
    class_index: &HashMap<&str, usize>,
    classes: &[ClassView<'_>],
    prop_meta: &[ClassPropertyMeta],
) -> Option<String> {
    let mut visited: HashSet<&str> = HashSet::new();
    let mut queue: VecDeque<&str> = VecDeque::new();
    queue.push_back(owner);

    while let Some(curr) = queue.pop_front() {
        if !visited.insert(curr) {
            continue;
        }
        if let Some(&idx) = class_index.get(curr) {
            if let Some(prop) = prop_meta[idx].internal_getters.get(getter_name) {
                return Some(prop.clone());
            }
            if let Some(sup) = classes[idx].super_class.as_deref() {
                queue.push_back(sup);
            }
            for iface in &classes[idx].interfaces {
                queue.push_back(iface.as_ref());
            }
        }
    }
    None
}

fn is_input_file_field(
    owner: &str,
    field_name: &str,
    class_index: &HashMap<&str, usize>,
    classes: &[ClassView<'_>],
    prop_meta: &[ClassPropertyMeta],
) -> bool {
    let mut visited: HashSet<&str> = HashSet::new();
    let mut queue: VecDeque<&str> = VecDeque::new();
    queue.push_back(owner);

    while let Some(curr) = queue.pop_front() {
        if !visited.insert(curr) {
            continue;
        }
        if let Some(&idx) = class_index.get(curr) {
            if prop_meta[idx].input_file_props.contains(field_name) {
                return true;
            }
            if let Some(sup) = classes[idx].super_class.as_deref() {
                queue.push_back(sup);
            }
        }
    }
    false
}

fn is_input_file_getter(
    owner: &str,
    getter_name: &str,
    class_index: &HashMap<&str, usize>,
    classes: &[ClassView<'_>],
    prop_meta: &[ClassPropertyMeta],
) -> bool {
    let mut visited: HashSet<&str> = HashSet::new();
    let mut queue: VecDeque<&str> = VecDeque::new();
    queue.push_back(owner);

    while let Some(curr) = queue.pop_front() {
        if !visited.insert(curr) {
            continue;
        }
        if let Some(&idx) = class_index.get(curr) {
            if prop_meta[idx].input_file_getters.contains(getter_name) {
                return true;
            }
            if let Some(sup) = classes[idx].super_class.as_deref() {
                queue.push_back(sup);
            }
            for iface in &classes[idx].interfaces {
                queue.push_back(iface.as_ref());
            }
        }
    }
    false
}

/// Returns `(param_types_slot_count, param_slot_offsets_by_arg_idx, return_slot_count)`
/// for a JVM method descriptor such as `(Ljava/lang/String;J)Z`.
fn parse_method_descriptor(desc: &str) -> (usize, Vec<usize>, usize) {
    let bytes = desc.as_bytes();
    let mut i = 0;
    if bytes.get(i) != Some(&b'(') {
        return (0, Vec::new(), 0);
    }
    i += 1;

    let mut total_param_slots = 0usize;
    let mut arg_slot_offsets = Vec::new();
    while i < bytes.len() && bytes[i] != b')' {
        arg_slot_offsets.push(total_param_slots);
        let width = parse_single_type_slot(bytes, &mut i);
        total_param_slots += width;
    }
    if i < bytes.len() && bytes[i] == b')' {
        i += 1;
    }
    let ret_slots = if i < bytes.len() {
        if bytes[i] == b'V' {
            0
        } else {
            parse_single_type_slot(bytes, &mut i)
        }
    } else {
        0
    };
    (total_param_slots, arg_slot_offsets, ret_slots)
}

fn parse_single_type_slot(bytes: &[u8], i: &mut usize) -> usize {
    if *i >= bytes.len() {
        return 1;
    }
    let is_array = bytes[*i] == b'[';
    while *i < bytes.len() && bytes[*i] == b'[' {
        *i += 1;
    }
    if *i >= bytes.len() {
        return 1;
    }
    let ch = bytes[*i];
    if ch == b'L' {
        while *i < bytes.len() && bytes[*i] != b';' {
            *i += 1;
        }
        if *i < bytes.len() {
            *i += 1;
        }
        1
    } else {
        *i += 1;
        if !is_array && (ch == b'J' || ch == b'D') {
            2
        } else {
            1
        }
    }
}

fn field_descriptor_slots(desc: &str) -> usize {
    match desc {
        "J" | "D" => 2,
        _ => 1,
    }
}

fn pop_slots(stack: &mut Vec<StackVal>, count: usize) -> Vec<StackVal> {
    let take = count.min(stack.len());
    let start = stack.len() - take;
    stack.drain(start..).collect()
}

fn push_slots(stack: &mut Vec<StackVal>, val: StackVal, slots: usize) {
    if slots == 0 {
        return;
    }
    stack.push(val);
    for _ in 1..slots {
        stack.push(StackVal::Other);
    }
}

fn set_local(locals: &mut Vec<StackVal>, idx: usize, val: StackVal, slots: usize) {
    let needed = idx + slots.max(1);
    if locals.len() < needed {
        locals.resize(needed, StackVal::Other);
    }
    locals[idx] = val;
    if slots == 2 {
        locals[idx + 1] = StackVal::Other;
    }
}

fn get_local(locals: &[StackVal], idx: usize) -> StackVal {
    locals.get(idx).cloned().unwrap_or(StackVal::Other)
}

fn merge_stack_val(a: &StackVal, b: &StackVal) -> StackVal {
    if a == b {
        a.clone()
    } else {
        StackVal::Other
    }
}

fn record_branch_state(
    states: &mut HashMap<u32, (Vec<StackVal>, Vec<StackVal>)>,
    target_bci: u32,
    stack: &[StackVal],
    locals: &[StackVal],
) {
    states
        .entry(target_bci)
        .and_modify(|(existing_stack, existing_locals)| {
            let min_s = existing_stack.len().min(stack.len());
            for i in 0..min_s {
                existing_stack[i] = merge_stack_val(&existing_stack[i], &stack[i]);
            }
            existing_stack.truncate(min_s);
            let max_l = existing_locals.len().max(locals.len());
            existing_locals.resize(max_l, StackVal::Other);
            for (i, slot) in existing_locals.iter_mut().enumerate() {
                let rhs = locals.get(i).unwrap_or(&StackVal::Other);
                *slot = merge_stack_val(slot, rhs);
            }
        })
        .or_insert_with(|| (stack.to_vec(), locals.to_vec()));
}

fn is_tracked_file_propagator(owner: &str, name: &str) -> bool {
    matches!(
        (owner, name),
        ("org/gradle/api/provider/Provider", "get" | "getOrNull")
            | ("org/gradle/api/file/RegularFileProperty", "get" | "getAsFile" | "getOrNull")
            | ("org/gradle/api/file/DirectoryProperty", "get" | "getAsFile" | "getOrNull")
            | ("org/gradle/api/file/FileSystemLocationProperty", "get" | "getAsFile" | "getOrNull")
            | ("org/gradle/api/file/FileSystemLocation", "getAsFile")
            | ("org/gradle/api/file/RegularFile", "getAsFile")
            | ("org/gradle/api/file/Directory", "getAsFile" | "file" | "dir")
            | ("org/gradle/api/file/FileCollection", "getSingleFile" | "getFiles" | "iterator")
            | ("org/gradle/api/file/ConfigurableFileCollection", "getSingleFile" | "getFiles" | "iterator")
            | ("java/io/File", "toPath" | "getAbsoluteFile" | "getCanonicalFile")
            | ("java/nio/file/Path", "toFile" | "resolve" | "normalize" | "toAbsolutePath")
            | ("java/lang/Iterable", "iterator")
            | ("java/util/Collection", "iterator")
            | ("java/util/Set", "iterator")
            | ("java/util/List", "iterator" | "get")
            | ("java/util/Iterator", "next")
    )
}

fn is_std_library_owner(owner: &str) -> bool {
    owner.starts_with("java/")
        || owner.starts_with("javax/")
        || owner.starts_with("jdk/")
        || owner.starts_with("sun/")
        || owner.starts_with("kotlin/")
        || owner.starts_with("kotlinx/")
        || owner.starts_with("org/gradle/")
}

fn resolve_call_targets(
    owner: &str,
    name: &str,
    descriptor: &str,
    is_virtual_or_iface: bool,
    class_index: &HashMap<&str, usize>,
    classes: &[ClassView<'_>],
    subclasses: &HashMap<&str, Vec<usize>>,
) -> Vec<(usize, usize)> {
    let mut targets = Vec::new();
    let mut seen = HashSet::new();

    // 1. Walk up super_class chain from `owner` to locate concrete implementation.
    let mut curr = Some(owner);
    let mut hops = 0usize;
    while let Some(cls_name) = curr {
        if hops > 32 {
            break;
        }
        hops += 1;
        if let Some(&c_idx) = class_index.get(cls_name) {
            if let Some(m_idx) = classes[c_idx]
                .methods
                .iter()
                .position(|m| m.name == name && m.descriptor == descriptor && m.code.is_some())
            {
                if seen.insert((c_idx, m_idx)) {
                    targets.push((c_idx, m_idx));
                }
                break;
            }
            curr = classes[c_idx].super_class.as_deref();
        } else {
            break;
        }
    }

    // 2. For virtual/interface calls on non-stdlib types, include overrides in scanned subclasses.
    if is_virtual_or_iface && !is_std_library_owner(owner) {
        let mut cls_queue = VecDeque::new();
        let mut visited_cls = HashSet::new();
        cls_queue.push_back(owner);
        while let Some(cls_name) = cls_queue.pop_front() {
            if !visited_cls.insert(cls_name) {
                continue;
            }
            if let Some(children) = subclasses.get(cls_name) {
                for &child_idx in children {
                    let child_cv = &classes[child_idx];
                    if let Some(m_idx) = child_cv.methods.iter().position(|m| {
                        m.name == name && m.descriptor == descriptor && m.code.is_some()
                    }) {
                        if seen.insert((child_idx, m_idx)) {
                            targets.push((child_idx, m_idx));
                        }
                    }
                    cls_queue.push_back(child_cv.this_class.as_ref());
                }
            }
        }
    }

    targets
}

fn check_flagged_api_call(
    owner: &str,
    name: &str,
    first_arg_is_tracked_file: bool,
) -> Option<(GradleStaticFindingKind, &'static str, String, String)> {
    match (owner, name) {
        ("java/lang/System", "getenv") => Some((
            GradleStaticFindingKind::UncapturedEnvVar,
            "high",
            "Task or build script calls System.getenv() directly, bypassing Gradle configuration and build cache input tracking.".to_string(),
            "Inject the environment variable via ProviderFactory.environmentVariable(...) or @Input property.".to_string(),
        )),
        ("java/lang/System", "getProperty" | "getProperties")
        | ("java/lang/Boolean", "getBoolean")
        | ("java/lang/Integer", "getInteger")
        | ("java/lang/Long", "getLong") => Some((
            GradleStaticFindingKind::UncapturedSystemProperty,
            "high",
            format!(
                "Task or build script reads JVM system property via {}.{}() without Gradle input tracking.",
                owner.replace('/', "."),
                name
            ),
            "Inject the property via ProviderFactory.systemProperty(...) or declare a typed @Input property.".to_string(),
        )),
        ("java/io/FileInputStream", "<init>")
        | ("java/io/FileReader", "<init>")
        | (
            "java/nio/file/Files",
            "readAllBytes" | "readString" | "readAllLines" | "newBufferedReader" | "newInputStream"
            | "lines",
        ) => {
            if first_arg_is_tracked_file {
                None
            } else {
                Some((
                    GradleStaticFindingKind::UntrackedFileRead,
                    "high",
                    format!(
                        "Untracked file read via {}.{}() not traced to an @InputFile/@InputDirectory/@InputFiles property.",
                        owner.replace('/', "."),
                        name
                    ),
                    "Declare the file or directory as @InputFile, @InputDirectory, or @InputFiles and read from that property.".to_string(),
                ))
            }
        }
        ("java/lang/ProcessBuilder", "<init>" | "start") | ("java/lang/Runtime", "exec") => Some((
            GradleStaticFindingKind::ExternalProcessExecution,
            "high",
            format!(
                "External process execution via {}.{}() bypasses Gradle ExecOperations tracking.",
                owner.replace('/', "."),
                name
            ),
            "Use injected ExecOperations.exec(...) or declare all process inputs/outputs explicitly on the task.".to_string(),
        )),
        ("java/net/InetAddress", "getLocalHost") => Some((
            GradleStaticFindingKind::HostIdentityRead,
            "medium",
            "Host identity read via InetAddress.getLocalHost() produces machine-dependent build outputs.".to_string(),
            "Remove host identity dependence from task/build logic so build outputs remain relocatable across machines.".to_string(),
        )),
        _ => None,
    }
}

fn discover_entry_points(
    classes: &[ClassView<'_>],
    class_index: &HashMap<&str, usize>,
) -> (Vec<EntryPoint>, usize) {
    let mut entries = Vec::new();
    let mut task_class_indices = HashSet::new();

    for (c_idx, cv) in classes.iter().enumerate() {
        let this_cls = cv.this_class.as_ref();
        let is_work_action = class_inherits_or_implements(
            this_cls,
            "org/gradle/workers/WorkAction",
            class_index,
            classes,
        );
        let is_plugin = class_inherits_or_implements(
            this_cls,
            "org/gradle/api/Plugin",
            class_index,
            classes,
        );
        let is_script = is_kotlin_dsl_script_class(cv, class_index, classes);
        let is_gradle_task = class_inherits_or_implements(
            this_cls,
            "org/gradle/api/Task",
            class_index,
            classes,
        ) || class_inherits_or_implements(
            this_cls,
            "org/gradle/api/DefaultTask",
            class_index,
            classes,
        );

        let has_non_synthetic_apply = cv.methods.iter().any(|m| {
            m.name == "apply" && m.code.is_some() && (m.access_flags & ACC_SYNTHETIC) == 0
        });

        let mut script_called_locally: HashSet<(String, String)> = HashSet::new();
        if is_script {
            for m in &cv.methods {
                if let Some(code) = &m.code {
                    if let Ok(insts) = code.decode_instructions() {
                        for inst in insts {
                            let cp_idx = match inst.operand {
                                Operand::CpIndex(idx)
                                    if matches!(inst.opcode, 0xB6 | 0xB7 | 0xB8 | 0xB9) =>
                                {
                                    Some(idx)
                                }
                                Operand::InvokeInterface { cp_index, .. } => Some(cp_index),
                                _ => None,
                            };
                            if let Some(idx) = cp_idx {
                                if let Ok(mref) = cv.cp.member_ref(idx) {
                                    if mref.owner == this_cls {
                                        script_called_locally.insert((
                                            mref.name.into_owned(),
                                            mref.descriptor.into_owned(),
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut class_has_entry = false;
        let mut script_entries_added = 0usize;

        for (m_idx, mv) in cv.methods.iter().enumerate() {
            if mv.code.is_none() {
                continue;
            }
            let dot_cls = this_cls.replace('/', ".");
            let label = format!("{dot_cls}.{}", mv.name);

            if has_annotation(&mv.annotations, TASK_ACTION_DESC) {
                entries.push(EntryPoint {
                    class_idx: c_idx,
                    method_idx: m_idx,
                    is_task_action: true,
                    label,
                });
                class_has_entry = true;
                continue;
            }

            if is_work_action
                && mv.name == "execute"
                && mv.descriptor == "()V"
                && (mv.access_flags & ACC_STATIC) == 0
            {
                entries.push(EntryPoint {
                    class_idx: c_idx,
                    method_idx: m_idx,
                    is_task_action: false,
                    label,
                });
                class_has_entry = true;
                continue;
            }

            if is_plugin
                && mv.name == "apply"
                && (mv.access_flags & ACC_STATIC) == 0
                && (!has_non_synthetic_apply || (mv.access_flags & ACC_SYNTHETIC) == 0)
            {
                entries.push(EntryPoint {
                    class_idx: c_idx,
                    method_idx: m_idx,
                    is_task_action: false,
                    label,
                });
                class_has_entry = true;
                continue;
            }

            if is_script
                && (mv.access_flags & ACC_SYNTHETIC) == 0
                && !mv.name.ends_with("$annotations")
            {
                let is_root = mv.name == "<init>"
                    || mv.name == "run"
                    || mv.name == "execute"
                    || !script_called_locally
                        .contains(&(mv.name.to_string(), mv.descriptor.to_string()));
                if is_root {
                    entries.push(EntryPoint {
                        class_idx: c_idx,
                        method_idx: m_idx,
                        is_task_action: false,
                        label,
                    });
                    script_entries_added += 1;
                    class_has_entry = true;
                }
            }
        }

        if is_script && script_entries_added == 0 {
            for (m_idx, mv) in cv.methods.iter().enumerate() {
                if mv.code.is_some()
                    && (mv.access_flags & ACC_SYNTHETIC) == 0
                    && matches!(mv.name.as_ref(), "<init>" | "run" | "execute")
                {
                    let dot_cls = this_cls.replace('/', ".");
                    entries.push(EntryPoint {
                        class_idx: c_idx,
                        method_idx: m_idx,
                        is_task_action: false,
                        label: format!("{dot_cls}.{}", mv.name),
                    });
                    class_has_entry = true;
                }
            }
        }

        if class_has_entry || is_gradle_task || is_work_action || is_plugin || is_script {
            task_class_indices.insert(c_idx);
        }
    }

    (entries, task_class_indices.len())
}

#[allow(clippy::too_many_arguments)]
fn analyze_method(
    state: &VisitState,
    entry: &EntryPoint,
    cv: &ClassView<'_>,
    mv: &MethodView<'_>,
    code: &CodeView<'_>,
    origin: &str,
    classes: &[ClassView<'_>],
    class_index: &HashMap<&str, usize>,
    subclasses: &HashMap<&str, Vec<usize>>,
    prop_meta: &[ClassPropertyMeta],
    summary_flags: &HashMap<(&str, &str, &str), u16>,
    queue: &mut VecDeque<VisitState>,
    findings: &mut Vec<GradleStaticFinding>,
) {
    let Ok(insts) = code.decode_instructions() else {
        return;
    };

    let exception_handlers: HashSet<u32> = code
        .exception_table
        .iter()
        .map(|h| u32::from(h.handler_pc))
        .collect();

    let (param_slots, arg_offsets, _) = parse_method_descriptor(mv.descriptor.as_ref());
    let is_static = (mv.access_flags & ACC_STATIC) != 0;
    let local_base = usize::from(!is_static);

    let mut locals: Vec<StackVal> = vec![StackVal::Other; local_base + param_slots];
    for (arg_idx, &offset) in arg_offsets.iter().enumerate() {
        if arg_idx < 64 && (state.tracked_param_mask & (1u64 << arg_idx)) != 0 {
            set_local(&mut locals, local_base + offset, StackVal::TrackedInputFile, 1);
        }
    }

    let mut stack: Vec<StackVal> = Vec::new();
    let mut branch_states: HashMap<u32, (Vec<StackVal>, Vec<StackVal>)> = HashMap::new();
    let mut prev_fell_through = true;

    for inst in &insts {
        if !prev_fell_through {
            if let Some((saved_stack, saved_locals)) = branch_states.get(&inst.bci) {
                stack = saved_stack.clone();
                locals = saved_locals.clone();
            } else {
                stack.clear();
                if exception_handlers.contains(&inst.bci) {
                    stack.push(StackVal::Other);
                }
            }
        } else if let Some((saved_stack, saved_locals)) = branch_states.get(&inst.bci) {
            let min_s = stack.len().min(saved_stack.len());
            for i in 0..min_s {
                stack[i] = merge_stack_val(&stack[i], &saved_stack[i]);
            }
            stack.truncate(min_s);
            let max_l = locals.len().max(saved_locals.len());
            locals.resize(max_l, StackVal::Other);
            for (i, slot) in locals.iter_mut().enumerate() {
                if let Some(rhs) = saved_locals.get(i) {
                    *slot = merge_stack_val(slot, rhs);
                }
            }
        } else if exception_handlers.contains(&inst.bci) && stack.is_empty() {
            stack.push(StackVal::Other);
        }

        prev_fell_through = true;
        let op = inst.opcode;

        match op {
            0x00 => {} // NOP
            0x01..=0x08 | 0x0B..=0x0D | 0x10 | 0x11 => {
                push_slots(&mut stack, StackVal::Other, 1)
            }
            0x09 | 0x0A | 0x0E | 0x0F => push_slots(&mut stack, StackVal::Other, 2),
            0x12 | 0x13 => {
                // LDC / LDC_W
                let cp_idx = match inst.operand {
                    Operand::CpIndex(idx) => Some(idx),
                    Operand::UByte(idx) => Some(u16::from(idx)),
                    _ => None,
                };
                let mut pushed = StackVal::Other;
                if let Some(idx) = cp_idx {
                    if let Some(slot) = cv.cp.slot(idx) {
                        if slot.tag == 7 {
                            if let Ok(cls_name) = cv.cp.class_name(idx) {
                                pushed = StackVal::ClassLiteral(cls_name.into_owned());
                            }
                        }
                    }
                }
                push_slots(&mut stack, pushed, 1);
            }
            0x14 => push_slots(&mut stack, StackVal::Other, 2), // LDC2_W
            0x15 | 0x17 | 0x19 => {
                let idx = match inst.operand {
                    Operand::Local(idx) => usize::from(idx),
                    Operand::UByte(idx) => usize::from(idx),
                    _ => 0,
                };
                let val = get_local(&locals, idx);
                push_slots(&mut stack, val, 1);
            }
            0x16 | 0x18 => {
                let idx = match inst.operand {
                    Operand::Local(idx) => usize::from(idx),
                    Operand::UByte(idx) => usize::from(idx),
                    _ => 0,
                };
                let val = get_local(&locals, idx);
                push_slots(&mut stack, val, 2);
            }
            0x1A..=0x1D => {
                let val = get_local(&locals, usize::from(op - 0x1A));
                push_slots(&mut stack, val, 1);
            }
            0x1E..=0x21 => {
                let val = get_local(&locals, usize::from(op - 0x1E));
                push_slots(&mut stack, val, 2);
            }
            0x22..=0x25 => {
                let val = get_local(&locals, usize::from(op - 0x22));
                push_slots(&mut stack, val, 1);
            }
            0x26..=0x29 => {
                let val = get_local(&locals, usize::from(op - 0x26));
                push_slots(&mut stack, val, 2);
            }
            0x2A..=0x2D => {
                let val = get_local(&locals, usize::from(op - 0x2A));
                push_slots(&mut stack, val, 1);
            }
            0x2E | 0x30 | 0x32..=0x35 => {
                pop_slots(&mut stack, 2);
                push_slots(&mut stack, StackVal::Other, 1);
            }
            0x2F | 0x31 => {
                pop_slots(&mut stack, 2);
                push_slots(&mut stack, StackVal::Other, 2);
            }
            0x36 | 0x38 | 0x3A => {
                let idx = match inst.operand {
                    Operand::Local(idx) => usize::from(idx),
                    Operand::UByte(idx) => usize::from(idx),
                    _ => 0,
                };
                let popped = pop_slots(&mut stack, 1);
                let val = popped.into_iter().next().unwrap_or(StackVal::Other);
                set_local(&mut locals, idx, val, 1);
            }
            0x37 | 0x39 => {
                let idx = match inst.operand {
                    Operand::Local(idx) => usize::from(idx),
                    Operand::UByte(idx) => usize::from(idx),
                    _ => 0,
                };
                pop_slots(&mut stack, 2);
                set_local(&mut locals, idx, StackVal::Other, 2);
            }
            0x3B..=0x3E => {
                let popped = pop_slots(&mut stack, 1);
                let val = popped.into_iter().next().unwrap_or(StackVal::Other);
                set_local(&mut locals, usize::from(op - 0x3B), val, 1);
            }
            0x3F..=0x42 => {
                pop_slots(&mut stack, 2);
                set_local(&mut locals, usize::from(op - 0x3F), StackVal::Other, 2);
            }
            0x43..=0x46 => {
                let popped = pop_slots(&mut stack, 1);
                let val = popped.into_iter().next().unwrap_or(StackVal::Other);
                set_local(&mut locals, usize::from(op - 0x43), val, 1);
            }
            0x47..=0x4A => {
                pop_slots(&mut stack, 2);
                set_local(&mut locals, usize::from(op - 0x47), StackVal::Other, 2);
            }
            0x4B..=0x4E => {
                let popped = pop_slots(&mut stack, 1);
                let val = popped.into_iter().next().unwrap_or(StackVal::Other);
                set_local(&mut locals, usize::from(op - 0x4B), val, 1);
            }
            0x4F | 0x51 | 0x53..=0x56 => {
                pop_slots(&mut stack, 3);
            }
            0x50 | 0x52 => {
                pop_slots(&mut stack, 4);
            }
            0x57 => {
                pop_slots(&mut stack, 1);
            }
            0x58 => {
                pop_slots(&mut stack, 2);
            }
            0x59 => {
                // DUP
                let top = stack.last().cloned().unwrap_or(StackVal::Other);
                stack.push(top);
            }
            0x5A => {
                // DUP_X1
                if stack.len() >= 2 {
                    let top = stack.last().cloned().unwrap();
                    let idx = stack.len() - 2;
                    stack.insert(idx, top);
                }
            }
            0x5B => {
                // DUP_X2
                if stack.len() >= 3 {
                    let top = stack.last().cloned().unwrap();
                    let idx = stack.len() - 3;
                    stack.insert(idx, top);
                }
            }
            0x5C => {
                // DUP2
                if stack.len() >= 2 {
                    let a = stack[stack.len() - 2].clone();
                    let b = stack[stack.len() - 1].clone();
                    stack.push(a);
                    stack.push(b);
                } else if let Some(top) = stack.last().cloned() {
                    stack.push(top);
                }
            }
            0x5D => {
                // DUP2_X1
                if stack.len() >= 3 {
                    let popped = pop_slots(&mut stack, 3);
                    let v3 = popped[0].clone();
                    let v2 = popped[1].clone();
                    let v1 = popped[2].clone();
                    stack.push(v2.clone());
                    stack.push(v1.clone());
                    stack.push(v3);
                    stack.push(v2);
                    stack.push(v1);
                }
            }
            0x5E => {
                // DUP2_X2
                if stack.len() >= 4 {
                    let popped = pop_slots(&mut stack, 4);
                    let v4 = popped[0].clone();
                    let v3 = popped[1].clone();
                    let v2 = popped[2].clone();
                    let v1 = popped[3].clone();
                    stack.push(v2.clone());
                    stack.push(v1.clone());
                    stack.push(v4);
                    stack.push(v3);
                    stack.push(v2);
                    stack.push(v1);
                }
            }
            0x5F => {
                // SWAP
                if stack.len() >= 2 {
                    let len = stack.len();
                    stack.swap(len - 1, len - 2);
                }
            }
            0x74 | 0x76 => {
                // ineg, fneg
                pop_slots(&mut stack, 1);
                push_slots(&mut stack, StackVal::Other, 1);
            }
            0x75 | 0x77 => {
                // lneg, dneg
                pop_slots(&mut stack, 2);
                push_slots(&mut stack, StackVal::Other, 2);
            }
            0x78 | 0x7A | 0x7C => {
                // ishl, ishr, iushr
                pop_slots(&mut stack, 2);
                push_slots(&mut stack, StackVal::Other, 1);
            }
            0x79 | 0x7B | 0x7D => {
                // lshl, lshr, lushr
                pop_slots(&mut stack, 3);
                push_slots(&mut stack, StackVal::Other, 2);
            }
            op @ (0x60..=0x73 | 0x7E..=0x83) if matches!(op & 3, 1 | 3) => {
                // ladd, dadd, lsub, dsub, lmul, dmul, ldiv, ddiv, lrem, drem, land, lor, lxor
                pop_slots(&mut stack, 4);
                push_slots(&mut stack, StackVal::Other, 2);
            }
            0x60..=0x73 | 0x7E..=0x83 => {
                // iadd, fadd, isub, fsub, imul, fmul, idiv, fdiv, irem, frem, iand, ior, ixor
                pop_slots(&mut stack, 2);
                push_slots(&mut stack, StackVal::Other, 1);
            }
            0x84 => {} // IINC
            0x85..=0x93 => {
                let pop_w = if matches!(op, 0x88 | 0x89 | 0x8A | 0x8E | 0x8F | 0x90) {
                    2
                } else {
                    1
                };
                let push_w = if matches!(op, 0x85 | 0x87 | 0x8A | 0x8C | 0x8D | 0x8F) {
                    2
                } else {
                    1
                };
                pop_slots(&mut stack, pop_w);
                push_slots(&mut stack, StackVal::Other, push_w);
            }
            0x94 | 0x97 | 0x98 => {
                pop_slots(&mut stack, 4);
                push_slots(&mut stack, StackVal::Other, 1);
            }
            0x95 | 0x96 => {
                pop_slots(&mut stack, 2);
                push_slots(&mut stack, StackVal::Other, 1);
            }
            0x99..=0x9E | 0xC6 | 0xC7 => {
                pop_slots(&mut stack, 1);
                if let Operand::Branch(off) = inst.operand {
                    let target = (i64::from(inst.bci) + i64::from(off)).max(0) as u32;
                    record_branch_state(&mut branch_states, target, &stack, &locals);
                }
            }
            0x9F..=0xA6 => {
                pop_slots(&mut stack, 2);
                if let Operand::Branch(off) = inst.operand {
                    let target = (i64::from(inst.bci) + i64::from(off)).max(0) as u32;
                    record_branch_state(&mut branch_states, target, &stack, &locals);
                }
            }
            0xA7 | 0xC8 => {
                // GOTO / GOTO_W
                if let Operand::Branch(off) = inst.operand {
                    let target = (i64::from(inst.bci) + i64::from(off)).max(0) as u32;
                    record_branch_state(&mut branch_states, target, &stack, &locals);
                }
                prev_fell_through = false;
            }
            0xA8 | 0xC9 => {
                // JSR / JSR_W
                if let Operand::Branch(off) = inst.operand {
                    push_slots(&mut stack, StackVal::Other, 1);
                    let target = (i64::from(inst.bci) + i64::from(off)).max(0) as u32;
                    record_branch_state(&mut branch_states, target, &stack, &locals);
                    pop_slots(&mut stack, 1);
                }
            }
            0xA9 => {
                // RET
                prev_fell_through = false;
            }
            0xAA => {
                // TABLESWITCH
                pop_slots(&mut stack, 1);
                if let Operand::TableSwitch {
                    default_offset,
                    offsets,
                    ..
                } = &inst.operand
                {
                    let target = (i64::from(inst.bci) + i64::from(*default_offset)).max(0) as u32;
                    record_branch_state(&mut branch_states, target, &stack, &locals);
                    for off in offsets {
                        let t = (i64::from(inst.bci) + i64::from(*off)).max(0) as u32;
                        record_branch_state(&mut branch_states, t, &stack, &locals);
                    }
                }
                prev_fell_through = false;
            }
            0xAB => {
                // LOOKUPSWITCH
                pop_slots(&mut stack, 1);
                if let Operand::LookupSwitch {
                    default_offset,
                    pairs,
                } = &inst.operand
                {
                    let target = (i64::from(inst.bci) + i64::from(*default_offset)).max(0) as u32;
                    record_branch_state(&mut branch_states, target, &stack, &locals);
                    for (_, off) in pairs {
                        let t = (i64::from(inst.bci) + i64::from(*off)).max(0) as u32;
                        record_branch_state(&mut branch_states, t, &stack, &locals);
                    }
                }
                prev_fell_through = false;
            }
            0xAC..=0xB1 => {
                // *RETURN
                prev_fell_through = false;
            }
            0xB2 => {
                // GETSTATIC
                let slots = if let Operand::CpIndex(idx) = inst.operand {
                    if let Ok(mref) = cv.cp.member_ref(idx) {
                        field_descriptor_slots(mref.descriptor.as_ref())
                    } else {
                        1
                    }
                } else {
                    1
                };
                push_slots(&mut stack, StackVal::Other, slots);
            }
            0xB3 => {
                // PUTSTATIC
                let slots = if let Operand::CpIndex(idx) = inst.operand {
                    if let Ok(mref) = cv.cp.member_ref(idx) {
                        field_descriptor_slots(mref.descriptor.as_ref())
                    } else {
                        1
                    }
                } else {
                    1
                };
                pop_slots(&mut stack, slots);
            }
            0xB4 => {
                // GETFIELD
                pop_slots(&mut stack, 1);
                let mut pushed = StackVal::Other;
                let mut slots = 1usize;

                if let Operand::CpIndex(idx) = inst.operand {
                    if let Ok(mref) = cv.cp.member_ref(idx) {
                        let owner = mref.owner.as_ref();
                        let field_name = mref.name.as_ref();
                        slots = field_descriptor_slots(mref.descriptor.as_ref());

                        if is_input_file_field(owner, field_name, class_index, classes, prop_meta) {
                            pushed = StackVal::TrackedInputFile;
                        }

                        if state.from_task_action {
                            if let Some(internal_prop) = find_internal_property_for_field(
                                owner,
                                field_name,
                                class_index,
                                classes,
                                prop_meta,
                            ) {
                                // Avoid double-reporting GETFIELD inside the property's own trivial getter.
                                let in_own_getter = cv.this_class.as_ref() == owner
                                    && normalize_property_from_method(mv.name.as_ref())
                                        .is_some_and(|(p, _)| p == internal_prop);
                                if !in_own_getter {
                                    findings.push(GradleStaticFinding {
                                        kind: GradleStaticFindingKind::InternalPropertyReadInTaskAction,
                                        severity: "high".to_string(),
                                        class_name: cv.this_class.replace('/', "."),
                                        method_name: mv.name.to_string(),
                                        source_file: cv
                                            .source_file
                                            .as_ref()
                                            .map(|s| s.to_string()),
                                        line: code.line_for_bci(inst.bci),
                                        bci: inst.bci,
                                        target_api_or_property: internal_prop.clone(),
                                        task_entry_point: entry.label.clone(),
                                        origin: origin.to_string(),
                                        description: format!(
                                            "@Internal property '{}' is read inside @TaskAction execution, which hides input changes from Gradle up-to-date checks and build cache.",
                                            internal_prop
                                        ),
                                        remediation: format!(
                                            "Annotate '{}' with @Input, @InputFile, @InputDirectory, or another appropriate Gradle input annotation.",
                                            internal_prop
                                        ),
                                    });
                                }
                            }
                        }
                    }
                }

                push_slots(&mut stack, pushed, slots);
            }
            0xB5 => {
                // PUTFIELD
                let slots = if let Operand::CpIndex(idx) = inst.operand {
                    if let Ok(mref) = cv.cp.member_ref(idx) {
                        field_descriptor_slots(mref.descriptor.as_ref())
                    } else {
                        1
                    }
                } else {
                    1
                };
                pop_slots(&mut stack, slots + 1);
            }
            0xB6..=0xB9 => {
                // INVOKEVIRTUAL, INVOKESPECIAL, INVOKESTATIC, INVOKEINTERFACE
                let cp_idx = match inst.operand {
                    Operand::CpIndex(idx) => Some(idx),
                    Operand::InvokeInterface { cp_index, .. } => Some(cp_index),
                    _ => None,
                };

                if let Some(idx) = cp_idx {
                    if let Ok(mref) = cv.cp.member_ref(idx) {
                        let owner = mref.owner.as_ref();
                        let name = mref.name.as_ref();
                        let desc = mref.descriptor.as_ref();
                        let (param_slots, arg_offsets, ret_slots) = parse_method_descriptor(desc);
                        let has_receiver = op != 0xB8;
                        let popped = pop_slots(&mut stack, param_slots + usize::from(has_receiver));

                        let receiver = if has_receiver {
                            popped.first().cloned().unwrap_or(StackVal::Other)
                        } else {
                            StackVal::Other
                        };
                        let arg_slice = if has_receiver && !popped.is_empty() {
                            &popped[1..]
                        } else {
                            &popped[..]
                        };

                        let first_arg_val = arg_offsets
                            .first()
                            .and_then(|&off| arg_slice.get(off))
                            .cloned()
                            .unwrap_or(StackVal::Other);
                        let first_arg_tracked = first_arg_val == StackVal::TrackedInputFile;

                        // Check WorkQueue.submit(MyWorkAction.class) bridge
                        if owner == "org/gradle/workers/WorkQueue" && name == "submit" {
                            let work_cls = match &first_arg_val {
                                StackVal::ClassLiteral(cls) => Some(cls.clone()),
                                _ => arg_slice.iter().find_map(|v| match v {
                                    StackVal::ClassLiteral(cls) => Some(cls.clone()),
                                    _ => None,
                                }),
                            };
                            if let Some(target_cls) = work_cls {
                                if let Some(&target_c_idx) = class_index.get(target_cls.as_str()) {
                                    if let Some(exec_m_idx) =
                                        classes[target_c_idx].methods.iter().position(|m| {
                                            m.name == "execute"
                                                && m.descriptor == "()V"
                                                && m.code.is_some()
                                        })
                                    {
                                        queue.push_back(VisitState {
                                            class_idx: target_c_idx,
                                            method_idx: exec_m_idx,
                                            tracked_param_mask: 0,
                                            from_task_action: state.from_task_action,
                                        });
                                    }
                                }
                            }
                        }

                        // Check @Internal getter read inside @TaskAction (or bridged WorkAction)
                        let mut skip_callee_into_internal_getter = false;
                        if state.from_task_action && has_receiver {
                            if let Some(internal_prop) = find_internal_property_for_getter(
                                owner,
                                name,
                                class_index,
                                classes,
                                prop_meta,
                            ) {
                                skip_callee_into_internal_getter = true;
                                findings.push(GradleStaticFinding {
                                    kind: GradleStaticFindingKind::InternalPropertyReadInTaskAction,
                                    severity: "high".to_string(),
                                    class_name: cv.this_class.replace('/', "."),
                                    method_name: mv.name.to_string(),
                                    source_file: cv.source_file.as_ref().map(|s| s.to_string()),
                                    line: code.line_for_bci(inst.bci),
                                    bci: inst.bci,
                                    target_api_or_property: internal_prop.clone(),
                                    task_entry_point: entry.label.clone(),
                                    origin: origin.to_string(),
                                    description: format!(
                                        "@Internal property '{}' is read via {}() inside @TaskAction execution, which hides input changes from Gradle up-to-date checks and build cache.",
                                        internal_prop, name
                                    ),
                                    remediation: format!(
                                        "Annotate '{}' with @Input, @InputFile, @InputDirectory, or another appropriate Gradle input annotation.",
                                        internal_prop
                                    ),
                                });
                            }
                        }

                        // Check flagged Gradle-unsafe APIs
                        let direct_flagged =
                            check_flagged_api_call(owner, name, first_arg_tracked);
                        let was_directly_flagged = direct_flagged.is_some();
                        if let Some((kind, severity, description, remediation)) = direct_flagged {
                            findings.push(GradleStaticFinding {
                                kind,
                                severity: severity.to_string(),
                                class_name: cv.this_class.replace('/', "."),
                                method_name: mv.name.to_string(),
                                source_file: cv.source_file.as_ref().map(|s| s.to_string()),
                                line: code.line_for_bci(inst.bci),
                                bci: inst.bci,
                                target_api_or_property: format!(
                                    "{}.{}",
                                    owner.replace('/', "."),
                                    name
                                ),
                                task_entry_point: entry.label.clone(),
                                origin: origin.to_string(),
                                description,
                                remediation,
                            });
                        }

                        // Propagate TrackedInputFile across File/Path/Provider/getter calls
                        let mut ret_val = StackVal::Other;
                        if is_input_file_getter(owner, name, class_index, classes, prop_meta) {
                            ret_val = StackVal::TrackedInputFile;
                        } else if is_tracked_file_propagator(owner, name)
                            && (receiver == StackVal::TrackedInputFile || first_arg_tracked)
                        {
                            ret_val = StackVal::TrackedInputFile;
                        } else if op == 0xB7 && name == "<init>" {
                            // Propagate TrackedInputFile on `new File(inputDir, "child")`
                            if let StackVal::Uninitialized(new_id) = receiver {
                                if owner == "java/io/File" && first_arg_tracked {
                                    for item in &mut stack {
                                        if *item == StackVal::Uninitialized(new_id) {
                                            *item = StackVal::TrackedInputFile;
                                        }
                                    }
                                    for item in &mut locals {
                                        if *item == StackVal::Uninitialized(new_id) {
                                            *item = StackVal::TrackedInputFile;
                                        }
                                    }
                                }
                            }
                        }

                        // Enqueue callee(s) for interprocedural reachability
                        if !skip_callee_into_internal_getter {
                            let mut tracked_mask = 0u64;
                            for (arg_idx, &off) in arg_offsets.iter().enumerate() {
                                if arg_idx < 64
                                    && arg_slice.get(off) == Some(&StackVal::TrackedInputFile)
                                {
                                    tracked_mask |= 1u64 << arg_idx;
                                }
                            }
                            let is_virtual = matches!(op, 0xB6 | 0xB9);
                            let targets = resolve_call_targets(
                                owner,
                                name,
                                desc,
                                is_virtual,
                                class_index,
                                classes,
                                subclasses,
                            );
                            if targets.is_empty()
                                && !was_directly_flagged
                                && !is_std_library_owner(owner)
                            {
                                if let Some(&flags) = summary_flags.get(&(owner, name, desc)) {
                                    if (flags & FLAG_HAS_ENV_OR_CLOCK) != 0 {
                                        findings.push(GradleStaticFinding {
                                            kind: GradleStaticFindingKind::UncapturedEnvVar,
                                            severity: "high".to_string(),
                                            class_name: cv.this_class.replace('/', "."),
                                            method_name: mv.name.to_string(),
                                            source_file: cv
                                                .source_file
                                                .as_ref()
                                                .map(|s| s.to_string()),
                                            line: code.line_for_bci(inst.bci),
                                            bci: inst.bci,
                                            target_api_or_property: format!(
                                                "{}.{}",
                                                owner.replace('/', "."),
                                                name
                                            ),
                                            task_entry_point: entry.label.clone(),
                                            origin: origin.to_string(),
                                            description: format!(
                                                "Call to {}.{}() transitively reads environment, system property, clock, or randomness (via ClasspathSummary), bypassing Gradle configuration and build cache input tracking.",
                                                owner.replace('/', "."),
                                                name
                                            ),
                                            remediation: "Inject environment variables, properties, or time inputs explicitly via Gradle ProviderFactory or @Input properties.".to_string(),
                                        });
                                    }
                                }
                            }
                            for (t_c_idx, t_m_idx) in targets {
                                queue.push_back(VisitState {
                                    class_idx: t_c_idx,
                                    method_idx: t_m_idx,
                                    tracked_param_mask: tracked_mask,
                                    from_task_action: state.from_task_action,
                                });
                            }
                        }

                        push_slots(&mut stack, ret_val, ret_slots);
                    }
                }
            }
            0xBA => {
                // INVOKEDYNAMIC (LambdaMetafactory)
                let cp_idx = match inst.operand {
                    Operand::InvokeDynamic { cp_index } => Some(cp_index),
                    Operand::CpIndex(cp_index) => Some(cp_index),
                    _ => None,
                };
                if let Some(idx) = cp_idx {
                    if let Ok(indy) = cv.cp.invoke_dynamic(idx) {
                        let (param_slots, arg_offsets, ret_slots) =
                            parse_method_descriptor(indy.descriptor.as_ref());
                        let popped = pop_slots(&mut stack, param_slots);
                        let mut tracked_mask = 0u64;
                        for (arg_idx, &off) in arg_offsets.iter().enumerate() {
                            if arg_idx < 64 && popped.get(off) == Some(&StackVal::TrackedInputFile)
                            {
                                tracked_mask |= 1u64 << arg_idx;
                            }
                        }
                        if let Some(target) = cv.resolve_invokedynamic_target(idx) {
                            let mut expanded_locally = false;
                            if let Some(&t_c_idx) = class_index.get(target.impl_owner.as_str()) {
                                if let Some(t_m_idx) =
                                    classes[t_c_idx].methods.iter().position(|m| {
                                        m.name.as_ref() == target.impl_name
                                            && m.descriptor.as_ref() == target.impl_descriptor
                                            && m.code.is_some()
                                    })
                                {
                                    let callee = &classes[t_c_idx].methods[t_m_idx];
                                    let is_instance_handle =
                                        matches!(target.impl_ref_kind, 5 | 7 | 9);
                                    let effective_mask = if is_instance_handle
                                        && (callee.access_flags & ACC_STATIC) == 0
                                    {
                                        tracked_mask >> 1
                                    } else {
                                        tracked_mask
                                    };
                                    queue.push_back(VisitState {
                                        class_idx: t_c_idx,
                                        method_idx: t_m_idx,
                                        tracked_param_mask: effective_mask,
                                        from_task_action: state.from_task_action,
                                    });
                                    expanded_locally = true;
                                }
                            }
                            if !expanded_locally && !is_std_library_owner(&target.impl_owner) {
                                if let Some(&flags) = summary_flags.get(&(
                                    target.impl_owner.as_str(),
                                    target.impl_name.as_str(),
                                    target.impl_descriptor.as_str(),
                                )) {
                                    if (flags & FLAG_HAS_ENV_OR_CLOCK) != 0 {
                                        findings.push(GradleStaticFinding {
                                            kind: GradleStaticFindingKind::UncapturedEnvVar,
                                            severity: "high".to_string(),
                                            class_name: cv.this_class.replace('/', "."),
                                            method_name: mv.name.to_string(),
                                            source_file: cv
                                                .source_file
                                                .as_ref()
                                                .map(|s| s.to_string()),
                                            line: code.line_for_bci(inst.bci),
                                            bci: inst.bci,
                                            target_api_or_property: format!(
                                                "{}.{}",
                                                target.impl_owner.replace('/', "."),
                                                target.impl_name
                                            ),
                                            task_entry_point: entry.label.clone(),
                                            origin: origin.to_string(),
                                            description: format!(
                                                "Lambda target {}.{}() transitively reads environment, system property, clock, or randomness (via ClasspathSummary), bypassing Gradle configuration and build cache input tracking.",
                                                target.impl_owner.replace('/', "."),
                                                target.impl_name
                                            ),
                                            remediation: "Inject environment variables, properties, or time inputs explicitly via Gradle ProviderFactory or @Input properties.".to_string(),
                                        });
                                    }
                                }
                            }
                        }
                        push_slots(&mut stack, StackVal::Other, ret_slots);
                    } else if let Some(target) = cv.resolve_invokedynamic_target(idx) {
                        if let Some(&t_c_idx) = class_index.get(target.impl_owner.as_str()) {
                            if let Some(t_m_idx) = classes[t_c_idx].methods.iter().position(|m| {
                                m.name.as_ref() == target.impl_name
                                    && m.descriptor.as_ref() == target.impl_descriptor
                                    && m.code.is_some()
                            }) {
                                queue.push_back(VisitState {
                                    class_idx: t_c_idx,
                                    method_idx: t_m_idx,
                                    tracked_param_mask: 0,
                                    from_task_action: state.from_task_action,
                                });
                            }
                        }
                    }
                }
            }
            0xBB => {
                // NEW
                push_slots(&mut stack, StackVal::Uninitialized(inst.bci), 1);
            }
            0xBC | 0xBD | 0xBE | 0xC1 => {
                pop_slots(&mut stack, 1);
                push_slots(&mut stack, StackVal::Other, 1);
            }
            0xBF => {
                // ATHROW
                stack.clear();
                prev_fell_through = false;
            }
            0xC0 => {
                // CHECKCAST preserves tracked/class values
            }
            0xC2 | 0xC3 => {
                pop_slots(&mut stack, 1);
            }
            0xC5 => {
                // MULTIANEWARRAY
                if let Operand::MultiANewArray { dimensions, .. } = inst.operand {
                    pop_slots(&mut stack, usize::from(dimensions));
                    push_slots(&mut stack, StackVal::Other, 1);
                }
            }
            _ => {}
        }
    }
}

/// Audit a slice of parsed [`ClassView`]s and parallel `origins` for Gradle build-cache
/// and configuration-cache static anti-patterns.
pub fn audit_gradle_classes(
    classes: &[ClassView<'_>],
    origins: &[String],
) -> Result<GradleStaticAuditReport> {
    audit_gradle_classes_with_summary(classes, origins, None)
}

/// Audit a slice of parsed [`ClassView`]s and parallel `origins` for Gradle build-cache
/// and configuration-cache static anti-patterns, using optional precomputed [`ClasspathSummary`]
/// flags for unexpanded callees.
pub fn audit_gradle_classes_with_summary(
    classes: &[ClassView<'_>],
    origins: &[String],
    summary: Option<&ClasspathSummary>,
) -> Result<GradleStaticAuditReport> {
    let mut class_index: HashMap<&str, usize> = HashMap::with_capacity(classes.len());
    let mut subclasses: HashMap<&str, Vec<usize>> = HashMap::new();

    for (idx, cv) in classes.iter().enumerate() {
        class_index.entry(cv.this_class.as_ref()).or_insert(idx);
        if let Some(sup) = cv.super_class.as_deref() {
            subclasses.entry(sup).or_default().push(idx);
        }
        for iface in &cv.interfaces {
            subclasses.entry(iface.as_ref()).or_default().push(idx);
        }
    }

    let mut summary_flags: HashMap<(&str, &str, &str), u16> = HashMap::new();
    if let Some(s) = summary {
        for m in &s.methods {
            *summary_flags
                .entry((
                    m.class_name.as_str(),
                    m.method_name.as_str(),
                    m.descriptor.as_str(),
                ))
                .or_insert(0) |= m.flags;
        }
    }

    let prop_meta = collect_property_metadata(classes);
    let (entries, task_classes_found) = discover_entry_points(classes, &class_index);

    let mut findings = Vec::new();
    for entry in &entries {
        let mut visited: HashSet<VisitState> = HashSet::new();
        let mut queue: VecDeque<VisitState> = VecDeque::new();
        queue.push_back(VisitState {
            class_idx: entry.class_idx,
            method_idx: entry.method_idx,
            tracked_param_mask: 0,
            from_task_action: entry.is_task_action,
        });

        while let Some(state) = queue.pop_front() {
            if !visited.insert(state.clone()) {
                continue;
            }
            let cv = &classes[state.class_idx];
            let mv = &cv.methods[state.method_idx];
            let Some(code) = &mv.code else {
                continue;
            };
            let origin = origins
                .get(state.class_idx)
                .map(String::as_str)
                .unwrap_or("");

            analyze_method(
                &state,
                entry,
                cv,
                mv,
                code,
                origin,
                classes,
                &class_index,
                &subclasses,
                &prop_meta,
                &summary_flags,
                &mut queue,
                &mut findings,
            );
        }
    }

    // Deterministic sort & deduplication
    findings.sort_by(|a, b| {
        (
            &a.class_name,
            &a.method_name,
            a.line.unwrap_or(u16::MAX),
            a.bci,
            a.kind,
            &a.target_api_or_property,
            &a.task_entry_point,
        )
            .cmp(&(
                &b.class_name,
                &b.method_name,
                b.line.unwrap_or(u16::MAX),
                b.bci,
                b.kind,
                &b.target_api_or_property,
                &b.task_entry_point,
            ))
    });

    let mut deduped = Vec::with_capacity(findings.len());
    let mut seen_keys = HashSet::new();
    for f in findings {
        let key = (
            f.kind,
            f.class_name.clone(),
            f.method_name.clone(),
            f.bci,
            f.target_api_or_property.clone(),
            f.task_entry_point.clone(),
        );
        if seen_keys.insert(key) {
            deduped.push(f);
        }
    }

    let scanned_roots: Vec<String> = origins
        .iter()
        .filter(|o| !o.is_empty())
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    Ok(GradleStaticAuditReport {
        scanned_roots,
        classes_scanned: classes.len(),
        task_classes_found,
        findings: deduped,
    })
}

/// Discover Gradle bytecode roots under `project_dir` (plus `extra_paths`),
/// scan and parse all `.class` files, and return a [`GradleStaticAuditReport`].
pub fn audit_gradle_project(
    project_dir: &Path,
    extra_paths: &[PathBuf],
) -> Result<GradleStaticAuditReport> {
    let mut root_set: BTreeSet<PathBuf> = discover_gradle_bytecode_roots(project_dir)
        .into_iter()
        .collect();
    for extra in extra_paths {
        if extra.exists() {
            root_set.insert(extra.clone());
        }
    }
    let roots: Vec<PathBuf> = root_set.into_iter().collect();
    if roots.is_empty() {
        return Ok(GradleStaticAuditReport::default());
    }

    let scan = scan_classpath(&roots)?;
    let mut classes = Vec::with_capacity(scan.classes.len());
    let mut origins = Vec::with_capacity(scan.classes.len());
    for loaded in &scan.classes {
        if let Ok(cv) = parse_class(&loaded.bytes) {
            classes.push(cv);
            origins.push(loaded.source_origin.clone());
        }
    }

    let mut report = audit_gradle_classes(&classes, &origins)?;
    report.scanned_roots = roots.iter().map(|p| p.display().to_string()).collect();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    struct SyntheticClassBuilder {
        this_class: String,
        super_class: String,
        interfaces: Vec<String>,
        source_file: Option<String>,
        fields: Vec<SyntheticField>,
        methods: Vec<SyntheticMethod>,
        bootstrap_methods: Vec<(u16, Vec<u16>)>,
        cp_entries: Vec<CpEntry>,
        cp_lookup: HashMap<CpKey, u16>,
    }

    #[derive(Clone)]
    struct SyntheticField {
        access_flags: u16,
        name: String,
        descriptor: String,
        annotations: Vec<String>,
    }

    #[derive(Clone)]
    struct SyntheticMethod {
        access_flags: u16,
        name: String,
        descriptor: String,
        annotations: Vec<String>,
        max_stack: u16,
        max_locals: u16,
        code: Option<Vec<u8>>,
        line_numbers: Vec<(u16, u16)>,
    }

    #[derive(Clone, Eq, PartialEq, Hash)]
    enum CpKey {
        Utf8(String),
        Class(String),
        NameAndType(String, String),
        Fieldref(String, String, String),
        Methodref(String, String, String),
        InterfaceMethodref(String, String, String),
        MethodHandle(u8, u16),
        MethodType(String),
        InvokeDynamic(u16, String, String),
    }

    enum CpEntry {
        Utf8(String),
        Class(u16),
        NameAndType(u16, u16),
        Fieldref(u16, u16),
        Methodref(u16, u16),
        InterfaceMethodref(u16, u16),
        MethodHandle(u8, u16),
        MethodType(u16),
        InvokeDynamic(u16, u16),
    }

    impl SyntheticClassBuilder {
        fn new(this_class: &str, super_class: &str) -> Self {
            Self {
                this_class: this_class.to_string(),
                super_class: super_class.to_string(),
                interfaces: Vec::new(),
                source_file: None,
                fields: Vec::new(),
                methods: Vec::new(),
                bootstrap_methods: Vec::new(),
                cp_entries: Vec::new(),
                cp_lookup: HashMap::new(),
            }
        }

        fn source_file(mut self, sf: &str) -> Self {
            self.source_file = Some(sf.to_string());
            self
        }

        fn interface(mut self, iface: &str) -> Self {
            self.interfaces.push(iface.to_string());
            self
        }

        fn add_field(
            mut self,
            access_flags: u16,
            name: &str,
            descriptor: &str,
            annotations: &[&str],
        ) -> Self {
            self.fields.push(SyntheticField {
                access_flags,
                name: name.to_string(),
                descriptor: descriptor.to_string(),
                annotations: annotations.iter().map(|s| (*s).to_string()).collect(),
            });
            self
        }

        fn add_method(
            mut self,
            access_flags: u16,
            name: &str,
            descriptor: &str,
            annotations: &[&str],
            max_stack: u16,
            max_locals: u16,
            code: Option<Vec<u8>>,
            line_numbers: &[(u16, u16)],
        ) -> Self {
            self.methods.push(SyntheticMethod {
                access_flags,
                name: name.to_string(),
                descriptor: descriptor.to_string(),
                annotations: annotations.iter().map(|s| (*s).to_string()).collect(),
                max_stack,
                max_locals,
                code,
                line_numbers: line_numbers.to_vec(),
            });
            self
        }

        fn utf8(&mut self, s: &str) -> u16 {
            let key = CpKey::Utf8(s.to_string());
            if let Some(&idx) = self.cp_lookup.get(&key) {
                return idx;
            }
            self.cp_entries.push(CpEntry::Utf8(s.to_string()));
            let idx = self.cp_entries.len() as u16;
            self.cp_lookup.insert(key, idx);
            idx
        }

        fn class(&mut self, name: &str) -> u16 {
            let key = CpKey::Class(name.to_string());
            if let Some(&idx) = self.cp_lookup.get(&key) {
                return idx;
            }
            let utf8_idx = self.utf8(name);
            self.cp_entries.push(CpEntry::Class(utf8_idx));
            let idx = self.cp_entries.len() as u16;
            self.cp_lookup.insert(key, idx);
            idx
        }

        fn nat(&mut self, name: &str, desc: &str) -> u16 {
            let key = CpKey::NameAndType(name.to_string(), desc.to_string());
            if let Some(&idx) = self.cp_lookup.get(&key) {
                return idx;
            }
            let n = self.utf8(name);
            let d = self.utf8(desc);
            self.cp_entries.push(CpEntry::NameAndType(n, d));
            let idx = self.cp_entries.len() as u16;
            self.cp_lookup.insert(key, idx);
            idx
        }

        fn fieldref(&mut self, owner: &str, name: &str, desc: &str) -> u16 {
            let key = CpKey::Fieldref(owner.to_string(), name.to_string(), desc.to_string());
            if let Some(&idx) = self.cp_lookup.get(&key) {
                return idx;
            }
            let c = self.class(owner);
            let nat = self.nat(name, desc);
            self.cp_entries.push(CpEntry::Fieldref(c, nat));
            let idx = self.cp_entries.len() as u16;
            self.cp_lookup.insert(key, idx);
            idx
        }

        fn methodref(&mut self, owner: &str, name: &str, desc: &str) -> u16 {
            let key = CpKey::Methodref(owner.to_string(), name.to_string(), desc.to_string());
            if let Some(&idx) = self.cp_lookup.get(&key) {
                return idx;
            }
            let c = self.class(owner);
            let nat = self.nat(name, desc);
            self.cp_entries.push(CpEntry::Methodref(c, nat));
            let idx = self.cp_entries.len() as u16;
            self.cp_lookup.insert(key, idx);
            idx
        }

        fn iface_methodref(&mut self, owner: &str, name: &str, desc: &str) -> u16 {
            let key =
                CpKey::InterfaceMethodref(owner.to_string(), name.to_string(), desc.to_string());
            if let Some(&idx) = self.cp_lookup.get(&key) {
                return idx;
            }
            let c = self.class(owner);
            let nat = self.nat(name, desc);
            self.cp_entries.push(CpEntry::InterfaceMethodref(c, nat));
            let idx = self.cp_entries.len() as u16;
            self.cp_lookup.insert(key, idx);
            idx
        }

        fn method_handle(&mut self, ref_kind: u8, ref_index: u16) -> u16 {
            let key = CpKey::MethodHandle(ref_kind, ref_index);
            if let Some(&idx) = self.cp_lookup.get(&key) {
                return idx;
            }
            self.cp_entries
                .push(CpEntry::MethodHandle(ref_kind, ref_index));
            let idx = self.cp_entries.len() as u16;
            self.cp_lookup.insert(key, idx);
            idx
        }

        fn method_type(&mut self, desc: &str) -> u16 {
            let key = CpKey::MethodType(desc.to_string());
            if let Some(&idx) = self.cp_lookup.get(&key) {
                return idx;
            }
            let d = self.utf8(desc);
            self.cp_entries.push(CpEntry::MethodType(d));
            let idx = self.cp_entries.len() as u16;
            self.cp_lookup.insert(key, idx);
            idx
        }

        fn bootstrap_method(&mut self, method_ref: u16, args: Vec<u16>) -> u16 {
            let idx = self.bootstrap_methods.len() as u16;
            self.bootstrap_methods.push((method_ref, args));
            idx
        }

        fn invoke_dynamic(&mut self, bsm_idx: u16, name: &str, desc: &str) -> u16 {
            let key = CpKey::InvokeDynamic(bsm_idx, name.to_string(), desc.to_string());
            if let Some(&idx) = self.cp_lookup.get(&key) {
                return idx;
            }
            let nat = self.nat(name, desc);
            self.cp_entries.push(CpEntry::InvokeDynamic(bsm_idx, nat));
            let idx = self.cp_entries.len() as u16;
            self.cp_lookup.insert(key, idx);
            idx
        }

        fn build(mut self) -> Vec<u8> {
            let this_idx = self.class(&self.this_class.clone());
            let super_idx = self.class(&self.super_class.clone());
            let iface_indices: Vec<u16> = self
                .interfaces
                .clone()
                .into_iter()
                .map(|i| self.class(&i))
                .collect();

            let rva_attr_idx = self.utf8("RuntimeVisibleAnnotations");
            let code_attr_idx = self.utf8("Code");
            let lnt_attr_idx = self.utf8("LineNumberTable");
            let sf_attr_idx = self.source_file.clone().map(|sf| {
                let attr = self.utf8("SourceFile");
                let val = self.utf8(&sf);
                (attr, val)
            });
            let bsm_attr_idx = if self.bootstrap_methods.is_empty() {
                None
            } else {
                Some(self.utf8("BootstrapMethods"))
            };

            let mut fields_out = Vec::new();
            for f in self.fields.clone() {
                let name_idx = self.utf8(&f.name);
                let desc_idx = self.utf8(&f.descriptor);
                let ann_indices: Vec<u16> =
                    f.annotations.iter().map(|a| self.utf8(a)).collect();
                fields_out.push((f.access_flags, name_idx, desc_idx, ann_indices));
            }

            let mut methods_out = Vec::new();
            for m in self.methods.clone() {
                let name_idx = self.utf8(&m.name);
                let desc_idx = self.utf8(&m.descriptor);
                let ann_indices: Vec<u16> =
                    m.annotations.iter().map(|a| self.utf8(a)).collect();
                methods_out.push((
                    m.access_flags,
                    name_idx,
                    desc_idx,
                    ann_indices,
                    m.max_stack,
                    m.max_locals,
                    m.code,
                    m.line_numbers,
                ));
            }

            let mut out = Vec::new();
            out.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes());
            out.extend_from_slice(&61u16.to_be_bytes());

            out.extend_from_slice(&((self.cp_entries.len() + 1) as u16).to_be_bytes());
            for entry in &self.cp_entries {
                match entry {
                    CpEntry::Utf8(s) => {
                        out.push(1);
                        out.extend_from_slice(&(s.len() as u16).to_be_bytes());
                        out.extend_from_slice(s.as_bytes());
                    }
                    CpEntry::Class(n) => {
                        out.push(7);
                        out.extend_from_slice(&n.to_be_bytes());
                    }
                    CpEntry::NameAndType(n, d) => {
                        out.push(12);
                        out.extend_from_slice(&n.to_be_bytes());
                        out.extend_from_slice(&d.to_be_bytes());
                    }
                    CpEntry::Fieldref(c, nat) => {
                        out.push(9);
                        out.extend_from_slice(&c.to_be_bytes());
                        out.extend_from_slice(&nat.to_be_bytes());
                    }
                    CpEntry::Methodref(c, nat) => {
                        out.push(10);
                        out.extend_from_slice(&c.to_be_bytes());
                        out.extend_from_slice(&nat.to_be_bytes());
                    }
                    CpEntry::InterfaceMethodref(c, nat) => {
                        out.push(11);
                        out.extend_from_slice(&c.to_be_bytes());
                        out.extend_from_slice(&nat.to_be_bytes());
                    }
                    CpEntry::MethodHandle(kind, idx) => {
                        out.push(15);
                        out.push(*kind);
                        out.extend_from_slice(&idx.to_be_bytes());
                    }
                    CpEntry::MethodType(idx) => {
                        out.push(16);
                        out.extend_from_slice(&idx.to_be_bytes());
                    }
                    CpEntry::InvokeDynamic(bsm, nat) => {
                        out.push(18);
                        out.extend_from_slice(&bsm.to_be_bytes());
                        out.extend_from_slice(&nat.to_be_bytes());
                    }
                }
            }

            out.extend_from_slice(&0x0021u16.to_be_bytes()); // ACC_PUBLIC | ACC_SUPER
            out.extend_from_slice(&this_idx.to_be_bytes());
            out.extend_from_slice(&super_idx.to_be_bytes());
            out.extend_from_slice(&(iface_indices.len() as u16).to_be_bytes());
            for idx in iface_indices {
                out.extend_from_slice(&idx.to_be_bytes());
            }

            // Fields
            out.extend_from_slice(&(fields_out.len() as u16).to_be_bytes());
            for (flags, n_idx, d_idx, anns) in fields_out {
                out.extend_from_slice(&flags.to_be_bytes());
                out.extend_from_slice(&n_idx.to_be_bytes());
                out.extend_from_slice(&d_idx.to_be_bytes());
                let attr_count: u16 = u16::from(!anns.is_empty());
                out.extend_from_slice(&attr_count.to_be_bytes());
                if !anns.is_empty() {
                    write_rva(&mut out, rva_attr_idx, &anns);
                }
            }

            // Methods
            out.extend_from_slice(&(methods_out.len() as u16).to_be_bytes());
            for (flags, n_idx, d_idx, anns, max_stack, max_locals, code, lnt) in methods_out {
                out.extend_from_slice(&flags.to_be_bytes());
                out.extend_from_slice(&n_idx.to_be_bytes());
                out.extend_from_slice(&d_idx.to_be_bytes());
                let attr_count = u16::from(code.is_some()) + u16::from(!anns.is_empty());
                out.extend_from_slice(&attr_count.to_be_bytes());

                if let Some(code_bytes) = code {
                    let has_lnt = !lnt.is_empty();
                    let lnt_attr_bytes = if has_lnt { 6 + 2 + lnt.len() * 4 } else { 0 };
                    let code_attr_len = 2 + 2 + 4 + code_bytes.len() + 2 + 2 + lnt_attr_bytes;
                    out.extend_from_slice(&code_attr_idx.to_be_bytes());
                    out.extend_from_slice(&(code_attr_len as u32).to_be_bytes());
                    out.extend_from_slice(&max_stack.to_be_bytes());
                    out.extend_from_slice(&max_locals.to_be_bytes());
                    out.extend_from_slice(&(code_bytes.len() as u32).to_be_bytes());
                    out.extend_from_slice(&code_bytes);
                    out.extend_from_slice(&0u16.to_be_bytes()); // exception_table_length
                    out.extend_from_slice(&u16::from(has_lnt).to_be_bytes());
                    if has_lnt {
                        let lnt_len = 2 + lnt.len() * 4;
                        out.extend_from_slice(&lnt_attr_idx.to_be_bytes());
                        out.extend_from_slice(&(lnt_len as u32).to_be_bytes());
                        out.extend_from_slice(&(lnt.len() as u16).to_be_bytes());
                        for (pc, line) in lnt {
                            out.extend_from_slice(&pc.to_be_bytes());
                            out.extend_from_slice(&line.to_be_bytes());
                        }
                    }
                }

                if !anns.is_empty() {
                    write_rva(&mut out, rva_attr_idx, &anns);
                }
            }

            // Class attributes
            let cls_attr_count =
                u16::from(sf_attr_idx.is_some()) + u16::from(bsm_attr_idx.is_some());
            out.extend_from_slice(&cls_attr_count.to_be_bytes());
            if let Some((attr, val)) = sf_attr_idx {
                out.extend_from_slice(&attr.to_be_bytes());
                out.extend_from_slice(&2u32.to_be_bytes());
                out.extend_from_slice(&val.to_be_bytes());
            }
            if let Some(attr) = bsm_attr_idx {
                let mut payload = Vec::new();
                payload.extend_from_slice(&(self.bootstrap_methods.len() as u16).to_be_bytes());
                for (method_ref, args) in &self.bootstrap_methods {
                    payload.extend_from_slice(&method_ref.to_be_bytes());
                    payload.extend_from_slice(&(args.len() as u16).to_be_bytes());
                    for &arg in args {
                        payload.extend_from_slice(&arg.to_be_bytes());
                    }
                }
                out.extend_from_slice(&attr.to_be_bytes());
                out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                out.extend_from_slice(&payload);
            }

            out
        }
    }

    fn write_rva(out: &mut Vec<u8>, attr_name_idx: u16, ann_type_indices: &[u16]) {
        let len = 2 + ann_type_indices.len() * 4;
        out.extend_from_slice(&attr_name_idx.to_be_bytes());
        out.extend_from_slice(&(len as u32).to_be_bytes());
        out.extend_from_slice(&(ann_type_indices.len() as u16).to_be_bytes());
        for &t_idx in ann_type_indices {
            out.extend_from_slice(&t_idx.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes()); // 0 element_value_pairs
        }
    }

    fn emit_u16_op(code: &mut Vec<u8>, opcode: u8, idx: u16) {
        code.push(opcode);
        code.extend_from_slice(&idx.to_be_bytes());
    }

    fn emit_ldc(code: &mut Vec<u8>, idx: u16) {
        if idx <= 255 {
            code.push(0x12); // LDC
            code.push(idx as u8);
        } else {
            emit_u16_op(code, 0x13, idx); // LDC_W
        }
    }

    #[test]
    fn task_action_getenv_and_boolean_get_boolean_provenance() {
        let mut b = SyntheticClassBuilder::new("com/acme/MyTask", "org/gradle/api/DefaultTask")
            .source_file("MyTask.kt");
        let getenv_ref = b.methodref(
            "java/lang/System",
            "getenv",
            "(Ljava/lang/String;)Ljava/lang/String;",
        );
        let bool_ref = b.methodref("java/lang/Boolean", "getBoolean", "(Ljava/lang/String;)Z");

        // bci 0: ACONST_NULL
        // bci 1: INVOKESTATIC System.getenv
        // bci 4: POP
        // bci 5: ACONST_NULL
        // bci 6: INVOKESTATIC Boolean.getBoolean
        // bci 9: POP
        // bci 10: RETURN
        let mut code = vec![0x01];
        emit_u16_op(&mut code, 0xB8, getenv_ref);
        code.push(0x57);
        code.push(0x01);
        emit_u16_op(&mut code, 0xB8, bool_ref);
        code.push(0x57);
        code.push(0xB1);

        b = b.add_method(
            0x0001,
            "run",
            "()V",
            &[TASK_ACTION_DESC],
            2,
            1,
            Some(code),
            &[(0, 14), (5, 18)],
        );

        let bytes = b.build();
        let cv = parse_class(&bytes).expect("parse synthetic MyTask");
        let report = audit_gradle_classes(&[cv], &["buildSrc/build/classes".to_string()])
            .expect("audit MyTask");

        assert_eq!(report.task_classes_found, 1);
        assert_eq!(report.findings.len(), 2);

        assert_eq!(report.findings[0].kind, GradleStaticFindingKind::UncapturedEnvVar);
        assert_eq!(report.findings[0].source_file.as_deref(), Some("MyTask.kt"));
        assert_eq!(report.findings[0].line, Some(14));
        assert_eq!(report.findings[0].bci, 1);
        assert_eq!(report.findings[0].target_api_or_property, "java.lang.System.getenv");

        assert_eq!(
            report.findings[1].kind,
            GradleStaticFindingKind::UncapturedSystemProperty
        );
        assert_eq!(report.findings[1].source_file.as_deref(), Some("MyTask.kt"));
        assert_eq!(report.findings[1].line, Some(18));
        assert_eq!(report.findings[1].bci, 6);
        assert_eq!(
            report.findings[1].target_api_or_property,
            "java.lang.Boolean.getBoolean"
        );
    }

    #[test]
    fn kotlin_annotations_internal_property_read_in_task_action() {
        let mut b =
            SyntheticClassBuilder::new("com/acme/SecretTask", "org/gradle/api/DefaultTask")
                .source_file("SecretTask.kt")
                .add_field(0x0002, "secret", "Ljava/lang/String;", &[]);

        let secret_field = b.fieldref("com/acme/SecretTask", "secret", "Ljava/lang/String;");
        let get_secret_ref =
            b.methodref("com/acme/SecretTask", "getSecret", "()Ljava/lang/String;");

        // Synthetic static holder: getSecret$annotations()V with @Internal
        b = b.add_method(
            0x0001 | ACC_STATIC | ACC_SYNTHETIC,
            "getSecret$annotations",
            "()V",
            &[INTERNAL_DESC],
            0,
            0,
            Some(vec![0xB1]),
            &[],
        );

        // Getter: getSecret() -> ALOAD_0, GETFIELD secret, ARETURN
        let mut getter_code = vec![0x2A];
        emit_u16_op(&mut getter_code, 0xB4, secret_field);
        getter_code.push(0xB0);
        b = b.add_method(
            0x0001,
            "getSecret",
            "()Ljava/lang/String;",
            &[],
            1,
            1,
            Some(getter_code),
            &[(0, 8)],
        );

        // @TaskAction run(): ALOAD_0, INVOKEVIRTUAL getSecret, POP, RETURN
        let mut run_code = vec![0x2A];
        emit_u16_op(&mut run_code, 0xB6, get_secret_ref);
        run_code.push(0x57);
        run_code.push(0xB1);
        b = b.add_method(
            0x0001,
            "run",
            "()V",
            &[TASK_ACTION_DESC],
            1,
            1,
            Some(run_code),
            &[(0, 22)],
        );

        let bytes = b.build();
        let cv = parse_class(&bytes).expect("parse SecretTask");
        let report = audit_gradle_classes(&[cv], &["buildSrc".to_string()]).expect("audit");

        assert_eq!(report.findings.len(), 1);
        let f = &report.findings[0];
        assert_eq!(
            f.kind,
            GradleStaticFindingKind::InternalPropertyReadInTaskAction
        );
        assert_eq!(f.target_api_or_property, "secret");
        assert_eq!(f.source_file.as_deref(), Some("SecretTask.kt"));
        assert_eq!(f.line, Some(22));
        assert_eq!(f.task_entry_point, "com.acme.SecretTask.run");
    }

    #[test]
    fn work_queue_submit_bridges_to_work_action_execute() {
        let mut task_b =
            SyntheticClassBuilder::new("com/acme/WorkerTask", "org/gradle/api/DefaultTask")
                .source_file("WorkerTask.kt");
        let work_cls_idx = task_b.class("com/acme/MyWorkAction");
        let submit_ref = task_b.iface_methodref(
            "org/gradle/workers/WorkQueue",
            "submit",
            "(Ljava/lang/Class;)V",
        );

        // ALOAD_1 (WorkQueue), LDC MyWorkAction.class, INVOKEINTERFACE WorkQueue.submit, RETURN
        let mut task_code = vec![0x2B];
        emit_ldc(&mut task_code, work_cls_idx);
        task_code.push(0xB9);
        task_code.extend_from_slice(&submit_ref.to_be_bytes());
        task_code.push(2);
        task_code.push(0);
        task_code.push(0xB1);

        task_b = task_b.add_method(
            0x0001,
            "run",
            "(Lorg/gradle/workers/WorkQueue;)V",
            &[TASK_ACTION_DESC],
            2,
            2,
            Some(task_code),
            &[(0, 12)],
        );

        let mut action_b =
            SyntheticClassBuilder::new("com/acme/MyWorkAction", "java/lang/Object")
                .interface("org/gradle/workers/WorkAction")
                .source_file("MyWorkAction.kt");
        let pb_start_ref =
            action_b.methodref("java/lang/ProcessBuilder", "start", "()Ljava/lang/Process;");
        let inet_ref = action_b.methodref(
            "java/net/InetAddress",
            "getLocalHost",
            "()Ljava/net/InetAddress;",
        );

        // ACONST_NULL, INVOKEVIRTUAL ProcessBuilder.start, POP, INVOKESTATIC InetAddress.getLocalHost, POP, RETURN
        let mut action_code = vec![0x01];
        emit_u16_op(&mut action_code, 0xB6, pb_start_ref);
        action_code.push(0x57);
        emit_u16_op(&mut action_code, 0xB8, inet_ref);
        action_code.push(0x57);
        action_code.push(0xB1);

        action_b = action_b.add_method(
            0x0001,
            "execute",
            "()V",
            &[],
            2,
            1,
            Some(action_code),
            &[(0, 30), (5, 34)],
        );

        let task_bytes = task_b.build();
        let action_bytes = action_b.build();
        let classes = vec![
            parse_class(&task_bytes).expect("parse WorkerTask"),
            parse_class(&action_bytes).expect("parse MyWorkAction"),
        ];
        let origins = vec!["buildSrc".to_string(), "buildSrc".to_string()];

        let report = audit_gradle_classes(&classes, &origins).expect("audit workqueue");
        let from_task: Vec<&GradleStaticFinding> = report
            .findings
            .iter()
            .filter(|f| f.task_entry_point == "com.acme.WorkerTask.run")
            .collect();
        assert_eq!(from_task.len(), 2);
        assert!(from_task
            .iter()
            .any(|f| f.kind == GradleStaticFindingKind::ExternalProcessExecution
                && f.line == Some(30)));
        assert!(from_task
            .iter()
            .any(|f| f.kind == GradleStaticFindingKind::HostIdentityRead && f.line == Some(34)));
    }

    #[test]
    fn kotlin_dsl_script_untracked_vs_input_file_read() {
        let mut b =
            SyntheticClassBuilder::new("Build_gradle", "org/gradle/kotlin/dsl/KotlinBuildScript")
                .source_file("build.gradle.kts")
                .add_field(
                    0x0002,
                    "trackedFile",
                    "Ljava/io/File;",
                    &["Lorg/gradle/api/tasks/InputFile;"],
                );

        let tracked_field = b.fieldref("Build_gradle", "trackedFile", "Ljava/io/File;");
        let to_path_ref = b.methodref("java/io/File", "toPath", "()Ljava/nio/file/Path;");
        let read_string_ref = b.methodref(
            "java/nio/file/Files",
            "readString",
            "(Ljava/nio/file/Path;)Ljava/lang/String;",
        );

        // 1. Tracked read: ALOAD_0, GETFIELD trackedFile, INVOKEVIRTUAL File.toPath, INVOKESTATIC Files.readString, POP
        // 2. Untracked read: ACONST_NULL, INVOKESTATIC Files.readString, POP, RETURN
        let mut code = vec![0x2A];
        emit_u16_op(&mut code, 0xB4, tracked_field);
        emit_u16_op(&mut code, 0xB6, to_path_ref);
        emit_u16_op(&mut code, 0xB8, read_string_ref);
        code.push(0x57);
        code.push(0x01);
        emit_u16_op(&mut code, 0xB8, read_string_ref);
        code.push(0x57);
        code.push(0xB1);

        let untracked_bci = (code.len() - 5) as u32;
        b = b.add_method(
            0x0001,
            "<init>",
            "()V",
            &[],
            2,
            1,
            Some(code),
            &[(0, 10), (untracked_bci as u16, 15)],
        );

        let bytes = b.build();
        let cv = parse_class(&bytes).expect("parse Build_gradle");
        let report = audit_gradle_classes(&[cv], &[".gradle/kotlin-dsl".to_string()])
            .expect("audit Build_gradle");

        assert_eq!(report.task_classes_found, 1);
        // Only the untracked Files.readString should be flagged (zero FP on trackedFile).
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].kind, GradleStaticFindingKind::UntrackedFileRead);
        assert_eq!(report.findings[0].bci, untracked_bci);
        assert_eq!(report.findings[0].line, Some(15));
        assert_eq!(
            report.findings[0].source_file.as_deref(),
            Some("build.gradle.kts")
        );
    }

    #[test]
    fn discover_gradle_bytecode_roots_finds_expected_dirs_and_jars() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        fs::create_dir_all(root.join("buildSrc/build/classes/kotlin/main")).unwrap();
        fs::create_dir_all(root.join("buildSrc/build/libs")).unwrap();
        fs::write(root.join("buildSrc/build/libs/buildSrc.jar"), b"").unwrap();
        fs::create_dir_all(root.join("build-logic/convention/build/classes")).unwrap();
        fs::create_dir_all(root.join("kotlin-dsl/scripts/abc/classes")).unwrap();
        fs::create_dir_all(root.join(".git/build/classes")).unwrap();

        let discovered = discover_gradle_bytecode_roots(root);
        assert!(discovered.contains(&root.join("buildSrc/build/classes")));
        assert!(discovered.contains(&root.join("buildSrc/build/libs/buildSrc.jar")));
        assert!(discovered.contains(&root.join("build-logic/convention/build/classes")));
        assert!(discovered.contains(&root.join("kotlin-dsl/scripts/abc/classes")));
        assert!(!discovered.contains(&root.join(".git/build/classes")));
    }

    #[test]
    fn stack_slot_accounting_handles_fconst_dconst_lshl_lneg_conversions_and_dup2_x2() {
        let mut b = SyntheticClassBuilder::new("com/acme/SlotTask", "org/gradle/api/DefaultTask")
            .source_file("SlotTask.kt")
            .add_field(
                0x0002,
                "inputFile",
                "Ljava/io/File;",
                &["Lorg/gradle/api/tasks/InputFile;"],
            );

        let tracked_field = b.fieldref("com/acme/SlotTask", "inputFile", "Ljava/io/File;");
        let to_path_ref = b.methodref("java/io/File", "toPath", "()Ljava/nio/file/Path;");
        let read_string_ref = b.methodref(
            "java/nio/file/Files",
            "readString",
            "(Ljava/nio/file/Path;)Ljava/lang/String;",
        );

        let mut code = vec![0x2A]; // ALOAD_0
        emit_u16_op(&mut code, 0xB4, tracked_field); // GETFIELD -> [Tracked]
        code.push(0x0B); // FCONST_0 -> [Tracked, f]
        code.push(0x57); // POP -> [Tracked]
        code.push(0x0F); // DCONST_1 -> [Tracked, d_hi, d_lo]
        code.push(0x90); // D2F -> [Tracked, f]
        code.push(0x8C); // F2L -> [Tracked, l_hi, l_lo]
        code.push(0x75); // LNEG -> [Tracked, l_hi, l_lo]
        code.push(0x04); // ICONST_1 -> [Tracked, l_hi, l_lo, i]
        code.push(0x79); // LSHL -> [Tracked, l_hi, l_lo]
        code.push(0x89); // L2F -> [Tracked, f]
        code.push(0x8C); // F2L -> [Tracked, l_hi, l_lo]
        code.push(0x88); // L2I -> [Tracked, i]
        code.push(0x85); // I2L -> [Tracked, l_hi, l_lo]
        code.push(0x09); // LCONST_0 -> [Tracked, l_hi, l_lo, l0_hi, l0_lo]
        code.push(0x5E); // DUP2_X2 -> [Tracked, l0_hi, l0_lo, l_hi, l_lo, l0_hi, l0_lo]
        code.push(0x58); // POP2
        code.push(0x58); // POP2
        code.push(0x58); // POP2 -> [Tracked]
        emit_u16_op(&mut code, 0xB6, to_path_ref);
        emit_u16_op(&mut code, 0xB8, read_string_ref);
        code.push(0x57); // POP
        code.push(0xB1); // RETURN

        b = b.add_method(
            0x0001,
            "act",
            "()V",
            &[TASK_ACTION_DESC],
            8,
            1,
            Some(code),
            &[(0, 12)],
        );

        let bytes = b.build();
        let cv = parse_class(&bytes).expect("parse SlotTask");
        let report = audit_gradle_classes(&[cv], &["buildSrc".to_string()]).expect("audit");
        assert!(
            report.findings.is_empty(),
            "expected TrackedInputFile to survive slot-width ops without UntrackedFileRead, got {:?}",
            report.findings
        );
    }

    #[test]
    fn instance_lambda_shifts_tracked_param_mask_past_captured_receiver() {
        let mut b =
            SyntheticClassBuilder::new("com/acme/LambdaTask", "org/gradle/api/DefaultTask")
                .source_file("LambdaTask.kt")
                .add_field(
                    0x0002,
                    "inputFile",
                    "Ljava/io/File;",
                    &["Lorg/gradle/api/tasks/InputFile;"],
                );

        let tracked_field = b.fieldref("com/acme/LambdaTask", "inputFile", "Ljava/io/File;");
        let to_path_ref = b.methodref("java/io/File", "toPath", "()Ljava/nio/file/Path;");
        let read_string_ref = b.methodref(
            "java/nio/file/Files",
            "readString",
            "(Ljava/nio/file/Path;)Ljava/lang/String;",
        );
        let mf_ref = b.methodref(
            "java/lang/invoke/LambdaMetafactory",
            "metafactory",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/CallSite;",
        );
        let mf_mh = b.method_handle(6, mf_ref); // REF_invokeStatic
        let sam_mt = b.method_type("()V");
        let lambda_ref = b.methodref("com/acme/LambdaTask", "lambda$act$0", "(Ljava/io/File;)V");
        let lambda_mh = b.method_handle(7, lambda_ref); // REF_invokeSpecial (instance method)
        let inst_mt = b.method_type("()V");
        let bsm_idx = b.bootstrap_method(mf_mh, vec![sam_mt, lambda_mh, inst_mt]);
        let indy_idx = b.invoke_dynamic(
            bsm_idx,
            "run",
            "(Lcom/acme/LambdaTask;Ljava/io/File;)Ljava/lang/Runnable;",
        );

        // @TaskAction act(): captures `this` (arg 0) + `inputFile` (arg 1) into instance lambda
        let mut act_code = vec![0x2A, 0x2A]; // ALOAD_0, ALOAD_0
        emit_u16_op(&mut act_code, 0xB4, tracked_field); // GETFIELD inputFile
        emit_u16_op(&mut act_code, 0xBA, indy_idx);
        act_code.extend_from_slice(&[0x00, 0x00]); // invokedynamic reserved bytes
        act_code.push(0x57); // POP Runnable
        act_code.push(0xB1); // RETURN
        b = b.add_method(
            0x0001,
            "act",
            "()V",
            &[TASK_ACTION_DESC],
            2,
            1,
            Some(act_code),
            &[(0, 10)],
        );

        // Non-static instance lambda body: local 0 = this, local 1 = File
        let mut lam_code = vec![0x2B]; // ALOAD_1 (File)
        emit_u16_op(&mut lam_code, 0xB6, to_path_ref);
        emit_u16_op(&mut lam_code, 0xB8, read_string_ref);
        lam_code.push(0x57); // POP
        lam_code.push(0xB1); // RETURN
        b = b.add_method(
            0x0002 | ACC_SYNTHETIC,
            "lambda$act$0",
            "(Ljava/io/File;)V",
            &[],
            2,
            2,
            Some(lam_code),
            &[(0, 15)],
        );

        let bytes = b.build();
        let cv = parse_class(&bytes).expect("parse LambdaTask");
        let report = audit_gradle_classes(&[cv], &["buildSrc".to_string()]).expect("audit");
        assert!(
            report.findings.is_empty(),
            "expected instance lambda tracked param mask to shift past captured `this`, got {:?}",
            report.findings
        );
    }

    #[test]
    fn classpath_summary_flags_transitive_env_or_clock_read() {
        use super::super::cha_summary::{ClasspathSummary, MethodSummaryEntry};

        let mut b = SyntheticClassBuilder::new("com/acme/SumTask", "org/gradle/api/DefaultTask")
            .source_file("SumTask.kt");
        let helper_ref = b.methodref("com/acme/ExternalHelper", "readClock", "()J");
        let mut code = Vec::new();
        emit_u16_op(&mut code, 0xB8, helper_ref);
        code.push(0x58); // POP2 (long)
        code.push(0xB1); // RETURN
        b = b.add_method(
            0x0001,
            "act",
            "()V",
            &[TASK_ACTION_DESC],
            2,
            1,
            Some(code),
            &[(0, 20)],
        );

        let bytes = b.build();
        let cv = parse_class(&bytes).expect("parse SumTask");
        let classes = vec![cv];
        let origins = vec!["buildSrc".to_string()];

        let without_summary = audit_gradle_classes(&classes, &origins).expect("audit without summary");
        assert!(without_summary.findings.is_empty());

        let summary = ClasspathSummary {
            version: 1,
            classpath_fingerprint: [0u8; 32],
            methods: vec![MethodSummaryEntry {
                class_name: "com/acme/ExternalHelper".to_string(),
                method_name: "readClock".to_string(),
                descriptor: "()J".to_string(),
                flags: FLAG_HAS_ENV_OR_CLOCK,
            }],
            effectively_final_fields: Vec::new(),
        };
        let with_summary = audit_gradle_classes_with_summary(&classes, &origins, Some(&summary))
            .expect("audit with summary");
        assert_eq!(with_summary.findings.len(), 1);
        assert_eq!(
            with_summary.findings[0].kind,
            GradleStaticFindingKind::UncapturedEnvVar
        );
        assert_eq!(
            with_summary.findings[0].target_api_or_property,
            "com.acme.ExternalHelper.readClock"
        );
    }
}
