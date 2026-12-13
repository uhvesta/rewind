//! `rewind unleash` Phase 0/1 on real bytecode: enumerate compiled JVM test classes and build
//! per-class [`TestRiskProfile`]s from their constant pools and instructions.
//!
//! A test class's profile covers the class itself, its superclass chain, and every *project*
//! class (one found in the scanned class directories, never in a jar) reachable through
//! constant-pool class references up to [`REACHABILITY_DEPTH`] hops. Counts are static evidence
//! of a hazard surface, not proof of a flake; a class whose reachable code could not be parsed
//! keeps an explicit `riskUnknown` profile so it is never pruned.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

use super::{RiskVector, TestRiskProfile};
use crate::classfile::parser::{
    parse_class, ClassView, Operand, ACC_ABSTRACT, ACC_ANNOTATION, ACC_FINAL, ACC_INTERFACE,
    ACC_PUBLIC, ACC_STATIC, ACC_SYNCHRONIZED,
};

/// Constant-pool reachability depth used for risk profiling.
pub const REACHABILITY_DEPTH: usize = 3;

/// Method annotation descriptors that mark a test method.
pub const TEST_METHOD_ANNOTATIONS: &[(&str, &str)] = &[
    ("Lorg/junit/Test;", "junit4"),
    ("Lorg/junit/jupiter/api/Test;", "junit5"),
    ("Lorg/junit/jupiter/params/ParameterizedTest;", "junit5"),
    ("Lorg/junit/jupiter/api/RepeatedTest;", "junit5"),
    ("Lorg/junit/jupiter/api/TestFactory;", "junit5"),
    ("Lorg/testng/annotations/Test;", "testng"),
];

const JUNIT3_TEST_CASE: &str = "junit/framework/TestCase";

/// One enumerated, runnable test class with its bytecode risk profile.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestClassInfo {
    /// Binary class name (`com.acme.FooTest`).
    pub class_name: String,
    /// Execution-context key (module / suite) this class runs in.
    pub module: String,
    /// `junit4`, `junit5`, `testng`, `junit3`, or `mixed`.
    pub framework: String,
    /// Test method names (own and inherited), sorted.
    pub test_methods: Vec<String>,
    /// `SourceFile` attribute, when compiled with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_file: Option<String>,
    /// First source line of each test method (from `LineNumberTable`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub method_lines: BTreeMap<String, u32>,
    pub profile: TestRiskProfile,
    /// `true` when some reachable project class could not be analyzed: never prune.
    pub risk_unknown: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analysis_note: Option<String>,
}

impl TestClassInfo {
    /// `File.java:line` for `method` (falls back to the class name).
    pub fn method_location(&self, method: &str) -> String {
        let file = self
            .source_file
            .clone()
            .unwrap_or_else(|| format!("{}.java", self.simple_name()));
        match self.method_lines.get(method) {
            Some(line) => format!("{file}:{line} ({}#{method})", self.class_name),
            None => format!("{file} ({}#{method})", self.class_name),
        }
    }

    pub fn simple_name(&self) -> &str {
        self.class_name.rsplit('.').next().unwrap_or(&self.class_name)
    }
}

#[derive(Clone, Debug, Default)]
struct FieldFacts {
    is_final: bool,
    descriptor: String,
}

/// Per-class static facts computed once and merged along reachability paths.
#[derive(Clone, Debug, Default)]
struct ClassFacts {
    risk: RiskVector,
    static_written_keys: BTreeSet<String>,
    static_read_keys: BTreeSet<String>,
    refs: BTreeSet<String>,
    super_class: Option<String>,
}

#[derive(Clone, Debug)]
struct ParsedClass {
    access_flags: u16,
    super_class: Option<String>,
    source_file: Option<String>,
    /// (name, access, descriptor, annotation descriptors, first line)
    methods: Vec<(String, u16, String, Vec<String>, Option<u32>)>,
}

