//! The inventory: target discovery, class resolution and rendering.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use rayon::prelude::*;
use serde::Serialize;

use crate::classfile::{ClassDoc, ClassRef};
use crate::error::{Diagnostic, Error, Result};
use crate::interp::eval::{Evaluator, ResolveEvent};
use crate::merge::{MergeDeref, MergeEvent, merge};
use crate::model;
use crate::path::KeyPath;
use crate::resolvers::Registry;
use crate::resolvers::builtin::process_literals;
use crate::source::{Origin, Sources};
use crate::value::{Node, Value};
use crate::yaml;

#[derive(Clone, Debug)]
pub struct InventoryConfig {
    /// The inventory directory (contains `targets/` and `classes/`).
    pub root: PathBuf,
    /// Name targets after their path (`gcp.project.foo`) instead of the file
    /// name. Off by default, as in the reference (`global.compose-target-name`,
    /// or the older `compile.compose-node-name`).
    pub compose_target_name: bool,
    pub ignore_class_not_found: bool,
    /// Expand glob patterns in `classes` lists (`enable-class-wildcards`).
    /// Off by default, as in the reference.
    pub class_wildcards: bool,
    /// Record merge and resolution history for `explain`.
    pub track_provenance: bool,
    /// Apply kapitan's typed normalisation of `parameters.kapitan`.
    pub normalize: bool,
    /// Resolution passes (the reference implementation makes three).
    pub passes: usize,
}

impl InventoryConfig {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        InventoryConfig {
            root: root.into(),
            compose_target_name: false,
            ignore_class_not_found: false,
            class_wildcards: false,
            track_provenance: true,
            normalize: true,
            passes: 3,
        }
    }

    pub fn targets_dir(&self) -> PathBuf {
        self.root.join("targets")
    }

    pub fn classes_dir(&self) -> PathBuf {
        self.root.join("classes")
    }
}

/// A target file found under `targets/`.
#[derive(Clone, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct TargetSpec {
    pub name: String,
    /// Path relative to `targets/`, with extension.
    pub path: String,
    pub file: PathBuf,
}

impl TargetSpec {
    /// The file's path as a dotted name (`prod/app.yml` -> `prod.app`). It is
    /// the target's name when `compose-target-name` is set, and stays usable
    /// for selecting a target either way.
    pub fn dotted_path(&self) -> String {
        self.path
            .rsplit_once('.')
            .map(|(stem, _)| stem)
            .unwrap_or(&self.path)
            .replace('/', ".")
    }
}

/// Outcome of resolving a class name: the file found (if any) and every
/// candidate path that was checked on the way.
#[derive(Clone, Debug)]
pub struct ClassResolution {
    pub found: Option<PathBuf>,
    pub tried: Vec<PathBuf>,
    /// `found` is one of the two reclass compatibility candidates.
    pub fallback: bool,
}

/// A parsed file, cached by path with its content digest.
pub struct LoadedFile {
    pub path: PathBuf,
    pub digest: [u8; 32],
    pub doc: ClassDoc,
}

/// A class file and the number of rendered targets that include it.
#[derive(Clone, Debug, Serialize, serde::Deserialize)]
pub struct ClassUsage {
    pub name: String,
    pub file: PathBuf,
    pub targets: usize,
}

/// Everything a class contributes, including its own classes, memoised per
/// class file. Merging two closures is associative, so a class rendered once
/// serves every target that includes it.
pub struct ClassClosure {
    pub params: Node,
    pub classes: Vec<String>,
    pub applications: Vec<Node>,
    pub exports: Node,
    /// Every file this closure was built from (itself first).
    pub files: Vec<PathBuf>,
    /// Every path that was checked while resolving class names (hits and
    /// misses). Creating a file at one of these can change the render.
    pub probes: Vec<PathBuf>,
    /// Warnings about this file and the included classes, one per location:
    /// unknown top-level keys, and class names resolved through a reclass
    /// compatibility fallback.
    pub warnings: Vec<Diagnostic>,
    pub log: Arc<Vec<MergeEvent>>,
}

/// Provenance of a rendered target.
#[derive(Default, Clone, Serialize)]
pub struct Provenance {
    /// Merge histories of the included classes, in inclusion order, followed by
    /// the target's own merge events.
    pub merges: Vec<Arc<Vec<MergeEvent>>>,
    pub resolutions: Vec<ResolveEvent>,
}

impl Provenance {
    /// All merge events touching `path` (or its children when `deep`).
    pub fn merge_events<'p>(
        &'p self,
        path: &'p KeyPath,
        deep: bool,
    ) -> impl Iterator<Item = &'p MergeEvent> + 'p {
        self.merges
            .iter()
            .flat_map(|log| log.iter())
            .filter(move |e| {
                let p = match e {
                    MergeEvent::Override { path, .. }
                    | MergeEvent::ListAppend { path, .. }
                    | MergeEvent::Dereference { path, .. } => path,
                };
                p == path || (deep && p.starts_with(path))
            })
    }

    pub fn resolution_of(&self, path: &KeyPath) -> Option<&ResolveEvent> {
        self.resolutions.iter().find(|e| &e.path == path)
    }
}

