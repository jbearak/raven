//! Arguments of package functions, read from R in the background.
//!
//! Starting R takes 130 ms or more, and the language server handles one
//! message at a time, so a request must never wait for it. [`SignatureCache`]
//! answers from memory only: a lookup it can't answer yet is queued for one
//! background worker, and the caller gets [`ArgumentLookup::Pending`].
//!
//! The worker asks for a whole package at once: one R run reads the arguments
//! of every function that a list of packages exports. Output is published
//! package by package as it arrives, so a slow package holds up only the
//! packages behind it. A package that hangs or crashes R is marked as failed
//! and the ones behind it are read again without it. At most one R process
//! runs here at any time.
//!
//! Two kinds of function are read one at a time instead: internal ones
//! (`pkg:::fn`), and exports stored as active bindings, because reading those
//! runs package code that nobody asked for.
//!
//! [`SignatureCache::library_changed`] is the only invalidation. It drops every
//! answer, stops the running R process, and discards its late results.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::num::NonZeroUsize;
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use lru::LruCache;

use crate::package_library::PackageLibrary;
use crate::parameter_resolver::{FunctionSignature, ParameterInfo, SignatureSource};
use crate::r_subprocess::{
    RSubprocess, is_valid_package_name, is_valid_r_identifier, package_name_batches,
    parse_formals_output, validate_and_join_package_names,
};

/// How long a failed lookup is remembered. Typing inside a call asks again on
/// every keystroke, and a failure rarely heals without a library change, which
/// clears it at once. The limit covers changes Raven can't see, for example
/// with `packages.watchLibraryPaths` off.
const FAILURE_TTL: Duration = Duration::from_secs(60);

/// How long R may be silent before the worker kills it. R itself gives up on a
/// package after [`PACKAGE_TIME_LIMIT_SECS`]; this covers a hang R can't
/// interrupt.
const IDLE_TIMEOUT: Duration = Duration::from_secs(40);

/// Time limit for reading one package, enforced inside R. It also ends the
/// process when Raven is killed while a package hangs on load.
const PACKAGE_TIME_LIMIT_SECS: u32 = 30;

/// Most packages one R process loads, which bounds its memory.
const MAX_PACKAGES_PER_RUN: usize = 40;

/// Largest output accepted for one package. The default packages take 125 KB
/// together, so more than this is not an argument list.
const MAX_PACKAGE_OUTPUT: usize = 32 * 1024 * 1024;

/// What a lookup knows right now. No variant means that R was waited for.
#[derive(Debug, Clone)]
pub enum ArgumentLookup {
    Found(FunctionSignature),
    /// The background worker is reading this function. Ask again.
    Pending,
    /// R has no such function, or could not be asked.
    Missing,
}

/// Cached arguments of package functions. See the module doc.
///
/// User-defined functions are deliberately not cached: they depend on the
/// cursor position, and a cache keyed by file and name returned stale
/// arguments when a file redefined a function. They always resolve through the
/// current file's syntax tree and the position-aware cross-file scope.
pub struct SignatureCache {
    shared: Arc<Mutex<Inner>>,
}

struct Inner {
    /// Bumped by [`SignatureCache::library_changed`]. A worker started before
    /// the bump can no longer store anything.
    generation: u64,
    packages: HashMap<String, PackageEntry>,
    /// Functions read one at a time, keyed `pkg::fn` or `pkg:::fn`.
    singles: LruCache<String, SingleEntry>,
    queued_packages: Vec<String>,
    queued_functions: VecDeque<FunctionJob>,
    /// Set by [`SignatureCache::close`]: no worker starts any more.
    closed: bool,
    worker: Option<tokio::task::AbortHandle>,
}

enum PackageEntry {
    Pending,
    Ready(ExportedFunctions),
    Failed(Instant),
}

enum SingleEntry {
    Pending,
    Ready(FunctionSignature),
    Failed(Instant),
}

struct FunctionJob {
    package: String,
    function: String,
    internal: bool,
}

/// What one R process does.
enum Work {
    Packages(Vec<String>),
    Function(FunctionJob),
}

impl Inner {
    /// Stop the worker, forget what it was asked for, and ignore what it still
    /// delivers.
    fn stop_reading(&mut self) {
        self.generation += 1;
        if let Some(worker) = self.worker.take() {
            // Dropping the task kills its R process.
            worker.abort();
        }
        self.queued_packages.clear();
        self.queued_functions.clear();
    }

    /// Take the next piece of work. Packages come first, because one run
    /// answers for all their functions.
    fn next_work(&mut self) -> Option<Work> {
        let batch = package_name_batches(&self.queued_packages, exported_arguments_code)
            .first()
            .map_or(0, |batch| batch.len().min(MAX_PACKAGES_PER_RUN));
        if batch > 0 {
            return Some(Work::Packages(
                self.queued_packages.drain(..batch).collect(),
            ));
        }
        self.queued_functions.pop_front().map(Work::Function)
    }
}