/// All classes found in the project's class directories, keyed by internal name.
#[derive(Clone, Debug, Default)]
pub struct ClassIndex {
    bytes: BTreeMap<String, Vec<u8>>,
    /// Paths whose bytes failed to parse, keyed by path-derived internal name.
    unparseable: BTreeMap<String, String>,
}

fn internal_name_from_path(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let s = rel.to_string_lossy().replace('\\', "/");
    s.strip_suffix(".class").map(str::to_string)
}

impl ClassIndex {
    /// Walks every directory in `roots` (non-directories are ignored) for `.class` files.
    pub fn from_dirs(roots: &[PathBuf]) -> Result<Self> {
        let mut idx = ClassIndex::default();
        for root in roots {
            if !root.is_dir() {
                continue;
            }
            for entry in WalkDir::new(root).follow_links(true).sort_by_file_name() {
                let entry = match entry {
                    Ok(e) => e,
                    Err(_) => continue,
                };
                let path = entry.path();
                if !entry.file_type().is_file()
                    || path.extension().and_then(|e| e.to_str()) != Some("class")
                {
                    continue;
                }
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name == "module-info.class" || name == "package-info.class" {
                    continue;
                }
                // Skip multi-release overlays; the base version is what Java 8+ loads first.
                if path.components().any(|c| c.as_os_str() == "versions")
                    && path.to_string_lossy().contains("META-INF")
                {
                    continue;
                }
                let bytes = fs::read(path)
                    .with_context(|| format!("failed to read {}", path.display()))?;
                let fallback = internal_name_from_path(root, path).unwrap_or_default();
                idx.insert_bytes(&fallback, bytes);
            }
        }
        Ok(idx)
    }

    /// Adds one class; `fallback_name` is used only when the bytes do not parse.
    pub fn insert_bytes(&mut self, fallback_name: &str, bytes: Vec<u8>) {
        match parse_class(&bytes) {
            Ok(cv) => {
                let name = cv.this_class.to_string();
                // First root wins (classpath order).
                self.bytes.entry(name).or_insert(bytes);
            }
            Err(e) => {
                if !fallback_name.is_empty() {
                    self.unparseable
                        .insert(fallback_name.to_string(), format!("{e:#}"));
                }
            }
        }
    }

    pub fn contains(&self, internal: &str) -> bool {
        self.bytes.contains_key(internal) || self.unparseable.contains_key(internal)
    }