#[derive(Clone, Serialize)]
pub struct RenderedTarget {
    pub name: String,
    pub path: String,
    pub parameters: Node,
    pub classes: Vec<String>,
    pub applications: Vec<Node>,
    pub exports: Node,
    /// Files whose content determined this render (target file first).
    pub files: Vec<PathBuf>,
    /// Paths probed while resolving class names; see `ClassClosure::probes`.
    pub probes: Vec<PathBuf>,
    /// Content digest over `files`: identical digest means identical render.
    pub digest: String,
    /// Digest of the rendered document (`to_document()` as JSON): identical
    /// digest means identical compile input.
    pub doc_digest: String,
    #[serde(skip)]
    pub provenance: Provenance,
    pub warnings: Vec<Diagnostic>,
}

impl RenderedTarget {
    /// The reference `kapitan inventory -t` document shape.
    pub fn to_document(&self) -> Node {
        let mut m = crate::value::Map::new();
        m.insert("parameters".into(), self.parameters.clone());
        m.insert(
            "classes".into(),
            Node::synthetic(Value::List(
                self.classes
                    .iter()
                    .map(|c| Node::synthetic(Value::Str(c.clone())))
                    .collect(),
            )),
        );
        m.insert(
            "applications".into(),
            Node::synthetic(Value::List(self.applications.clone())),
        );
        m.insert("exports".into(), self.exports.clone());
        // kapitan 0.36 leaks this internal flag into its output; kept for byte compatibility.
        m.insert("resolved".into(), Node::synthetic(Value::Bool(false)));
        Node::synthetic(Value::Map(m))
    }
}

pub struct Inventory {
    pub cfg: InventoryConfig,
    pub sources: Sources,
    pub registry: Arc<Registry>,
    files: Mutex<HashMap<PathBuf, Arc<LoadedFile>>>,
    closures: Mutex<HashMap<PathBuf, Arc<ClassClosure>>>,
}

impl Inventory {
    pub fn new(cfg: InventoryConfig, registry: Arc<Registry>) -> Self {
        Inventory {
            cfg,
            sources: Sources::new(),
            registry,
            files: Mutex::new(HashMap::new()),
            closures: Mutex::new(HashMap::new()),
        }
    }

    pub fn open(root: impl Into<PathBuf>) -> Self {
        Self::new(
            InventoryConfig::new(root),
            Arc::new(Registry::with_builtins()),
        )
    }

    /// Forget everything cached about `path` (and every closure built from it).
    pub fn invalidate(&self, path: &Path) -> Vec<PathBuf> {
        self.files.lock().remove(path);
        let mut closures = self.closures.lock();
        let dropped: Vec<PathBuf> = closures
            .iter()
            .filter(|(_, c)| c.files.iter().chain(c.probes.iter()).any(|f| f == path))
            .map(|(k, _)| k.clone())
            .collect();
        for k in &dropped {
            closures.remove(k);
        }
        dropped
    }

    /// Drop every cached closure that (transitively) depends on `paths`, by
    /// content or by class resolution. `files`/`probes` already list the
    /// transitive inputs, so one pass over the cache is enough. A probed
    /// directory (the `classes/` listing behind a wildcard) depends on every
    /// path under it.
    pub fn invalidate_dependents(&self, paths: &[PathBuf]) {
        let mut closures = self.closures.lock();
        closures.retain(|_, c| {
            !c.files.iter().any(|f| paths.contains(f))
                && !c
                    .probes
                    .iter()
                    .any(|f| paths.iter().any(|p| p.starts_with(f)))
        });
        let mut files = self.files.lock();
        for p in paths {
            files.remove(p);
        }
    }

    /// Drop every cached closure that depends on anything under `dir`.
    pub fn invalidate_under(&self, dir: &Path) {
        let mut closures = self.closures.lock();
        closures.retain(|_, c| {
            !c.files
                .iter()
                .chain(c.probes.iter())
                .any(|f| f.starts_with(dir))
        });
        self.files.lock().retain(|p, _| !p.starts_with(dir));
    }

    pub fn invalidate_all(&self) {
        self.files.lock().clear();
        self.closures.lock().clear();
    }

    /// Class files currently cached, with the files each depends on.
    pub fn cached_closures(&self) -> Vec<(PathBuf, Vec<PathBuf>)> {
        self.closures
            .lock()
            .iter()
            .map(|(k, c)| (k.clone(), c.files.clone()))
            .collect()
    }

    // ---- discovery --------------------------------------------------------