/// One package's exported functions, kept as R's own text and parsed when a
/// function is asked for. The default packages export 2,500 functions, and few
/// are ever looked up.
#[derive(Debug, Default)]
struct ExportedFunctions {
    text: String,
    /// Byte range of each function's lines in `text`; `None` for an active
    /// binding, which the batch leaves alone.
    functions: HashMap<Box<str>, Option<Range<usize>>>,
}

fn is_fresh(failed_at: Instant) -> bool {
    failed_at.elapsed() < FAILURE_TTL
}

fn single_key(package: &str, function: &str, internal: bool) -> String {
    let accessor = if internal { ":::" } else { "::" };
    format!("{package}{accessor}{function}")
}

impl fmt::Debug for SignatureCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignatureCache").finish_non_exhaustive()
    }
}

impl SignatureCache {
    /// A cache that keeps at most `max_singles` functions read one at a time.
    /// Whole packages aren't counted: their number is bounded by the packages
    /// open files name.
    pub fn new(max_singles: usize) -> Self {
        let cap = NonZeroUsize::new(max_singles).unwrap_or(NonZeroUsize::MIN);
        Self {
            shared: Arc::new(Mutex::new(Inner {
                generation: 0,
                packages: HashMap::new(),
                singles: LruCache::new(cap),
                queued_packages: Vec::new(),
                queued_functions: VecDeque::new(),
                closed: false,
                worker: None,
            })),
        }
    }

    /// The function stored under `key` (`pkg::fn`), if it was read on its own.
    pub fn get_package(&self, key: &str) -> Option<FunctionSignature> {
        match lock(&self.shared).singles.peek(key)? {
            SingleEntry::Ready(signature) => Some(signature.clone()),
            SingleEntry::Pending | SingleEntry::Failed(_) => None,
        }
    }

    /// Store a function under `key` (`pkg::fn`).
    pub fn insert_package(&self, key: String, signature: FunctionSignature) {
        lock(&self.shared)
            .singles
            .push(key, SingleEntry::Ready(signature));
    }

    /// The arguments of `package::function`, or of `package:::function` when
    /// `internal`. Never waits: an unknown function is queued for the worker.
    pub fn lookup(
        &self,
        library: &PackageLibrary,
        package: &str,
        function: &str,
        internal: bool,
    ) -> ArgumentLookup {
        let mut inner = lock(&self.shared);
        let exported_key = single_key(package, function, false);
        if let Some(SingleEntry::Ready(signature)) = inner.singles.peek(&exported_key) {
            return ArgumentLookup::Found(signature.clone());
        }
        match inner.packages.get(package) {
            Some(PackageEntry::Pending) => return ArgumentLookup::Pending,
            Some(PackageEntry::Failed(at)) if is_fresh(*at) => return ArgumentLookup::Missing,
            Some(PackageEntry::Ready(exports)) => match exports.functions.get(function) {
                Some(Some(range)) => {
                    return ArgumentLookup::Found(signature(
                        package,
                        function,
                        parse_formals_output(&exports.text[range.clone()]),
                    ));
                }
                None if !internal => return ArgumentLookup::Missing,
                Some(None) | None => {}
            },
            Some(PackageEntry::Failed(_)) | None => {
                // Asking R about a package that isn't installed costs a whole
                // process start, and names are half typed most of the time.
                if library.package_exists(package) {
                    self.enqueue_packages(&mut inner, library, [package.to_string()]);
                } else {
                    let failed = PackageEntry::Failed(Instant::now());
                    inner.packages.insert(package.to_string(), failed);
                }
                return match inner.packages.get(package) {
                    Some(PackageEntry::Pending) => ArgumentLookup::Pending,
                    _ => ArgumentLookup::Missing,
                };
            }
        }

        // An internal function or an active binding: read it alone.
        let key = single_key(package, function, internal);
        match inner.singles.peek(&key) {
            Some(SingleEntry::Ready(signature)) => ArgumentLookup::Found(signature.clone()),
            Some(SingleEntry::Pending) => ArgumentLookup::Pending,
            Some(SingleEntry::Failed(at)) if is_fresh(*at) => ArgumentLookup::Missing,
            Some(SingleEntry::Failed(_)) | None => {
                if !is_valid_r_identifier(function) || !is_valid_package_name(package) {
                    return ArgumentLookup::Missing;
                }
                if !self.ensure_worker(&mut inner, library) {
                    return ArgumentLookup::Missing;
                }
                inner.queued_functions.push_back(FunctionJob {
                    package: package.to_string(),
                    function: function.to_string(),
                    internal,
                });
                inner.singles.push(key, SingleEntry::Pending);
                ArgumentLookup::Pending
            }
        }
    }

    /// Read the exports of `packages` in the background. Packages already read,
    /// being read, or known to fail are skipped, so this is cheap to repeat.
    pub fn fetch(&self, library: &PackageLibrary, packages: impl IntoIterator<Item = String>) {
        self.enqueue_packages(&mut lock(&self.shared), library, packages);
    }