    pub fn class_names(&self) -> impl Iterator<Item = &String> {
        self.bytes.keys()
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

fn strip_array_descriptor(name: &str) -> Option<&str> {
    let trimmed = name.trim_start_matches('[');
    if trimmed.len() != name.len() {
        // Array class: `[Lpkg/Foo;` or `[I`.
        trimmed.strip_prefix('L').and_then(|s| s.strip_suffix(';'))
    } else {
        Some(name)
    }
}

fn parse_summary(cv: &ClassView<'_>) -> ParsedClass {
    let methods = cv
        .methods
        .iter()
        .map(|m| {
            let first_line = m.code.as_ref().and_then(|c| {
                c.line_numbers
                    .iter()
                    .min_by_key(|ln| ln.start_pc)
                    .map(|ln| u32::from(ln.line_number))
            });
            (
                m.name.to_string(),
                m.access_flags,
                m.descriptor.to_string(),
                m.annotations.iter().map(|a| a.descriptor.clone()).collect(),
                first_line,
            )
        })
        .collect();
    ParsedClass {
        access_flags: cv.access_flags,
        super_class: cv.super_class.as_ref().map(|s| s.to_string()),
        source_file: cv.source_file.as_ref().map(|s| s.to_string()),
        methods,
    }
}

const HASH_ORDER_TYPES: &[&str] = &[
    "java/util/HashMap",
    "java/util/HashSet",
    "java/util/Hashtable",
    "java/util/IdentityHashMap",
    "java/util/WeakHashMap",
    "java/util/concurrent/ConcurrentHashMap",
];

const COLLECTION_MUTATORS: &[&str] = &[
    "add", "addAll", "put", "putAll", "putIfAbsent", "remove", "removeAll", "removeIf",
    "retainAll", "clear", "set", "offer", "push", "poll", "pop", "compute", "computeIfAbsent",
    "computeIfPresent", "merge", "replace", "replaceAll", "addFirst", "addLast",
];

fn is_collection_descriptor(desc: &str) -> bool {
    desc.starts_with("Ljava/util/") || desc.starts_with('[')
}

/// Classifies one invoke / `new` / field reference into [`RiskVector`] counters.
fn classify_member(risk: &mut RiskVector, opcode: u8, owner: &str, name: &str, desc: &str) {
    let is_new = opcode == 0xbb;
    // Threads
    if owner == "java/lang/Thread" && (is_new || name == "start") {
        risk.threads += 1;
    }
    if owner == "java/lang/Thread" && name == "sleep" {
        risk.timers_clocks += 1;
    }
    // Async
    if (owner.starts_with("java/util/concurrent/")
        && (owner.contains("Executor")
            || owner.ends_with("ForkJoinPool")
            || owner.ends_with("CompletableFuture")))
        || owner == "java/util/Timer"
    {
        risk.async_tasks += 1;
    }
    // Locks & atomics & sync helpers
    if owner.starts_with("java/util/concurrent/locks/")
        || owner.starts_with("java/util/concurrent/atomic/")
        || matches!(
            owner,
            "java/util/concurrent/CountDownLatch"
                | "java/util/concurrent/CyclicBarrier"
                | "java/util/concurrent/Semaphore"
                | "java/util/concurrent/Phaser"
        )
    {
        risk.locks_atomics += 1;
    }
    // Clocks, timers, time zone and locale defaults
    let clock = match (owner, name) {
        ("java/lang/System", "currentTimeMillis" | "nanoTime") => true,
        ("java/util/Date", "<init>") => desc == "()V",
        ("java/util/Calendar", "getInstance") => true,
        ("java/util/TimeZone", "getDefault") => true,
        ("java/util/Locale", "getDefault") => true,
        ("java/text/SimpleDateFormat", "<init>") => true,
        ("java/text/DateFormat", _) if name.ends_with("Instance") => true,
        ("java/text/NumberFormat", _) if name.ends_with("Instance") => desc.starts_with("()"),
        ("java/text/DecimalFormat", "<init>") => true,
        ("java/lang/Object", "wait") => desc == "(J)V" || desc == "(JI)V",
        ("java/lang/String", "toUpperCase" | "toLowerCase") => desc == "()Ljava/lang/String;",
        ("java/lang/String", "format") => desc.starts_with("(Ljava/lang/String;"),
        ("java/time/ZoneId", "systemDefault") => true,
        ("java/time/format/DateTimeFormatter", "ofPattern") => {
            desc == "(Ljava/lang/String;)Ljava/time/format/DateTimeFormatter;"
        }
        (o, "now") if o.starts_with("java/time/") => true,
        _ => false,
    };
    if clock {
        risk.timers_clocks += 1;
    }
    // Hash / reflection order and randomness
    let rng = HASH_ORDER_TYPES.contains(&owner)
        || (owner == "java/lang/Class"
            && matches!(
                name,
                "getDeclaredFields"
                    | "getDeclaredMethods"
                    | "getDeclaredConstructors"
                    | "getMethods"
                    | "getFields"
                    | "getConstructors"
            ))
        || owner == "java/util/Random"
        || (owner == "java/lang/Math" && name == "random")
        || (owner == "java/util/UUID" && name == "randomUUID")
        || owner == "java/util/ServiceLoader";
    if rng {
        risk.rng_hash += 1;
    }
    // External I/O
    if owner.starts_with("java/net/")
        || owner.starts_with("java/sql/")
        || owner.starts_with("java/nio/file/")
        || owner.starts_with("java/io/File")
        || owner.starts_with("java/nio/channels/")
    {
        risk.io_net_db += 1;
        let writes = matches!(owner, "java/io/FileOutputStream" | "java/io/FileWriter")
            || (owner == "java/nio/file/Files"
                && (name.starts_with("write")
                    || name.starts_with("newOutputStream")
                    || name.starts_with("newBufferedWriter")
                    || name.starts_with("create")
                    || name.starts_with("delete")
                    || name == "move"
                    || name == "copy"))
            || (owner == "java/io/File"
                && matches!(name, "delete" | "createNewFile" | "mkdir" | "mkdirs" | "renameTo"));
        let reads = matches!(owner, "java/io/FileInputStream" | "java/io/FileReader")
            || (owner == "java/nio/file/Files"
                && (name.starts_with("read")
                    || name.starts_with("newInputStream")
                    || name.starts_with("newBufferedReader")
                    || name == "lines"
                    || name == "exists"
                    || name == "list"));
        if writes {
            risk.file_writes += 1;
        }
        if reads {
            risk.file_reads += 1;
        }
    }
}

fn dotted(internal: &str) -> String {
    internal.replace('/', ".")
}

fn compute_facts(
    cv: &ClassView<'_>,
    index_fields: &BTreeMap<(String, String), FieldFacts>,
    is_project: &dyn Fn(&str) -> bool,
) -> ClassFacts {
    let mut facts = ClassFacts {
        super_class: cv.super_class.as_ref().map(|s| s.to_string()),
        ..ClassFacts::default()
    };
    // Constant-pool class references (reachability edges).
    for idx in 1..cv.cp.len() {
        let Ok(idx16) = u16::try_from(idx) else {
            break;
        };
        if cv.cp.slot(idx16).map(|s| s.tag) != Some(7) {
            continue;
        }
        if let Ok(name) = cv.cp.class_name(idx16) {
            if let Some(n) = strip_array_descriptor(&name) {
                if n != &*cv.this_class && is_project(n) {
                    facts.refs.insert(n.to_string());
                }
            }
        }
    }

    for m in &cv.methods {
        if (m.access_flags & ACC_SYNCHRONIZED) != 0 {
            facts.risk.locks_atomics += 1;
        }
        let Some(code) = m.code.as_ref() else {
            continue;
        };
        let Ok(instrs) = code.decode_instructions() else {
            continue;
        };
        let in_clinit = m.name == "<clinit>";
        let mut pending_static_collection: Option<(String, usize)> = None;
        for (i, ins) in instrs.iter().enumerate() {
            let cp_idx = match ins.operand {
                Operand::CpIndex(ix) => Some(ix),
                Operand::InvokeInterface { cp_index, .. } => Some(cp_index),
                _ => None,
            };
            match ins.opcode {
                0xc2 => facts.risk.locks_atomics += 1, // monitorenter
                0xbb => {
                    if let Some(name) = cp_idx.and_then(|ix| cv.cp.class_name(ix).ok()) {
                        classify_member(&mut facts.risk, 0xbb, &name, "<init>", "");
                    }
                }
                0xb2 | 0xb3 => {
                    let Some(mr) = cp_idx.and_then(|ix| cv.cp.member_ref(ix).ok()) else {
                        continue;
                    };
                    if !is_project(&*mr.owner) {
                        continue;
                    }
                    let key = format!("{}.{}", dotted(&mr.owner), mr.name);
                    let field = index_fields.get(&(mr.owner.to_string(), mr.name.to_string()));
                    let is_final = field.map(|f| f.is_final).unwrap_or(false);
                    let desc = field
                        .map(|f| f.descriptor.as_str())
                        .unwrap_or(&*mr.descriptor);
                    let collection = is_collection_descriptor(desc);
                    if ins.opcode == 0xb3 {
                        if !in_clinit {
                            facts.risk.static_writes += 1;
                            facts.static_written_keys.insert(key);
                        }
                    } else {
                        if !is_final || collection {
                            facts.risk.static_reads += 1;
                            facts.static_read_keys.insert(key.clone());
                        }
                        if collection && !in_clinit {
                            pending_static_collection = Some((key, i));
                        }
                    }
                }
                0xb6..=0xb9 => {
                    let Some(mr) = cp_idx.and_then(|ix| cv.cp.member_ref(ix).ok()) else {
                        continue;
                    };
                    classify_member(&mut facts.risk, ins.opcode, &mr.owner, &mr.name, &mr.descriptor);
                    if let Some((key, at)) = pending_static_collection.as_ref() {
                        if i - at <= 8
                            && mr.owner.starts_with("java/util/")
                            && COLLECTION_MUTATORS.contains(&&*mr.name)
                        {
                            facts.risk.static_writes += 1;
                            facts.static_written_keys.insert(key.clone());
                            pending_static_collection = None;
                        } else if i - at > 8 {
                            pending_static_collection = None;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    facts
}

fn add_risk(into: &mut RiskVector, from: &RiskVector) {
    into.threads += from.threads;
    into.async_tasks += from.async_tasks;
    into.locks_atomics += from.locks_atomics;
    into.timers_clocks += from.timers_clocks;
    into.rng_hash += from.rng_hash;
    into.io_net_db += from.io_net_db;
    into.static_writes += from.static_writes;
    into.static_reads += from.static_reads;
    into.file_writes += from.file_writes;
    into.file_reads += from.file_reads;
}

/// Pre-parsed facts for every class in a [`ClassIndex`].
pub struct ClassFactsTable {
    parsed: BTreeMap<String, ParsedClass>,
    facts: BTreeMap<String, ClassFacts>,
    unparseable: BTreeMap<String, String>,
}

impl ClassFactsTable {
    pub fn build(index: &ClassIndex) -> Self {
        let mut fields = BTreeMap::new();
        let mut views = Vec::new();
        let mut unparseable = index.unparseable.clone();
        for (name, bytes) in &index.bytes {
            match parse_class(bytes) {
                Ok(cv) => {
                    for f in &cv.fields {
                        if (f.access_flags & ACC_STATIC) != 0 {
                            fields.insert(
                                (name.clone(), f.name.to_string()),
                                FieldFacts {
                                    is_final: (f.access_flags & ACC_FINAL) != 0,
                                    descriptor: f.descriptor.to_string(),
                                },
                            );
                        }
                    }
                    views.push((name.clone(), cv));
                }
                Err(e) => {
                    unparseable.insert(name.clone(), format!("{e:#}"));
                }
            }
        }
        let is_project = |n: &str| index.contains(n);
        let mut parsed = BTreeMap::new();
        let mut facts = BTreeMap::new();
        for (name, cv) in &views {
            parsed.insert(name.clone(), parse_summary(cv));
            facts.insert(name.clone(), compute_facts(cv, &fields, &is_project));
        }
        Self {
            parsed,
            facts,
            unparseable,
        }
    }

    /// Superclass chain inside the index (excluding the class itself).
    fn super_chain(&self, internal: &str) -> Vec<String> {
        let mut chain = Vec::new();
        let mut cur = self.parsed.get(internal).and_then(|p| p.super_class.clone());
        while let Some(s) = cur {
            if chain.contains(&s) || chain.len() > 32 {
                break;
            }
            chain.push(s.clone());
            cur = self.parsed.get(&s).and_then(|p| p.super_class.clone());
        }
        chain
    }

    /// Returns `(framework, test methods)` when `internal` is a runnable test class.
    fn test_methods_of(&self, internal: &str) -> Option<(String, Vec<String>)> {
        let pc = self.parsed.get(internal)?;
        if (pc.access_flags & (ACC_ABSTRACT | ACC_INTERFACE | ACC_ANNOTATION)) != 0 {
            return None;
        }
        let simple = internal.rsplit('/').next().unwrap_or(internal);
        if simple.contains('$') {
            return None;
        }
        let mut frameworks = BTreeSet::new();
        let mut methods = BTreeSet::new();
        let mut chain = vec![internal.to_string()];
        chain.extend(self.super_chain(internal));
        let junit3 = chain.iter().any(|c| c == JUNIT3_TEST_CASE);
        for cls in &chain {
            let Some(p) = self.parsed.get(cls) else {
                continue;
            };
            for (name, access, desc, annos, _) in &p.methods {
                if let Some((_, fw)) = TEST_METHOD_ANNOTATIONS
                    .iter()
                    .find(|(d, _)| annos.iter().any(|a| a == d))
                {
                    frameworks.insert(*fw);
                    methods.insert(name.clone());
                } else if junit3
                    && name.starts_with("test")
                    && desc == "()V"
                    && (access & ACC_PUBLIC) != 0
                    && (access & ACC_STATIC) == 0
                {
                    frameworks.insert("junit3");
                    methods.insert(name.clone());
                }
            }
        }
        if methods.is_empty() {
            return None;
        }
        let framework = if frameworks.len() == 1 {
            frameworks.into_iter().next().unwrap_or("junit4").to_string()
        } else {
            "mixed".to_string()
        };
        Some((framework, methods.into_iter().collect()))
    }

    /// Merges facts over the class, its superclass chain, and project classes reachable
    /// within [`REACHABILITY_DEPTH`] constant-pool hops.
    fn reachable_profile(&self, internal: &str) -> (TestRiskProfile, bool, Option<String>) {
        let mut profile = TestRiskProfile {
            test_id: dotted(internal),
            ..TestRiskProfile::default()
        };
        let mut unknown = false;
        let mut note = None;
        let mut seen = BTreeSet::new();
        let mut queue = VecDeque::new();
        queue.push_back((internal.to_string(), 0usize));
        for s in self.super_chain(internal) {
            queue.push_back((s, 0));
        }
        while let Some((name, depth)) = queue.pop_front() {
            if !seen.insert(name.clone()) {
                continue;
            }
            if let Some(err) = self.unparseable.get(&name) {
                unknown = true;
                note.get_or_insert_with(|| {
                    format!("could not analyze reachable class {}: {err}", dotted(&name))
                });
                continue;
            }
            let Some(f) = self.facts.get(&name) else {
                continue;
            };
            add_risk(&mut profile.risk, &f.risk);
            profile
                .static_written_keys
                .extend(f.static_written_keys.iter().cloned());
            profile
                .static_read_keys
                .extend(f.static_read_keys.iter().cloned());
            if depth < REACHABILITY_DEPTH {
                for r in &f.refs {
                    if !seen.contains(r) {
                        queue.push_back((r.clone(), depth + 1));
                    }
                }
            }
        }
        (profile, unknown, note)
    }
}

/// Enumerates runnable test classes among `test_classes` (internal names, normally every class
/// under the compiled test roots) and profiles each one against the whole `table`.
pub fn enumerate_test_classes(
    table: &ClassFactsTable,
    test_classes: &BTreeSet<String>,
    module: &str,
) -> Vec<TestClassInfo> {
    let mut out = Vec::new();
    for internal in test_classes {
        let Some((framework, test_methods)) = table.test_methods_of(internal) else {
            continue;
        };
        let (profile, risk_unknown, analysis_note) = table.reachable_profile(internal);
        let mut method_lines = BTreeMap::new();
        let mut chain = vec![internal.clone()];
        chain.extend(table.super_chain(internal));
        for cls in &chain {
            if let Some(p) = table.parsed.get(cls) {
                for (name, _, _, _, line) in &p.methods {
                    if let Some(l) = line {
                        if test_methods.contains(name) {
                            method_lines.entry(name.clone()).or_insert(*l);
                        }
                    }
                }
            }
        }
        let source_file = table.parsed.get(internal).and_then(|p| p.source_file.clone());
        out.push(TestClassInfo {
            class_name: dotted(internal),
            module: module.to_string(),
            framework,
            test_methods,
            source_file,
            method_lines,
            profile,
            risk_unknown,
            analysis_note,
        });
    }
    out
}

/// Internal names of every class under `roots` (directories only).
pub fn class_names_under(roots: &[PathBuf]) -> Result<BTreeSet<String>> {
    Ok(ClassIndex::from_dirs(roots)?.class_names().cloned().collect())
}

/// Conventional compiled-test-class roots of a Gradle or Maven module directory.
pub fn conventional_test_class_roots(module_dir: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for lang in ["java", "kotlin", "groovy", "scala"] {
        let base = module_dir.join("build").join("classes").join(lang);
        if let Ok(rd) = fs::read_dir(&base) {
            let mut dirs: Vec<PathBuf> = rd
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| {
                    p.is_dir()
                        && p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with("test"))
                })
                .collect();
            dirs.sort();
            roots.extend(dirs);
        }
    }
    let maven = module_dir.join("target").join("test-classes");
    if maven.is_dir() {
        roots.push(maven);
    }
    roots
        .into_iter()
        .filter(|r| dir_has_class_files(r))
        .collect()
}

/// Conventional compiled main-class roots of a Gradle or Maven module directory.
pub fn conventional_main_class_roots(module_dir: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for lang in ["java", "kotlin", "groovy", "scala"] {
        let main = module_dir.join("build").join("classes").join(lang).join("main");
        if main.is_dir() {
            roots.push(main);
        }
    }
    let maven = module_dir.join("target").join("classes");
    if maven.is_dir() {
        roots.push(maven);
    }
    roots
}

fn dir_has_class_files(dir: &Path) -> bool {
    WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
        .any(|e| e.file_type().is_file() && e.path().extension().and_then(|x| x.to_str()) == Some("class"))
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::*;
    use super::super::prune_pure_tests;
    use super::*;

    fn fixture_index() -> ClassIndex {
        let mut idx = ClassIndex::default();
        for bytes in [
            FIXTURE_JUNIT4_TEST,
            FIXTURE_HELPER,
            FIXTURE_JUNIT5_TEST,
            FIXTURE_ABSTRACT_BASE,
            FIXTURE_INHERITS_TEST,
        ] {
            idx.insert_bytes("", bytes.to_vec());
        }
        idx
    }

    #[test]
    fn enumerates_junit4_junit5_and_inherited_tests_but_not_abstract_or_helpers() {
        let idx = fixture_index();
        assert_eq!(idx.len(), 5);
        let table = ClassFactsTable::build(&idx);
        let names: BTreeSet<String> = idx.class_names().cloned().collect();
        let classes = enumerate_test_classes(&table, &names, "m");
        let got: Vec<(&str, &str, Vec<&str>)> = classes
            .iter()
            .map(|c| {
                (
                    c.class_name.as_str(),
                    c.framework.as_str(),
                    c.test_methods.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                ("fx.FixtureInheritsTest", "junit4", vec!["inherited"]),
                ("fx.FixtureJUnit4Test", "junit4", vec!["first", "second"]),
                ("fx.FixtureJUnit5Test", "junit5", vec!["runsThread"]),
            ]
        );
        let j4 = &classes[1];
        assert_eq!(j4.source_file.as_deref(), Some("FixtureJUnit4Test.java"));
        assert!(j4.method_lines.contains_key("first"));
        assert!(j4.method_location("first").starts_with("FixtureJUnit4Test.java:"));
    }

    #[test]
    fn risk_profiles_come_from_bytecode_and_reachable_project_classes() {
        let idx = fixture_index();
        let table = ClassFactsTable::build(&idx);
        let names: BTreeSet<String> = idx.class_names().cloned().collect();
        let classes = enumerate_test_classes(&table, &names, "m");
        let by_name: BTreeMap<&str, &TestClassInfo> =
            classes.iter().map(|c| (c.class_name.as_str(), c)).collect();

        let j4 = by_name["fx.FixtureJUnit4Test"];
        assert!(!j4.risk_unknown);
        assert!(j4.profile.risk.rng_hash >= 1, "HashMap: {:?}", j4.profile.risk);
        // currentTimeMillis lives in FixtureHelper, one constant-pool hop away.
        assert!(j4.profile.risk.timers_clocks >= 1, "{:?}", j4.profile.risk);
        assert_eq!(j4.profile.risk.threads, 0);
        assert!(j4
            .profile
            .static_written_keys
            .contains("fx.FixtureJUnit4Test.counter"));
        // SEEN.add(..) on a static collection is a write even though the field is final.
        assert!(j4.profile.static_written_keys.contains("fx.FixtureHelper.SEEN"));
        assert!(j4.profile.static_read_keys.contains("fx.FixtureJUnit4Test.counter"));
        assert!(j4.profile.static_read_keys.contains("fx.FixtureHelper.SEEN"));

        let j5 = by_name["fx.FixtureJUnit5Test"];
        assert!(j5.profile.risk.threads >= 1, "{:?}", j5.profile.risk);
        assert!(j5.profile.risk.locks_atomics >= 1, "monitorenter: {:?}", j5.profile.risk);
        assert_eq!(j5.profile.risk.rng_hash, 0);
        assert!(j5.profile.static_written_keys.is_empty());

        let inh = by_name["fx.FixtureInheritsTest"];
        assert!(inh.profile.risk.is_intrinsically_pure(), "{:?}", inh.profile.risk);

        let profiles: Vec<TestRiskProfile> = classes.iter().map(|c| c.profile.clone()).collect();
        let prune = prune_pure_tests(&profiles);
        assert_eq!(prune.pruned_pure_tests, vec!["fx.FixtureInheritsTest".to_string()]);
        assert!(prune
            .retained_for_concurrency
            .contains(&"fx.FixtureJUnit5Test".to_string()));
    }

    #[test]
    fn unparseable_reachable_class_marks_profile_unknown() {
        let mut idx = ClassIndex::default();
        idx.insert_bytes("", FIXTURE_JUNIT4_TEST.to_vec());
        idx.insert_bytes("fx/FixtureHelper", vec![0xca, 0xfe, 0xba, 0xbe, 0, 0]);
        let table = ClassFactsTable::build(&idx);
        let names: BTreeSet<String> = ["fx/FixtureJUnit4Test".to_string()].into();
        let classes = enumerate_test_classes(&table, &names, "m");
        assert_eq!(classes.len(), 1);
        assert!(classes[0].risk_unknown);
        assert!(classes[0]
            .analysis_note
            .as_deref()
            .unwrap_or("")
            .contains("fx.FixtureHelper"));
    }

    #[test]
    fn conventional_roots_find_gradle_and_maven_test_dirs_with_classes() {
        let dir = tempfile::tempdir().unwrap();
        let m = dir.path();
        let g = m.join("build/classes/java/test/fx");
        fs::create_dir_all(&g).unwrap();
        fs::write(g.join("FixtureJUnit4Test.class"), FIXTURE_JUNIT4_TEST).unwrap();
        fs::create_dir_all(m.join("build/classes/kotlin/test")).unwrap(); // empty: ignored
        let mv = m.join("target/test-classes/fx");
        fs::create_dir_all(&mv).unwrap();
        fs::write(mv.join("FixtureJUnit5Test.class"), FIXTURE_JUNIT5_TEST).unwrap();
        let roots = conventional_test_class_roots(m);
        assert_eq!(
            roots,
            vec![m.join("build/classes/java/test"), m.join("target/test-classes")]
        );
        let names = class_names_under(&roots).unwrap();
        assert!(names.contains("fx/FixtureJUnit4Test"));
        assert!(names.contains("fx/FixtureJUnit5Test"));
    }
}