    pub fn discover_targets(&self) -> Result<Vec<TargetSpec>> {
        let dir = self.cfg.targets_dir();
        if !dir.is_dir() {
            return Err(Error::new(
                "inventory::no_targets_dir",
                format!("no targets directory at {}", dir.display()),
            )
            .with_help(
                "run from the directory containing `inventory/`, or pass --inventory-path",
            ));
        }
        let mut files = Vec::new();
        walk(&dir, false, &mut files)?;
        files.sort();
        let mut targets: Vec<TargetSpec> = Vec::new();
        let mut seen: HashMap<String, &TargetSpec> = HashMap::new();
        let mut specs = Vec::new();
        for file in files {
            let ext = file.extension().and_then(|e| e.to_str()).unwrap_or("");
            if ext != "yml" && ext != "yaml" {
                continue;
            }
            let rel = file.strip_prefix(&dir).unwrap();
            let rel_str = rel
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/");
            let stem = rel_str
                .rsplit_once('.')
                .map(|(s, _)| s.to_string())
                .unwrap_or(rel_str.clone());
            let name = if self.cfg.compose_target_name {
                stem.replace('/', ".")
            } else {
                file.file_stem().unwrap().to_string_lossy().to_string()
            };
            specs.push(TargetSpec {
                name,
                path: rel_str,
                file,
            });
        }
        for spec in &specs {
            if let Some(other) = seen.get(&spec.name) {
                return Err(Error::new(
                    "inventory::conflicting_targets",
                    format!(
                        "conflicting targets {}: {} and {}",
                        spec.name, spec.path, other.path
                    ),
                )
                .with_help("enable compose-target-name so nested targets get distinct names"));
            }
            seen.insert(spec.name.clone(), spec);
        }
        targets.extend(specs);
        Ok(targets)
    }

    pub fn target_spec(&self, name: &str) -> Result<TargetSpec> {
        let targets = self.discover_targets()?;
        targets
            .into_iter()
            .find(|t| t.name == name || t.dotted_path() == name)
            .ok_or_else(|| {
                Error::new(
                    "inventory::unknown_target",
                    format!("target `{name}` not found"),
                )
                .with_help("list targets with `krab inventory targets`")
            })
    }

