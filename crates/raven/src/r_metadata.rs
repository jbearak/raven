//! Facts about R packages, read from R's own files instead of asking R.
//!
//! When R installs a package it writes the answers to three of Raven's questions
//! into small files, and R itself answers from them:
//!
//! | Question | R's way of asking | Files |
//! |---|---|---|
//! | Datasets | `data(package = p)` | `Meta/data.rds` |
//! | Exports of an `exportPattern()` package | `getNamespaceExports(p)` | `Meta/nsInfo.rds`, `R/<p>.rdx`, `R/sysdata.rdx` |
//! | Objects in a project's `R/sysdata.rda` | `load()` | the file itself |
//!
//! Reading them takes a few milliseconds. Asking R takes 0.15 s or more per
//! call, and loads the package, its dependencies and their shared libraries.
//!
//! # Exports that only exist after loading
//!
//! `loadNamespace()` matches the patterns after the package has loaded, and
//! loading can create objects that no index lists. [`installed_exports`] says
//! [`Completeness::MayMissLoadTimeNames`] when it sees a way for that to happen:
//!
//! - an `.onLoad` hook, which can assign anything;
//! - `useDynLib(pkg, .registration = TRUE)`, which binds every routine the shared
//!   library registers (`fields` exports 19 of them);
//! - S4 metadata objects. Load actions (`.__A__`) run code; Rcpp modules use them
//!   to define classes (`raster` exports 4). For generics and method tables R
//!   applies rules of its own on top of the patterns.
//!
//! The caller then asks R, once per installed copy of the package: see
//! `r_answer_cache`. Two rarer cases are accepted as misses: a *dependency* whose
//! own load assigns into the package's namespace, and a user's load hook, which
//! `R --vanilla` doesn't run either.
//!
//! Every reader returns `None` when a file isn't in the form it expects. That
//! means "ask R", never "nothing there". The files are untrusted input; the
//! limits are in `r_serialize`.

use crate::r_serialize::{Data, Value, read_rds, saved_object_names};
use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::Path;

/// Largest metadata file read from an installed package, as stored. The largest
/// in a library of 625 packages is 30 KB.
const MAX_METADATA_BYTES: u64 = 16 * 1024 * 1024;
/// Largest metadata file once decompressed.
const MAX_METADATA_INFLATED: u64 = 64 * 1024 * 1024;
/// Largest `sysdata.rda` once decompressed. The data is streamed, so this bounds
/// time, not memory: about 8 s of bzip2, the slower format. R's own attempt is
/// stopped after 10 s.
const MAX_SAVED_DATA_INFLATED: u64 = 256 * 1024 * 1024;

/// Most `exportPattern()` patterns tried on a package's objects.
const MAX_PATTERNS: usize = 200;

/// Whether an export list read from files is the one R would report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Completeness {
    Complete,
    /// Every name is right, but loading the package may add more.
    MayMissLoadTimeNames,
}

/// The names in `data(package = )$results[, "Item"]` for an installed package,
/// from the index R reads for it.
pub(crate) fn dataset_items(pkg_dir: &Path) -> Option<Vec<String>> {
    let index = read_metadata(&pkg_dir.join("Meta").join("data.rds"))??;
    // A character matrix with columns item and title. Titles aren't used, so
    // one whose encoding is unknown does no harm.
    let Data::Strings(cells) = &index.data else {
        return None;
    };
    let [rows, 2] = index.dim[..] else {
        return None;
    };
    let rows = usize::try_from(rows).ok()?;
    if cells.len() != rows.checked_mul(2)? {
        return None;
    }
    cells[..rows].iter().cloned().collect()
}

/// The names `ls()` lists after `load()`ing a `save()` file, given its bytes.
pub(crate) fn saved_object_symbols(bytes: &[u8]) -> Option<BTreeSet<String>> {
    let names = saved_object_names(bytes, MAX_SAVED_DATA_INFLATED)?;
    Some(
        names
            .into_iter()
            .filter(|name| !name.starts_with('.'))
            .collect(),
    )
}