    /// Forget everything: `library` replaced the library the answers came from.
    ///
    /// Stops the running R process and reads the packages that were in use
    /// again, together with `packages`.
    pub fn library_changed(
        &self,
        library: &PackageLibrary,
        packages: impl IntoIterator<Item = String>,
    ) {
        let mut inner = lock(&self.shared);
        inner.stop_reading();
        inner.singles.clear();
        let held = std::mem::take(&mut inner.packages)
            .into_iter()
            .filter(|(_, entry)| !matches!(entry, PackageEntry::Failed(_)))
            .map(|(package, _)| package);
        self.enqueue_packages(&mut inner, library, held.chain(packages));
    }

    /// Stop the running R process and start no other: the server is shutting
    /// down. The client can keep the process open for a while after that.
    pub fn close(&self) {
        let mut inner = lock(&self.shared);
        inner.closed = true;
        inner.stop_reading();
    }

    /// Queue every package that has no usable entry, default packages first.
    fn enqueue_packages(
        &self,
        inner: &mut Inner,
        library: &PackageLibrary,
        packages: impl IntoIterator<Item = String>,
    ) {
        let mut wanted: Vec<String> = packages
            .into_iter()
            .filter(|package| {
                // The load_all() sentinel is not a valid name either.
                is_valid_package_name(package)
                    && match inner.packages.get(package) {
                        Some(PackageEntry::Failed(at)) => !is_fresh(*at),
                        Some(PackageEntry::Pending | PackageEntry::Ready(_)) => false,
                        None => true,
                    }
            })
            .collect();
        wanted.sort_unstable_by(|a, b| {
            let rank = |package: &str| (!library.is_base_package(package), package != "base");
            rank(a).cmp(&rank(b)).then_with(|| a.cmp(b))
        });
        wanted.dedup();
        if wanted.is_empty() || !self.ensure_worker(inner, library) {
            return;
        }
        for package in &wanted {
            inner
                .packages
                .insert(package.clone(), PackageEntry::Pending);
        }
        inner.queued_packages.extend(wanted);
    }

    /// Start the worker unless it is running. It can't take work before the
    /// caller releases the lock. Returns false when R or the async runtime is
    /// missing, which means nothing can be read.
    fn ensure_worker(&self, inner: &mut Inner, library: &PackageLibrary) -> bool {
        if inner.worker.as_ref().is_some_and(|w| !w.is_finished()) {
            return true;
        }
        if inner.closed {
            return false;
        }
        let (Some(r), Ok(runtime)) = (
            library.r_subprocess(),
            tokio::runtime::Handle::try_current(),
        ) else {
            return false;
        };
        // `R --vanilla` doesn't activate a project's renv library, so pass the
        // paths the package library already found.
        let r = r.clone().with_library_paths(library.lib_paths());
        let task = runtime.spawn(run_worker(Arc::clone(&self.shared), r, inner.generation));
        inner.worker = Some(task.abort_handle());
        true
    }
}