    /// Every class file under `classes/`, with its dotted class name.
    pub fn class_files(&self) -> Result<Vec<(String, PathBuf)>> {
        let dir = self.cfg.classes_dir();
        let mut files = Vec::new();
        if dir.is_dir() {
            walk(&dir, true, &mut files)?;
        }
        files.sort();
        Ok(files
            .into_iter()
            .filter(|f| matches!(f.extension().and_then(|e| e.to_str()), Some("yml" | "yaml")))
            .map(|f| {
                let rel = f.strip_prefix(&dir).unwrap().with_extension("");
                let mut name = rel
                    .to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, ".");
                if let Some(stripped) = name.strip_suffix(".init") {
                    name = stripped.to_string();
                } else if name == "init" {
                    name = String::new();
                }
                (name, f)
            })
            .collect())
    }

    /// How many rendered targets each class file ends up in. Classes with a
    /// zero count are dead: nothing includes them.
    pub fn class_usage(&self, report: &RenderReport) -> Result<Vec<ClassUsage>> {
        let mut usage: Vec<ClassUsage> = self
            .class_files()?
            .into_iter()
            .map(|(name, file)| ClassUsage {
                name,
                file,
                targets: 0,
            })
            .collect();
        let index: HashMap<&PathBuf, usize> = usage
            .iter()
            .enumerate()
            .map(|(i, u)| (&u.file, i))
            .collect();
        let mut counts = vec![0usize; usage.len()];
        for t in report.targets.values() {
            for f in t.files.iter().skip(1) {
                if let Some(&i) = index.get(f) {
                    counts[i] += 1;
                }
            }
        }
        for (u, c) in usage.iter_mut().zip(counts) {
            u.targets = c;
        }
        Ok(usage)
    }

    // ---- files & classes --------------------------------------------------

    fn load(&self, path: &Path) -> Result<Arc<LoadedFile>> {
        if let Some(f) = self.files.lock().get(path) {
            return Ok(f.clone());
        }
        let text = std::fs::read_to_string(path)
            .map_err(|e| Error::new("io", format!("cannot read {}: {e}", path.display())))?;
        let digest = *blake3::hash(text.as_bytes()).as_bytes();
        let id = self.sources.intern(path);
        let node = yaml::parse_document(&text, id)?;
        let doc = ClassDoc::from_node(node)?;
        let loaded = Arc::new(LoadedFile {
            path: path.to_path_buf(),
            digest,
            doc,
        });
        self.files.lock().insert(path.to_path_buf(), loaded.clone());
        Ok(loaded)
    }

    /// Resolve a class name to a file, the way the reference does: `a.b` is
    /// `classes/a/b/init.yml` or `classes/a/b.yml`; `.a` is relative to the
    /// including class' directory; two reclass compatibility fallbacks drop
    /// the first two name components.
    pub fn resolve_class_file(&self, class_name: &str, from_file: &Path) -> ClassResolution {
        let classes = self.cfg.classes_dir();
        let parent_dir: PathBuf = match from_file
            .parent()
            .and_then(|p| p.strip_prefix(&classes).ok())
        {
            Some(rel) => rel.to_path_buf(),
            None => from_file
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_default(),
        };
        let base = if class_name.starts_with('.') {
            classes.join(&parent_dir)
        } else {
            classes.clone()
        };
        let parts: Vec<&str> = class_name.split('.').collect();
        let joined = |segments: &[&str]| -> PathBuf {
            let mut p = base.clone();
            for s in segments {
                if !s.is_empty() {
                    p.push(s);
                }
            }
            p
        };
        let mut tried = Vec::new();
        for ext in ["yml", "yaml"] {
            let full = joined(&parts);
            let compat = joined(parts.get(2..).unwrap_or(&[]));
            let cases = [
                full.join(format!("init.{ext}")),
                with_ext(&full, ext),
                with_ext(&compat, ext),
                compat.join(format!("init.{ext}")),
            ];
            for (i, case) in cases.into_iter().enumerate() {
                let hit = case.is_file();
                tried.push(case.clone());
                if hit {
                    return ClassResolution {
                        found: Some(case),
                        tried,
                        fallback: i >= 2,
                    };
                }
            }
        }
        ClassResolution {
            found: None,
            tried,
            fallback: false,
        }
    }

    /// kapitan's `expand_class_patterns` (kapicorp/kapitan#1084): `None`
    /// when no entry is a pattern. Otherwise each pattern is replaced in place
    /// by the sorted class names it matches and duplicates are dropped,
    /// keeping the first. Entries containing `${` and entries naming an
    /// existing class stay as written. A pattern that matches nothing is an
    /// error on its entry (kapitan fails the whole inventory instead).
    fn expand_class_patterns(&self, refs: &[ClassRef]) -> Result<Option<Vec<ClassRef>>> {
        let is_pattern = |n: &str| n.contains(['*', '?', '[']);
        let is_reference = |n: &str| n.contains("${") && n.contains('}');
        if !refs
            .iter()
            .any(|r| is_pattern(&r.name) && !is_reference(&r.name))
        {
            return Ok(None);
        }
        // kapitan's `discover_classes`: `a/b.yml` and `a/b/init.yml` are
        // `a.b`, a top-level `init.yml` is `init`, hidden entries are skipped.
        let dir = self.cfg.classes_dir();
        let mut available: Vec<String> = self
            .class_files()?
            .into_iter()
            .filter_map(|(_, f)| {
                let rel = f.strip_prefix(&dir).ok()?;
                let mut parts: Vec<String> = Vec::new();
                for c in rel.components() {
                    let c = c.as_os_str().to_string_lossy();
                    if c.starts_with('.') {
                        return None;
                    }
                    parts.push(c.into_owned());
                }
                let file = parts.pop()?;
                let stem = file.rsplit_once('.').map_or(file.as_str(), |(s, _)| s);
                if stem != "init" || parts.is_empty() {
                    parts.push(stem.to_string());
                }
                Some(parts.join("."))
            })
            .collect();
        available.sort();
        available.dedup();
        let mut out: Vec<ClassRef> = Vec::new();
        let mut push = |r: ClassRef| {
            if !out.iter().any(|o| o.name == r.name) {
                out.push(r);
            }
        };
        for r in refs {
            if is_reference(&r.name)
                || available.binary_search(&r.name).is_ok()
                || !is_pattern(&r.name)
            {
                push(r.clone());
                continue;
            }
            let matches: Vec<&String> = available.iter().filter(|c| fnmatch(&r.name, c)).collect();
            if matches.is_empty() && !self.cfg.ignore_class_not_found {
                return Err(Error::new(
                    "inventory::class_not_found",
                    format!("class pattern `{}` did not match any classes", r.name),
                )
                .with_label(r.origin, "referenced here")
                .with_help(
                    "a pattern (`*`, `?`, `[...]`) matches whole dotted class names under `classes/`; relative patterns are not expanded",
                ));
            }
            for m in matches {
                push(ClassRef {
                    name: m.clone(),
                    origin: r.origin,
                });
            }
        }
        Ok(Some(out))
    }

    fn class_closure(&self, file: &Path, stack: &mut Vec<PathBuf>) -> Result<Arc<ClassClosure>> {
        if let Some(c) = self.closures.lock().get(file) {
            return Ok(c.clone());
        }
        let closure = Arc::new(self.build_closure(file, None, stack)?);
        self.closures
            .lock()
            .insert(file.to_path_buf(), closure.clone());
        Ok(closure)
    }

    /// The recursive loader: classes first (depth first, in order), then the
    /// file's own parameters.
    fn build_closure(
        &self,
        file: &Path,
        initial: Option<Node>,
        stack: &mut Vec<PathBuf>,
    ) -> Result<ClassClosure> {
        let loaded = self.load(file)?;
        stack.push(file.to_path_buf());
        let result = self.build_closure_inner(file, &loaded.doc, initial, stack);
        stack.pop();
        result
    }

    fn build_closure_inner(
        &self,
        file: &Path,
        doc: &ClassDoc,
        initial: Option<Node>,
        stack: &mut Vec<PathBuf>,
    ) -> Result<ClassClosure> {
        let mut params = initial.unwrap_or_else(|| Node::map(Origin::SYNTHETIC));
        let mut classes = Vec::new();
        let mut applications = Vec::new();
        let mut exports = Node::map(Origin::SYNTHETIC);
        let mut files = vec![file.to_path_buf()];
        let mut probes: Vec<PathBuf> = Vec::new();
        let mut warnings: Vec<Diagnostic> = doc.warnings.clone();
        let mut own_log: Vec<MergeEvent> = Vec::new();
        let mut log = if self.cfg.track_provenance {
            Some(&mut own_log)
        } else {
            None
        };
        let mut nested_logs: Vec<Arc<Vec<MergeEvent>>> = Vec::new();
        let deref = EvalDeref { inv: self };
        let classes_dir = self.cfg.classes_dir();
        let inventory_dir = classes_dir.parent().unwrap_or(&classes_dir);
        let rel = |p: &Path| {
            p.strip_prefix(inventory_dir)
                .unwrap_or(p)
                .display()
                .to_string()
        };
        let expanded = if self.cfg.class_wildcards {
            self.expand_class_patterns(&doc.classes)?
        } else {
            None
        };
        if expanded.is_some() {
            // A class file added or removed anywhere under `classes/` can
            // change what the patterns match.
            probes.push(self.cfg.classes_dir());
        }
        for class_ref in expanded.as_deref().unwrap_or(&doc.classes) {
            let resolution = self.resolve_class_file(&class_ref.name, file);
            for p in &resolution.tried {
                if !probes.contains(p) {
                    probes.push(p.clone());
                }
            }
            let class_file = match resolution.found {
                Some(p) => p,
                None => {
                    let tried = resolution.tried;
                    if self.cfg.ignore_class_not_found {
                        continue;
                    }
                    return Err(Error::new(
                        "inventory::class_not_found",
                        format!("class `{}` not found", class_ref.name),
                    )
                    .with_label(class_ref.origin, "referenced here")
                    .with_help(format!(
                        "looked for:\n{}",
                        tried
                            .iter()
                            .take(4)
                            .map(|p| format!("  {}", p.display()))
                            .collect::<Vec<_>>()
                            .join("\n")
                    )));
                }
            };
            if resolution.fallback {
                // Nothing of the name is left (`classes/init.yml`,
                // `<inventory>/classes.yml`): this cannot be the class meant (D23).
                let unrelated = ["yml", "yaml"].iter().any(|ext| {
                    class_file == classes_dir.join(format!("init.{ext}"))
                        || class_file == with_ext(&classes_dir, ext)
                });
                let later = if unrelated {
                    "; this will be an `inventory::class_not_found` error in a later release"
                } else {
                    ""
                };
                let expected: Vec<String> = resolution.tried[..2]
                    .iter()
                    .map(|p| format!("  {}", p.display()))
                    .collect();
                warnings.push(
                    Diagnostic::warning(
                        "inventory::class_fallback",
                        format!(
                            "class `{}` resolved through a reclass compatibility fallback to `{}`{later}",
                            class_ref.name,
                            rel(&class_file)
                        ),
                    )
                    .with_label(class_ref.origin, "referenced here")
                    .with_help(format!("looked for:\n{}", expected.join("\n"))),
                );
            }
            if stack.contains(&class_file) {
                // The reference recurses forever here; we stop with a clear error.
                return Err(Error::new(
                    "inventory::class_cycle",
                    format!(
                        "class `{}` includes itself (directly or through its parents)",
                        class_ref.name
                    ),
                )
                .with_label(class_ref.origin, "cycle closes here"));
            }
            let closure = self.class_closure(&class_file, stack).map_err(|e| {
                e.with_label(
                    class_ref.origin,
                    format!("included as `{}`", class_ref.name),
                )
            })?;
            if !closure.params.as_map().is_some_and(|m| m.is_empty()) {
                merge(&mut params, closure.params.clone(), &deref, &mut log);
            }
            classes.extend(closure.classes.iter().cloned());
            classes.push(class_ref.name.clone());
            applications.extend(closure.applications.iter().cloned());
            merge(&mut exports, closure.exports.clone(), &deref, &mut None);
            for f in &closure.files {
                if !files.contains(f) {
                    files.push(f.clone());
                }
            }
            for p in &closure.probes {
                if !probes.contains(p) {
                    probes.push(p.clone());
                }
            }
            for w in &closure.warnings {
                let at = |d: &Diagnostic| d.labels.first().map(|l| l.origin);
                if !warnings.iter().any(|x| at(x) == at(w)) {
                    warnings.push(w.clone());
                }
            }
            nested_logs.push(closure.log.clone());
        }
        if !doc.parameters.as_map().is_some_and(|m| m.is_empty()) {
            merge(&mut params, doc.parameters.clone(), &deref, &mut log);
        }
        merge(&mut exports, doc.exports.clone(), &deref, &mut None);
        applications.extend(doc.applications.iter().cloned());
        // Flatten: nested class logs in order, then this file's own events.
        let mut combined: Vec<MergeEvent> = Vec::new();
        for l in nested_logs {
            combined.extend(l.iter().cloned());
        }
        combined.extend(own_log);
        Ok(ClassClosure {
            params,
            classes,
            applications,
            exports,
            files,
            probes,
            warnings,
            log: Arc::new(combined),
        })
    }

    // ---- rendering --------------------------------------------------------

    pub fn render(&self, spec: &TargetSpec) -> Result<RenderedTarget> {
        let path_no_ext = spec
            .path
            .rsplit_once('.')
            .map(|(s, _)| s.to_string())
            .unwrap_or(spec.path.clone());
        let initial = model::initial_parameters(&spec.name, &path_no_ext);
        let closure = self
            .build_closure(&spec.file, Some(initial), &mut Vec::new())
            .map_err(|e| e.with_target(&spec.name))?;
        let ClassClosure {
            mut params,
            classes,
            applications,
            exports,
            files,
            probes,
            warnings,
            log,
        } = closure;

        let mut warnings: Vec<Diagnostic> = warnings
            .into_iter()
            .map(|w| w.with_target(&spec.name))
            .collect();
        let resolutions = {
            let mut ev = Evaluator::new(
                &mut params,
                &self.registry,
                &self.sources,
                &spec.name,
                self.cfg.track_provenance,
            );
            ev.resolve_all(self.cfg.passes)?;
            warnings.append(&mut ev.warnings);
            std::mem::take(&mut ev.events)
        };
        process_literals(&mut params);
        if self.cfg.normalize {
            model::normalize(&mut params, &spec.name)?;
        }
        let mut hasher = blake3::Hasher::new();
        for f in &files {
            hasher.update(f.to_string_lossy().as_bytes());
            if let Some(loaded) = self.files.lock().get(f) {
                hasher.update(&loaded.digest);
            }
        }
        let digest = hasher.finalize().to_hex().to_string();
        let mut target = RenderedTarget {
            name: spec.name.clone(),
            path: spec.path.clone(),
            parameters: params,
            classes,
            applications,
            exports,
            files,
            probes,
            digest,
            doc_digest: String::new(),
            provenance: Provenance {
                merges: vec![log],
                resolutions,
            },
            warnings,
        };
        target.doc_digest = blake3::hash(&serde_json::to_vec(&target.to_document()).unwrap())
            .to_hex()
            .to_string();
        Ok(target)
    }

    pub fn render_named(&self, name: &str) -> Result<RenderedTarget> {
        let spec = self.target_spec(name)?;
        self.render(&spec)
    }

    /// Render every target in parallel. Failures are collected per target.
    pub fn render_all(&self) -> Result<RenderReport> {
        let specs = self.discover_targets()?;
        self.render_many(&specs)
    }

    pub fn render_many(&self, specs: &[TargetSpec]) -> Result<RenderReport> {
        let results: Vec<(String, Result<RenderedTarget>)> = specs
            .par_iter()
            .map(|s| (s.name.clone(), self.render(s)))
            .collect();
        let mut report = RenderReport::default();
        for (name, r) in results {
            match r {
                Ok(t) => {
                    report.targets.insert(name, t);
                }
                Err(e) => report
                    .errors
                    .push(e.with_target(name).resolve(&self.sources)),
            }
        }
        Ok(report)
    }
}

