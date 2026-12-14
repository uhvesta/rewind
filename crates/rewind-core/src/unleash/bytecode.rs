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
    descriptor_param_count, descriptor_return_type, parse_class, parse_descriptor_param_types,
    ClassView, CodeView, Instruction, Operand, ACC_ABSTRACT, ACC_ANNOTATION, ACC_FINAL,
    ACC_INTERFACE, ACC_PRIVATE, ACC_PUBLIC, ACC_STATIC, ACC_SYNCHRONIZED, ACC_SYNTHETIC,
};

/// Constant-pool reachability depth used for risk profiling.
pub const REACHABILITY_DEPTH: usize = 5;

/// Maximum number of CHA subtype edges traversed per interface/base class.
const MAX_CHA_SUBTYPES: usize = 32;

/// Method annotation descriptors that mark a test method.
pub const TEST_METHOD_ANNOTATIONS: &[(&str, &str)] = &[
    ("Lorg/junit/Test;", "junit4"),
    ("Lorg/junit/jupiter/api/Test;", "junit5"),
    ("Lorg/junit/jupiter/params/ParameterizedTest;", "junit5"),
    ("Lorg/junit/jupiter/api/RepeatedTest;", "junit5"),
    ("Lorg/junit/jupiter/api/TestFactory;", "junit5"),
    ("Lorg/junit/jupiter/api/TestTemplate;", "junit5"),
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
    file_written_paths: BTreeSet<String>,
    file_read_paths: BTreeSet<String>,
    mutation_unknown: bool,
    mutation_unknown_note: Option<String>,
    refs: BTreeSet<String>,
    super_class: Option<String>,
}

#[derive(Clone, Debug)]
struct ParsedClass {
    access_flags: u16,
    super_class: Option<String>,
    interfaces: Vec<String>,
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
    match s.rsplit_once('.') {
        Some((stem, ext)) if ext.eq_ignore_ascii_case("class") => Some(stem.to_string()),
        _ => None,
    }
}