/// What `getNamespaceExports()` returns for an installed package, as far as its
/// files tell.
///
/// `base` has no namespace file and exports everything it defines, but its
/// primitives exist only inside the R executable, so it is never `Complete`.
pub(crate) fn installed_exports(name: &str, pkg_dir: &Path) -> Option<(Vec<String>, Completeness)> {
    let code_dir = pkg_dir.join("R");
    if name == "base" {
        let names = indexed_names(&code_dir.join("base.rdx"))??;
        return Some((names, Completeness::MayMissLoadTimeNames));
    }

    let namespace = read_metadata(&pkg_dir.join("Meta").join("nsInfo.rds"))??;
    let owned = |field: &str| -> Option<Vec<String>> {
        let strings = namespace.field(field)?.strings()?;
        Some(strings.into_iter().map(str::to_owned).collect())
    };
    let explicit = owned("exports")?;
    let patterns = owned("exportPatterns")?;

    // Objects the namespace holds once its code and sysdata are in place.
    let mut objects = match indexed_names(&code_dir.join(format!("{name}.rdx")))? {
        Some(names) if is_lazy_loader(&code_dir.join(name)) => names,
        // A package without R code: data or C++ headers only.
        None if !exists(&code_dir.join(name)) => Vec::new(),
        _ => return None,
    };
    if let Some(names) = indexed_names(&code_dir.join("sysdata.rdx"))? {
        objects.extend(names);
    }

    let mut completeness = Completeness::Complete;
    let runs_code_or_uses_s4 = |object: &String| {
        object == ".onLoad"
            || object.starts_with(".__A__")
            || object.starts_with(".__C__")
            || object.starts_with(".__T__")
    };
    if objects.iter().any(runs_code_or_uses_s4) {
        completeness = Completeness::MayMissLoadTimeNames;
    }
    let native = native_symbols(&namespace)?;
    if native.registers_unlisted {
        completeness = Completeness::MayMissLoadTimeNames;
    }
    objects.extend(native.names);

    let mut exports = explicit;
    if patterns.len() > MAX_PATTERNS {
        return None;
    }
    if !patterns.is_empty() {
        // R's regular expressions follow the session's locale for other text.
        if !objects.iter().all(|object| object.is_ascii()) {
            return None;
        }
        for pattern in &patterns {
            let pattern = translate_pattern(pattern)?;
            exports.extend(
                objects
                    .iter()
                    .filter(|object| pattern.is_match(object))
                    .cloned(),
            );
        }
    }
    exports.retain(|export| !NEVER_EXPORTED.contains(&export.as_str()));
    exports.sort_unstable();
    exports.dedup();
    Some((exports, completeness))
}

/// `loadNamespace()`'s stop list: names no pattern can export.
const NEVER_EXPORTED: &[&str] = &[
    ".__NAMESPACE__.",
    ".__S3MethodsTable__.",
    ".packageName",
    ".First.lib",
    ".onLoad",
    ".onAttach",
    ".conflicts.OK",
    ".noGenerics",
    ".__global__",
    ".__suppressForeign__",
];

/// Objects that `useDynLib()` directives put in the namespace.
struct NativeSymbols {
    names: Vec<String>,
    /// A directive also binds whatever the shared library registers.
    registers_unlisted: bool,
}

fn native_symbols(namespace: &Value) -> Option<NativeSymbols> {
    let mut symbols = NativeSymbols {
        names: Vec::new(),
        registers_unlisted: false,
    };
    // `useDynLib(alias = library)` binds `alias`. Unnamed entries are "".
    let libraries = namespace.field("dynlibs")?;
    libraries.strings()?;
    for alias in &libraries.names {
        let alias = alias.as_deref()?;
        if !alias.is_empty() {
            symbols.names.push(alias.to_owned());
        }
    }
    let routines = namespace.field("nativeRoutines")?;
    let directives = match &routines.data {
        Data::Null => return Some(symbols),
        Data::List(directives) => directives,
        _ => return None,
    };
    for directive in directives {
        let Data::Integers(registration) = &directive.field("useRegistration")?.data else {
            return None;
        };
        symbols.registers_unlisted |= registration.iter().any(|&flag| flag != 0);
        let listed = directive.field("symbolNames")?;
        if listed.strings()?.len() != listed.names.len() {
            return None;
        }
        for bound in &listed.names {
            symbols.names.push(bound.clone()?);
        }
    }
    Some(symbols)
}

fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Read a metadata file. The outer `None` is a file Raven can't read, the inner
/// one a file that isn't there.
fn read_metadata(path: &Path) -> Option<Option<Value>> {
    match crate::bounded_read::read_regular_file_with_cap(path, MAX_METADATA_BYTES) {
        Ok(bytes) => Some(Some(read_rds(&bytes, MAX_METADATA_INFLATED)?)),
        Err(error) if error.kind() == ErrorKind::NotFound => Some(None),
        Err(_) => None,
    }
}

/// The object names in a lazy-load index, the `.rdx` file. The inner `None` is a
/// missing file.
fn indexed_names(path: &Path) -> Option<Option<Vec<String>>> {
    let Some(index) = read_metadata(path)? else {
        return Some(None);
    };
    let variables = index.field("variables")?;
    let Data::List(entries) = &variables.data else {
        return None;
    };
    if entries.len() != variables.names.len() {
        return None;
    }
    variables
        .names
        .iter()
        .cloned()
        .collect::<Option<_>>()
        .map(Some)
}