#[derive(Default)]
pub struct RenderReport {
    pub targets: std::collections::BTreeMap<String, RenderedTarget>,
    pub errors: Vec<Error>,
}

/// Merge-time dereferencing: evaluate `${...}` against a snapshot of the tree
/// merged so far. Only used when a container is merged over a placeholder.
struct EvalDeref<'i> {
    inv: &'i Inventory,
}

impl MergeDeref for EvalDeref<'_> {
    fn deref(&self, root: &Node, at: &KeyPath, _expr: &str) -> Option<Value> {
        let mut snapshot = root.clone();
        let mut ev = Evaluator::new(
            &mut snapshot,
            &self.inv.registry,
            &self.inv.sources,
            "",
            false,
        );
        let r = ev.deref_at(at).ok()?;
        match r {
            crate::interp::eval::Resolved::At(_) | crate::interp::eval::Resolved::Config(_) => {
                ev.deep_value(r).ok()
            }
            crate::interp::eval::Resolved::Owned(_) => None,
        }
    }
}

fn with_ext(p: &Path, ext: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".");
    s.push(ext);
    PathBuf::from(s)
}

/// Python's `fnmatch.fnmatchcase`: `*` matches any run of characters, `?`
/// one character, `[seq]` / `[!seq]` a character in (or not in) the set; a
/// `[` without its `]` is a literal.
fn fnmatch(pattern: &str, name: &str) -> bool {
    enum Tok {
        Star,
        One,
        Set(bool, Vec<(char, char)>),
        Lit(char),
    }
    let p: Vec<char> = pattern.chars().collect();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < p.len() {
        match p[i] {
            '*' => toks.push(Tok::Star),
            '?' => toks.push(Tok::One),
            '[' => {
                let mut j = i + 1;
                if p.get(j) == Some(&'!') {
                    j += 1;
                }
                if p.get(j) == Some(&']') {
                    j += 1;
                }
                while j < p.len() && p[j] != ']' {
                    j += 1;
                }
                if j >= p.len() {
                    toks.push(Tok::Lit('['));
                } else {
                    let negate = p[i + 1] == '!';
                    let body = &p[if negate { i + 2 } else { i + 1 }..j];
                    let mut ranges = Vec::new();
                    let mut k = 0;
                    while k < body.len() {
                        if k + 2 < body.len() && body[k + 1] == '-' {
                            // A reversed range is empty, as in the reference.
                            if body[k] <= body[k + 2] {
                                ranges.push((body[k], body[k + 2]));
                            }
                            k += 3;
                        } else {
                            ranges.push((body[k], body[k]));
                            k += 1;
                        }
                    }
                    toks.push(Tok::Set(negate, ranges));
                    i = j;
                }
            }
            c => toks.push(Tok::Lit(c)),
        }
        i += 1;
    }
    let n: Vec<char> = name.chars().collect();
    let one = |t: &Tok, c: char| match t {
        Tok::One => true,
        Tok::Lit(l) => *l == c,
        Tok::Set(negate, ranges) => {
            ranges.iter().any(|(lo, hi)| (*lo..=*hi).contains(&c)) != *negate
        }
        Tok::Star => unreachable!(),
    };
    // Greedy match with backtracking to the last `*`.
    let (mut t, mut c) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while c < n.len() {
        if t < toks.len() && matches!(toks[t], Tok::Star) {
            star = Some((t, c));
            t += 1;
        } else if t < toks.len() && one(&toks[t], n[c]) {
            t += 1;
            c += 1;
        } else if let Some((st, sc)) = star {
            t = st + 1;
            c = sc + 1;
            star = Some((st, sc + 1));
        } else {
            return false;
        }
    }
    toks[t..].iter().all(|t| matches!(t, Tok::Star))
}