fn lock(shared: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

fn signature(package: &str, function: &str, parameters: Vec<ParameterInfo>) -> FunctionSignature {
    FunctionSignature {
        name: function.to_string(),
        parameters,
        source: SignatureSource::RSubprocess {
            package: Some(package.to_string()),
        },
    }
}

/// Work off the queue, one R process at a time, until it is empty.
async fn run_worker(shared: Arc<Mutex<Inner>>, r: RSubprocess, generation: u64) {
    loop {
        let work = {
            let mut inner = lock(&shared);
            if inner.generation != generation {
                return;
            }
            let Some(work) = inner.next_work() else {
                inner.worker = None;
                return;
            };
            work
        };
        match work {
            Work::Packages(batch) => read_packages(&shared, &r, generation, &batch).await,
            Work::Function(job) => read_function(&shared, &r, generation, job).await,
        }
    }
}

/// Read one function that the package batch can't answer.
async fn read_function(shared: &Mutex<Inner>, r: &RSubprocess, generation: u64, job: FunctionJob) {
    let FunctionJob {
        package,
        function,
        internal,
    } = job;
    let entry = match r
        .get_function_formals(&function, Some(&package), !internal)
        .await
    {
        Ok(parameters) => SingleEntry::Ready(signature(&package, &function, parameters)),
        Err(error) => {
            log::trace!("No arguments for {package}, {function}: {error}");
            SingleEntry::Failed(Instant::now())
        }
    };
    let mut inner = lock(shared);
    if inner.generation == generation {
        inner
            .singles
            .push(single_key(&package, &function, internal), entry);
    }
}

/// Read one batch of packages and publish each as soon as it is complete.
async fn read_packages(shared: &Mutex<Inner>, r: &RSubprocess, generation: u64, batch: &[String]) {
    let store = |package: String, entry: PackageEntry| {
        let mut inner = lock(shared);
        if inner.generation == generation {
            inner.packages.insert(package, entry);
        }
    };
    let mut reader = BatchReader::default();
    let run = async {
        let code = exported_arguments_code(&validate_and_join_package_names(batch)?);
        r.stream_r_code(&code, IDLE_TIMEOUT, |output| {
            reader.push(output, |package, exports| {
                store(
                    package,
                    match exports {
                        Ok(exports) => PackageEntry::Ready(exports),
                        Err(error) => {
                            log::trace!("Could not read a package's arguments: {error}");
                            PackageEntry::Failed(Instant::now())
                        }
                    },
                );
            })
        })
        .await
    };
    if let Err(error) = run.await {
        log::trace!("Reading arguments of {batch:?} stopped early: {error}");
    }

    let mut inner = lock(shared);
    if inner.generation != generation {
        return;
    }
    let mut unread: Vec<String> = batch
        .iter()
        .filter(|package| matches!(inner.packages.get(*package), Some(PackageEntry::Pending)))
        .cloned()
        .collect();
    // R stopped inside one package: give up on that one and read the rest
    // again. If it stopped outside every package, a retry would do the same.
    let culprit = reader.current.map(|current| current.package);
    if let Some(at) = unread.iter().position(|p| Some(p) == culprit.as_ref()) {
        let culprit = unread.remove(at);
        inner.queued_packages.splice(0..0, unread);
        unread = vec![culprit];
    }
    for package in unread {
        let failed = PackageEntry::Failed(Instant::now());
        inner.packages.insert(package, failed);
    }
}

/// R code that prints the arguments of every function the packages export.
///
/// Lines starting with `\001` are markers: `P` starts a package, `F` a
/// function, `A` names an export that is an active binding, and `E` ends the
/// package with an empty message or R's error. Lines after `F` hold one
/// argument each, exactly as [`RSubprocess::get_function_formals`] prints them.
/// Anything a package prints while loading comes before its first function and
/// is ignored. It may not end its last line, hence the line break before the
/// first function.
///
/// R flushes stdout after every write, so each package is written in one
/// piece. Don't assign `f[[n]]` to a variable: an argument without a default is
/// R's missing-argument symbol, and reading such a variable is an error.
fn exported_arguments_code(packages: &str) -> String {
    format!(
        r#"options(warn = -1)
for (p in c({packages})) {{
cat("\001P\t", p, "\n", sep = "")
m <- tryCatch({{
setTimeLimit(elapsed = {PACKAGE_TIME_LIMIT_SECS}, transient = TRUE)
ns <- asNamespace(p)
ex <- if (p != "base") getNamespaceInfo(ns, "exports")
o <- vapply(getNamespaceExports(ns), function(e) tryCatch({{
i <- if (is.null(ex)) e else ex[[e]]
w <- ns
while (!exists(i, envir = w, inherits = FALSE)) w <- parent.env(w)
if (bindingIsActive(as.name(i), w)) paste0("\001A\t", e, "\n") else {{
fn <- getExportedValue(p, e)
if (is.function(fn)) {{
f <- if (is.primitive(fn)) formals(args(fn)) else formals(fn)
paste(c("\001F\t", e, "\n", vapply(names(f), function(n) paste0(n, "\t", if (is.symbol(f[[n]]) && nchar(as.character(f[[n]])) == 0) "" else deparse(f[[n]], width.cutoff = 500)[1], "\n"), "")), collapse = "")
}} else "" }}
}}, error = function(e) ""), "")
cat(paste(c("\n", o), collapse = ""))
""
}}, error = function(e) paste("failed:", gsub("[[:cntrl:]]", " ", conditionMessage(e))))
cat("\001E\t", p, "\t", m, "\n", sep = "")
flush(stdout())
}}"#
    )
}

/// Splits the output of [`exported_arguments_code`] into packages as it
/// arrives, in pieces of any size.
#[derive(Default)]
struct BatchReader {
    /// The start of a line whose end has not arrived.
    partial: Vec<u8>,
    /// The package being read. Still set when R stopped inside a package.
    current: Option<PackageOutput>,
}

struct PackageOutput {
    package: String,
    exports: ExportedFunctions,
    function: Option<(Box<str>, usize)>,
}

impl PackageOutput {
    fn finish_function(&mut self) {
        if let Some((name, start)) = self.function.take() {
            let end = self.exports.text.len();
            self.exports.functions.insert(name, Some(start..end));
        }
    }
}

impl BatchReader {
    fn push(
        &mut self,
        output: &[u8],
        mut finished: impl FnMut(String, Result<ExportedFunctions, String>),
    ) -> anyhow::Result<()> {
        for piece in output.split_inclusive(|byte| *byte == b'\n') {
            self.partial.extend_from_slice(piece);
            let held = self.current.as_ref().map_or(0, |c| c.exports.text.len());
            if self.partial.len() + held > MAX_PACKAGE_OUTPUT {
                anyhow::bail!("R printed more than {MAX_PACKAGE_OUTPUT} bytes for one package");
            }
            if self.partial.ends_with(b"\n") {
                let line = std::mem::take(&mut self.partial);
                self.line(&String::from_utf8_lossy(&line), &mut finished);
            }
        }
        Ok(())
    }

    fn line(
        &mut self,
        line: &str,
        finished: &mut impl FnMut(String, Result<ExportedFunctions, String>),
    ) {
        let content = line.trim_end_matches(['\n', '\r']);
        if let Some(package) = content.strip_prefix("\u{1}P\t") {
            self.current = Some(PackageOutput {
                package: package.to_string(),
                exports: ExportedFunctions::default(),
                function: None,
            });
            return;
        }
        let Some(current) = self.current.as_mut() else {
            return;
        };
        if let Some(name) = content.strip_prefix("\u{1}F\t") {
            current.finish_function();
            current.function = Some((name.into(), current.exports.text.len()));
        } else if let Some(name) = content.strip_prefix("\u{1}A\t") {
            current.finish_function();
            current.exports.functions.insert(name.into(), None);
        } else if let Some(end) = content.strip_prefix("\u{1}E\t") {
            let error = match end.split_once('\t') {
                Some((package, error)) if package == current.package => error.to_string(),
                _ => return,
            };
            current.finish_function();
            if let Some(mut output) = self.current.take() {
                output.exports.text.shrink_to_fit();
                let result = if error.is_empty() {
                    Ok(output.exports)
                } else {
                    Err(format!("{}: {error}", output.package))
                };
                finished(output.package, result);
            }
        } else if current.function.is_some() {
            current.exports.text.push_str(line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type ReadPackage = (String, Result<ExportedFunctions, String>);

    /// Feed `output` in pieces; returns the finished packages and the name of
    /// the unfinished one.
    fn read(output: &[u8], piece: usize) -> (Vec<ReadPackage>, Option<String>) {
        let mut reader = BatchReader::default();
        let mut packages = Vec::new();
        for piece in output.chunks(piece) {
            reader
                .push(piece, |package, exports| packages.push((package, exports)))
                .unwrap();
        }
        (packages, reader.current.map(|current| current.package))
    }

    #[test]
    fn batch_output_is_read_in_pieces_of_any_size() {
        let output = "loading noise\n\u{1}P\tdemo\nHello from .onLoad\n\u{1}F\tplain\n\u{1}F\tfé\n\
                      x\t\nsep\t\", \"\n...\t\n\u{1}A\tlive\n\u{1}E\tdemo\t\n\
                      \u{1}P\tbroken\n\u{1}E\tbroken\tfailed: no such package\n\u{1}P\tcut\n\u{1}F\tf\nx\t";
        for piece in [1, 2, 7, 4096] {
            let (packages, unfinished) = read(output.as_bytes(), piece);
            assert_eq!(packages.len(), 2);
            let demo = packages[0].1.as_ref().unwrap();
            let arguments = |name: &str| {
                let range = demo.functions[name].clone().unwrap();
                parse_formals_output(&demo.text[range])
                    .iter()
                    .map(ParameterInfo::label)
                    .collect::<Vec<_>>()
            };
            assert_eq!(arguments("plain"), Vec::<String>::new());
            assert_eq!(arguments("fé"), ["x", "sep = \", \"", "..."]);
            assert!(demo.functions["live"].is_none());
            assert_eq!(packages[1].0, "broken");
            assert!(packages[1].1.is_err());
            assert_eq!(unfinished.as_deref(), Some("cut"), "piece size {piece}");
        }
    }

    #[test]
    fn endless_output_is_refused() {
        let mut reader = BatchReader::default();
        let noise = vec![b'x'; 1024 * 1024];
        let refused = (0..64).any(|_| reader.push(&noise, |_, _| {}).is_err());
        assert!(refused, "a line without an end must not grow forever");
    }

    #[test]
    fn functions_read_alone_are_bounded() {
        let cache = SignatureCache::new(2);
        for i in 0..3 {
            let name = format!("func_{i}");
            cache.insert_package(format!("pkg::{name}"), signature("pkg", &name, Vec::new()));
        }
        assert!(cache.get_package("pkg::func_0").is_none());
        assert_eq!(cache.get_package("pkg::func_2").unwrap().name, "func_2");
    }

    /// `(function, arguments)` for a lookup that must succeed.
    fn labels(lookup: &ArgumentLookup) -> Vec<String> {
        match lookup {
            ArgumentLookup::Found(signature) => signature
                .parameters
                .iter()
                .map(ParameterInfo::label)
                .collect(),
            other => panic!("expected arguments, got {other:?}"),
        }
    }

    /// Ask again until the background worker has an answer.
    async fn settle(
        cache: &SignatureCache,
        library: &PackageLibrary,
        package: &str,
        function: &str,
        internal: bool,
    ) -> ArgumentLookup {
        for _ in 0..1_500 {
            match cache.lookup(library, package, function, internal) {
                ArgumentLookup::Pending => tokio::time::sleep(Duration::from_millis(20)).await,
                answer => return answer,
            }
        }
        panic!("{package}::{function} stayed pending");
    }

    #[cfg(unix)]
    mod with_fake_r {
        use super::*;
        use std::path::Path;

        /// A stand-in for R that logs one line per run and answers for each
        /// package named in the query with `f(x)`. `case` adds shell `case`
        /// branches for packages that behave differently.
        fn library(dir: &Path, packages: &[&str], case: &str) -> PackageLibrary {
            use std::os::unix::fs::PermissionsExt;
            let script = dir.join("R");
            let lib = dir.join("lib");
            for package in packages {
                std::fs::create_dir_all(lib.join(package)).unwrap();
                let description = format!("Package: {package}\nVersion: 1.0\n");
                std::fs::write(lib.join(package).join("DESCRIPTION"), description).unwrap();
            }
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\necho \"$$ $R_LIBS\" >> '{log}'\n\
                     for p in {packages}; do\ncase \"$4\" in *\"\\\"$p\\\"\"*) ;; *) continue ;; esac\n\
                     printf '\\001P\\t%s\\n' $p\ncase $p in {case} esac\n\
                     printf '\\001F\\tf\\nx\\t\\n\\001E\\t%s\\t\\n' $p\ndone\n",
                    log = dir.join("runs").display(),
                    packages = packages.join(" "),
                ),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let mut library =
                PackageLibrary::with_subprocess(Some(RSubprocess::new_for_test(script)));
            library.add_library_paths(&[lib]);
            library
        }

        fn runs(dir: &Path) -> Vec<String> {
            let log = std::fs::read_to_string(dir.join("runs")).unwrap_or_default();
            log.lines().map(str::to_string).collect()
        }

        fn first_pid(dir: &Path) -> libc::pid_t {
            let runs = runs(dir);
            runs[0].split(' ').next().unwrap().parse().unwrap()
        }

        async fn wait_until_gone(pid: libc::pid_t) {
            for _ in 0..250 {
                // SAFETY: signal 0 only checks whether the process exists.
                if unsafe { libc::kill(pid, 0) } == -1 {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("the R process is still running");
        }

        /// The point of the cache: many functions, one R process, and nobody
        /// waits for it.
        #[tokio::test]
        async fn one_run_answers_for_every_function_of_every_package() {
            let dir = tempfile::tempdir().unwrap();
            let library = library(dir.path(), &["aa", "bb"], "*) sleep 1 ;;");
            let cache = SignatureCache::new(10);
            let start = Instant::now();
            cache.fetch(&library, ["aa".to_string(), "bb".to_string()]);
            for _ in 0..50 {
                assert!(matches!(
                    cache.lookup(&library, "bb", "f", false),
                    ArgumentLookup::Pending
                ));
            }
            assert!(
                start.elapsed() < Duration::from_millis(900),
                "a lookup waited for R"
            );
            assert_eq!(
                labels(&settle(&cache, &library, "bb", "f", false).await),
                ["x"]
            );
            assert_eq!(
                labels(&settle(&cache, &library, "aa", "f", false).await),
                ["x"]
            );
            let missing = settle(&cache, &library, "aa", "nope", false).await;
            assert!(matches!(missing, ArgumentLookup::Missing));
            cache.fetch(&library, ["aa".to_string()]);
            tokio::time::sleep(Duration::from_millis(200)).await;
            let runs = runs(dir.path());
            assert_eq!(runs.len(), 1, "{runs:?}");
            let lib = dir.path().join("lib");
            assert!(runs[0].ends_with(&lib.display().to_string()), "{runs:?}");
        }

        #[tokio::test]
        async fn a_package_that_ends_r_does_not_take_the_others_with_it() {
            let dir = tempfile::tempdir().unwrap();
            let library = library(dir.path(), &["aa", "bad", "zz"], "bad) kill -9 $$ ;;");
            let cache = SignatureCache::new(10);
            cache.fetch(&library, ["aa", "bad", "zz"].map(String::from));
            assert_eq!(
                labels(&settle(&cache, &library, "zz", "f", false).await),
                ["x"]
            );
            assert_eq!(
                labels(&settle(&cache, &library, "aa", "f", false).await),
                ["x"]
            );
            for _ in 0..20 {
                let failed = settle(&cache, &library, "bad", "f", false).await;
                assert!(matches!(failed, ArgumentLookup::Missing));
            }
            assert_eq!(runs(dir.path()).len(), 2, "the failure must be remembered");
        }

        #[tokio::test]
        async fn an_r_that_answers_nothing_fails_without_a_retry_loop() {
            let dir = tempfile::tempdir().unwrap();
            let library = library(dir.path(), &["aa"], "*) ;;");
            std::fs::write(
                dir.path().join("R"),
                format!(
                    "#!/bin/sh\necho run >> '{}'\nexit 1\n",
                    dir.path().join("runs").display()
                ),
            )
            .unwrap();
            let cache = SignatureCache::new(10);
            let answer = settle(&cache, &library, "aa", "f", false).await;
            assert!(matches!(answer, ArgumentLookup::Missing));
            assert_eq!(runs(dir.path()).len(), 1);
        }

        #[tokio::test]
        async fn a_package_that_is_not_installed_starts_no_r() {
            let dir = tempfile::tempdir().unwrap();
            let library = library(dir.path(), &["aa"], "*) ;;");
            let cache = SignatureCache::new(10);
            for package in ["nope", "__raven_load_all__", "x\"); q(\""] {
                let answer = cache.lookup(&library, package, "f", false);
                assert!(matches!(answer, ArgumentLookup::Missing), "{package}");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(runs(dir.path()).len(), 0);
        }

        /// An old answer must not survive a library change, whether it was
        /// stored before the change or arrives after it.
        #[tokio::test]
        async fn a_library_change_stops_r_and_drops_its_answers() {
            let dir = tempfile::tempdir().unwrap();
            let slow = library(dir.path(), &["aa"], "*) exec sleep 30 ;;");
            let cache = SignatureCache::new(10);
            cache.insert_package("aa::g".to_string(), signature("aa", "g", Vec::new()));
            cache.fetch(&slow, ["aa".to_string()]);
            while runs(dir.path()).is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let pid = first_pid(dir.path());

            let new_dir = tempfile::tempdir().unwrap();
            let new = library(new_dir.path(), &["aa"], "*) ;;");
            cache.library_changed(&new, []);
            assert!(cache.get_package("aa::g").is_none());
            // `aa` was in use, so it is read again without being asked for.
            assert_eq!(labels(&settle(&cache, &new, "aa", "f", false).await), ["x"]);
            assert_eq!(runs(new_dir.path()).len(), 1);
            wait_until_gone(pid).await;
        }

        /// After `shutdown` the client can take its time to close the pipe, and
        /// no R may run on until then.
        #[tokio::test]
        async fn closing_stops_r_for_good() {
            let dir = tempfile::tempdir().unwrap();
            let library = library(dir.path(), &["aa", "bb"], "*) exec sleep 30 ;;");
            let cache = SignatureCache::new(10);
            cache.fetch(&library, ["aa".to_string()]);
            while runs(dir.path()).is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let pid = first_pid(dir.path());
            cache.close();
            wait_until_gone(pid).await;
            for _ in 0..3 {
                let _ = cache.lookup(&library, "bb", "f", false);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(runs(dir.path()).len(), 1);
        }

        /// A restricted workspace reads arguments with the library's own R,
        /// which runs in a private directory and never activates renv.
        #[tokio::test]
        async fn a_restricted_workspace_reads_arguments_in_a_private_directory() {
            use crate::workspace_trust::{fake_r_calls, recording_fake_r};
            let workspace = tempfile::tempdir().unwrap();
            std::fs::create_dir(workspace.path().join("renv")).unwrap();
            std::fs::write(workspace.path().join("renv/activate.R"), "").unwrap();
            let tools = tempfile::tempdir().unwrap();
            let (r, log) = recording_fake_r(tools.path(), "/");
            let outcome = crate::package_library::build_package_library_tier1_only(
                Some(r),
                &[],
                Some(workspace.path().to_path_buf()),
                crate::workspace_trust::WorkspaceTrust::Restricted,
            )
            .await;
            std::fs::remove_file(&log).unwrap();
            let cache = SignatureCache::new(10);
            cache.fetch(&outcome.library, ["stats".to_string()]);
            let _ = settle(&cache, &outcome.library, "stats", "lm", false).await;
            let calls = fake_r_calls(&log);
            assert_eq!(calls.len(), 1, "{calls:?}");
            let (cwd, args) = &calls[0];
            assert!(args.starts_with("--vanilla "), "{args}");
            assert!(!args.contains("activate"), "{args}");
            let workspace = workspace.path().canonicalize().unwrap();
            assert!(!Path::new(cwd).starts_with(&workspace), "{cwd}");
        }
    }

    /// Install a package from `files` into `lib`.
    fn install(r: &RSubprocess, lib: &std::path::Path, name: &str, files: &[(&str, &str)]) {
        let source = tempfile::tempdir().unwrap();
        let root = source.path().join(name);
        std::fs::create_dir_all(root.join("R")).unwrap();
        let description = format!(
            "Package: {name}\nVersion: 1.0\nTitle: T\nDescription: D.\nLicense: GPL-3\nEncoding: UTF-8\n\
             Imports: methods\n"
        );
        std::fs::write(root.join("DESCRIPTION"), description).unwrap();
        for (path, text) in files {
            std::fs::write(root.join(path), text).unwrap();
        }
        let output = std::process::Command::new(r.r_path())
            .args([
                "CMD",
                "INSTALL",
                "--no-docs",
                "--no-byte-compile",
                "--no-test-load",
            ])
            .arg(format!("--library={}", lib.display()))
            .arg(&root)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{log}");
    }

    /// The batch must say what the one-function query says, for ordinary
    /// functions, primitives, S4 generics, re-exports and odd names alike. It
    /// must not run an active binding, and neither a package that fails to load
    /// nor one that prints half a line while it loads may hide the others.
    #[tokio::test]
    async fn the_batch_agrees_with_reading_functions_one_at_a_time() {
        let Some(r) = RSubprocess::new(None) else {
            eprintln!("skip: no R");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("lib");
        std::fs::create_dir(&lib).unwrap();
        let forced = dir.path().join("forced");
        install(
            &r,
            &lib,
            "ravendemo",
            &[
                (
                    "NAMESPACE",
                    "export(plain, quoted, \"odd name\", live, renamed)\nexportMethods(area)\n\
                     importFrom(utils, head)\nexport(head)\nimportFrom(methods, setGeneric)\n",
                ),
                (
                    "R/a.R",
                    &format!(
                        "plain <- function(x, ..., n = c(1, 2), f = function(a) a + 1) NULL\n\
                         quoted <- function(sep = \"\\t'\\\"(\", e = \"caf\\u00e9\") NULL\n\
                         `odd name` <- function(`my arg`, y) NULL\n\
                         renamed <- sum\nhidden <- function(secret = TRUE) NULL\n\
                         setGeneric(\"area\", function(shape, unit = \"m\") standardGeneric(\"area\"))\n\
                         .onLoad <- function(...) {{\n\
                         cat(\"loading ravendemo\\n\")\n\
                         makeActiveBinding(\"live\", function() {{ file.create(\"{}\"); function(now) NULL }}, topenv())\n}}\n",
                        // R reads a backslash in a Windows path as an escape.
                        forced.display().to_string().replace('\\', "/")
                    ),
                ),
            ],
        );
        install(
            &r,
            &lib,
            "ravenbroken",
            &[
                ("NAMESPACE", "export(f)\n"),
                (
                    "R/a.R",
                    "f <- function(x) x\n.onLoad <- function(...) stop(\"cannot load\")\n",
                ),
            ],
        );
        install(
            &r,
            &lib,
            "ravennoisy",
            &[
                ("NAMESPACE", "export(f, g)\n"),
                (
                    "R/a.R",
                    "f <- function(x) x\ng <- function(y) y\n\
                     .onLoad <- function(...) cat(\"half a line\")\n",
                ),
            ],
        );
        let mut library = PackageLibrary::with_subprocess(Some(r.clone()));
        library.add_library_paths(std::slice::from_ref(&lib));
        let _ = std::fs::remove_file(&forced);

        let cache = SignatureCache::new(50);
        cache.fetch(
            &library,
            [
                "ravenbroken",
                "ravennoisy",
                "ravendemo",
                "base",
                "stats",
                "methods",
            ]
            .map(String::from),
        );
        for (function, argument) in [("f", "x"), ("g", "y")] {
            let answer = settle(&cache, &library, "ravennoisy", function, false).await;
            assert_eq!(labels(&answer), [argument]);
        }
        let single = r.clone().with_library_paths(&[lib]);
        for (package, function) in [
            ("ravendemo", "plain"),
            ("ravendemo", "quoted"),
            ("ravendemo", "renamed"),
            ("ravendemo", "area"),
            ("ravendemo", "head"),
            ("base", "sum"),
            ("base", "switch"),
            ("base", "paste"),
            ("stats", "lm"),
            ("methods", "show"),
        ] {
            let expected: Vec<String> = single
                .get_function_formals(function, Some(package), true)
                .await
                .unwrap()
                .iter()
                .map(ParameterInfo::label)
                .collect();
            let answer = settle(&cache, &library, package, function, false).await;
            assert_eq!(labels(&answer), expected, "{package}::{function}");
        }
        let odd = settle(&cache, &library, "ravendemo", "odd name", false).await;
        assert_eq!(labels(&odd), ["my arg", "y"]);
        for (package, function) in [
            ("ravenbroken", "f"),
            ("ravendemo", "noise"),
            ("ravendemo", "hidden"),
        ] {
            let answer = settle(&cache, &library, package, function, false).await;
            assert!(
                matches!(answer, ArgumentLookup::Missing),
                "{package}::{function}"
            );
        }
        let hidden = settle(&cache, &library, "ravendemo", "hidden", true).await;
        assert_eq!(labels(&hidden), ["secret = TRUE"]);
        assert!(!forced.exists(), "the batch ran an active binding");
        let live = settle(&cache, &library, "ravendemo", "live", false).await;
        assert_eq!(labels(&live), ["now"]);
        assert!(forced.exists());
    }
}