/// Whether a package's code file is the stub that fills the namespace from the
/// lazy-load index and does nothing else.
///
/// R copies the stub from `share/R/nspackloader.R`, unchanged since 2012. A
/// package installed without lazy loading has its source there instead.
fn is_lazy_loader(path: &Path) -> bool {
    const LOADER: &str = r#"local({
    info <- loadingNamespaceInfo()
    pkg <- info$pkgname
    ns <- .getNamespace(as.name(pkg))
    if (is.null(ns))
        stop("cannot find namespace environment for ", pkg, domain = NA);
    dbbase <- file.path(info$libname, pkg, "R", pkg)
    lazyLoad(dbbase, ns, filter = function(n) n != ".__NAMESPACE__.")
})"#;
    let Ok(bytes) = crate::bounded_read::read_regular_file_with_cap(path, 64 * 1024) else {
        return false;
    };
    let code = |text: &str| -> Vec<String> {
        text.lines()
            .map(|line| line.trim().to_owned())
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect()
    };
    std::str::from_utf8(&bytes).is_ok_and(|text| code(text) == code(LOADER))
}

/// Translate an `exportPattern()` for use on ASCII names, or `None` when it uses
/// anything beyond a small set of constructs.
///
/// R matches with TRE's POSIX extended syntax, which differs from the `regex`
/// crate's in ways that change results without an error: a backslash inside
/// brackets is an ordinary character, `&&` and `--` there have no meaning, and
/// `\<` is a word boundary. So only constructs known to agree are translated, and
/// every literal is written out so the crate can't read it as syntax.
fn translate_pattern(pattern: &str) -> Option<regex::Regex> {
    const LONGEST: usize = 1_000;
    if pattern.len() > LONGEST {
        return None;
    }
    let mut out = String::new();
    let mut chars = pattern.chars().peekable();
    // Whether a repetition operator may follow.
    let mut repeatable = false;
    while let Some(c) = chars.next() {
        repeatable = match c {
            '^' | '$' | '|' | '(' => {
                out.push(c);
                false
            }
            ')' | '.' => {
                out.push(c);
                true
            }
            '*' | '+' | '?' if repeatable => {
                out.push(c);
                false
            }
            '[' => {
                translate_brackets(&mut chars, &mut out)?;
                true
            }
            '\\' => {
                let escaped = chars
                    .next()
                    .filter(|c| r".\_-%[](){}^$*+?|/".contains(*c))?;
                push_literal(&mut out, escaped);
                true
            }
            '*' | '+' | '?' | '{' | '}' | ']' => return None,
            c if c.is_ascii_graphic() || c == ' ' => {
                push_literal(&mut out, c);
                true
            }
            _ => return None,
        };
    }
    regex::Regex::new(&out).ok()
}

fn push_literal(out: &mut String, c: char) {
    use std::fmt::Write;
    let _ = write!(out, r"\x{{{:x}}}", u32::from(c));
}

/// Translate a bracket expression whose `[` has been read.
fn translate_brackets(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    out: &mut String,
) -> Option<()> {
    const CLASSES: &[&str] = &[
        "alnum", "alpha", "blank", "cntrl", "digit", "graph", "lower", "print", "punct", "space",
        "upper", "xdigit",
    ];
    out.push('[');
    if chars.next_if_eq(&'^').is_some() {
        out.push('^');
    }
    let mut first = true;
    loop {
        let c = chars.next()?;
        if c == ']' && !first {
            out.push(']');
            return Some(());
        }
        first = false;
        if !c.is_ascii() {
            return None;
        }
        if c == '[' && matches!(chars.peek(), Some(':' | '.' | '=')) {
            if chars.next() != Some(':') {
                return None;
            }
            let mut class = String::new();
            while let Some(letter) = chars.next_if(char::is_ascii_lowercase) {
                class.push(letter);
            }
            if chars.next() != Some(':')
                || chars.next() != Some(']')
                || !CLASSES.contains(&class.as_str())
            {
                return None;
            }
            out.push_str(&format!("[:{class}:]"));
            continue;
        }
        push_literal(out, c);
        // A `-` before the closing bracket is itself.
        let mut ahead = chars.clone();
        if ahead.next() == Some('-') && ahead.peek().is_some_and(|&next| next != ']') {
            chars.next();
            let last = chars.next()?;
            if !last.is_ascii() || last < c || last == '[' {
                return None;
            }
            out.push('-');
            push_literal(out, last);
        }
    }
}

#[cfg(test)]
#[path = "r_metadata_tests.rs"]
pub(crate) mod tests;