fn walk(dir: &Path, follow_links: bool, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir)
        .map_err(|e| Error::new("io", format!("cannot read {}: {e}", dir.display())))?
    {
        let entry = entry.map_err(|e| Error::new("io", e.to_string()))?;
        let path = entry.path();
        if path.is_dir() {
            // Like `os.walk`, a link to a directory is never a file, and is
            // descended into only when following links.
            if follow_links || !entry.file_type().is_ok_and(|t| t.is_symlink()) {
                walk(&path, follow_links, out)?;
            }
        } else {
            out.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway inventory tree. No test-only dependency for this: the
    /// directory is unique per test and removed when the guard drops.
    struct Tree(PathBuf);

    impl Tree {
        fn new(label: &str, files: &[&str]) -> Tree {
            let root =
                std::env::temp_dir().join(format!("krab-targets-{label}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            for f in files {
                let path = root.join("targets").join(f);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, "parameters:\n  a: 1\n").unwrap();
            }
            std::fs::create_dir_all(root.join("classes")).unwrap();
            Tree(root)
        }

        fn inventory(&self, compose: bool) -> Inventory {
            let mut cfg = InventoryConfig::new(&self.0);
            cfg.compose_target_name = compose;
            Inventory::new(cfg, Arc::new(Registry::with_builtins()))
        }

        fn names(&self, compose: bool) -> Vec<String> {
            let mut n: Vec<String> = self
                .inventory(compose)
                .discover_targets()
                .unwrap()
                .into_iter()
                .map(|t| t.name)
                .collect();
            n.sort();
            n
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// kapitan walks `targets/` with `os.walk` (no `followlinks`) and
    /// `classes/` with `followlinks=True`.
    #[cfg(unix)]
    #[test]
    fn target_discovery_does_not_follow_symlinked_directories() {
        use std::os::unix::fs::symlink;
        let tree = Tree::new("symlinks", &["top.yml"]);
        let shared = tree.0.join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(shared.join("other.yml"), "parameters: {}\n").unwrap();
        symlink(".", tree.0.join("targets/self")).unwrap();
        symlink(&shared, tree.0.join("targets/linked")).unwrap();
        symlink(&shared, tree.0.join("targets/dir.yml")).unwrap();
        symlink(&shared, tree.0.join("classes/linked")).unwrap();
        assert_eq!(tree.names(false), ["top"]);
        let classes = tree.inventory(false).class_files().unwrap();
        assert_eq!(classes[0].0, "linked.other");
    }

    #[test]
    fn a_target_in_a_subdirectory_is_named_after_its_file() {
        let tree = Tree::new("subdir", &["prod/app.yml", "top.yml"]);
        assert_eq!(tree.names(false), ["app", "top"]);
        assert_eq!(tree.names(true), ["prod.app", "top"]);
    }

    #[test]
    fn a_target_is_selectable_by_name_and_by_its_dotted_path() {
        let tree = Tree::new("select", &["prod/app.yml"]);
        let inv = tree.inventory(false);
        assert_eq!(inv.target_spec("app").unwrap().name, "app");
        assert_eq!(inv.target_spec("prod.app").unwrap().name, "app");
        assert!(inv.target_spec("nope").is_err());
    }

    #[test]
    fn two_files_with_one_name_are_reported_rather_than_rendered() {
        let tree = Tree::new("conflict", &["a/x.yml", "b/x.yml"]);
        let err = tree.inventory(false).discover_targets().unwrap_err();
        assert_eq!(err.diagnostic().code, "inventory::conflicting_targets");
    }

    #[test]
    fn a_class_found_through_a_reclass_fallback_warns() {
        let tree = Tree::new("fallback", &[]);
        let write = |f: &str, text: &str| {
            let path = tree.0.join(f);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("classes/common.yml", "parameters:\n  common: 1\n");
        write("classes/init.yml", "parameters:\n  root: 1\n");
        write("classes/app/web.yml", "parameters:\n  web: 1\n");
        write("targets/ok.yml", "classes:\n  - app.web\n");
        write("targets/legacy.yml", "classes:\n  - team.legacy.common\n");
        write("targets/typo.yml", "classes:\n  - componets.nginx\n");
        let inv = tree.inventory(false);

        assert!(inv.render_named("ok").unwrap().warnings.is_empty());

        // Output is kapitan's: `classes/common.yml` is merged, with a warning.
        let legacy = inv.render_named("legacy").unwrap();
        assert!(legacy.parameters.get("common").is_some());
        let [w] = legacy.warnings.as_slice() else {
            panic!("{:?}", legacy.warnings)
        };
        assert_eq!(w.code, "inventory::class_fallback");
        assert!(w.message.contains("`team.legacy.common`"), "{}", w.message);
        assert!(w.message.contains("common.yml"), "{}", w.message);
        let help = w.help.as_deref().unwrap();
        assert!(help.contains("team/legacy/common.yml"), "{help}");

        // kapitan loads `classes/init.yml` for this typo; so does krab, for now (D23).
        let typo = inv.render_named("typo").unwrap();
        assert!(typo.parameters.get("root").is_some());
        let [w] = typo.warnings.as_slice() else {
            panic!("{:?}", typo.warnings)
        };
        assert_eq!(w.code, "inventory::class_fallback");
        assert!(w.message.contains("`classes/init.yml`"), "{}", w.message);
        assert!(
            w.message.contains("error in a later release"),
            "{}",
            w.message
        );
        assert!(!legacy.warnings[0].message.contains("later release"));
    }

    /// An inventory from `(path, content)` pairs, with wildcards on.
    fn wild(label: &str, files: &[(&str, &str)]) -> (Tree, Inventory) {
        let tree = Tree::new(label, &[]);
        for (f, text) in files {
            let path = tree.0.join(f);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let mut cfg = InventoryConfig::new(&tree.0);
        cfg.class_wildcards = true;
        let inv = Inventory::new(cfg, Arc::new(Registry::with_builtins()));
        (tree, inv)
    }

    #[test]
    fn fnmatch_follows_pythons_fnmatchcase() {
        for (p, n, want) in [
            ("comp.*", "comp.a.b", true),
            ("comp.*", "comp", false),
            ("c?mp", "comp", true),
            ("[a-c]x", "bx", true),
            ("[!a-c]x", "bx", false),
            ("[]]", "]", true),
            ("[z-a]", "z", false),
            ("a[", "a[", true),
            ("**", "", true),
            ("*.b", "a.B", false),
        ] {
            assert_eq!(fnmatch(p, n), want, "{p} ~ {n}");
        }
    }

    #[test]
    fn wildcards_follow_the_reference() {
        let (_tree, inv) = wild(
            "wild",
            &[
                ("classes/init.yml", ""),
                ("classes/x[1].yml", ""),
                ("targets/t.yml", "classes: [\"i*\", \"x[1]\"]\n"),
                ("targets/miss.yml", "classes: [\"nope.*\"]\n"),
                ("targets/ok.yml", "classes: [init]\n"),
            ],
        );
        let t = inv.render_named("t").unwrap();
        assert_eq!(
            t.classes,
            ["init", "x[1]"],
            "root init.yml is `init`; an existing name is literal"
        );
        let report = inv.render_all().unwrap();
        assert!(
            report.targets.contains_key("ok"),
            "only the target using the pattern fails"
        );
        assert_eq!(report.errors.len(), 1);
        assert_eq!(
            report.errors[0].diagnostic().code,
            "inventory::class_not_found"
        );

        let mut cfg = inv.cfg.clone();
        cfg.ignore_class_not_found = true;
        let inv = Inventory::new(cfg, Arc::new(Registry::with_builtins()));
        assert!(inv.render_named("miss").unwrap().classes.is_empty());
    }
}