impl ClassIndex {
    fn insert_dir(&mut self, root: &Path) -> Result<()> {
        if !root.is_dir() {
            return Ok(());
        }
        for entry in WalkDir::new(root).follow_links(true).sort_by_file_name() {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };
            let path = entry.path();
            if !entry.file_type().is_file()
                || !path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("class"))
            {
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.eq_ignore_ascii_case("module-info.class")
                || name.eq_ignore_ascii_case("package-info.class")
            {
                continue;
            }
            // Skip multi-release overlays; the base version is what Java 8+ loads first.
            if path.components().any(|c| c.as_os_str() == "versions")
                && path.to_string_lossy().contains("META-INF")
            {
                continue;
            }
            let bytes =
                fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
            let fallback = internal_name_from_path(root, path).unwrap_or_default();
            self.insert_bytes(&fallback, bytes);
        }
        Ok(())
    }

    /// Walks every directory in `roots` (non-directories are ignored) for `.class` files.
    pub fn from_dirs(roots: &[PathBuf]) -> Result<Self> {
        let mut idx = ClassIndex::default();
        for root in roots {
            idx.insert_dir(root)?;
        }
        Ok(idx)
    }

    /// Reads a `.jar`/`.zip` archive and indexes all class files inside it.
    pub fn insert_jar(&mut self, jar_path: &Path) -> Result<usize> {
        let bytes = fs::read(jar_path)
            .with_context(|| format!("failed to read JAR {}", jar_path.display()))?;
        let label = jar_path.to_string_lossy();
        let (classes, _) =
            crate::classfile::zip_scan::scan_jar_class_entries(&bytes, &label, None)?;
        let count = classes.len();
        for entry in classes {
            self.insert_bytes(&entry.internal_name, entry.bytes);
        }
        Ok(count)
    }

    /// Indexes `.class` files across directories, `.jar`/`.zip` archives, and loose `.class` files.
    /// Corrupt archives are recorded in `unparseable` so they never abort classpath indexing.
    pub fn from_classpath(entries: &[PathBuf]) -> Result<Self> {
        let mut idx = ClassIndex::default();
        for entry in entries {
            if entry.is_dir() {
                idx.insert_dir(entry)?;
            } else if entry.is_file() {
                let ext = entry
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_ascii_lowercase());
                match ext.as_deref() {
                    Some("jar") | Some("zip") => {
                        if let Err(e) = idx.insert_jar(entry) {
                            idx.unparseable
                                .insert(entry.to_string_lossy().into_owned(), format!("{e:#}"));
                        }
                    }
                    Some("class") => {
                        let name = entry
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("");
                        if name.eq_ignore_ascii_case("module-info.class")
                            || name.eq_ignore_ascii_case("package-info.class")
                        {
                            continue;
                        }
                        let bytes = fs::read(entry)
                            .with_context(|| format!("failed to read {}", entry.display()))?;
                        let fallback = entry
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_string();
                        idx.insert_bytes(&fallback, bytes);
                    }
                    _ => {}
                }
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
        interfaces: cv.interfaces.iter().map(|s| s.to_string()).collect(),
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
    // Collection / List / Set
    "add",
    "addAll",
    "clear",
    "remove",
    "removeAll",
    "removeIf",
    "retainAll",
    "set",
    "sort",
    "replaceAll",
    // Collections static algorithms (addAll, replaceAll already above)
    "reverse",
    "swap",
    "shuffle",
    "rotate",
    "fill",
    "copy",
    // Queue / Deque / SequencedCollection / BlockingQueue / BlockingDeque
    "offer",
    "offerFirst",
    "offerLast",
    "poll",
    "pollFirst",
    "pollLast",
    "push",
    "pop",
    "addFirst",
    "addLast",
    "removeFirst",
    "removeLast",
    "removeFirstOccurrence",
    "removeLastOccurrence",
    "put",
    "putFirst",
    "putLast",
    "take",
    "takeFirst",
    "takeLast",
    "drainTo",
    // Map / NavigableMap / SequencedMap
    "putAll",
    "putIfAbsent",
    "compute",
    "computeIfAbsent",
    "computeIfPresent",
    "merge",
    "replace",
    "pollFirstEntry",
    "pollLastEntry",
    // Legacy Vector / Stack / Properties
    "addElement",
    "insertElementAt",
    "removeElement",
    "removeElementAt",
    "removeAllElements",
    "setElementAt",
    "setSize",
    "setProperty",
    // Iterator / ListIterator mutators (`remove`, `set`, `add` already listed above)
];

fn is_collection_descriptor(desc: &str) -> bool {
    desc.starts_with("Ljava/util/") || desc == "Ljava/lang/Iterable;" || desc.starts_with('[')
}

/// Classifies one invoke / `new` / field reference into [`RiskVector`] counters.
fn classify_member(risk: &mut RiskVector, opcode: u8, owner: &str, name: &str, desc: &str) {
    let is_new = opcode == 0xbb;
    // Threads
    if (owner == "java/lang/Thread"
        && (is_new
            || matches!(
                name,
                "start" | "startVirtualThread" | "ofVirtual" | "ofPlatform"
            )))
        || owner.starts_with("java/lang/Thread$Builder")
    {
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
        || owner == "java/util/concurrent/StructuredTaskScope"
        || owner.starts_with("java/util/concurrent/StructuredTaskScope$")
    {
        risk.async_tasks += 1;
    }
    // Locks & atomics & sync helpers
    if owner.starts_with("java/util/concurrent/locks/")
        || owner.starts_with("java/util/concurrent/atomic/")
        || owner == "java/lang/invoke/VarHandle"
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
        (
            "java/time/Clock",
            "millis"
            | "instant"
            | "systemUTC"
            | "systemDefaultZone"
            | "system"
            | "tickMillis"
            | "tickSeconds",
        ) => true,
        (o, "millis" | "instant") if o.starts_with("java/time/Clock$") => true,
        ("java/time/InstantSource", "millis" | "instant" | "system") => true,
        (o, "millis" | "instant") if o.starts_with("java/time/InstantSource$") => true,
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
        || owner == "java/util/concurrent/ThreadLocalRandom"
        || owner == "java/security/SecureRandom"
        || owner == "java/util/SplittableRandom"
        || owner == "kotlin/random/Random"
        || owner.starts_with("kotlin/random/Random$")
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
        || (owner == "java/io/PrintWriter"
            && name == "<init>"
            && (desc.starts_with("(Ljava/lang/String;") || desc.starts_with("(Ljava/io/File;")))
    {
        risk.io_net_db += 1;
        let writes = matches!(owner, "java/io/FileOutputStream" | "java/io/FileWriter")
            || (owner == "java/io/PrintWriter"
                && name == "<init>"
                && (desc.starts_with("(Ljava/lang/String;") || desc.starts_with("(Ljava/io/File;")))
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
                    || name == "size"
                    || name == "list"))
            || (owner == "java/io/File"
                && matches!(name, "exists" | "length" | "list" | "listFiles"));
        if writes {
            risk.file_writes += 1;
        }
        if reads {
            risk.file_reads += 1;
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TrackedVal {
    StringLit(String),
    PathLit(String),
    NewRef(usize),
    StringArray(usize),
    Other,
}

impl TrackedVal {
    fn as_literal(&self) -> Option<&str> {
        match self {
            TrackedVal::StringLit(s) | TrackedVal::PathLit(s) => Some(s.as_str()),
            _ => None,
        }
    }
}

fn looks_like_path_literal(s: &str) -> bool {
    let trimmed = s.trim();
    !trimmed.is_empty() && trimmed.len() <= 512 && !trimmed.chars().any(|c| c.is_control())
}

fn record_path(set: &mut BTreeSet<String>, val: Option<&str>) {
    if let Some(s) = val {
        if looks_like_path_literal(s) {
            set.insert(s.to_string());
        }
    }
}

fn join_path_parts(base: &str, child: &str) -> String {
    if child.is_empty() {
        return base.to_string();
    }
    if base.is_empty() {
        return child.to_string();
    }
    let b = base.trim_end_matches(['/', '\\']);
    let c = child.trim_start_matches(['/', '\\']);
    format!("{b}/{c}")
}

fn pop_or_underflow(stack: &mut Vec<TrackedVal>, underflow: &mut bool) -> TrackedVal {
    match stack.pop() {
        Some(v) => v,
        None => {
            *underflow = true;
            TrackedVal::Other
        }
    }
}

fn analyze_file_paths_in_method(
    cv: &ClassView<'_>,
    code: &CodeView<'_>,
    instrs: &[Instruction],
    facts: &mut ClassFacts,
) {
    let mut branch_targets = BTreeSet::new();
    let mut handler_targets = BTreeSet::new();
    for h in &code.exception_table {
        let pc = u32::from(h.handler_pc);
        branch_targets.insert(pc);
        handler_targets.insert(pc);
    }
    for ins in instrs {
        match &ins.operand {
            Operand::Branch(off) => {
                if let Ok(target) = u32::try_from(i64::from(ins.bci) + i64::from(*off)) {
                    branch_targets.insert(target);
                }
            }
            Operand::TableSwitch {
                default_offset,
                offsets,
                ..
            } => {
                if let Ok(t) = u32::try_from(i64::from(ins.bci) + i64::from(*default_offset)) {
                    branch_targets.insert(t);
                }
                for off in offsets {
                    if let Ok(t) = u32::try_from(i64::from(ins.bci) + i64::from(*off)) {
                        branch_targets.insert(t);
                    }
                }
            }
            Operand::LookupSwitch {
                default_offset,
                pairs,
            } => {
                if let Ok(t) = u32::try_from(i64::from(ins.bci) + i64::from(*default_offset)) {
                    branch_targets.insert(t);
                }
                for (_, off) in pairs {
                    if let Ok(t) = u32::try_from(i64::from(ins.bci) + i64::from(*off)) {
                        branch_targets.insert(t);
                    }
                }
            }
            _ => {}
        }
    }

    let mut stack: Vec<TrackedVal> = Vec::new();
    let mut locals: Vec<TrackedVal> = vec![TrackedVal::Other; usize::from(code.max_locals).max(8)];
    let mut arrays: Vec<Vec<String>> = Vec::new();
    let mut next_alloc_id = 1usize;
    let mut recent_literal: Option<String> = None;

    for ins in instrs {
        if branch_targets.contains(&ins.bci) {
            stack.clear();
            recent_literal = None;
            if handler_targets.contains(&ins.bci) {
                stack.push(TrackedVal::Other);
            }
        }

        let cp_idx = match ins.operand {
            Operand::CpIndex(ix) => Some(ix),
            Operand::InvokeInterface { cp_index, .. } => Some(cp_index),
            _ => None,
        };

        match ins.opcode {
            0x00 | 0x84 => {} // nop, iinc
            0x01..=0x11 | 0x14 => {
                stack.push(TrackedVal::Other);
            }
            0x12 | 0x13 => {
                if let Some(s) = cp_idx.and_then(|ix| cv.cp.string_const(ix).ok()) {
                    let s = s.into_owned();
                    if looks_like_path_literal(&s) {
                        recent_literal = Some(s.clone());
                    }
                    stack.push(TrackedVal::StringLit(s));
                } else {
                    stack.push(TrackedVal::Other);
                }
            }
            0x15..=0x18 | 0x1a..=0x29 => {
                stack.push(TrackedVal::Other);
            }
            0x19 => {
                let idx = match ins.operand {
                    Operand::Local(ix) => ix as usize,
                    _ => 0,
                };
                stack.push(locals.get(idx).cloned().unwrap_or(TrackedVal::Other));
            }
            0x2a..=0x2d => {
                let idx = usize::from(ins.opcode - 0x2a);
                stack.push(locals.get(idx).cloned().unwrap_or(TrackedVal::Other));
            }
            0x2e..=0x35 => {
                let _ = stack.pop();
                let _ = stack.pop();
                stack.push(TrackedVal::Other);
            }
            0x36..=0x39 | 0x3b..=0x4a => {
                let _ = stack.pop();
            }
            0x3a => {
                let idx = match ins.operand {
                    Operand::Local(ix) => ix as usize,
                    _ => 0,
                };
                let val = stack.pop().unwrap_or(TrackedVal::Other);
                if idx >= locals.len() && idx < 4096 {
                    locals.resize(idx + 1, TrackedVal::Other);
                }
                if idx < locals.len() {
                    locals[idx] = val;
                }
            }
            0x4b..=0x4e => {
                let idx = usize::from(ins.opcode - 0x4b);
                let val = stack.pop().unwrap_or(TrackedVal::Other);
                if idx >= locals.len() {
                    locals.resize(idx + 1, TrackedVal::Other);
                }
                locals[idx] = val;
            }
            0x53 => {
                // aastore: arrayref, index, value
                let val = stack.pop().unwrap_or(TrackedVal::Other);
                let _idx = stack.pop();
                let arr = stack.pop().unwrap_or(TrackedVal::Other);
                if let TrackedVal::StringArray(arr_id) = arr {
                    if let Some(s) = val.as_literal() {
                        if let Some(items) = arrays.get_mut(arr_id) {
                            if items.len() < 32 {
                                items.push(s.to_string());
                            }
                        }
                    }
                }
            }
            0x4f..=0x52 | 0x54..=0x56 => {
                for _ in 0..3 {
                    let _ = stack.pop();
                }
            }
            0x57 | 0x58 => {
                let _ = stack.pop();
            }
            0x59 => {
                if let Some(top) = stack.last().cloned() {
                    stack.push(top);
                }
            }
            0x5a => {
                if stack.len() >= 2 {
                    let b = stack.pop().unwrap();
                    let a = stack.pop().unwrap();
                    stack.push(b.clone());
                    stack.push(a);
                    stack.push(b);
                }
            }
            0x5b => {
                if stack.len() >= 3 {
                    let c = stack.pop().unwrap();
                    let b = stack.pop().unwrap();
                    let a = stack.pop().unwrap();
                    stack.push(c.clone());
                    stack.push(a);
                    stack.push(b);
                    stack.push(c);
                }
            }
            0x5c => {
                if let Some(top) = stack.last().cloned() {
                    stack.push(top);
                }
            }
            0x5f => {
                let n = stack.len();
                if n >= 2 {
                    stack.swap(n - 1, n - 2);
                }
            }
            0x74..=0x77 | 0x85..=0x93 => {
                let _ = stack.pop();
                stack.push(TrackedVal::Other);
            }
            0x60..=0x73 | 0x78..=0x83 | 0x94..=0x98 => {
                let _ = stack.pop();
                let _ = stack.pop();
                stack.push(TrackedVal::Other);
            }
            0x99..=0x9e | 0xc2 | 0xc3 | 0xc6 | 0xc7 => {
                let _ = stack.pop();
            }
            0x9f..=0xa6 => {
                let _ = stack.pop();
                let _ = stack.pop();
            }
            0xa7 | 0xa9 | 0xac..=0xb1 | 0xbf | 0xc8 | 0xc9 => {
                stack.clear();
                recent_literal = None;
            }
            0xaa | 0xab => {
                stack.clear();
                recent_literal = None;
            }
            0xb2 => {
                stack.push(TrackedVal::Other);
            }
            0xb3 => {
                let _ = stack.pop();
            }
            0xb4 => {
                let _ = stack.pop();
                stack.push(TrackedVal::Other);
            }
            0xb5 => {
                let _ = stack.pop();
                let _ = stack.pop();
            }
            0xb6..=0xb9 => {
                let Some(mr) = cp_idx.and_then(|ix| cv.cp.member_ref(ix).ok()) else {
                    stack.clear();
                    continue;
                };
                let is_static = ins.opcode == 0xb8;
                let param_count = descriptor_param_count(&mr.descriptor);
                let mut underflow = false;
                let mut args = vec![TrackedVal::Other; param_count];
                for slot in args.iter_mut().rev() {
                    *slot = pop_or_underflow(&mut stack, &mut underflow);
                }
                let receiver = if is_static {
                    None
                } else {
                    Some(pop_or_underflow(&mut stack, &mut underflow))
                };

                let fallback_lit = || {
                    if underflow {
                        recent_literal.as_deref()
                    } else {
                        None
                    }
                };

                let mut ret_val = TrackedVal::Other;
                let owner = mr.owner.as_ref();
                let name = mr.name.as_ref();
                let desc = mr.descriptor.as_ref();

                // 1. Path / File construction & propagation
                if owner == "java/io/File" && name == "<init>" {
                    let built = match args.len() {
                        1 => args[0]
                            .as_literal()
                            .or_else(fallback_lit)
                            .map(str::to_string),
                        2 => match (args[0].as_literal(), args[1].as_literal()) {
                            (Some(parent), Some(child)) => Some(join_path_parts(parent, child)),
                            _ => None,
                        },
                        _ => None,
                    };
                    if let (Some(path_str), Some(TrackedVal::NewRef(id))) = (built, receiver.as_ref())
                    {
                        for v in stack.iter_mut().chain(locals.iter_mut()) {
                            if *v == TrackedVal::NewRef(*id) {
                                *v = TrackedVal::PathLit(path_str.clone());
                            }
                        }
                    }
                } else if (owner == "java/nio/file/Paths" && name == "get")
                    || (owner == "java/nio/file/Path" && name == "of")
                {
                    if let Some(first) = args.first().and_then(|v| v.as_literal()).or_else(fallback_lit)
                    {
                        let mut full = first.to_string();
                        if let Some(TrackedVal::StringArray(arr_id)) = args.get(1) {
                            if let Some(more) = arrays.get(*arr_id) {
                                for part in more {
                                    full = join_path_parts(&full, part);
                                }
                            }
                        }
                        ret_val = TrackedVal::PathLit(full);
                    }
                } else if (owner == "java/io/File" && name == "toPath")
                    || (owner == "java/nio/file/Path" && name == "toFile")
                {
                    if let Some(p) = receiver.as_ref().and_then(|r| r.as_literal()) {
                        ret_val = TrackedVal::PathLit(p.to_string());
                    }
                } else if owner == "java/nio/file/Path" && name == "resolve" {
                    if let (Some(base), Some(child)) = (
                        receiver.as_ref().and_then(|r| r.as_literal()),
                        args.first().and_then(|a| a.as_literal()),
                    ) {
                        ret_val = TrackedVal::PathLit(join_path_parts(base, child));
                    }
                }

                // 2. Write APIs
                if (matches!(owner, "java/io/FileOutputStream" | "java/io/FileWriter")
                    && name == "<init>")
                    || (owner == "java/io/PrintWriter"
                        && name == "<init>"
                        && (desc.starts_with("(Ljava/lang/String;")
                            || desc.starts_with("(Ljava/io/File;")))
                {
                    let p = args.first().and_then(|a| a.as_literal()).or_else(fallback_lit);
                    record_path(&mut facts.file_written_paths, p);
                } else if owner == "java/nio/file/Files" {
                    if matches!(
                        name,
                        "write"
                            | "writeString"
                            | "newOutputStream"
                            | "newBufferedWriter"
                            | "createFile"
                            | "createDirectories"
                            | "createDirectory"
                            | "delete"
                            | "deleteIfExists"
                    ) {
                        let p = args.first().and_then(|a| a.as_literal()).or_else(fallback_lit);
                        record_path(&mut facts.file_written_paths, p);
                    } else if name == "move" {
                        let src = args.first().and_then(|a| a.as_literal());
                        let dst = args.get(1).and_then(|a| a.as_literal());
                        record_path(&mut facts.file_read_paths, src);
                        record_path(&mut facts.file_written_paths, src);
                        record_path(&mut facts.file_written_paths, dst);
                    } else if name == "copy" {
                        let ptypes = parse_descriptor_param_types(desc);
                        if ptypes.first().copied() == Some("Ljava/nio/file/Path;") {
                            record_path(
                                &mut facts.file_read_paths,
                                args.first().and_then(|a| a.as_literal()),
                            );
                        }
                        if ptypes.get(1).copied() == Some("Ljava/nio/file/Path;") {
                            record_path(
                                &mut facts.file_written_paths,
                                args.get(1).and_then(|a| a.as_literal()),
                            );
                        }
                    }
                } else if owner == "java/io/File"
                    && matches!(
                        name,
                        "createNewFile" | "mkdir" | "mkdirs" | "delete" | "renameTo"
                    )
                {
                    let recv_p = receiver
                        .as_ref()
                        .and_then(|r| r.as_literal())
                        .or_else(fallback_lit);
                    record_path(&mut facts.file_written_paths, recv_p);
                    if name == "renameTo" {
                        record_path(
                            &mut facts.file_written_paths,
                            args.first().and_then(|a| a.as_literal()),
                        );
                    }
                }

                // 3. Read APIs
                if matches!(owner, "java/io/FileInputStream" | "java/io/FileReader")
                    && name == "<init>"
                {
                    let p = args.first().and_then(|a| a.as_literal()).or_else(fallback_lit);
                    record_path(&mut facts.file_read_paths, p);
                } else if owner == "java/nio/file/Files"
                    && matches!(
                        name,
                        "readAllBytes"
                            | "readString"
                            | "readAllLines"
                            | "lines"
                            | "newInputStream"
                            | "newBufferedReader"
                            | "exists"
                            | "size"
                    )
                {
                    let p = args.first().and_then(|a| a.as_literal()).or_else(fallback_lit);
                    record_path(&mut facts.file_read_paths, p);
                } else if owner == "java/io/File"
                    && matches!(name, "exists" | "length" | "list" | "listFiles")
                {
                    let p = receiver
                        .as_ref()
                        .and_then(|r| r.as_literal())
                        .or_else(fallback_lit);
                    record_path(&mut facts.file_read_paths, p);
                }

                if descriptor_return_type(desc) != "V" {
                    stack.push(ret_val);
                }
                recent_literal = None;
            }
            0xba => {
                if let Operand::InvokeDynamic { cp_index } = ins.operand {
                    if let Ok(indy) = cv.cp.invoke_dynamic(cp_index) {
                        for _ in 0..descriptor_param_count(&indy.descriptor) {
                            let _ = stack.pop();
                        }
                        if descriptor_return_type(&indy.descriptor) != "V" {
                            stack.push(TrackedVal::Other);
                        }
                    }
                }
                recent_literal = None;
            }
            0xbb => {
                let id = next_alloc_id;
                next_alloc_id += 1;
                stack.push(TrackedVal::NewRef(id));
            }
            0xbc | 0xbe | 0xc1 => {
                let _ = stack.pop();
                stack.push(TrackedVal::Other);
            }
            0xbd => {
                let _ = stack.pop();
                let is_string_arr = cp_idx
                    .and_then(|ix| cv.cp.class_name(ix).ok())
                    .is_some_and(|c| c == "java/lang/String");
                if is_string_arr && arrays.len() < 64 {
                    let arr_id = arrays.len();
                    arrays.push(Vec::new());
                    stack.push(TrackedVal::StringArray(arr_id));
                } else {
                    stack.push(TrackedVal::Other);
                }
            }
            0xc0 => {} // checkcast preserves top value
            0xc5 => {
                if let Operand::MultiANewArray { dimensions, .. } = ins.operand {
                    for _ in 0..dimensions {
                        let _ = stack.pop();
                    }
                }
                stack.push(TrackedVal::Other);
            }
            _ => {}
        }
    }
}

fn dotted(internal: &str) -> String {
    internal.replace('/', ".")
}

/// Resolves a static field reference following JVMS §5.4.3.2 recursive DFS:
/// class -> direct superinterfaces recursively in declaration order -> superclass.
fn resolve_static_field<'a>(
    owner: &'a str,
    name: &str,
    desc: &str,
    super_of: &'a BTreeMap<String, Option<String>>,
    interfaces_of: &'a BTreeMap<String, Vec<String>>,
    index_fields: &'a BTreeMap<(String, String, String), FieldFacts>,
) -> (&'a str, Option<&'a FieldFacts>) {
    fn resolve_in_interfaces<'a>(
        roots: &'a [String],
        name: &str,
        desc: &str,
        interfaces_of: &'a BTreeMap<String, Vec<String>>,
        index_fields: &'a BTreeMap<(String, String, String), FieldFacts>,
        visited: &mut BTreeSet<&'a str>,
    ) -> Option<(&'a str, &'a FieldFacts)> {
        let mut stack: Vec<&'a str> = roots.iter().rev().map(String::as_str).collect();
        while let Some(iface) = stack.pop() {
            if !visited.insert(iface) {
                continue;
            }
            if let Some(ff) =
                index_fields.get(&(iface.to_string(), name.to_string(), desc.to_string()))
            {
                return Some((iface, ff));
            }
            if let Some(parents) = interfaces_of.get(iface) {
                for p in parents.iter().rev() {
                    if !visited.contains(p.as_str()) {
                        stack.push(p.as_str());
                    }
                }
            }
        }
        None
    }

    let mut visited: BTreeSet<&'a str> = BTreeSet::new();
    let mut cur = Some(owner);
    while let Some(cls) = cur {
        if !visited.insert(cls) {
            break;
        }
        if let Some(ff) =
            index_fields.get(&(cls.to_string(), name.to_string(), desc.to_string()))
        {
            return (cls, Some(ff));
        }
        if let Some(ifaces) = interfaces_of.get(cls) {
            if let Some((iface, ff)) = resolve_in_interfaces(
                ifaces,
                name,
                desc,
                interfaces_of,
                index_fields,
                &mut visited,
            ) {
                return (iface, Some(ff));
            }
        }
        cur = super_of.get(cls).and_then(|s| s.as_deref());
    }
    (owner, None)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ArrayVal {
    /// Known project static-array fields this value may alias.
    static_keys: BTreeSet<String>,
    /// Known project static-collection fields this value may alias.
    collection_keys: BTreeSet<String>,
    /// True if this value may originate from an unescaped local array allocation.
    may_be_local_fresh: bool,
    /// Allocation site bitmask used to propagate aliasing if a fresh array escapes.
    fresh_ids: u64,
    /// True if this value may originate from an unknown/parameter/instance/returned array.
    may_be_unknown: bool,
    is_cat2: bool,
}

impl ArrayVal {
    fn scalar(is_cat2: bool) -> Self {
        Self {
            is_cat2,
            ..Self::default()
        }
    }

    fn static_field(key: String) -> Self {
        let mut static_keys = BTreeSet::new();
        static_keys.insert(key);
        Self {
            static_keys,
            ..Self::default()
        }
    }

    fn fresh(bit: u64) -> Self {
        Self {
            may_be_local_fresh: true,
            fresh_ids: bit,
            ..Self::default()
        }
    }

    fn unknown(is_cat2: bool) -> Self {
        Self {
            may_be_unknown: true,
            is_cat2,
            ..Self::default()
        }
    }

    fn join(&mut self, other: &Self) -> bool {
        let mut changed = false;
        for k in &other.static_keys {
            if self.static_keys.insert(k.clone()) {
                changed = true;
            }
        }
        for k in &other.collection_keys {
            if self.collection_keys.insert(k.clone()) {
                changed = true;
            }
        }
        if other.may_be_local_fresh && !self.may_be_local_fresh {
            self.may_be_local_fresh = true;
            changed = true;
        }
        let merged_ids = self.fresh_ids | other.fresh_ids;
        if merged_ids != self.fresh_ids {
            self.fresh_ids = merged_ids;
            changed = true;
        }
        if other.may_be_unknown && !self.may_be_unknown {
            self.may_be_unknown = true;
            changed = true;
        }
        changed
    }

    fn mark_escaped(&mut self, fresh_mask: u64, escaped_to_static: &BTreeSet<String>) {
        if (self.fresh_ids & fresh_mask) == 0 {
            return;
        }
        if escaped_to_static.is_empty() {
            self.may_be_unknown = true;
        } else {
            self.static_keys.extend(escaped_to_static.iter().cloned());
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ArrayFrameState {
    stack: Vec<ArrayVal>,
    locals: Vec<ArrayVal>,
}

impl ArrayFrameState {
    fn join(&mut self, other: &Self) -> bool {
        let mut changed = false;
        let min_stack = self.stack.len().min(other.stack.len());
        if self.stack.len() > min_stack {
            let drop_prefix = self.stack.len() - min_stack;
            self.stack.drain(..drop_prefix);
            changed = true;
        }
        for i in 0..min_stack {
            let s_idx = self.stack.len() - 1 - i;
            let o_idx = other.stack.len() - 1 - i;
            if self.stack[s_idx].join(&other.stack[o_idx]) {
                changed = true;
            }
        }
        if other.locals.len() > self.locals.len() {
            let old_len = self.locals.len();
            self.locals
                .extend(other.locals[old_len..].iter().cloned());
            changed = true;
        }
        for (slot, o_val) in self.locals.iter_mut().zip(other.locals.iter()) {
            if slot.join(o_val) {
                changed = true;
            }
        }
        changed
    }

    fn escape_fresh(&mut self, fresh_mask: u64, escaped_to_static: &BTreeSet<String>) {
        if fresh_mask == 0 {
            return;
        }
        for v in &mut self.stack {
            v.mark_escaped(fresh_mask, escaped_to_static);
        }
        for v in &mut self.locals {
            v.mark_escaped(fresh_mask, escaped_to_static);
        }
    }
}

fn pop_arr_or_unknown(stack: &mut Vec<ArrayVal>) -> ArrayVal {
    stack.pop().unwrap_or_else(|| ArrayVal::unknown(false))
}

fn ins_local_slot(ins: &Instruction) -> Option<usize> {
    match ins.operand {
        Operand::Local(ix) => Some(usize::from(ix)),
        Operand::UByte(ix) => Some(usize::from(ix)),
        _ => None,
    }
}

fn is_readonly_array_call(owner: &str, name: &str) -> bool {
    (owner == "java/util/Arrays"
        && matches!(
            name,
            "equals"
                | "deepEquals"
                | "hashCode"
                | "deepHashCode"
                | "toString"
                | "deepToString"
                | "copyOf"
                | "copyOfRange"
                | "binarySearch"
                | "mismatch"
                | "compare"
                | "compareUnsigned"
                | "stream"
        ))
        || (owner == "java/nio/file/Path" && name == "of")
        || (owner == "java/nio/file/Paths" && name == "get")
        || (owner == "java/lang/String" && matches!(name, "format" | "valueOf"))
}

fn may_hold_array_type(desc: &str) -> bool {
    desc.starts_with('[')
        || matches!(
            desc,
            "Ljava/lang/Object;" | "Ljava/lang/Cloneable;" | "Ljava/io/Serializable;"
        )
}

fn analyze_array_mutations_in_method(
    cv: &ClassView<'_>,
    method: &crate::classfile::parser::MethodView<'_>,
    code: &CodeView<'_>,
    instrs: &[Instruction],
    index_fields: &BTreeMap<(String, String, String), FieldFacts>,
    super_of: &BTreeMap<String, Option<String>>,
    interfaces_of: &BTreeMap<String, Vec<String>>,
    is_project: &dyn Fn(&str) -> bool,
    facts: &mut ClassFacts,
) {
    if instrs.is_empty() {
        return;
    }
    let in_clinit = method.name == "<clinit>";
    let has_array_store_or_copy = instrs.iter().any(|ins| {
        matches!(ins.opcode, 0x4f..=0x56)
            || (matches!(ins.opcode, 0xb8 | 0xb9)
                && matches!(
                    ins.operand,
                    Operand::CpIndex(_) | Operand::InvokeInterface { .. }
                ))
    });
    let has_collection_mutator_call = !in_clinit
        && instrs.iter().any(|ins| {
            if !matches!(ins.opcode, 0xb6..=0xb9) {
                return false;
            }
            let cp_idx = match ins.operand {
                Operand::CpIndex(ix) => Some(ix),
                Operand::InvokeInterface { cp_index, .. } => Some(cp_index),
                _ => None,
            };
            cp_idx
                .and_then(|ix| cv.cp.member_ref(ix).ok())
                .is_some_and(|mr| {
                    mr.owner.starts_with("java/util/") && COLLECTION_MUTATORS.contains(&&*mr.name)
                })
        });
    if !has_array_store_or_copy && !has_collection_mutator_call {
        return;
    }

    let mut bci_to_idx = BTreeMap::new();
    for (idx, ins) in instrs.iter().enumerate() {
        bci_to_idx.insert(ins.bci, idx);
    }

    let mut cfg_succs = vec![Vec::new(); instrs.len()];
    let mut exc_succs = vec![Vec::new(); instrs.len()];
    for (idx, ins) in instrs.iter().enumerate() {
        let falls_through = !matches!(
            ins.opcode,
            0xa7 | 0xc8 | 0xa8 | 0xc9 | 0xa9 | 0xaa | 0xab | 0xac..=0xb1 | 0xbf
        );
        if falls_through && idx + 1 < instrs.len() {
            cfg_succs[idx].push(idx + 1);
        }
        match &ins.operand {
            Operand::Branch(off) => {
                if let Ok(target) = u32::try_from(i64::from(ins.bci) + i64::from(*off)) {
                    if let Some(&t_idx) = bci_to_idx.get(&target) {
                        cfg_succs[idx].push(t_idx);
                    }
                }
            }
            Operand::TableSwitch {
                default_offset,
                offsets,
                ..
            } => {
                if let Ok(t) = u32::try_from(i64::from(ins.bci) + i64::from(*default_offset)) {
                    if let Some(&t_idx) = bci_to_idx.get(&t) {
                        cfg_succs[idx].push(t_idx);
                    }
                }
                for off in offsets {
                    if let Ok(t) = u32::try_from(i64::from(ins.bci) + i64::from(*off)) {
                        if let Some(&t_idx) = bci_to_idx.get(&t) {
                            cfg_succs[idx].push(t_idx);
                        }
                    }
                }
            }
            Operand::LookupSwitch {
                default_offset,
                pairs,
            } => {
                if let Ok(t) = u32::try_from(i64::from(ins.bci) + i64::from(*default_offset)) {
                    if let Some(&t_idx) = bci_to_idx.get(&t) {
                        cfg_succs[idx].push(t_idx);
                    }
                }
                for (_, off) in pairs {
                    if let Ok(t) = u32::try_from(i64::from(ins.bci) + i64::from(*off)) {
                        if let Some(&t_idx) = bci_to_idx.get(&t) {
                            cfg_succs[idx].push(t_idx);
                        }
                    }
                }
            }
            _ => {}
        }
        for h in &code.exception_table {
            if u32::from(h.start_pc) <= ins.bci && ins.bci < u32::from(h.end_pc) {
                if let Some(&h_idx) = bci_to_idx.get(&u32::from(h.handler_pc)) {
                    exc_succs[idx].push(h_idx);
                }
            }
        }
    }

    let mut init_locals = vec![ArrayVal::scalar(false); usize::from(code.max_locals).max(8)];
    let is_static_method = (method.access_flags & ACC_STATIC) != 0;
    let mut param_slot = usize::from(!is_static_method);
    for pty in parse_descriptor_param_types(&method.descriptor) {
        let is_cat2 = pty == "J" || pty == "D";
        if param_slot >= init_locals.len() && param_slot < 4096 {
            init_locals.resize(param_slot + 1, ArrayVal::scalar(false));
        }
        if param_slot < init_locals.len() && may_hold_array_type(pty) {
            init_locals[param_slot] = ArrayVal::unknown(is_cat2);
        } else if param_slot < init_locals.len() {
            init_locals[param_slot] = ArrayVal::scalar(is_cat2);
        }
        param_slot += if is_cat2 { 2 } else { 1 };
    }
    let init_state = ArrayFrameState {
        stack: Vec::new(),
        locals: init_locals,
    };

    let mut in_states: Vec<Option<ArrayFrameState>> = vec![None; instrs.len()];
    let mut visits = vec![0usize; instrs.len()];
    let mut worklist = VecDeque::new();
    in_states[0] = Some(init_state.clone());
    worklist.push_back(0usize);

    let mut astore_obs: BTreeMap<usize, ArrayVal> = BTreeMap::new();
    let mut coll_mut_obs: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
    let mut alloc_bits: BTreeMap<usize, u64> = BTreeMap::new();
    let mut next_bit_idx = 0usize;
    let mut alloc_bit_for = |idx: usize| -> u64 {
        *alloc_bits.entry(idx).or_insert_with(|| {
            let bit = 1u64 << (next_bit_idx % 64);
            next_bit_idx += 1;
            bit
        })
    };

    let mut next_unvisited_scan = 0usize;
    loop {
        if worklist.is_empty() {
            while next_unvisited_scan < instrs.len() {
                if in_states[next_unvisited_scan].is_none() {
                    let is_handler = code
                        .exception_table
                        .iter()
                        .any(|h| u32::from(h.handler_pc) == instrs[next_unvisited_scan].bci);
                    if is_handler {
                        let mut catch_seed = init_state.clone();
                        catch_seed.stack.push(ArrayVal::scalar(false));
                        in_states[next_unvisited_scan] = Some(catch_seed);
                        worklist.push_back(next_unvisited_scan);
                        next_unvisited_scan += 1;
                        break;
                    }
                }
                next_unvisited_scan += 1;
            }
            if worklist.is_empty() {
                break;
            }
        }

        let Some(idx) = worklist.pop_front() else {
            break;
        };
        if visits[idx] >= 32 {
            if has_array_store_or_copy {
                facts.mutation_unknown = true;
                facts.mutation_unknown_note.get_or_insert_with(|| {
                    format!(
                        "array-origin dataflow exceeded visit cap in {}.{}{}",
                        dotted(&cv.this_class),
                        method.name,
                        method.descriptor
                    )
                });
            }
            break;
        }
        visits[idx] += 1;

        let Some(mut state) = in_states[idx].clone() else {
            continue;
        };
        if !exc_succs[idx].is_empty() {
            let ex_state = ArrayFrameState {
                stack: vec![ArrayVal::scalar(false)],
                locals: state.locals.clone(),
            };
            for &h_idx in &exc_succs[idx] {
                let changed = match &mut in_states[h_idx] {
                    Some(existing) => existing.join(&ex_state),
                    slot @ None => {
                        *slot = Some(ex_state.clone());
                        true
                    }
                };
                if changed {
                    worklist.push_back(h_idx);
                }
            }
        }

        let ins = &instrs[idx];
        let cp_idx = match ins.operand {
            Operand::CpIndex(ix) => Some(ix),
            Operand::InvokeInterface { cp_index, .. } => Some(cp_index),
            _ => None,
        };

        match ins.opcode {
            0x00 | 0x84 | 0xa7 | 0xa8 | 0xa9 | 0xc0 | 0xc8 | 0xc9 => {}
            0x01..=0x11 => {
                let is_cat2 = matches!(ins.opcode, 0x09 | 0x0a | 0x0e | 0x0f);
                state.stack.push(ArrayVal::scalar(is_cat2));
            }
            0x12 | 0x13 => state.stack.push(ArrayVal::scalar(false)),
            0x14 => state.stack.push(ArrayVal::scalar(true)),
            0x15 | 0x17 | 0x1a..=0x1d | 0x22..=0x25 => state.stack.push(ArrayVal::scalar(false)),
            0x16 | 0x18 | 0x1e..=0x21 | 0x26..=0x29 => state.stack.push(ArrayVal::scalar(true)),
            0x19 => {
                let slot = ins_local_slot(ins).unwrap_or(0);
                let val = state
                    .locals
                    .get(slot)
                    .cloned()
                    .unwrap_or_else(|| ArrayVal::unknown(false));
                state.stack.push(val);
            }
            0x2a..=0x2d => {
                let slot = usize::from(ins.opcode - 0x2a);
                let val = state
                    .locals
                    .get(slot)
                    .cloned()
                    .unwrap_or_else(|| ArrayVal::unknown(false));
                state.stack.push(val);
            }
            0x32 => {
                // aaload preserves multi-dimensional array origins (e.g. `State.matrix[0][0] = 1`).
                let _index = pop_arr_or_unknown(&mut state.stack);
                let arr = pop_arr_or_unknown(&mut state.stack);
                state.stack.push(ArrayVal {
                    static_keys: arr.static_keys,
                    collection_keys: BTreeSet::new(),
                    may_be_local_fresh: arr.may_be_local_fresh,
                    fresh_ids: arr.fresh_ids,
                    may_be_unknown: arr.may_be_unknown,
                    is_cat2: false,
                });
            }
            0x2e..=0x31 | 0x33..=0x35 => {
                let _ = pop_arr_or_unknown(&mut state.stack);
                let _ = pop_arr_or_unknown(&mut state.stack);
                state
                    .stack
                    .push(ArrayVal::scalar(matches!(ins.opcode, 0x2f | 0x31)));
            }
            0x36..=0x39 | 0x3b..=0x4a => {
                let _ = pop_arr_or_unknown(&mut state.stack);
            }
            0x3a | 0x4b..=0x4e => {
                let slot = if ins.opcode == 0x3a {
                    ins_local_slot(ins).unwrap_or(0)
                } else {
                    usize::from(ins.opcode - 0x4b)
                };
                let val = pop_arr_or_unknown(&mut state.stack);
                if slot >= state.locals.len() && slot < 4096 {
                    state.locals.resize(slot + 1, ArrayVal::scalar(false));
                }
                if slot < state.locals.len() {
                    state.locals[slot] = val;
                }
            }
            0x4f..=0x56 => {
                let val = pop_arr_or_unknown(&mut state.stack);
                let _idx = pop_arr_or_unknown(&mut state.stack);
                let arr = pop_arr_or_unknown(&mut state.stack);
                astore_obs
                    .entry(idx)
                    .and_modify(|existing| {
                        existing.join(&arr);
                    })
                    .or_insert_with(|| arr.clone());
                if ins.opcode == 0x53 && val.fresh_ids != 0 && (!arr.static_keys.is_empty() || arr.may_be_unknown) {
                    let target_static = if arr.may_be_unknown {
                        BTreeSet::new()
                    } else {
                        arr.static_keys
                    };
                    state.escape_fresh(val.fresh_ids, &target_static);
                }
            }
            0x57 => {
                let _ = pop_arr_or_unknown(&mut state.stack);
            }
            0x58 => {
                let v1 = pop_arr_or_unknown(&mut state.stack);
                if !v1.is_cat2 {
                    let _ = pop_arr_or_unknown(&mut state.stack);
                }
            }
            0x59 => {
                if let Some(top) = state.stack.last().cloned() {
                    state.stack.push(top);
                }
            }
            0x5a => {
                if state.stack.len() >= 2 {
                    let v1 = state.stack.pop().unwrap();
                    let v2 = state.stack.pop().unwrap();
                    state.stack.push(v1.clone());
                    state.stack.push(v2);
                    state.stack.push(v1);
                }
            }
            0x5b => {
                if let (Some(v1), Some(v2)) = (state.stack.pop(), state.stack.pop()) {
                    if v2.is_cat2 {
                        state.stack.push(v1.clone());
                        state.stack.push(v2);
                        state.stack.push(v1);
                    } else if let Some(v3) = state.stack.pop() {
                        state.stack.push(v1.clone());
                        state.stack.push(v3);
                        state.stack.push(v2);
                        state.stack.push(v1);
                    } else {
                        state.stack.push(v2);
                        state.stack.push(v1);
                    }
                }
            }
            0x5c => {
                if let Some(v1) = state.stack.pop() {
                    if v1.is_cat2 {
                        state.stack.push(v1.clone());
                        state.stack.push(v1);
                    } else if let Some(v2) = state.stack.pop() {
                        state.stack.push(v2.clone());
                        state.stack.push(v1.clone());
                        state.stack.push(v2);
                        state.stack.push(v1);
                    } else {
                        state.stack.push(v1.clone());
                        state.stack.push(v1);
                    }
                }
            }
            0x5d => {
                if let (Some(v1), Some(v2)) = (state.stack.pop(), state.stack.pop()) {
                    if v1.is_cat2 {
                        state.stack.push(v1.clone());
                        state.stack.push(v2);
                        state.stack.push(v1);
                    } else if let Some(v3) = state.stack.pop() {
                        state.stack.push(v2.clone());
                        state.stack.push(v1.clone());
                        state.stack.push(v3);
                        state.stack.push(v2);
                        state.stack.push(v1);
                    }
                }
            }
            0x5e => {
                if let Some(v1) = state.stack.pop() {
                    if let Some(v2) = state.stack.pop() {
                        if v1.is_cat2 && v2.is_cat2 {
                            state.stack.push(v1.clone());
                            state.stack.push(v2);
                            state.stack.push(v1);
                        } else if v1.is_cat2 && !v2.is_cat2 {
                            if let Some(v3) = state.stack.pop() {
                                state.stack.push(v1.clone());
                                state.stack.push(v3);
                                state.stack.push(v2);
                                state.stack.push(v1);
                            } else {
                                state.stack.push(v2);
                                state.stack.push(v1);
                            }
                        } else if !v1.is_cat2 && !v2.is_cat2 {
                            if let Some(v3) = state.stack.pop() {
                                if v3.is_cat2 {
                                    state.stack.push(v2.clone());
                                    state.stack.push(v1.clone());
                                    state.stack.push(v3);
                                    state.stack.push(v2);
                                    state.stack.push(v1);
                                } else if let Some(v4) = state.stack.pop() {
                                    state.stack.push(v2.clone());
                                    state.stack.push(v1.clone());
                                    state.stack.push(v4);
                                    state.stack.push(v3);
                                    state.stack.push(v2);
                                    state.stack.push(v1);
                                } else {
                                    state.stack.push(v3);
                                    state.stack.push(v2);
                                    state.stack.push(v1);
                                }
                            } else {
                                state.stack.push(v2);
                                state.stack.push(v1);
                            }
                        } else {
                            state.stack.push(v2);
                            state.stack.push(v1);
                        }
                    } else {
                        state.stack.push(v1);
                    }
                }
            }
            0x5f => {
                let n = state.stack.len();
                if n >= 2 {
                    state.stack.swap(n - 1, n - 2);
                }
            }
            0x74..=0x77 | 0x85..=0x93 => {
                let _ = pop_arr_or_unknown(&mut state.stack);
                let is_cat2 = matches!(ins.opcode, 0x75 | 0x77 | 0x85 | 0x87 | 0x8a | 0x8c | 0x8d | 0x8f);
                state.stack.push(ArrayVal::scalar(is_cat2));
            }
            0x60..=0x73 | 0x78..=0x83 | 0x94..=0x98 => {
                let _ = pop_arr_or_unknown(&mut state.stack);
                let _ = pop_arr_or_unknown(&mut state.stack);
                let is_cat2 = matches!(
                    ins.opcode,
                    0x61 | 0x63
                        | 0x65
                        | 0x67
                        | 0x69
                        | 0x6b
                        | 0x6d
                        | 0x6f
                        | 0x71
                        | 0x73
                        | 0x79
                        | 0x7b
                        | 0x7d
                        | 0x7f
                        | 0x81
                        | 0x83
                );
                state.stack.push(ArrayVal::scalar(is_cat2));
            }
            0x99..=0x9e | 0xc2 | 0xc3 | 0xc6 | 0xc7 | 0xaa | 0xab | 0xac..=0xb0 | 0xbf => {
                let _ = pop_arr_or_unknown(&mut state.stack);
            }
            0x9f..=0xa6 => {
                let _ = pop_arr_or_unknown(&mut state.stack);
                let _ = pop_arr_or_unknown(&mut state.stack);
            }
            0xb1 => {}
            0xb2 => {
                if let Some(mr) = cp_idx.and_then(|ix| cv.cp.member_ref(ix).ok()) {
                    let desc = &*mr.descriptor;
                    let resolved = if is_project(&*mr.owner) {
                        Some(resolve_static_field(
                            &mr.owner,
                            &mr.name,
                            desc,
                            super_of,
                            interfaces_of,
                            index_fields,
                        ))
                    } else {
                        None
                    };
                    let field_desc = resolved
                        .and_then(|(_, f)| f.map(|ff| ff.descriptor.as_str()))
                        .unwrap_or(desc);
                    let mut val = if may_hold_array_type(desc) || may_hold_array_type(field_desc) {
                        if let Some((decl_owner, _)) = resolved {
                            let key = format!("{}.{}", dotted(decl_owner), mr.name);
                            ArrayVal::static_field(key)
                        } else {
                            ArrayVal::unknown(false)
                        }
                    } else {
                        ArrayVal::scalar(matches!(desc, "J" | "D"))
                    };
                    if let Some((decl_owner, _)) = resolved {
                        if (field_desc.starts_with('L') && !field_desc.starts_with("["))
                            || (desc.starts_with('L') && !desc.starts_with("["))
                        {
                            val.collection_keys
                                .insert(format!("{}.{}", dotted(decl_owner), mr.name));
                        }
                    }
                    state.stack.push(val);
                } else {
                    state.stack.push(ArrayVal::unknown(false));
                }
            }
            0xb3 => {
                let val = pop_arr_or_unknown(&mut state.stack);
                if val.fresh_ids != 0 {
                    let mut static_set = BTreeSet::new();
                    if let Some(mr) = cp_idx.and_then(|ix| cv.cp.member_ref(ix).ok()) {
                        if !in_clinit && is_project(&*mr.owner) {
                            let (decl_owner, _) = resolve_static_field(
                                &mr.owner,
                                &mr.name,
                                &mr.descriptor,
                                super_of,
                                interfaces_of,
                                index_fields,
                            );
                            static_set.insert(format!("{}.{}", dotted(decl_owner), mr.name));
                        }
                    }
                    state.escape_fresh(val.fresh_ids, &static_set);
                }
            }
            0xb4 => {
                let _obj = pop_arr_or_unknown(&mut state.stack);
                if let Some(mr) = cp_idx.and_then(|ix| cv.cp.member_ref(ix).ok()) {
                    let desc = &*mr.descriptor;
                    if may_hold_array_type(desc) {
                        state.stack.push(ArrayVal::unknown(false));
                    } else {
                        state
                            .stack
                            .push(ArrayVal::scalar(matches!(desc, "J" | "D")));
                    }
                } else {
                    state.stack.push(ArrayVal::unknown(false));
                }
            }
            0xb5 => {
                let val = pop_arr_or_unknown(&mut state.stack);
                let _obj = pop_arr_or_unknown(&mut state.stack);
                if val.fresh_ids != 0 {
                    state.escape_fresh(val.fresh_ids, &BTreeSet::new());
                }
            }
            0xb6..=0xb9 => {
                let Some(mr) = cp_idx.and_then(|ix| cv.cp.member_ref(ix).ok()) else {
                    state.stack.clear();
                    for &next_idx in &cfg_succs[idx] {
                        let changed = match &mut in_states[next_idx] {
                            Some(existing) => existing.join(&state),
                            slot @ None => {
                                *slot = Some(state.clone());
                                true
                            }
                        };
                        if changed {
                            worklist.push_back(next_idx);
                        }
                    }
                    continue;
                };
                let param_count = descriptor_param_count(&mr.descriptor);
                let mut args = vec![ArrayVal::default(); param_count];
                for slot in args.iter_mut().rev() {
                    *slot = pop_arr_or_unknown(&mut state.stack);
                }
                let recv = if ins.opcode == 0xb8 {
                    None
                } else {
                    Some(pop_arr_or_unknown(&mut state.stack))
                };
                let owner = mr.owner.as_ref();
                let name = mr.name.as_ref();
                if owner == "java/lang/System" && name == "arraycopy" {
                    if let Some(dst) = args.get(2) {
                        astore_obs
                            .entry(idx)
                            .and_modify(|existing| {
                                existing.join(dst);
                            })
                            .or_insert_with(|| dst.clone());
                    }
                } else if (owner == "java/util/Arrays"
                    && matches!(
                        name,
                        "fill"
                            | "sort"
                            | "parallelSort"
                            | "parallelPrefix"
                            | "setAll"
                            | "parallelSetAll"
                    ))
                    || (owner == "java/lang/reflect/Array" && name.starts_with("set"))
                {
                    if let Some(arr) = args.first() {
                        astore_obs
                            .entry(idx)
                            .and_modify(|existing| {
                                existing.join(arr);
                            })
                            .or_insert_with(|| arr.clone());
                    }
                }
                if !in_clinit
                    && owner.starts_with("java/util/")
                    && COLLECTION_MUTATORS.contains(&name)
                {
                    if ins.opcode == 0xb8 {
                        if owner == "java/util/Collections"
                            && matches!(
                                name,
                                "addAll"
                                    | "replaceAll"
                                    | "sort"
                                    | "reverse"
                                    | "swap"
                                    | "shuffle"
                                    | "rotate"
                                    | "fill"
                                    | "copy"
                            )
                        {
                            if let Some(target) = args.first() {
                                if !target.collection_keys.is_empty() {
                                    coll_mut_obs
                                        .entry(idx)
                                        .or_default()
                                        .extend(target.collection_keys.iter().cloned());
                                }
                            }
                        }
                    } else {
                        if let Some(target) = recv.as_ref() {
                            if !target.collection_keys.is_empty() {
                                coll_mut_obs
                                    .entry(idx)
                                    .or_default()
                                    .extend(target.collection_keys.iter().cloned());
                            }
                        }
                        if name == "drainTo" {
                            if let Some(dest) = args.first() {
                                if !dest.collection_keys.is_empty() {
                                    coll_mut_obs
                                        .entry(idx)
                                        .or_default()
                                        .extend(dest.collection_keys.iter().cloned());
                                }
                            }
                        }
                    }
                }
                if !is_readonly_array_call(owner, name) {
                    let mut escape_mask = recv.as_ref().map_or(0, |r| r.fresh_ids);
                    for a in &args {
                        escape_mask |= a.fresh_ids;
                    }
                    state.escape_fresh(escape_mask, &BTreeSet::new());
                }
                let ret = descriptor_return_type(&mr.descriptor);
                if ret != "V" {
                    let view_keys = if ins.opcode != 0xb8
                        && (owner.starts_with("java/util/")
                            || (owner == "java/lang/Iterable" && name == "iterator"))
                    {
                        if matches!(
                            name,
                            "subList"
                                | "keySet"
                                | "values"
                                | "entrySet"
                                | "headSet"
                                | "tailSet"
                                | "subSet"
                                | "headMap"
                                | "tailMap"
                                | "subMap"
                                | "descendingSet"
                                | "descendingMap"
                                | "reversed"
                                | "iterator"
                                | "listIterator"
                                | "descendingIterator"
                        ) {
                            recv.as_ref()
                                .map(|r| r.collection_keys.clone())
                                .unwrap_or_default()
                        } else {
                            BTreeSet::new()
                        }
                    } else if ins.opcode == 0xb8
                        && owner == "java/util/Collections"
                        && (name.starts_with("synchronized") || name.starts_with("checked"))
                    {
                        args.first()
                            .map(|a| a.collection_keys.clone())
                            .unwrap_or_default()
                    } else {
                        BTreeSet::new()
                    };
                    let mut ret_val = if may_hold_array_type(ret) {
                        ArrayVal::unknown(false)
                    } else {
                        ArrayVal::scalar(matches!(ret, "J" | "D"))
                    };
                    ret_val.collection_keys = view_keys;
                    state.stack.push(ret_val);
                }
            }
            0xba => {
                if let Operand::InvokeDynamic { cp_index } = ins.operand {
                    if let Ok(indy) = cv.cp.invoke_dynamic(cp_index) {
                        let mut escape_mask = 0u64;
                        for _ in 0..descriptor_param_count(&indy.descriptor) {
                            escape_mask |= pop_arr_or_unknown(&mut state.stack).fresh_ids;
                        }
                        state.escape_fresh(escape_mask, &BTreeSet::new());
                        let ret = descriptor_return_type(&indy.descriptor);
                        if ret != "V" {
                            if may_hold_array_type(ret) {
                                state.stack.push(ArrayVal::unknown(false));
                            } else {
                                state
                                    .stack
                                    .push(ArrayVal::scalar(matches!(ret, "J" | "D")));
                            }
                        }
                    }
                }
            }
            0xbb => state.stack.push(ArrayVal::scalar(false)),
            0xbc | 0xbd => {
                let _ = pop_arr_or_unknown(&mut state.stack);
                let bit = alloc_bit_for(idx);
                state.stack.push(ArrayVal::fresh(bit));
            }
            0xbe | 0xc1 => {
                let _ = pop_arr_or_unknown(&mut state.stack);
                state.stack.push(ArrayVal::scalar(false));
            }
            0xc5 => {
                let dims = match ins.operand {
                    Operand::MultiANewArray { dimensions, .. } => usize::from(dimensions),
                    _ => 1,
                };
                for _ in 0..dims {
                    let _ = pop_arr_or_unknown(&mut state.stack);
                }
                let bit = alloc_bit_for(idx);
                state.stack.push(ArrayVal::fresh(bit));
            }
            _ => {}
        }

        for &next_idx in &cfg_succs[idx] {
            let changed = match &mut in_states[next_idx] {
                Some(existing) => existing.join(&state),
                slot @ None => {
                    *slot = Some(state.clone());
                    true
                }
            };
            if changed {
                worklist.push_back(next_idx);
            }
        }
    }

    if !in_clinit {
        for keys in coll_mut_obs.into_values() {
            if !keys.is_empty() {
                facts.risk.static_writes += 1;
                facts.static_written_keys.extend(keys);
            }
        }
        for arr in astore_obs.into_values() {
            if !arr.static_keys.is_empty() {
                facts.risk.static_writes += 1;
                facts.static_written_keys.extend(arr.static_keys);
            } else if arr.may_be_unknown || !arr.may_be_local_fresh {
                facts.mutation_unknown = true;
                facts.mutation_unknown_note.get_or_insert_with(|| {
                    format!(
                        "uncertain array mutation in {}.{}{}",
                        dotted(&cv.this_class),
                        method.name,
                        method.descriptor
                    )
                });
            }
            if arr.may_be_unknown && !facts.mutation_unknown {
                facts.mutation_unknown = true;
                facts.mutation_unknown_note.get_or_insert_with(|| {
                    format!(
                        "uncertain array mutation in {}.{}{}",
                        dotted(&cv.this_class),
                        method.name,
                        method.descriptor
                    )
                });
            }
        }
    }
}

fn compute_facts(
    cv: &ClassView<'_>,
    index_fields: &BTreeMap<(String, String, String), FieldFacts>,
    super_of: &BTreeMap<String, Option<String>>,
    interfaces_of: &BTreeMap<String, Vec<String>>,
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
        analyze_file_paths_in_method(cv, code, &instrs, &mut facts);
        analyze_array_mutations_in_method(
            cv,
            m,
            code,
            &instrs,
            index_fields,
            super_of,
            interfaces_of,
            is_project,
            &mut facts,
        );
        let in_clinit = m.name == "<clinit>";
        for ins in &instrs {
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
                    let (decl_owner, field) = resolve_static_field(
                        &mr.owner,
                        &mr.name,
                        &mr.descriptor,
                        super_of,
                        interfaces_of,
                        index_fields,
                    );
                    let key = format!("{}.{}", dotted(decl_owner), mr.name);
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
                    } else if !is_final || collection {
                        facts.risk.static_reads += 1;
                        facts.static_read_keys.insert(key);
                    }
                }
                0xb6..=0xb9 => {
                    let Some(mr) = cp_idx.and_then(|ix| cv.cp.member_ref(ix).ok()) else {
                        continue;
                    };
                    classify_member(&mut facts.risk, ins.opcode, &mr.owner, &mr.name, &mr.descriptor);
                }
                0xba => {
                    if let Operand::InvokeDynamic { cp_index } = ins.operand {
                        if let Some(target) = cv.resolve_invokedynamic_target(cp_index) {
                            let opcode = if target.impl_ref_kind == 8 { 0xbb } else { 0xb8 };
                            classify_member(
                                &mut facts.risk,
                                opcode,
                                &target.impl_owner,
                                &target.impl_name,
                                &target.impl_descriptor,
                            );
                            if target.impl_owner.as_str() != cv.this_class.as_ref()
                                && is_project(&target.impl_owner)
                            {
                                facts.refs.insert(target.impl_owner);
                            }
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
    subtypes: BTreeMap<String, Vec<String>>,
    unparseable: BTreeMap<String, String>,
}

fn is_skippable_inner_name(simple: &str) -> bool {
    simple.contains("$$")
        || simple
            .split('$')
            .skip(1)
            .any(|seg| seg.as_bytes().first().is_some_and(u8::is_ascii_digit))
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
                                (name.clone(), f.name.to_string(), f.descriptor.to_string()),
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
        let mut super_of: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut interfaces_of: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (name, cv) in &views {
            super_of.insert(name.clone(), cv.super_class.as_ref().map(|s| s.to_string()));
            interfaces_of.insert(
                name.clone(),
                cv.interfaces.iter().map(|i| i.to_string()).collect(),
            );
        }
        let mut parsed = BTreeMap::new();
        let mut facts = BTreeMap::new();
        let mut subtypes: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (name, cv) in &views {
            parsed.insert(name.clone(), parse_summary(cv));
            facts.insert(
                name.clone(),
                compute_facts(cv, &fields, &super_of, &interfaces_of, &is_project),
            );
            if let Some(sup) = cv.super_class.as_ref() {
                if sup.as_ref() != name.as_str() && is_project(sup.as_ref()) {
                    subtypes.entry(sup.to_string()).or_default().push(name.clone());
                }
            }
            for iface in &cv.interfaces {
                if iface.as_ref() != name.as_str() && is_project(iface.as_ref()) {
                    subtypes.entry(iface.to_string()).or_default().push(name.clone());
                }
            }
        }
        Self {
            parsed,
            facts,
            subtypes,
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

    /// Transitive superinterfaces of `internal` and its superclass chain, deduplicated
    /// with a visited set and ordered with subinterfaces before their superinterfaces.
    fn super_interfaces(&self, internal: &str) -> Vec<String> {
        let mut roots = Vec::new();
        let mut chain = vec![internal.to_string()];
        chain.extend(self.super_chain(internal));
        for cls in &chain {
            if let Some(p) = self.parsed.get(cls) {
                roots.extend(p.interfaces.iter().cloned());
            }
        }

        let mut visited = BTreeSet::new();
        let mut post_order = Vec::new();
        let mut stack: Vec<(String, bool)> = Vec::new();
        for root in roots.into_iter().rev() {
            if !visited.contains(&root) {
                stack.push((root, false));
            }
        }
        while let Some((iface, expanded)) = stack.pop() {
            if expanded {
                post_order.push(iface);
                continue;
            }
            if !visited.insert(iface.clone()) {
                continue;
            }
            stack.push((iface.clone(), true));
            if let Some(p) = self.parsed.get(&iface) {
                for parent in p.interfaces.iter().rev() {
                    if !visited.contains(parent) {
                        stack.push((parent.clone(), false));
                    }
                }
            }
        }
        post_order.reverse();
        post_order
    }

    /// Returns `(framework, test methods)` when `internal` is a runnable test class.
    fn test_methods_of(&self, internal: &str) -> Option<(String, Vec<String>)> {
        let pc = self.parsed.get(internal)?;
        if (pc.access_flags & (ACC_ABSTRACT | ACC_INTERFACE | ACC_ANNOTATION | ACC_SYNTHETIC)) != 0 {
            return None;
        }
        let simple = internal.rsplit('/').next().unwrap_or(internal);
        if is_skippable_inner_name(simple) {
            return None;
        }
        let mut frameworks = BTreeSet::new();
        let mut methods = BTreeSet::new();
        let mut seen_concrete: BTreeSet<(String, String)> = BTreeSet::new();
        let mut seen_tests: BTreeSet<(String, String)> = BTreeSet::new();
        let mut chain = vec![internal.to_string()];
        chain.extend(self.super_chain(internal));
        let junit3 = chain.iter().any(|c| c == JUNIT3_TEST_CASE);
        for cls in &chain {
            let Some(p) = self.parsed.get(cls) else {
                continue;
            };
            for (name, access, desc, annos, _) in &p.methods {
                if name == "<init>" || name == "<clinit>" {
                    continue;
                }
                let is_overridable_concrete =
                    (access & (ACC_ABSTRACT | ACC_STATIC | ACC_PRIVATE)) == 0;
                if is_overridable_concrete && !seen_concrete.insert((name.clone(), desc.clone())) {
                    continue;
                }
                if let Some((_, fw)) = TEST_METHOD_ANNOTATIONS
                    .iter()
                    .find(|(d, _)| annos.iter().any(|a| a == d))
                {
                    if seen_tests.insert((name.clone(), desc.clone())) {
                        frameworks.insert(*fw);
                        methods.insert(name.clone());
                    }
                } else if junit3
                    && name.starts_with("test")
                    && desc == "()V"
                    && (access & ACC_PUBLIC) != 0
                    && (access & ACC_STATIC) == 0
                {
                    if seen_tests.insert((name.clone(), desc.clone())) {
                        frameworks.insert("junit3");
                        methods.insert(name.clone());
                    }
                }
            }
        }
        for iface in self.super_interfaces(internal) {
            let Some(p) = self.parsed.get(&iface) else {
                continue;
            };
            if (p.access_flags & ACC_INTERFACE) == 0 {
                continue;
            }
            for (name, access, desc, annos, _) in &p.methods {
                if name == "<init>" || name == "<clinit>" {
                    continue;
                }
                // Concrete/default JUnit Jupiter methods inherited from transitive interfaces.
                if (access & (ACC_ABSTRACT | ACC_STATIC | ACC_PRIVATE)) != 0 {
                    continue;
                }
                if !seen_concrete.insert((name.clone(), desc.clone())) {
                    continue;
                }
                if let Some((_, fw)) = TEST_METHOD_ANNOTATIONS
                    .iter()
                    .find(|(d, fw)| *fw == "junit5" && annos.iter().any(|a| a == d))
                {
                    if seen_tests.insert((name.clone(), desc.clone())) {
                        frameworks.insert(*fw);
                        methods.insert(name.clone());
                    }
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
    /// within [`REACHABILITY_DEPTH`] constant-pool and CHA subtype hops.
    fn reachable_profile(&self, internal: &str) -> (TestRiskProfile, bool, Option<String>) {
        let mut profile = TestRiskProfile {
            test_id: dotted(internal),
            ..TestRiskProfile::default()
        };
        let mut unknown = false;
        let mut note = None;
        let mut seen = BTreeSet::new();
        let mut queue = VecDeque::new();
        let mut truncated_subtypes: Vec<(String, Vec<String>)> = Vec::new();
        if seen.insert(internal.to_string()) {
            queue.push_back((internal.to_string(), 0usize));
        }
        for s in self.super_chain(internal) {
            if seen.insert(s.clone()) {
                queue.push_back((s, 0));
            }
        }
        for iface in self.super_interfaces(internal) {
            if seen.insert(iface.clone()) {
                queue.push_back((iface, 0));
            }
        }
        while let Some((name, depth)) = queue.pop_front() {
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
            if f.mutation_unknown {
                unknown = true;
                if let Some(reason) = &f.mutation_unknown_note {
                    note.get_or_insert_with(|| reason.clone());
                }
            }
            add_risk(&mut profile.risk, &f.risk);
            profile
                .static_written_keys
                .extend(f.static_written_keys.iter().cloned());
            profile
                .static_read_keys
                .extend(f.static_read_keys.iter().cloned());
            profile
                .file_written_paths
                .extend(f.file_written_paths.iter().cloned());
            profile
                .file_read_paths
                .extend(f.file_read_paths.iter().cloned());
            let subtype_slice = if depth > 0 {
                self.subtypes.get(&name).map(|v| v.as_slice()).unwrap_or(&[])
            } else {
                &[]
            };
            if depth < REACHABILITY_DEPTH {
                let edges = f.refs.iter().chain(subtype_slice.iter().take(MAX_CHA_SUBTYPES));
                for r in edges {
                    if seen.insert(r.clone()) {
                        queue.push_back((r.clone(), depth + 1));
                    }
                }
                if subtype_slice.len() > MAX_CHA_SUBTYPES {
                    truncated_subtypes.push((
                        name.clone(),
                        subtype_slice[MAX_CHA_SUBTYPES..].to_vec(),
                    ));
                }
            } else {
                let mut edges = f.refs.iter().chain(subtype_slice.iter());
                if let Some(unexplored) = edges.find(|r| !seen.contains(*r)) {
                    unknown = true;
                    note.get_or_insert_with(|| {
                        format!(
                            "reachability depth limit ({REACHABILITY_DEPTH}) reached before {}",
                            dotted(unexplored)
                        )
                    });
                }
            }
        }
        for (parent, skipped) in truncated_subtypes {
            if let Some(omitted) = skipped.iter().find(|s| !seen.contains(*s)) {
                unknown = true;
                note.get_or_insert_with(|| {
                    format!(
                        "CHA subtype fanout limit ({MAX_CHA_SUBTYPES}) reached on {} before {}",
                        dotted(&parent),
                        dotted(omitted)
                    )
                });
                break;
            }
        }
        profile.risk_unknown = unknown;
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
        chain.extend(table.super_interfaces(internal));
        for cls in &chain {
            if let Some(p) = table.parsed.get(cls) {
                for (name, access, _, _, line) in &p.methods {
                    if (access & ACC_ABSTRACT) == 0 {
                        if let Some(l) = line {
                            if test_methods.contains(name) {
                                method_lines.entry(name.clone()).or_insert(*l);
                            }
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
        .follow_links(true)
        .into_iter()
        .filter_map(|e| e.ok())
        .any(|e| {
            let ft = e.file_type();
            let is_file = ft.is_file()
                || (ft.is_symlink() && fs::metadata(e.path()).is_ok_and(|m| m.is_file()));
            is_file
                && e.path()
                    .extension()
                    .and_then(|x| x.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("class"))
        })
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::*;
    use super::super::prune_pure_tests;
    use super::*;
    use crate::classfile::parser::test_builder::ClassBuilder;
    use crate::classfile::parser::AnnotationInfo;

    fn add_annotated_test_method(
        b: &mut ClassBuilder,
        name: &str,
        anno_desc: &str,
        code: Vec<u8>,
    ) {
        b.add_method_full(
            ACC_PUBLIC,
            name,
            "()V",
            4,
            1,
            Some(code),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec![AnnotationInfo {
                descriptor: anno_desc.to_string(),
                visible: true,
                elements: Vec::new(),
            }],
            Vec::new(),
        );
    }

    fn op_u16(op: u8, idx: u16) -> [u8; 3] {
        let [hi, lo] = idx.to_be_bytes();
        [op, hi, lo]
    }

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

    #[test]
    fn discovers_nested_and_enclosed_inner_test_classes_while_skipping_anonymous() {
        let mut idx = ClassIndex::default();

        let mut outer = ClassBuilder::new("fx/OuterTest");
        outer.add_method(ACC_PUBLIC, "<init>", "()V", Some(vec![0xb1]));
        idx.insert_bytes("", outer.build());

        let mut nested = ClassBuilder::new("fx/OuterTest$NestedCases");
        add_annotated_test_method(
            &mut nested,
            "nestedCase",
            "Lorg/junit/jupiter/api/Test;",
            vec![0xb1],
        );
        idx.insert_bytes("", nested.build());

        let mut enclosed = ClassBuilder::new("fx/OuterTest$StaticEnclosed");
        enclosed.access_flags(ACC_PUBLIC | ACC_STATIC);
        add_annotated_test_method(&mut enclosed, "enclosedCase", "Lorg/junit/Test;", vec![0xb1]);
        idx.insert_bytes("", enclosed.build());

        let mut helper = ClassBuilder::new("fx/OuterTest$HelperDto");
        helper.access_flags(ACC_PUBLIC | ACC_STATIC);
        helper.add_method(ACC_PUBLIC, "helper", "()V", Some(vec![0xb1]));
        idx.insert_bytes("", helper.build());

        let mut anon = ClassBuilder::new("fx/OuterTest$1");
        add_annotated_test_method(&mut anon, "anonCase", "Lorg/junit/Test;", vec![0xb1]);
        idx.insert_bytes("", anon.build());

        let mut nested_anon = ClassBuilder::new("fx/OuterTest$NestedCases$2");
        add_annotated_test_method(&mut nested_anon, "deepAnon", "Lorg/junit/Test;", vec![0xb1]);
        idx.insert_bytes("", nested_anon.build());

        let mut lambda_cls = ClassBuilder::new("fx/OuterTest$$Lambda$1");
        add_annotated_test_method(&mut lambda_cls, "lamCase", "Lorg/junit/Test;", vec![0xb1]);
        idx.insert_bytes("", lambda_cls.build());

        let mut synth = ClassBuilder::new("fx/OuterTest$SyntheticBridge");
        synth.access_flags(ACC_PUBLIC | ACC_SYNTHETIC);
        add_annotated_test_method(&mut synth, "synthCase", "Lorg/junit/Test;", vec![0xb1]);
        idx.insert_bytes("", synth.build());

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
                ("fx.OuterTest$NestedCases", "junit5", vec!["nestedCase"]),
                ("fx.OuterTest$StaticEnclosed", "junit4", vec!["enclosedCase"]),
            ]
        );
    }

    #[test]
    fn invokedynamic_method_ref_prevents_pure_pruning() {
        let mut b = ClassBuilder::new("fx/IndyTimerTest");
        let mf_ref = b.add_methodref(
            "java/lang/invoke/LambdaMetafactory",
            "metafactory",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/CallSite;",
        );
        let mf_mh = b.add_method_handle(6, mf_ref);
        let sam_mt = b.add_method_type("()J");
        let nano_ref = b.add_methodref("java/lang/System", "nanoTime", "()J");
        let nano_mh = b.add_method_handle(6, nano_ref);
        let inst_mt = b.add_method_type("()J");
        let bsm_idx = b.add_bootstrap_method(mf_mh, vec![sam_mt, nano_mh, inst_mt]);
        let indy_idx = b.add_invoke_dynamic(bsm_idx, "getAsLong", "()Ljava/util/function/LongSupplier;");

        let mut code = Vec::new();
        code.extend_from_slice(&op_u16(0xba, indy_idx));
        code.extend_from_slice(&[0, 0]);
        code.push(0x57); // pop
        code.push(0xb1); // return
        add_annotated_test_method(
            &mut b,
            "usesMethodRef",
            "Lorg/junit/jupiter/api/Test;",
            code,
        );

        let mut idx = ClassIndex::default();
        idx.insert_bytes("", b.build());
        let table = ClassFactsTable::build(&idx);
        let names: BTreeSet<String> = idx.class_names().cloned().collect();
        let classes = enumerate_test_classes(&table, &names, "m");
        assert_eq!(classes.len(), 1);
        assert!(
            classes[0].profile.risk.timers_clocks >= 1,
            "expected timers_clocks from System::nanoTime method ref, got {:?}",
            classes[0].profile.risk
        );
        let prune = prune_pure_tests(&[classes[0].profile.clone()]);
        assert!(
            prune.pruned_pure_tests.is_empty(),
            "invokedynamic method ref must prevent pure pruning: {:?}",
            prune
        );
    }

    #[test]
    fn classifies_virtual_threads_varhandle_and_modern_rngs() {
        let mut b = ClassBuilder::new("fx/ModernJavaTest");
        let start_vt = b.add_methodref(
            "java/lang/Thread",
            "startVirtualThread",
            "(Ljava/lang/Runnable;)Ljava/lang/Thread;",
        );
        let builder_start = b.add_interface_methodref(
            "java/lang/Thread$Builder$OfVirtual",
            "start",
            "(Ljava/lang/Runnable;)Ljava/lang/Thread;",
        );
        let scope_init = b.add_methodref(
            "java/util/concurrent/StructuredTaskScope$ShutdownOnFailure",
            "<init>",
            "()V",
        );
        let var_handle_op =
            b.add_methodref("java/lang/invoke/VarHandle", "getAndAdd", "([Ljava/lang/Object;)I");
        let tlr_current = b.add_methodref(
            "java/util/concurrent/ThreadLocalRandom",
            "current",
            "()Ljava/util/concurrent/ThreadLocalRandom;",
        );
        let sec_rand = b.add_methodref("java/security/SecureRandom", "nextInt", "()I");
        let split_rand = b.add_methodref("java/util/SplittableRandom", "nextLong", "()J");
        let kt_rand = b.add_methodref("kotlin/random/Random$Default", "nextInt", "()I");

        let mut code = Vec::new();
        code.extend_from_slice(&op_u16(0xb8, start_vt));
        code.extend_from_slice(&op_u16(0xb9, builder_start));
        code.extend_from_slice(&[1, 0]);
        code.extend_from_slice(&op_u16(0xb7, scope_init));
        code.extend_from_slice(&op_u16(0xb6, var_handle_op));
        code.extend_from_slice(&op_u16(0xb8, tlr_current));
        code.extend_from_slice(&op_u16(0xb6, sec_rand));
        code.extend_from_slice(&op_u16(0xb6, split_rand));
        code.extend_from_slice(&op_u16(0xb6, kt_rand));
        code.push(0xb1);

        add_annotated_test_method(
            &mut b,
            "exercisesModernApis",
            "Lorg/junit/jupiter/api/Test;",
            code,
        );

        let mut idx = ClassIndex::default();
        idx.insert_bytes("", b.build());
        let table = ClassFactsTable::build(&idx);
        let names: BTreeSet<String> = idx.class_names().cloned().collect();
        let classes = enumerate_test_classes(&table, &names, "m");
        assert_eq!(classes.len(), 1);
        let risk = &classes[0].profile.risk;
        assert!(risk.threads >= 2, "expected virtual thread refs: {risk:?}");
        assert!(risk.async_tasks >= 1, "expected StructuredTaskScope: {risk:?}");
        assert!(risk.locks_atomics >= 1, "expected VarHandle: {risk:?}");
        assert!(risk.rng_hash >= 4, "expected modern RNGs: {risk:?}");
    }

    #[test]
    fn reachable_profile_follows_interface_subtype_implementations() {
        let mut iface = ClassBuilder::new("fx/PaymentGateway");
        iface.access_flags(ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT);
        iface.add_method(ACC_PUBLIC | ACC_ABSTRACT, "charge", "()V", None);

        let mut impl_cls = ClassBuilder::new("fx/AsyncStripeGateway");
        impl_cls.add_interface("fx/PaymentGateway");
        let run_async = b_run_async(&mut impl_cls);
        let mut impl_code = Vec::new();
        impl_code.extend_from_slice(&op_u16(0xb8, run_async));
        impl_code.push(0x57); // pop
        impl_code.push(0xb1);
        impl_cls.add_method(ACC_PUBLIC, "charge", "()V", Some(impl_code));

        let mut test_cls = ClassBuilder::new("fx/CheckoutTest");
        let charge_ref = test_cls.add_interface_methodref("fx/PaymentGateway", "charge", "()V");
        let mut test_code = Vec::new();
        test_code.extend_from_slice(&op_u16(0xb9, charge_ref));
        test_code.extend_from_slice(&[1, 0]);
        test_code.push(0xb1);
        add_annotated_test_method(
            &mut test_cls,
            "processesPayment",
            "Lorg/junit/jupiter/api/Test;",
            test_code,
        );

        let mut pure_cls = ClassBuilder::new("fx/PureSiblingTest");
        add_annotated_test_method(
            &mut pure_cls,
            "pure",
            "Lorg/junit/jupiter/api/Test;",
            vec![0xb1],
        );

        let mut idx = ClassIndex::default();
        idx.insert_bytes("", iface.build());
        idx.insert_bytes("", impl_cls.build());
        idx.insert_bytes("", test_cls.build());
        idx.insert_bytes("", pure_cls.build());

        let table = ClassFactsTable::build(&idx);
        let names: BTreeSet<String> = idx.class_names().cloned().collect();
        let classes = enumerate_test_classes(&table, &names, "m");
        let by_name: BTreeMap<&str, &TestClassInfo> =
            classes.iter().map(|c| (c.class_name.as_str(), c)).collect();

        let checkout = by_name["fx.CheckoutTest"];
        assert!(!checkout.risk_unknown);
        assert!(
            checkout.profile.risk.async_tasks >= 1,
            "expected async_tasks from AsyncStripeGateway via PaymentGateway subtype edge: {:?}",
            checkout.profile.risk
        );
        let profiles: Vec<TestRiskProfile> = classes.iter().map(|c| c.profile.clone()).collect();
        let prune = prune_pure_tests(&profiles);
        assert_eq!(
            prune.pruned_pure_tests,
            vec!["fx.PureSiblingTest".to_string()]
        );
    }

    fn b_run_async(b: &mut ClassBuilder) -> u16 {
        b.add_methodref(
            "java/util/concurrent/CompletableFuture",
            "runAsync",
            "(Ljava/lang/Runnable;)Ljava/util/concurrent/CompletableFuture;",
        )
    }

    fn make_stored_jar(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for (name, data) in entries {
            let crc = crate::artifact_diff::crc32_ieee(data);
            let size = data.len() as u32;
            let lfh_offset = out.len() as u32;
            let name_bytes = name.as_bytes();

            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&size.to_le_bytes());
            cd.extend_from_slice(&size.to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&lfh_offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }
        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn captures_literal_file_written_and_read_paths_into_test_risk_profile() {
        // Test 1: Files.writeString(Path.of("/tmp/shared.txt"), "payload")
        let mut writer_test = ClassBuilder::new("fx/WriterTest");
        let lit_shared = writer_test.add_string("/tmp/shared.txt");
        let lit_payload = writer_test.add_string("payload");
        let str_cls = writer_test.add_class("java/lang/String");
        let path_of = writer_test.add_interface_methodref(
            "java/nio/file/Path",
            "of",
            "(Ljava/lang/String;[Ljava/lang/String;)Ljava/nio/file/Path;",
        );
        let open_opt_cls = writer_test.add_class("java/nio/file/OpenOption");
        let write_str = writer_test.add_methodref(
            "java/nio/file/Files",
            "writeString",
            "(Ljava/nio/file/Path;Ljava/lang/CharSequence;[Ljava/nio/file/OpenOption;)Ljava/nio/file/Path;",
        );
        let fos_cls = writer_test.add_class("java/io/FileOutputStream");
        let fos_init =
            writer_test.add_methodref("java/io/FileOutputStream", "<init>", "(Ljava/lang/String;)V");
        let lit_fos = writer_test.add_string("/tmp/fos.bin");

        let mut w_code = Vec::new();
        // Files.writeString(Path.of("/tmp/shared.txt"), "payload")
        w_code.extend_from_slice(&[0x12, lit_shared as u8]); // ldc "/tmp/shared.txt"
        w_code.push(0x03); // iconst_0
        w_code.extend_from_slice(&op_u16(0xbd, str_cls)); // anewarray String
        w_code.extend_from_slice(&op_u16(0xb9, path_of));
        w_code.extend_from_slice(&[2, 0]);
        w_code.extend_from_slice(&[0x12, lit_payload as u8]); // ldc "payload"
        w_code.push(0x03); // iconst_0
        w_code.extend_from_slice(&op_u16(0xbd, open_opt_cls)); // anewarray OpenOption
        w_code.extend_from_slice(&op_u16(0xb8, write_str));
        w_code.push(0x57); // pop
        // new FileOutputStream("/tmp/fos.bin")
        w_code.extend_from_slice(&op_u16(0xbb, fos_cls));
        w_code.push(0x59); // dup
        w_code.extend_from_slice(&[0x12, lit_fos as u8]);
        w_code.extend_from_slice(&op_u16(0xb7, fos_init));
        w_code.push(0x57); // pop
        w_code.push(0xb1); // return

        add_annotated_test_method(
            &mut writer_test,
            "writesFiles",
            "Lorg/junit/jupiter/api/Test;",
            w_code,
        );

        // Test 2: new FileInputStream(new File("/tmp/shared.txt")) + Files.readString(Paths.get("/tmp/fos.bin")) via helper
        let mut reader_helper = ClassBuilder::new("fx/ReaderHelper");
        let h_lit_shared = reader_helper.add_string("/tmp/shared.txt");
        let file_cls = reader_helper.add_class("java/io/File");
        let file_init =
            reader_helper.add_methodref("java/io/File", "<init>", "(Ljava/lang/String;)V");
        let fis_cls = reader_helper.add_class("java/io/FileInputStream");
        let fis_init =
            reader_helper.add_methodref("java/io/FileInputStream", "<init>", "(Ljava/io/File;)V");
        let mut h_code = Vec::new();
        h_code.extend_from_slice(&op_u16(0xbb, fis_cls));
        h_code.push(0x59); // dup
        h_code.extend_from_slice(&op_u16(0xbb, file_cls));
        h_code.push(0x59); // dup
        h_code.extend_from_slice(&[0x12, h_lit_shared as u8]);
        h_code.extend_from_slice(&op_u16(0xb7, file_init));
        h_code.extend_from_slice(&op_u16(0xb7, fis_init));
        h_code.push(0x57); // pop
        h_code.push(0xb1);
        reader_helper.add_method(ACC_PUBLIC | ACC_STATIC, "read", "()V", Some(h_code));

        let mut reader_test = ClassBuilder::new("fx/ReaderTest");
        let call_helper = reader_test.add_methodref("fx/ReaderHelper", "read", "()V");
        let r_lit_fos = reader_test.add_string("/tmp/fos.bin");
        let r_str_cls = reader_test.add_class("java/lang/String");
        let paths_get = reader_test.add_methodref(
            "java/nio/file/Paths",
            "get",
            "(Ljava/lang/String;[Ljava/lang/String;)Ljava/nio/file/Path;",
        );
        let read_str = reader_test.add_methodref(
            "java/nio/file/Files",
            "readString",
            "(Ljava/nio/file/Path;)Ljava/lang/String;",
        );
        let mut r_code = Vec::new();
        r_code.extend_from_slice(&op_u16(0xb8, call_helper));
        r_code.extend_from_slice(&[0x12, r_lit_fos as u8]);
        r_code.push(0x03);
        r_code.extend_from_slice(&op_u16(0xbd, r_str_cls));
        r_code.extend_from_slice(&op_u16(0xb8, paths_get));
        r_code.extend_from_slice(&op_u16(0xb8, read_str));
        r_code.push(0x57); // pop
        r_code.push(0xb1);
        add_annotated_test_method(
            &mut reader_test,
            "readsFiles",
            "Lorg/junit/jupiter/api/Test;",
            r_code,
        );

        let mut idx = ClassIndex::default();
        idx.insert_bytes("", writer_test.build());
        idx.insert_bytes("", reader_helper.build());
        idx.insert_bytes("", reader_test.build());

        let table = ClassFactsTable::build(&idx);
        let names: BTreeSet<String> = idx.class_names().cloned().collect();
        let classes = enumerate_test_classes(&table, &names, "m");
        let by_name: BTreeMap<&str, &TestClassInfo> =
            classes.iter().map(|c| (c.class_name.as_str(), c)).collect();

        let w = by_name["fx.WriterTest"];
        assert_eq!(
            w.profile.file_written_paths,
            BTreeSet::from(["/tmp/fos.bin".to_string(), "/tmp/shared.txt".to_string()])
        );
        assert!(w.profile.file_read_paths.is_empty());

        let r = by_name["fx.ReaderTest"];
        assert_eq!(
            r.profile.file_read_paths,
            BTreeSet::from(["/tmp/fos.bin".to_string(), "/tmp/shared.txt".to_string()])
        );
        assert!(r.profile.file_written_paths.is_empty());

        // Verify bipartite pollution detector links WriterTest -> ReaderTest over file paths.
        let prune = prune_pure_tests(&[w.profile.clone(), r.profile.clone()]);
        assert!(prune.pruned_pure_tests.is_empty());
        assert!(prune
            .pollution_edges
            .iter()
            .any(|e| e.writer_test == "fx.WriterTest"
                && e.reader_test == "fx.ReaderTest"
                && e.resource_key == "/tmp/shared.txt"));
    }

    #[test]
    fn class_index_from_classpath_indexes_dirs_and_jars_and_skips_corrupt_jars() {
        let dir = tempfile::tempdir().unwrap();
        let classes_dir = dir.path().join("classes");
        fs::create_dir_all(classes_dir.join("fx")).unwrap();

        let mut dir_cls = ClassBuilder::new("fx/FromDirTest");
        add_annotated_test_method(&mut dir_cls, "ok", "Lorg/junit/Test;", vec![0xb1]);
        fs::write(classes_dir.join("fx/FromDirTest.class"), dir_cls.build()).unwrap();

        let mut jar_cls = ClassBuilder::new("fx/FromJarHelper");
        jar_cls.add_method(ACC_PUBLIC, "helper", "()V", Some(vec![0xb1]));
        let jar_bytes = make_stored_jar(&[("fx/FromJarHelper.class", &jar_cls.build())]);
        let valid_jar = dir.path().join("deps.jar");
        fs::write(&valid_jar, &jar_bytes).unwrap();

        let corrupt_jar = dir.path().join("broken.jar");
        fs::write(&corrupt_jar, b"not-a-jar").unwrap();

        // Direct insert_jar succeeds on valid JAR and returns Err on corrupt JAR.
        let mut direct_idx = ClassIndex::default();
        assert_eq!(direct_idx.insert_jar(&valid_jar).unwrap(), 1);
        assert!(direct_idx.contains("fx/FromJarHelper"));
        assert!(direct_idx.insert_jar(&corrupt_jar).is_err());

        // from_classpath indexes both directory and valid JAR, while recording corrupt JAR non-fatally.
        let cp_idx =
            ClassIndex::from_classpath(&[classes_dir, valid_jar, corrupt_jar.clone()]).unwrap();
        assert!(cp_idx.contains("fx/FromDirTest"));
        assert!(cp_idx.contains("fx/FromJarHelper"));
        assert_eq!(cp_idx.len(), 2);
        assert!(cp_idx
            .unparseable
            .contains_key(corrupt_jar.to_string_lossy().as_ref()));
    }

    #[test]
    fn cha_subtype_truncation_marks_risk_unknown_when_unvisited_subtype_omitted() {
        let build_scenario = |num_impls: usize, direct_ref_last: bool| -> TestClassInfo {
            let mut iface = ClassBuilder::new("fx/Plugin");
            iface.access_flags(ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT);
            iface.add_method(ACC_PUBLIC | ACC_ABSTRACT, "run", "()V", None);

            let mut idx = ClassIndex::default();
            idx.insert_bytes("", iface.build());

            let last_name = format!("fx/PluginImpl{:02}", num_impls - 1);
            for i in 0..num_impls {
                let name = format!("fx/PluginImpl{i:02}");
                let mut impl_cls = ClassBuilder::new(&name);
                impl_cls.add_interface("fx/Plugin");
                let mut code = Vec::new();
                if i == num_impls - 1 {
                    let run_async = b_run_async(&mut impl_cls);
                    code.extend_from_slice(&op_u16(0xb8, run_async));
                    code.push(0x57);
                }
                code.push(0xb1);
                impl_cls.add_method(ACC_PUBLIC, "run", "()V", Some(code));
                idx.insert_bytes("", impl_cls.build());
            }

            let mut test_cls = ClassBuilder::new("fx/PluginTest");
            let run_ref = test_cls.add_interface_methodref("fx/Plugin", "run", "()V");
            let mut test_code = Vec::new();
            test_code.extend_from_slice(&op_u16(0xb9, run_ref));
            test_code.extend_from_slice(&[1, 0]);
            if direct_ref_last {
                let last_ref = test_cls.add_methodref(&last_name, "run", "()V");
                test_code.push(0x01); // aconst_null
                test_code.extend_from_slice(&op_u16(0xb6, last_ref));
            }
            test_code.push(0xb1);
            add_annotated_test_method(
                &mut test_cls,
                "runsPlugin",
                "Lorg/junit/jupiter/api/Test;",
                test_code,
            );
            idx.insert_bytes("", test_cls.build());

            let table = ClassFactsTable::build(&idx);
            let names: BTreeSet<String> = ["fx/PluginTest".to_string()].into();
            enumerate_test_classes(&table, &names, "m")
                .into_iter()
                .next()
                .unwrap()
        };

        // At exact cap (32), all subtypes are visited -> risk_unknown stays false.
        let exact = build_scenario(MAX_CHA_SUBTYPES, false);
        assert!(!exact.risk_unknown, "{:?}", exact.analysis_note);
        assert!(exact.analysis_note.is_none());
        assert!(exact.profile.risk.async_tasks >= 1);

        // Past cap (33) with unvisited 33rd subtype -> risk_unknown = true with analysis note.
        let truncated = build_scenario(MAX_CHA_SUBTYPES + 1, false);
        assert!(truncated.risk_unknown);
        let note = truncated.analysis_note.as_deref().unwrap_or("");
        assert!(
            note.contains("CHA subtype fanout limit") && note.contains("fx.PluginImpl32"),
            "unexpected note: {note}"
        );

        // Past cap (33) when the 33rd subtype was already directly visited -> not omitted -> false.
        let covered = build_scenario(MAX_CHA_SUBTYPES + 1, true);
        assert!(!covered.risk_unknown, "{:?}", covered.analysis_note);
    }

    #[test]
    fn uh03_discovers_junit5_default_methods_across_transitive_interfaces_with_overrides_and_dedup() {
        use crate::classfile::parser::LineNumberEntry;

        fn add_method_with_line(
            b: &mut ClassBuilder,
            access: u16,
            name: &str,
            desc: &str,
            anno_desc: Option<&str>,
            code: Option<Vec<u8>>,
            line: Option<u16>,
        ) {
            let lines = line
                .map(|ln| {
                    vec![LineNumberEntry {
                        start_pc: 0,
                        line_number: ln,
                    }]
                })
                .unwrap_or_default();
            let annos = anno_desc
                .map(|d| {
                    vec![AnnotationInfo {
                        descriptor: d.to_string(),
                        visible: true,
                        elements: Vec::new(),
                    }]
                })
                .unwrap_or_default();
            b.add_method_full(
                access,
                name,
                desc,
                4,
                2,
                code,
                Vec::new(),
                lines,
                Vec::new(),
                annos,
                Vec::new(),
            );
        }

        // GrandIface: @Test default grandTest (overridden without @Test in MidIfaceB),
        // @ParameterizedTest default paramTest(int), @TestTemplate default templateTest,
        // abstract @Test abstractNotDefault (must be ignored), static @Test staticHelper (ignored),
        // JUnit 4 @org.junit.Test default junit4Default (ignored on interface).
        let mut grand = ClassBuilder::new("fx/GrandIface");
        grand.access_flags(ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT);
        add_method_with_line(
            &mut grand,
            ACC_PUBLIC,
            "grandTest",
            "()V",
            Some("Lorg/junit/jupiter/api/Test;"),
            Some(vec![0xb1]),
            Some(10),
        );
        add_method_with_line(
            &mut grand,
            ACC_PUBLIC,
            "paramTest",
            "(I)V",
            Some("Lorg/junit/jupiter/params/ParameterizedTest;"),
            Some(vec![0xb1]),
            Some(20),
        );
        add_method_with_line(
            &mut grand,
            ACC_PUBLIC,
            "templateTest",
            "()V",
            Some("Lorg/junit/jupiter/api/TestTemplate;"),
            Some(vec![0xb1]),
            Some(30),
        );
        add_method_with_line(
            &mut grand,
            ACC_PUBLIC | ACC_ABSTRACT,
            "abstractNotDefault",
            "()V",
            Some("Lorg/junit/jupiter/api/Test;"),
            None,
            None,
        );
        add_method_with_line(
            &mut grand,
            ACC_PUBLIC | ACC_STATIC,
            "staticHelper",
            "()V",
            Some("Lorg/junit/jupiter/api/Test;"),
            Some(vec![0xb1]),
            Some(32),
        );
        add_method_with_line(
            &mut grand,
            ACC_PUBLIC,
            "junit4Default",
            "()V",
            Some("Lorg/junit/Test;"),
            Some(vec![0xb1]),
            Some(33),
        );

        // MidIfaceA extends GrandIface: @RepeatedTest default repeatedTest, @TestFactory default factoryTest
        // (calls System.nanoTime so risk profile picks it up), overrides templateTest with @TestTemplate at line 35.
        let mut mid_a = ClassBuilder::new("fx/MidIfaceA");
        mid_a.access_flags(ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT);
        mid_a.add_interface("fx/GrandIface");
        add_method_with_line(
            &mut mid_a,
            ACC_PUBLIC,
            "repeatedTest",
            "()V",
            Some("Lorg/junit/jupiter/api/RepeatedTest;"),
            Some(vec![0xb1]),
            Some(40),
        );
        let nano_ref = mid_a.add_methodref("java/lang/System", "nanoTime", "()J");
        let mut factory_code = Vec::new();
        factory_code.extend_from_slice(&op_u16(0xb8, nano_ref));
        factory_code.push(0x58); // pop2
        factory_code.push(0x01); // aconst_null
        factory_code.push(0xb0); // areturn
        add_method_with_line(
            &mut mid_a,
            ACC_PUBLIC,
            "factoryTest",
            "()Ljava/util/List;",
            Some("Lorg/junit/jupiter/api/TestFactory;"),
            Some(factory_code),
            Some(50),
        );
        add_method_with_line(
            &mut mid_a,
            ACC_PUBLIC,
            "templateTest",
            "()V",
            Some("Lorg/junit/jupiter/api/TestTemplate;"),
            Some(vec![0xb1]),
            Some(35),
        );

        // MidIfaceB extends GrandIface (diamond): overrides grandTest() WITHOUT @Test, suppressing GrandIface.grandTest.
        let mut mid_b = ClassBuilder::new("fx/MidIfaceB");
        mid_b.access_flags(ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT);
        mid_b.add_interface("fx/GrandIface");
        add_method_with_line(
            &mut mid_b,
            ACC_PUBLIC,
            "grandTest",
            "()V",
            None,
            Some(vec![0xb1]),
            Some(60),
        );

        // BaseTest implements MidIfaceA, MidIfaceB (also checks superclass->interface traversal).
        let mut base = ClassBuilder::new("fx/BaseContractTest");
        base.access_flags(ACC_PUBLIC | ACC_ABSTRACT);
        base.add_interface("fx/MidIfaceA");
        base.add_interface("fx/MidIfaceB");

        // ConcreteTest extends BaseContractTest: overrides paramTest(int) with @ParameterizedTest at line 75
        // and defines non-test overload paramTest()V (different descriptor, must not override (I)V).
        let mut concrete = ClassBuilder::new("fx/ConcreteContractTest");
        concrete.super_class(Some("fx/BaseContractTest"));
        add_method_with_line(
            &mut concrete,
            ACC_PUBLIC,
            "paramTest",
            "(I)V",
            Some("Lorg/junit/jupiter/params/ParameterizedTest;"),
            Some(vec![0xb1]),
            Some(75),
        );
        add_method_with_line(
            &mut concrete,
            ACC_PUBLIC,
            "paramTest",
            "()V",
            None,
            Some(vec![0xb1]),
            Some(80),
        );
        add_method_with_line(
            &mut concrete,
            ACC_PUBLIC,
            "abstractNotDefault",
            "()V",
            None,
            Some(vec![0xb1]),
            Some(85),
        );

        let mut idx = ClassIndex::default();
        idx.insert_bytes("", grand.build());
        idx.insert_bytes("", mid_a.build());
        idx.insert_bytes("", mid_b.build());
        idx.insert_bytes("", base.build());
        idx.insert_bytes("", concrete.build());

        let table = ClassFactsTable::build(&idx);
        let names: BTreeSet<String> = idx.class_names().cloned().collect();
        let classes = enumerate_test_classes(&table, &names, "m");
        assert_eq!(classes.len(), 1);
        let c = &classes[0];
        assert_eq!(c.class_name, "fx.ConcreteContractTest");
        assert_eq!(c.framework, "junit5");
        assert_eq!(
            c.test_methods,
            vec!["factoryTest", "paramTest", "repeatedTest", "templateTest"]
        );
        assert_eq!(c.method_lines.get("paramTest"), Some(&75));
        assert_eq!(c.method_lines.get("templateTest"), Some(&35));
        assert_eq!(c.method_lines.get("repeatedTest"), Some(&40));
        assert_eq!(c.method_lines.get("factoryTest"), Some(&50));
        assert!(
            c.profile.risk.timers_clocks >= 1,
            "inherited interface default test risk must be profiled: {:?}",
            c.profile.risk
        );
    }

    #[test]
    fn j_stat_10_resolves_inherited_static_fields_to_declaring_class_with_descriptor() {
        // Base declares `static int state`, `static final int CONST`, and `static int overloaded`.
        let mut base = ClassBuilder::new("fx/BaseState");
        base.add_field(ACC_PUBLIC | ACC_STATIC, "state", "I");
        base.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "CONST", "I");
        base.add_field(ACC_PUBLIC | ACC_STATIC, "overloaded", "I");

        // Sub extends Base: does NOT redeclare `state` or `CONST`, but declares `static String overloaded`.
        let mut sub = ClassBuilder::new("fx/SubState");
        sub.super_class(Some("fx/BaseState"));
        sub.add_field(ACC_PUBLIC | ACC_STATIC, "overloaded", "Ljava/lang/String;");

        // WriterTest writes SubState.state = 1 (resolved via SubState in CP).
        let mut writer = ClassBuilder::new("fx/SubWriterTest");
        let w_state = writer.add_fieldref("fx/SubState", "state", "I");
        let w_code = vec![0x04, 0xb3, (w_state >> 8) as u8, w_state as u8, 0xb1]; // iconst_1; putstatic; return
        add_annotated_test_method(
            &mut writer,
            "mutatesViaSub",
            "Lorg/junit/jupiter/api/Test;",
            w_code,
        );

        // ReaderTest reads BaseState.state (and BaseState.overloaded:I via SubState).
        let mut reader = ClassBuilder::new("fx/BaseReaderTest");
        let r_state = reader.add_fieldref("fx/BaseState", "state", "I");
        let r_over_i = reader.add_fieldref("fx/SubState", "overloaded", "I");
        let r_over_s = reader.add_fieldref("fx/SubState", "overloaded", "Ljava/lang/String;");
        let mut r_code = Vec::new();
        r_code.extend_from_slice(&op_u16(0xb2, r_state));
        r_code.push(0x57); // pop
        r_code.extend_from_slice(&op_u16(0xb2, r_over_i));
        r_code.push(0x57); // pop
        r_code.extend_from_slice(&op_u16(0xb2, r_over_s));
        r_code.push(0x57); // pop
        r_code.push(0xb1); // return
        add_annotated_test_method(
            &mut reader,
            "readsViaBase",
            "Lorg/junit/jupiter/api/Test;",
            r_code,
        );

        // ConstReaderTest reads SubState.CONST (inherited static final int -> must NOT count as mutable read).
        let mut const_reader = ClassBuilder::new("fx/SubConstReaderTest");
        let c_const = const_reader.add_fieldref("fx/SubState", "CONST", "I");
        let mut c_code = Vec::new();
        c_code.extend_from_slice(&op_u16(0xb2, c_const));
        c_code.push(0x57);
        c_code.push(0xb1);
        add_annotated_test_method(
            &mut const_reader,
            "readsConstViaSub",
            "Lorg/junit/jupiter/api/Test;",
            c_code,
        );

        let mut idx = ClassIndex::default();
        idx.insert_bytes("", base.build());
        idx.insert_bytes("", sub.build());
        idx.insert_bytes("", writer.build());
        idx.insert_bytes("", reader.build());
        idx.insert_bytes("", const_reader.build());

        let table = ClassFactsTable::build(&idx);
        let names: BTreeSet<String> = idx.class_names().cloned().collect();
        let classes = enumerate_test_classes(&table, &names, "m");
        let by_name: BTreeMap<&str, &TestClassInfo> =
            classes.iter().map(|c| (c.class_name.as_str(), c)).collect();

        let w = by_name["fx.SubWriterTest"];
        let r = by_name["fx.BaseReaderTest"];
        let cr = by_name["fx.SubConstReaderTest"];

        assert_eq!(
            w.profile.static_written_keys,
            BTreeSet::from(["fx.BaseState.state".to_string()])
        );
        assert!(r.profile.static_read_keys.contains("fx.BaseState.state"));
        assert!(r
            .profile
            .static_read_keys
            .contains("fx.BaseState.overloaded"));
        assert!(r.profile.static_read_keys.contains("fx.SubState.overloaded"));
        assert_eq!(cr.profile.risk.static_reads, 0);
        assert!(cr.profile.static_read_keys.is_empty());

        let prune = prune_pure_tests(&[w.profile.clone(), r.profile.clone(), cr.profile.clone()]);
        assert_eq!(
            prune.pruned_pure_tests,
            vec!["fx.SubConstReaderTest".to_string()]
        );
        assert!(
            prune
                .retained_for_order_pollution
                .contains(&"fx.BaseReaderTest".to_string()),
            "victim reading BaseState.state must not be pruned when writer mutates SubState.state: {:?}",
            prune
        );
        assert!(prune.pollution_edges.iter().any(|e| {
            e.writer_test == "fx.SubWriterTest"
                && e.reader_test == "fx.BaseReaderTest"
                && e.resource_key == "fx.BaseState.state"
        }));
    }

    #[test]
    fn k_stat_10_tracks_static_array_writes_and_marks_uncertain_array_mutations_unknown() {
        fn add_helper_method(
            b: &mut ClassBuilder,
            access: u16,
            name: &str,
            desc: &str,
            code: Vec<u8>,
        ) {
            b.add_method_full(
                access,
                name,
                desc,
                6,
                4,
                Some(code),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            );
        }

        // State holds static arrays (1D, 2D, static final) and an opaque getter.
        let mut state_cls = ClassBuilder::new("fx/ArrState");
        state_cls.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "VALUES", "[I");
        state_cls.add_field(ACC_PUBLIC | ACC_STATIC, "matrix", "[[I");
        add_helper_method(
            &mut state_cls,
            ACC_PUBLIC | ACC_STATIC,
            "getExternal",
            "()[I",
            vec![0x01, 0xb0], // aconst_null; areturn
        );
        // <clinit> writing VALUES[0] = 7 must NOT count as a test mutation.
        let f_cl_vals = state_cls.add_fieldref("fx/ArrState", "VALUES", "[I");
        let mut clinit_code = vec![0x05, 0xbc, 10]; // iconst_2; newarray int
        clinit_code.push(0x59); // dup
        clinit_code.extend_from_slice(&op_u16(0xb3, f_cl_vals)); // putstatic VALUES
        clinit_code.extend_from_slice(&[0x03, 0x10, 7, 0x4f, 0xb1]); // iconst_0; bipush 7; iastore; return
        add_helper_method(&mut state_cls, ACC_STATIC, "<clinit>", "()V", clinit_code);

        // 1. Direct static array mutation: ArrState.VALUES[0] = 1;
        let mut direct_writer = ClassBuilder::new("fx/ArrDirectWriterTest");
        let f_dw = direct_writer.add_fieldref("fx/ArrState", "VALUES", "[I");
        let mut dw_code = Vec::new();
        dw_code.extend_from_slice(&op_u16(0xb2, f_dw)); // getstatic VALUES
        dw_code.extend_from_slice(&[0x03, 0x04, 0x4f, 0xb1]); // iconst_0; iconst_1; iastore; return
        add_annotated_test_method(
            &mut direct_writer,
            "mutatesDirect",
            "Lorg/junit/jupiter/api/Test;",
            dw_code,
        );

        // 2. Local variable alias + ternary/branch index + 2D matrix:
        //    int[] a = ArrState.VALUES; a[1] = 2; ArrState.matrix[0][0] = 3;
        let mut alias_writer = ClassBuilder::new("fx/ArrAliasWriterTest");
        let f_aw_vals = alias_writer.add_fieldref("fx/ArrState", "VALUES", "[I");
        let f_aw_mat = alias_writer.add_fieldref("fx/ArrState", "matrix", "[[I");
        let mut aw_code = Vec::new();
        aw_code.extend_from_slice(&op_u16(0xb2, f_aw_vals));
        aw_code.extend_from_slice(&[0x4c, 0x2b, 0x04, 0x05, 0x4f]); // astore_1; aload_1; iconst_1; iconst_2; iastore
        aw_code.extend_from_slice(&op_u16(0xb2, f_aw_mat));
        aw_code.extend_from_slice(&[0x03, 0x32, 0x03, 0x06, 0x4f, 0xb1]); // iconst_0; aaload; iconst_0; iconst_3; iastore; return
        add_annotated_test_method(
            &mut alias_writer,
            "mutatesAliasAndMatrix",
            "Lorg/junit/jupiter/api/Test;",
            aw_code,
        );

        // 3. Reader test reading ArrState.VALUES[0] (must NOT be pruned because DirectWriter mutates VALUES).
        let mut arr_reader = ClassBuilder::new("fx/ArrReaderTest");
        let f_ar = arr_reader.add_fieldref("fx/ArrState", "VALUES", "[I");
        let mut ar_code = Vec::new();
        ar_code.extend_from_slice(&op_u16(0xb2, f_ar));
        ar_code.extend_from_slice(&[0x03, 0x2e, 0x57, 0xb1]); // iconst_0; iaload; pop; return
        add_annotated_test_method(
            &mut arr_reader,
            "readsArray",
            "Lorg/junit/jupiter/api/Test;",
            ar_code,
        );

        // 4. Uncertain array mutation via method parameter / getter return:
        //    ArrState.getExternal()[0] = 1; -> risk_unknown = true -> never pruned!
        let mut uncertain_test = ClassBuilder::new("fx/ArrUncertainMutationTest");
        let m_ext = uncertain_test.add_methodref("fx/ArrState", "getExternal", "()[I");
        let mut u_code = Vec::new();
        u_code.extend_from_slice(&op_u16(0xb8, m_ext));
        u_code.extend_from_slice(&[0x03, 0x04, 0x4f, 0xb1]); // iconst_0; iconst_1; iastore; return
        add_annotated_test_method(
            &mut uncertain_test,
            "mutatesUncertain",
            "Lorg/junit/jupiter/api/Test;",
            u_code,
        );

        // 5. Pure local array creation + store + varargs String[] AASTORE:
        //    int[] local = new int[2]; local[0] = 1; String[] strs = new String[1]; strs[0] = "ok";
        //    Must stay pure and BE pruned!
        let mut local_pure = ClassBuilder::new("fx/ArrLocalPureTest");
        let c_str = local_pure.add_class("java/lang/String");
        let l_ok = local_pure.add_string("ok");
        let mut lp_code = Vec::new();
        lp_code.extend_from_slice(&[0x05, 0xbc, 10, 0x4c, 0x2b, 0x03, 0x04, 0x4f]); // int[2] -> local[0]=1
        lp_code.push(0x04); // iconst_1
        lp_code.extend_from_slice(&op_u16(0xbd, c_str)); // anewarray String
        lp_code.extend_from_slice(&[0x59, 0x03, 0x12, l_ok as u8, 0x53, 0x57, 0xb1]); // dup; iconst_0; ldc "ok"; aastore; pop; return
        add_annotated_test_method(
            &mut local_pure,
            "pureLocalArrays",
            "Lorg/junit/jupiter/api/Test;",
            lp_code,
        );

        let mut idx = ClassIndex::default();
        idx.insert_bytes("", state_cls.build());
        idx.insert_bytes("", direct_writer.build());
        idx.insert_bytes("", alias_writer.build());
        idx.insert_bytes("", arr_reader.build());
        idx.insert_bytes("", uncertain_test.build());
        idx.insert_bytes("", local_pure.build());

        let table = ClassFactsTable::build(&idx);
        let names: BTreeSet<String> = idx.class_names().cloned().collect();
        let classes = enumerate_test_classes(&table, &names, "m");
        let by_name: BTreeMap<&str, &TestClassInfo> =
            classes.iter().map(|c| (c.class_name.as_str(), c)).collect();

        let dw = by_name["fx.ArrDirectWriterTest"];
        assert!(!dw.risk_unknown);
        assert!(dw.profile.risk.static_writes >= 1, "{:?}", dw.profile.risk);
        assert!(dw.profile.static_written_keys.contains("fx.ArrState.VALUES"));

        let aw = by_name["fx.ArrAliasWriterTest"];
        assert!(!aw.risk_unknown);
        assert!(aw.profile.risk.static_writes >= 2, "{:?}", aw.profile.risk);
        assert!(aw.profile.static_written_keys.contains("fx.ArrState.VALUES"));
        assert!(aw.profile.static_written_keys.contains("fx.ArrState.matrix"));

        let um = by_name["fx.ArrUncertainMutationTest"];
        assert!(um.risk_unknown);
        assert!(um.profile.risk_unknown);

        let lp = by_name["fx.ArrLocalPureTest"];
        assert!(!lp.risk_unknown);
        assert_eq!(lp.profile.risk.static_writes, 0);
        assert!(lp.profile.static_written_keys.is_empty());

        let profiles: Vec<TestRiskProfile> = classes.iter().map(|c| c.profile.clone()).collect();
        let prune = prune_pure_tests(&profiles);
        assert_eq!(
            prune.pruned_pure_tests,
            vec!["fx.ArrLocalPureTest".to_string()],
            "only pure local-array test should be pruned; got {prune:?}"
        );
        assert!(prune
            .retained_for_order_pollution
            .contains(&"fx.ArrDirectWriterTest".to_string()));
        assert!(prune
            .retained_for_order_pollution
            .contains(&"fx.ArrReaderTest".to_string()));
        assert!(prune.pollution_edges.iter().any(|e| {
            e.writer_test == "fx.ArrDirectWriterTest"
                && e.reader_test == "fx.ArrReaderTest"
                && e.resource_key == "fx.ArrState.VALUES"
        }));
    }

    #[test]
    fn l_stat_07_collection_mutations_track_receiver_origin_via_stack_not_lookback() {
        let mut holder = ClassBuilder::new("fx/CollHolder");
        holder.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "DEST", "Ljava/util/List;");
        holder.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "SOURCE", "Ljava/util/List;");
        holder.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "MAP_DEST", "Ljava/util/Map;");

        // 1. DEST.addAll(SOURCE) -> MUST attribute write ONLY to DEST, never SOURCE!
        let mut dest_add_all = ClassBuilder::new("fx/CollDestAddAllTest");
        let f_dest = dest_add_all.add_fieldref("fx/CollHolder", "DEST", "Ljava/util/List;");
        let f_src = dest_add_all.add_fieldref("fx/CollHolder", "SOURCE", "Ljava/util/List;");
        let m_add_all = dest_add_all.add_interface_methodref(
            "java/util/List",
            "addAll",
            "(Ljava/util/Collection;)Z",
        );
        let mut code1 = Vec::new();
        code1.extend_from_slice(&op_u16(0xb2, f_dest)); // getstatic DEST
        code1.extend_from_slice(&op_u16(0xb2, f_src)); // getstatic SOURCE
        code1.extend_from_slice(&op_u16(0xb9, m_add_all)); // invokeinterface addAll(Collection)Z
        code1.push(1);
        code1.push(0);
        code1.push(0x57); // pop
        code1.push(0xb1); // return
        add_annotated_test_method(
            &mut dest_add_all,
            "destAddAllSource",
            "Lorg/junit/jupiter/api/Test;",
            code1,
        );

        // 2. local.addAll(SOURCE) where `local = new ArrayList()` -> MUST NOT mark SOURCE as written!
        let mut local_add_all = ClassBuilder::new("fx/CollLocalAddAllTest");
        let c_al = local_add_all.add_class("java/util/ArrayList");
        let m_al_init = local_add_all.add_methodref("java/util/ArrayList", "<init>", "()V");
        let f_lsrc = local_add_all.add_fieldref("fx/CollHolder", "SOURCE", "Ljava/util/List;");
        let m_ladd_all = local_add_all.add_interface_methodref(
            "java/util/List",
            "addAll",
            "(Ljava/util/Collection;)Z",
        );
        let mut code2 = Vec::new();
        code2.extend_from_slice(&op_u16(0xbb, c_al)); // new ArrayList
        code2.push(0x59); // dup
        code2.extend_from_slice(&op_u16(0xb7, m_al_init)); // invokespecial <init>()V
        code2.push(0x4c); // astore_1
        code2.push(0x2b); // aload_1
        code2.extend_from_slice(&op_u16(0xb2, f_lsrc)); // getstatic SOURCE
        code2.extend_from_slice(&op_u16(0xb9, m_ladd_all)); // invokeinterface addAll(Collection)Z
        code2.push(1);
        code2.push(0);
        code2.push(0x57); // pop
        code2.push(0xb1); // return
        add_annotated_test_method(
            &mut local_add_all,
            "localAddAllSource",
            "Lorg/junit/jupiter/api/Test;",
            code2,
        );

        // 3. Alias stored in local across >8 instructions + Map.put(long, SOURCE) with 2-slot arg:
        //    List alias = DEST; (10 nops); alias.add("x"); MAP_DEST.put(0L, SOURCE);
        let mut long_and_alias = ClassBuilder::new("fx/CollAliasAndMapTest");
        let f_adest = long_and_alias.add_fieldref("fx/CollHolder", "DEST", "Ljava/util/List;");
        let f_amap = long_and_alias.add_fieldref("fx/CollHolder", "MAP_DEST", "Ljava/util/Map;");
        let f_asrc = long_and_alias.add_fieldref("fx/CollHolder", "SOURCE", "Ljava/util/List;");
        let c_x = long_and_alias.add_string("x");
        let m_add = long_and_alias.add_interface_methodref(
            "java/util/List",
            "add",
            "(Ljava/lang/Object;)Z",
        );
        let m_put = long_and_alias.add_interface_methodref(
            "java/util/Map",
            "put",
            "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
        );
        let m_long_val = long_and_alias.add_methodref("java/lang/Long", "valueOf", "(J)Ljava/lang/Long;");
        let mut code3 = Vec::new();
        code3.extend_from_slice(&op_u16(0xb2, f_adest)); // getstatic DEST
        code3.push(0x4c); // astore_1
        for _ in 0..10 {
            code3.push(0x00); // >8 instructions gap between getstatic and add
        }
        code3.push(0x2b); // aload_1
        code3.push(0x12); // ldc "x"
        code3.push(c_x as u8);
        code3.extend_from_slice(&op_u16(0xb9, m_add));
        code3.push(2);
        code3.push(0);
        code3.push(0x57); // pop
        code3.extend_from_slice(&op_u16(0xb2, f_amap)); // getstatic MAP_DEST
        code3.push(0x09); // lconst_0 (cat2!)
        code3.extend_from_slice(&op_u16(0xb8, m_long_val)); // Long.valueOf(J) -> pops cat2, pushes ref
        code3.extend_from_slice(&op_u16(0xb2, f_asrc)); // getstatic SOURCE
        code3.extend_from_slice(&op_u16(0xb9, m_put)); // put(k, v)
        code3.push(3);
        code3.push(0);
        code3.push(0x57); // pop
        code3.push(0xb1);
        add_annotated_test_method(
            &mut long_and_alias,
            "aliasAndMapPut",
            "Lorg/junit/jupiter/api/Test;",
            code3,
        );

        let mut idx = ClassIndex::default();
        idx.insert_bytes("", holder.build());
        idx.insert_bytes("", dest_add_all.build());
        idx.insert_bytes("", local_add_all.build());
        idx.insert_bytes("", long_and_alias.build());

        let table = ClassFactsTable::build(&idx);
        let names: BTreeSet<String> = idx.class_names().cloned().collect();
        let classes = enumerate_test_classes(&table, &names, "m");
        let by_name: BTreeMap<&str, &TestClassInfo> =
            classes.iter().map(|c| (c.class_name.as_str(), c)).collect();

        let t1 = by_name["fx.CollDestAddAllTest"];
        assert!(
            t1.profile.static_written_keys.contains("fx.CollHolder.DEST"),
            "DEST.addAll(SOURCE) must mark DEST as written: {:?}",
            t1.profile.static_written_keys
        );
        assert!(
            !t1.profile.static_written_keys.contains("fx.CollHolder.SOURCE"),
            "DEST.addAll(SOURCE) must NOT attribute write to argument SOURCE: {:?}",
            t1.profile.static_written_keys
        );
        assert!(t1.profile.static_read_keys.contains("fx.CollHolder.SOURCE"));

        let t2 = by_name["fx.CollLocalAddAllTest"];
        assert!(
            !t2.profile.static_written_keys.contains("fx.CollHolder.SOURCE"),
            "local.addAll(SOURCE) must NOT mark SOURCE as written: {:?}",
            t2.profile.static_written_keys
        );
        assert_eq!(t2.profile.risk.static_writes, 0);
        assert!(!t2.risk_unknown);

        let t3 = by_name["fx.CollAliasAndMapTest"];
        assert!(t3.profile.static_written_keys.contains("fx.CollHolder.DEST"));
        assert!(t3.profile.static_written_keys.contains("fx.CollHolder.MAP_DEST"));
        assert!(!t3.profile.static_written_keys.contains("fx.CollHolder.SOURCE"));
    }

    #[test]
    fn m_stat_06_resolve_static_field_uses_jvms_5432_dfs() {
        // I1Parent declares mutable `static int X`; I1 extends I1Parent.
        let mut i1p = ClassBuilder::new("fx/DfsI1Parent");
        i1p.access_flags(ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT);
        i1p.add_field(ACC_PUBLIC | ACC_STATIC, "X", "I");

        let mut i1 = ClassBuilder::new("fx/DfsI1");
        i1.access_flags(ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT);
        i1.add_interface("fx/DfsI1Parent");

        // I2 declares `static final int X` (must lose to DFS I1Parent!).
        let mut i2 = ClassBuilder::new("fx/DfsI2");
        i2.access_flags(ACC_PUBLIC | ACC_INTERFACE | ACC_ABSTRACT);
        i2.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "X", "I");

        // Base declares `static final int X` (must lose to interfaces!).
        let mut base = ClassBuilder::new("fx/DfsBase");
        base.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "X", "I");

        let mut sub = ClassBuilder::new("fx/DfsSub");
        sub.super_class(Some("fx/DfsBase"));
        sub.add_interface("fx/DfsI1");
        sub.add_interface("fx/DfsI2");

        let mut writer = ClassBuilder::new("fx/DfsWriterTest");
        let f_w = writer.add_fieldref("fx/DfsSub", "X", "I");
        let mut w_code = vec![0x04]; // iconst_1
        w_code.extend_from_slice(&op_u16(0xb3, f_w)); // putstatic DfsSub.X
        w_code.push(0xb1);
        add_annotated_test_method(
            &mut writer,
            "writesViaSub",
            "Lorg/junit/jupiter/api/Test;",
            w_code,
        );

        let mut reader = ClassBuilder::new("fx/DfsReaderTest");
        let f_r = reader.add_fieldref("fx/DfsI1Parent", "X", "I");
        let mut r_code = Vec::new();
        r_code.extend_from_slice(&op_u16(0xb2, f_r));
        r_code.push(0x57);
        r_code.push(0xb1);
        add_annotated_test_method(
            &mut reader,
            "readsFromI1Parent",
            "Lorg/junit/jupiter/api/Test;",
            r_code,
        );

        let mut idx = ClassIndex::default();
        idx.insert_bytes("", i1p.build());
        idx.insert_bytes("", i1.build());
        idx.insert_bytes("", i2.build());
        idx.insert_bytes("", base.build());
        idx.insert_bytes("", sub.build());
        idx.insert_bytes("", writer.build());
        idx.insert_bytes("", reader.build());

        let table = ClassFactsTable::build(&idx);
        let names: BTreeSet<String> = idx.class_names().cloned().collect();
        let classes = enumerate_test_classes(&table, &names, "m");
        let by_name: BTreeMap<&str, &TestClassInfo> =
            classes.iter().map(|c| (c.class_name.as_str(), c)).collect();

        let w = by_name["fx.DfsWriterTest"];
        let r = by_name["fx.DfsReaderTest"];
        assert_eq!(
            w.profile.static_written_keys,
            BTreeSet::from(["fx.DfsI1Parent.X".to_string()]),
            "JVMS §5.4.3.2 recursive DFS must resolve Sub.X to I1Parent.X: {:?}",
            w.profile.static_written_keys
        );
        assert_eq!(
            r.profile.static_read_keys,
            BTreeSet::from(["fx.DfsI1Parent.X".to_string()])
        );
        let prune = prune_pure_tests(&[w.profile.clone(), r.profile.clone()]);
        assert!(prune.pruned_pure_tests.is_empty());
        assert!(prune.pollution_edges.iter().any(|e| {
            e.writer_test == "fx.DfsWriterTest"
                && e.reader_test == "fx.DfsReaderTest"
                && e.resource_key == "fx.DfsI1Parent.X"
        }));
    }

    #[test]
    fn m_stat_07_collections_algorithms_list_sort_and_deque_mutators() {
        let mut holder = ClassBuilder::new("fx/M7Holder");
        holder.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "L_SORT", "Ljava/util/List;");
        holder.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "L_REV", "Ljava/util/List;");
        holder.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "L_DEST", "Ljava/util/List;");
        holder.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "L_SRC", "Ljava/util/List;");
        holder.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "L_LISTSORT", "Ljava/util/List;");
        holder.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "DQ1", "Ljava/util/Deque;");
        holder.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "DQ2", "Ljava/util/Deque;");
        holder.add_field(
            ACC_PUBLIC | ACC_STATIC | ACC_FINAL,
            "BQ",
            "Ljava/util/concurrent/BlockingQueue;",
        );

        // 1. Collections static algorithms: sort, reverse, swap, shuffle, rotate, fill, copy(L_DEST, L_SRC)
        let mut t_colls = ClassBuilder::new("fx/M7CollectionsTest");
        let f_lsort = t_colls.add_fieldref("fx/M7Holder", "L_SORT", "Ljava/util/List;");
        let f_lrev = t_colls.add_fieldref("fx/M7Holder", "L_REV", "Ljava/util/List;");
        let f_ldest = t_colls.add_fieldref("fx/M7Holder", "L_DEST", "Ljava/util/List;");
        let f_lsrc = t_colls.add_fieldref("fx/M7Holder", "L_SRC", "Ljava/util/List;");
        let m_csort =
            t_colls.add_methodref("java/util/Collections", "sort", "(Ljava/util/List;)V");
        let m_crev =
            t_colls.add_methodref("java/util/Collections", "reverse", "(Ljava/util/List;)V");
        let m_cswap =
            t_colls.add_methodref("java/util/Collections", "swap", "(Ljava/util/List;II)V");
        let m_cshuf =
            t_colls.add_methodref("java/util/Collections", "shuffle", "(Ljava/util/List;)V");
        let m_crot =
            t_colls.add_methodref("java/util/Collections", "rotate", "(Ljava/util/List;I)V");
        let m_cfill = t_colls.add_methodref(
            "java/util/Collections",
            "fill",
            "(Ljava/util/List;Ljava/lang/Object;)V",
        );
        let m_ccopy = t_colls.add_methodref(
            "java/util/Collections",
            "copy",
            "(Ljava/util/List;Ljava/util/List;)V",
        );
        let mut c1 = Vec::new();
        c1.extend_from_slice(&op_u16(0xb2, f_lsort));
        c1.extend_from_slice(&op_u16(0xb8, m_csort));
        c1.extend_from_slice(&op_u16(0xb2, f_lrev));
        c1.extend_from_slice(&op_u16(0xb8, m_crev));
        c1.extend_from_slice(&op_u16(0xb2, f_lrev));
        c1.extend_from_slice(&[0x03, 0x04]); // iconst_0; iconst_1
        c1.extend_from_slice(&op_u16(0xb8, m_cswap));
        c1.extend_from_slice(&op_u16(0xb2, f_lrev));
        c1.extend_from_slice(&op_u16(0xb8, m_cshuf));
        c1.extend_from_slice(&op_u16(0xb2, f_lrev));
        c1.push(0x04); // iconst_1
        c1.extend_from_slice(&op_u16(0xb8, m_crot));
        c1.extend_from_slice(&op_u16(0xb2, f_lrev));
        c1.push(0x01); // aconst_null
        c1.extend_from_slice(&op_u16(0xb8, m_cfill));
        c1.extend_from_slice(&op_u16(0xb2, f_ldest));
        c1.extend_from_slice(&op_u16(0xb2, f_lsrc));
        c1.extend_from_slice(&op_u16(0xb8, m_ccopy));
        c1.push(0xb1);
        add_annotated_test_method(
            &mut t_colls,
            "mutatesCollectionsAlgos",
            "Lorg/junit/jupiter/api/Test;",
            c1,
        );

        // 2. List.sort, Deque methods (removeFirst/removeLast/pollFirst/pollLast/offerFirst/offerLast),
        //    and BlockingQueue.drainTo(L_DEST).
        let mut t_inst = ClassBuilder::new("fx/M7InstanceMutatorsTest");
        let f_il = t_inst.add_fieldref("fx/M7Holder", "L_LISTSORT", "Ljava/util/List;");
        let f_dq1 = t_inst.add_fieldref("fx/M7Holder", "DQ1", "Ljava/util/Deque;");
        let f_dq2 = t_inst.add_fieldref("fx/M7Holder", "DQ2", "Ljava/util/Deque;");
        let f_bq = t_inst.add_fieldref(
            "fx/M7Holder",
            "BQ",
            "Ljava/util/concurrent/BlockingQueue;",
        );
        let f_idest = t_inst.add_fieldref("fx/M7Holder", "L_DEST", "Ljava/util/List;");
        let m_lsort =
            t_inst.add_interface_methodref("java/util/List", "sort", "(Ljava/util/Comparator;)V");
        let m_rm_first =
            t_inst.add_interface_methodref("java/util/Deque", "removeFirst", "()Ljava/lang/Object;");
        let m_poll_last =
            t_inst.add_interface_methodref("java/util/Deque", "pollLast", "()Ljava/lang/Object;");
        let m_off_first = t_inst.add_interface_methodref(
            "java/util/Deque",
            "offerFirst",
            "(Ljava/lang/Object;)Z",
        );
        let m_drain = t_inst.add_interface_methodref(
            "java/util/concurrent/BlockingQueue",
            "drainTo",
            "(Ljava/util/Collection;)I",
        );
        let mut c2 = Vec::new();
        c2.extend_from_slice(&op_u16(0xb2, f_il));
        c2.push(0x01); // aconst_null
        c2.extend_from_slice(&op_u16(0xb9, m_lsort));
        c2.extend_from_slice(&[2, 0]);
        c2.extend_from_slice(&op_u16(0xb2, f_dq1));
        c2.extend_from_slice(&op_u16(0xb9, m_rm_first));
        c2.extend_from_slice(&[1, 0, 0x57]); // pop
        c2.extend_from_slice(&op_u16(0xb2, f_dq1));
        c2.extend_from_slice(&op_u16(0xb9, m_poll_last));
        c2.extend_from_slice(&[1, 0, 0x57]);
        c2.extend_from_slice(&op_u16(0xb2, f_dq2));
        c2.push(0x01);
        c2.extend_from_slice(&op_u16(0xb9, m_off_first));
        c2.extend_from_slice(&[2, 0, 0x57]);
        c2.extend_from_slice(&op_u16(0xb2, f_bq));
        c2.extend_from_slice(&op_u16(0xb2, f_idest));
        c2.extend_from_slice(&op_u16(0xb9, m_drain));
        c2.extend_from_slice(&[2, 0, 0x57, 0xb1]);
        add_annotated_test_method(
            &mut t_inst,
            "mutatesListAndDequeAndDrain",
            "Lorg/junit/jupiter/api/Test;",
            c2,
        );

        let mut idx = ClassIndex::default();
        idx.insert_bytes("", holder.build());
        idx.insert_bytes("", t_colls.build());
        idx.insert_bytes("", t_inst.build());

        let table = ClassFactsTable::build(&idx);
        let names: BTreeSet<String> = idx.class_names().cloned().collect();
        let classes = enumerate_test_classes(&table, &names, "m");
        let by_name: BTreeMap<&str, &TestClassInfo> =
            classes.iter().map(|c| (c.class_name.as_str(), c)).collect();

        let tc = by_name["fx.M7CollectionsTest"];
        for k in [
            "fx.M7Holder.L_SORT",
            "fx.M7Holder.L_REV",
            "fx.M7Holder.L_DEST",
        ] {
            assert!(
                tc.profile.static_written_keys.contains(k),
                "Collections.* mutator must record write to {k}: {:?}",
                tc.profile.static_written_keys
            );
        }
        assert!(
            !tc.profile.static_written_keys.contains("fx.M7Holder.L_SRC"),
            "Collections.copy(dest, src) must NOT mark src as written: {:?}",
            tc.profile.static_written_keys
        );
        assert!(tc.profile.static_read_keys.contains("fx.M7Holder.L_SRC"));

        let ti = by_name["fx.M7InstanceMutatorsTest"];
        for k in [
            "fx.M7Holder.L_LISTSORT",
            "fx.M7Holder.DQ1",
            "fx.M7Holder.DQ2",
            "fx.M7Holder.BQ",
            "fx.M7Holder.L_DEST",
        ] {
            assert!(
                ti.profile.static_written_keys.contains(k),
                "instance/drainTo mutator must record write to {k}: {:?}",
                ti.profile.static_written_keys
            );
        }

        let prune = prune_pure_tests(&[tc.profile.clone(), ti.profile.clone()]);
        assert!(prune.pruned_pure_tests.is_empty());
    }

    #[test]
    fn m_stat_08_java_time_clock_and_instant_source_increment_timers_clocks() {
        let mut b_clock = ClassBuilder::new("fx/ClockRiskTest");
        let m_sys_utc = b_clock.add_methodref("java/time/Clock", "systemUTC", "()Ljava/time/Clock;");
        let m_sys_def = b_clock.add_methodref(
            "java/time/Clock",
            "systemDefaultZone",
            "()Ljava/time/Clock;",
        );
        let m_millis = b_clock.add_methodref("java/time/Clock", "millis", "()J");
        let m_instant =
            b_clock.add_methodref("java/time/Clock", "instant", "()Ljava/time/Instant;");
        let mut c1 = Vec::new();
        c1.extend_from_slice(&op_u16(0xb8, m_sys_utc));
        c1.extend_from_slice(&op_u16(0xb6, m_millis));
        c1.push(0x58); // pop2
        c1.extend_from_slice(&op_u16(0xb8, m_sys_def));
        c1.extend_from_slice(&op_u16(0xb6, m_instant));
        c1.push(0x57); // pop
        c1.push(0xb1);
        add_annotated_test_method(&mut b_clock, "usesClock", "Lorg/junit/jupiter/api/Test;", c1);

        let mut b_src = ClassBuilder::new("fx/InstantSourceRiskTest");
        let m_is_sys = b_src.add_methodref(
            "java/time/InstantSource",
            "system",
            "()Ljava/time/InstantSource;",
        );
        let m_is_inst = b_src.add_interface_methodref(
            "java/time/InstantSource",
            "instant",
            "()Ljava/time/Instant;",
        );
        let m_is_ms =
            b_src.add_interface_methodref("java/time/InstantSource", "millis", "()J");
        let mut c2 = Vec::new();
        c2.extend_from_slice(&op_u16(0xb8, m_is_sys));
        c2.push(0x59); // dup
        c2.extend_from_slice(&op_u16(0xb9, m_is_inst));
        c2.extend_from_slice(&[1, 0, 0x57]); // pop
        c2.extend_from_slice(&op_u16(0xb9, m_is_ms));
        c2.extend_from_slice(&[1, 0, 0x58, 0xb1]); // pop2; return
        add_annotated_test_method(
            &mut b_src,
            "usesInstantSource",
            "Lorg/junit/jupiter/api/Test;",
            c2,
        );

        let mut idx = ClassIndex::default();
        idx.insert_bytes("", b_clock.build());
        idx.insert_bytes("", b_src.build());

        let table = ClassFactsTable::build(&idx);
        let names: BTreeSet<String> = idx.class_names().cloned().collect();
        let classes = enumerate_test_classes(&table, &names, "m");
        let by_name: BTreeMap<&str, &TestClassInfo> =
            classes.iter().map(|c| (c.class_name.as_str(), c)).collect();

        let tc = by_name["fx.ClockRiskTest"];
        let ts = by_name["fx.InstantSourceRiskTest"];
        assert!(
            tc.profile.risk.timers_clocks >= 4,
            "expected timers_clocks from Clock.*, got {:?}",
            tc.profile.risk
        );
        assert!(
            ts.profile.risk.timers_clocks >= 3,
            "expected timers_clocks from InstantSource.*, got {:?}",
            ts.profile.risk
        );
        let prune = prune_pure_tests(&[tc.profile.clone(), ts.profile.clone()]);
        assert!(
            prune.pruned_pure_tests.is_empty(),
            "Clock/InstantSource tests must not be pruned as pure: {:?}",
            prune
        );
    }

    #[test]
    fn t_stat_02_iterator_mutators_propagate_collection_provenance() {
        let mut holder = ClassBuilder::new("fx/T2State");
        holder.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "SHARED", "Ljava/util/List;");
        holder.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "DEQUE", "Ljava/util/Deque;");
        holder.add_field(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "MAP", "Ljava/util/Map;");
        holder.add_field(
            ACC_PUBLIC | ACC_STATIC | ACC_FINAL,
            "ITERABLE",
            "Ljava/lang/Iterable;",
        );

        // 1. State.SHARED.iterator().remove()
        let mut t_iter_rm = ClassBuilder::new("fx/T2IterRemoveTest");
        let f_shared = t_iter_rm.add_fieldref("fx/T2State", "SHARED", "Ljava/util/List;");
        let m_list_iter =
            t_iter_rm.add_interface_methodref("java/util/List", "iterator", "()Ljava/util/Iterator;");
        let m_iter_rm =
            t_iter_rm.add_interface_methodref("java/util/Iterator", "remove", "()V");
        let mut c1 = Vec::new();
        c1.extend_from_slice(&op_u16(0xb2, f_shared));
        c1.extend_from_slice(&op_u16(0xb9, m_list_iter));
        c1.extend_from_slice(&[1, 0]);
        c1.extend_from_slice(&op_u16(0xb9, m_iter_rm));
        c1.extend_from_slice(&[1, 0, 0xb1]);
        add_annotated_test_method(
            &mut t_iter_rm,
            "mutatesViaIteratorRemove",
            "Lorg/junit/jupiter/api/Test;",
            c1,
        );

        // 2. State.SHARED.listIterator(0).set("x") and State.SHARED.listIterator().add("y")
        let mut t_list_iter = ClassBuilder::new("fx/T2ListIterSetAddTest");
        let f_li_shared = t_list_iter.add_fieldref("fx/T2State", "SHARED", "Ljava/util/List;");
        let m_li0 = t_list_iter.add_interface_methodref(
            "java/util/List",
            "listIterator",
            "()Ljava/util/ListIterator;",
        );
        let m_li_idx = t_list_iter.add_interface_methodref(
            "java/util/List",
            "listIterator",
            "(I)Ljava/util/ListIterator;",
        );
        let m_li_set = t_list_iter.add_interface_methodref(
            "java/util/ListIterator",
            "set",
            "(Ljava/lang/Object;)V",
        );
        let m_li_add = t_list_iter.add_interface_methodref(
            "java/util/ListIterator",
            "add",
            "(Ljava/lang/Object;)V",
        );
        let s_x = t_list_iter.add_string("x");
        let mut c2 = Vec::new();
        c2.extend_from_slice(&op_u16(0xb2, f_li_shared));
        c2.push(0x03); // iconst_0
        c2.extend_from_slice(&op_u16(0xb9, m_li_idx));
        c2.extend_from_slice(&[2, 0]);
        c2.extend_from_slice(&[0x12, s_x as u8]);
        c2.extend_from_slice(&op_u16(0xb9, m_li_set));
        c2.extend_from_slice(&[2, 0]);
        c2.extend_from_slice(&op_u16(0xb2, f_li_shared));
        c2.extend_from_slice(&op_u16(0xb9, m_li0));
        c2.extend_from_slice(&[1, 0]);
        c2.extend_from_slice(&[0x12, s_x as u8]);
        c2.extend_from_slice(&op_u16(0xb9, m_li_add));
        c2.extend_from_slice(&[2, 0, 0xb1]);
        add_annotated_test_method(
            &mut t_list_iter,
            "mutatesViaListIteratorSetAndAdd",
            "Lorg/junit/jupiter/api/Test;",
            c2,
        );

        // 3. State.DEQUE.descendingIterator().remove(), State.MAP.keySet().iterator().remove(),
        //    and State.ITERABLE.iterator().remove()
        let mut t_chained = ClassBuilder::new("fx/T2DescAndChainedIterTest");
        let f_dq = t_chained.add_fieldref("fx/T2State", "DEQUE", "Ljava/util/Deque;");
        let f_map = t_chained.add_fieldref("fx/T2State", "MAP", "Ljava/util/Map;");
        let f_itbl = t_chained.add_fieldref("fx/T2State", "ITERABLE", "Ljava/lang/Iterable;");
        let m_desc_iter = t_chained.add_interface_methodref(
            "java/util/Deque",
            "descendingIterator",
            "()Ljava/util/Iterator;",
        );
        let m_key_set =
            t_chained.add_interface_methodref("java/util/Map", "keySet", "()Ljava/util/Set;");
        let m_set_iter =
            t_chained.add_interface_methodref("java/util/Set", "iterator", "()Ljava/util/Iterator;");
        let m_itbl_iter = t_chained.add_interface_methodref(
            "java/lang/Iterable",
            "iterator",
            "()Ljava/util/Iterator;",
        );
        let m_rm = t_chained.add_interface_methodref("java/util/Iterator", "remove", "()V");
        let mut c3 = Vec::new();
        c3.extend_from_slice(&op_u16(0xb2, f_dq));
        c3.extend_from_slice(&op_u16(0xb9, m_desc_iter));
        c3.extend_from_slice(&[1, 0]);
        c3.extend_from_slice(&op_u16(0xb9, m_rm));
        c3.extend_from_slice(&[1, 0]);
        c3.extend_from_slice(&op_u16(0xb2, f_map));
        c3.extend_from_slice(&op_u16(0xb9, m_key_set));
        c3.extend_from_slice(&[1, 0]);
        c3.extend_from_slice(&op_u16(0xb9, m_set_iter));
        c3.extend_from_slice(&[1, 0]);
        c3.extend_from_slice(&op_u16(0xb9, m_rm));
        c3.extend_from_slice(&[1, 0]);
        c3.extend_from_slice(&op_u16(0xb2, f_itbl));
        c3.extend_from_slice(&op_u16(0xb9, m_itbl_iter));
        c3.extend_from_slice(&[1, 0]);
        c3.extend_from_slice(&op_u16(0xb9, m_rm));
        c3.extend_from_slice(&[1, 0, 0xb1]);
        add_annotated_test_method(
            &mut t_chained,
            "mutatesViaDescAndChainedIterators",
            "Lorg/junit/jupiter/api/Test;",
            c3,
        );

        // 4. Reader of State.SHARED (must get a pollution edge from T2IterRemoveTest!)
        let mut t_reader = ClassBuilder::new("fx/T2SharedReaderTest");
        let f_r = t_reader.add_fieldref("fx/T2State", "SHARED", "Ljava/util/List;");
        let c_r = vec![
            op_u16(0xb2, f_r)[0],
            op_u16(0xb2, f_r)[1],
            op_u16(0xb2, f_r)[2],
            0x57, // pop
            0xb1, // return
        ];
        add_annotated_test_method(
            &mut t_reader,
            "readsShared",
            "Lorg/junit/jupiter/api/Test;",
            c_r,
        );

        // 5. Pure local list mutated via iterator: new ArrayList().iterator().remove() -> MUST stay pure!
        let mut t_local = ClassBuilder::new("fx/T2LocalIterPureTest");
        let c_al = t_local.add_class("java/util/ArrayList");
        let m_al_init = t_local.add_methodref("java/util/ArrayList", "<init>", "()V");
        let m_al_iter =
            t_local.add_methodref("java/util/ArrayList", "iterator", "()Ljava/util/Iterator;");
        let m_l_rm = t_local.add_interface_methodref("java/util/Iterator", "remove", "()V");
        let mut c5 = Vec::new();
        c5.extend_from_slice(&op_u16(0xbb, c_al));
        c5.push(0x59);
        c5.extend_from_slice(&op_u16(0xb7, m_al_init));
        c5.extend_from_slice(&op_u16(0xb6, m_al_iter));
        c5.extend_from_slice(&op_u16(0xb9, m_l_rm));
        c5.extend_from_slice(&[1, 0, 0xb1]);
        add_annotated_test_method(
            &mut t_local,
            "mutatesLocalIteratorOnly",
            "Lorg/junit/jupiter/api/Test;",
            c5,
        );

        let mut idx = ClassIndex::default();
        idx.insert_bytes("", holder.build());
        idx.insert_bytes("", t_iter_rm.build());
        idx.insert_bytes("", t_list_iter.build());
        idx.insert_bytes("", t_chained.build());
        idx.insert_bytes("", t_reader.build());
        idx.insert_bytes("", t_local.build());

        let table = ClassFactsTable::build(&idx);
        let names: BTreeSet<String> = idx.class_names().cloned().collect();
        let classes = enumerate_test_classes(&table, &names, "m");
        let by_name: BTreeMap<&str, &TestClassInfo> =
            classes.iter().map(|c| (c.class_name.as_str(), c)).collect();

        let tw_rm = by_name["fx.T2IterRemoveTest"];
        assert!(tw_rm.profile.risk.static_writes >= 1);
        assert!(tw_rm
            .profile
            .static_written_keys
            .contains("fx.T2State.SHARED"));

        let tw_li = by_name["fx.T2ListIterSetAddTest"];
        assert!(tw_li.profile.risk.static_writes >= 2);
        assert!(tw_li
            .profile
            .static_written_keys
            .contains("fx.T2State.SHARED"));

        let tw_ch = by_name["fx.T2DescAndChainedIterTest"];
        for k in [
            "fx.T2State.DEQUE",
            "fx.T2State.MAP",
            "fx.T2State.ITERABLE",
        ] {
            assert!(
                tw_ch.profile.static_written_keys.contains(k),
                "expected {k} in static_written_keys: {:?}",
                tw_ch.profile.static_written_keys
            );
        }

        let tl = by_name["fx.T2LocalIterPureTest"];
        assert_eq!(tl.profile.risk.static_writes, 0);
        assert!(tl.profile.static_written_keys.is_empty());
        assert!(!tl.risk_unknown);

        let profiles: Vec<TestRiskProfile> = classes.iter().map(|c| c.profile.clone()).collect();
        let prune = prune_pure_tests(&profiles);
        assert_eq!(
            prune.pruned_pure_tests,
            vec!["fx.T2LocalIterPureTest".to_string()],
            "only local iterator test should be pruned: {prune:?}"
        );
        assert!(prune.pollution_edges.iter().any(|e| {
            e.writer_test == "fx.T2IterRemoveTest"
                && e.reader_test == "fx.T2SharedReaderTest"
                && e.resource_key == "fx.T2State.SHARED"
        }));
    }
}
