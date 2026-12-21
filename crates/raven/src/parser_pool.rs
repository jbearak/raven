//
// parser_pool.rs
//
// Budgeted R parsing for production code, and a thread-local parser pool
// for tests and benches
//

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ops::ControlFlow;
use tree_sitter::{ParseOptions, ParseState, Parser, Tree};

thread_local! {
    #[cfg(test)]
    pub(crate) static PARSE_COUNT: Cell<usize> = const { Cell::new(0) };

    static PARSER: RefCell<Parser> = RefCell::new({
        let mut parser = Parser::new();
        parser.set_language(&tree_sitter_r::LANGUAGE.into())
            .expect("Failed to set R language");
        parser
    });
}

/// Execute a function with a thread-local parser instance.
/// The parser is reused across calls on the same thread.
/// Production analysis must use `parse_r` so the tree is depth-checked.
pub fn with_parser<F, R>(f: F) -> R
where
    F: FnOnce(&mut Parser) -> R,
{
    PARSER.with(|parser| f(&mut parser.borrow_mut()))
}

/// Why a file is not analysed. Each variant's `depth` and `limit` are in
/// its own unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NestingError {
    /// The syntax tree is deeper than `analysis_stack::nesting_limit()`
    /// levels; see [`check_depth`].
    Tree { depth: usize, limit: usize },
    /// Brackets nest deeper than tree-sitter-r can parse, so the text was
    /// never parsed; see [`check_brackets`].
    Brackets { depth: usize, limit: usize },
    /// Parsing the `bytes` bytes of text took more work than its budget
    /// allows, so the parse was stopped (see [`parse_within_budget`]), or
    /// would have, rereading the text at raw strings with no terminator, so
    /// it never started (see [`check_raw_strings`]).
    Work { bytes: usize },
}

impl NestingError {
    /// The measurement in parentheses after the message, shared by the
    /// diagnostic and `raven graph`'s warning.
    pub(crate) fn detail(&self) -> String {
        match self {
            Self::Tree { depth, limit } => format!("depth {depth}, limit {limit}"),
            Self::Brackets { depth, limit } => {
                format!("brackets nested {depth} deep, limit {limit}")
            }
            Self::Work { bytes } => {
                format!("parse work over the limit for a file of {bytes} bytes")
            }
        }
    }
}

impl std::fmt::Display for NestingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let problem = match self {
            Self::Tree { .. } | Self::Brackets { .. } => "nested too deeply to analyze",
            Self::Work { .. } => "too costly to parse",
        };
        write!(f, "File is {problem} ({})", self.detail())
    }
}

/// Parse R for analysis, including stand-alone snippets and closed files.
pub(crate) fn parse_r(text: &str) -> Result<Tree, NestingError> {
    parse_r_with_old_tree(text, None)
}

pub(crate) fn parse_r_with_old_tree(
    text: &str,
    old_tree: Option<&Tree>,
) -> Result<Tree, NestingError> {
    check_depth(parse_within_budget(text, old_tree)?)
}

/// Parse R `text` with a parser of its own, refusing what the parser cannot
/// finish in bounded time: brackets nested past [`MAX_OPEN_BRACKETS`]
/// ([`check_brackets`]), raw strings with no terminator that the scanner
/// would reread past [`raw_string_budget`] ([`check_raw_strings`]), and any
/// parse that outgrows [`work_budget`].
///
/// After a syntax error, tree-sitter-r can skip a closer without popping its
/// opener, so text whose every line nests one bracket deep can still fill the
/// parser's bracket stack, which the pre-scan cannot see. Error recovery past
/// that is quadratic: `f(if)` repeated 16,000 times took 7 seconds to parse
/// in a release build, and `raven check`, which parses a file several times,
/// 44. Each step of that recovery copies the children of an ever larger error
/// node into a new one, and counts as a single operation, so tree-sitter's
/// operation count, which its progress callback reports in steps of 100,
/// grows only linearly. The bytes those copies reallocate grow with the real
/// cost. The budget is on those bytes, counted by the allocator
/// [`install_allocation_counter`] installs, so the cutoff does not depend on
/// the machine or its load.
///
/// Nor does it depend on what the thread parsed before. A parser keeps the
/// arrays it grew, and a reused one reallocates less for the same text. For
/// `f(if)` repeated 1,798 times, a reused parser stayed under the budget at
/// every progress checkpoint (where the budget is checked), while a new one
/// passed it. So each budgeted parse gets a new parser, at a cost
/// too small to show in the parse or on-type indentation benchmarks, and a
/// given text and old tree always count the same.
pub(crate) fn parse_within_budget(
    text: &str,
    old_tree: Option<&Tree>,
) -> Result<Tree, NestingError> {
    #[cfg(test)]
    PARSE_COUNT.set(PARSE_COUNT.get() + 1);
    check_brackets(text)?;
    check_raw_strings(text)?;
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_r::LANGUAGE.into())
        .expect("tree-sitter-r's language matches the tree-sitter library");
    let budget = work_budget(text.len());
    let start = reallocated();
    let mut over_budget = |_: &ParseState| {
        if reallocated().wrapping_sub(start) > budget {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    let bytes = text.as_bytes();
    let tree = parser.parse_with_options(
        &mut |offset, _| bytes.get(offset..).unwrap_or_default(),
        old_tree,
        Some(ParseOptions::new().progress_callback(&mut over_budget)),
    );
    // A stopped parse stays pending in the parser, which is dropped here.
    tree.ok_or(NestingError::Work { bytes: text.len() })
}

/// Bytes [`REALLOCATED`] may grow by while parsing `len` bytes of R: 4 MiB,
/// plus 4,096 per byte of text.
///
/// Ordinary R counts at most 1.1 bytes per byte of text in files above 2 KB,
/// and at most 14 with an unclosed bracket or quote typed in: every R file in
/// the repository's corpora and in the sources of mgcv, data.table, survival,
/// Matrix, ggplot2, dplyr, shiny, and other CRAN packages, and the largest of
/// them with such an edit. A call with 400,000 arguments counts 1.3. The
/// most measured is 170, for 200,000 lines of `x <- )`, a syntax error on
/// every line. Quadratic recovery passes 4,096 bytes per byte early: the
/// parse of `f(if)` repeated 16,000 times is stopped after about 0.2
/// seconds, and of `x <- f(})` on 16,000 lines after about 0.5, where they
/// took 7 and 2 seconds to finish.
/// `ordinary_code_parses_identically_far_inside_the_work_budget` holds the
/// corpus and the dense shapes to an eighth of this.
fn work_budget(len: usize) -> u64 {
    const BASE: u64 = 4 << 20;
    const PER_BYTE: u64 = 4096;
    BASE.saturating_add(PER_BYTE.saturating_mul(len as u64))
}

thread_local! {
    /// Bytes tree-sitter has reallocated on this thread, in blocks of at
    /// least [`COUNTED_FROM`] bytes, through the `realloc`
    /// [`install_allocation_counter`] installs. Only differences are read,
    /// so it never needs resetting. Const-initialized and without a
    /// destructor, so the allocator can read it at any point in a thread's
    /// life.
    static REALLOCATED: Cell<u64> = const { Cell::new(0) };
}

fn reallocated() -> u64 {
    REALLOCATED.with(Cell::get)
}

/// The smallest reallocation [`REALLOCATED`] counts.
///
/// tree-sitter builds a node's child list by growing an array, then grows it
/// once more to hold the node itself, all with `realloc`. Runaway recovery
/// shows as ever larger such arrays. Ordinary nodes have a few children each,
/// since tree-sitter balances long repetitions into trees, so their arrays are
/// small. Counting only large ones leaves ordinary R near zero and spares
/// nearly every reallocation the thread-local update.
const COUNTED_FROM: usize = 256;

/// tree-sitter's `realloc`, counting into [`REALLOCATED`].
///
/// Only `realloc` is replaced: wrapping `malloc` as well cost on-type
/// indentation 1% of its time, an extra call on each of the 55,000
/// allocations one reparse of a 10,000-line file makes, and counted nothing
/// the budget needs.
unsafe extern "C" fn counting_realloc(ptr: *mut c_void, size: usize) -> *mut c_void {
    unsafe extern "C" {
        fn realloc(ptr: *mut c_void, size: usize) -> *mut c_void;
    }
    if size >= COUNTED_FROM {
        REALLOCATED.with(|total| total.set(total.get().wrapping_add(size as u64)));
    }
    // SAFETY: tree-sitter passes a block from the C runtime's allocator,
    // which `realloc` may resize.
    let resized = unsafe { realloc(ptr, size) };
    // tree-sitter's default `realloc` aborts when the C runtime's fails, and
    // the parser relies on that.
    if resized.is_null() && size > 0 {
        std::process::abort();
    }
    resized
}

/// Route tree-sitter's reallocations through the counter that
/// `parse_within_budget` reads. The wrapper calls the C runtime's `realloc`,
/// which tree-sitter's default calls too, and every other allocator function
/// stays the default, so blocks allocated before the switch are resized and
/// freed correctly after it.
///
/// tree-sitter keeps the allocator in process-wide function pointers that
/// every thread reads without synchronization, and the binding writes its
/// own copy of `free` to a `static mut`. Writing them while another thread
/// is inside tree-sitter would be a data race, so they are written once, by
/// [`INSTALL_ALLOCATION_COUNTER`], as the process starts: before `main`, and
/// so before any thread the server, a test harness, or a bench starts. That
/// covers every executable linking this crate, whatever constructs its
/// parsers and queries.
extern "C" fn install_allocation_counter() {
    // SAFETY: the process has one thread, and the defaults stay for
    // `malloc`, `calloc`, and `free`. The new `realloc` resizes blocks with
    // the C runtime's `realloc`, as the default does, so every block is
    // resized and freed by the heap it came from.
    unsafe {
        tree_sitter::set_allocator(None, None, Some(counting_realloc), None);
    }
}

/// Runs [`install_allocation_counter`] as the process starts, from the
/// platform's initializer list: `.init_array` on ELF, `__mod_init_func` on
/// Apple platforms, and the C runtime's `.CRT$XCU` on Windows. `#[used]`
/// keeps it in every binary that links this crate.
/// `parse_past_its_work_budget_is_stopped` fails in a test binary without it,
/// and `parse_past_its_work_budget_is_stopped_quickly` in `raven` itself.
#[used]
#[cfg_attr(
    all(unix, not(target_vendor = "apple")),
    unsafe(link_section = ".init_array")
)]
#[cfg_attr(
    target_vendor = "apple",
    unsafe(link_section = "__DATA,__mod_init_func")
)]
#[cfg_attr(windows, unsafe(link_section = ".CRT$XCU"))]
static INSTALL_ALLOCATION_COUNTER: extern "C" fn() = install_allocation_counter;

#[cfg(not(any(unix, windows)))]
compile_error!("the parse work budget needs a process-start initializer on this platform");

/// Reject the tree before even the first package or metadata walk. Count
/// edges from the root, including anonymous tokens and recovery nodes.
pub(crate) fn check_depth(tree: Tree) -> Result<Tree, NestingError> {
    let limit = crate::analysis_stack::nesting_limit();
    match walk_depth(&tree, limit).over_limit {
        Some(depth) => Err(NestingError::Tree { depth, limit }),
        None => Ok(tree),
    }
}

/// How many brackets tree-sitter-r can hold open at once. Its external
/// scanner keeps one stack, shared by `(`, `{`, `[`, and `[[`, in the
/// 1024-byte state buffer tree-sitter serializes
/// (`TREE_SITTER_SERIALIZATION_BUFFER_SIZE`), and fails every opener past it.
/// A test pins this against the grammar.
pub(crate) const MAX_OPEN_BRACKETS: usize = 1024;

/// Refuse `text` before parsing when its brackets nest deeper than
/// [`MAX_OPEN_BRACKETS`].
///
/// tree-sitter-r cannot parse such text: every opener past the limit is a
/// syntax error. Error recovery from it is quadratic for nested calls: 16,000
/// nested `f(` took 18 seconds to parse in a release build, and a language
/// server parsing that file answered nothing else meanwhile. So no such file
/// reaches the parser. It is not valid R either, since R's own parser stops at
/// 50 nested brackets.
///
/// The text is read twice, once with raw strings ([`bracket_depth`]) and
/// once without, and the deeper reading counts. Whether `r"` opens a raw
/// string depends on the grammar's context (in a formal list, `r` is a
/// parameter name), and a raw string read where the parser reads none can
/// hide every bracket after it. Text must mislead both readings to get past
/// the check. The cost is an over-count: a real raw string holding its own
/// quote can expose the brackets after it to the second reading, up to the
/// next quote, or swap strings and code there for the rest of the file.
/// Refusal still needs more than 1,024 unbalanced openers in that exposed
/// text, which ordinary code does not hold.
/// Text where no `r` that can start a token comes right before a quote is
/// read once, since both readings of it agree (see [`may_hold_raw_string`]).
///
/// The limit is independent of [`check_depth`]'s, which counts tree levels.
/// Before this check, such a file was analysed as a cascade of syntax errors,
/// one for each opener past the limit.
pub(crate) fn check_brackets(text: &str) -> Result<(), NestingError> {
    // An editor buffer can keep a leading BOM; the parser skips it, so a raw
    // string right after it must still be read as one.
    let text = crate::utf16::strip_leading_bom_for_scan(text);
    let no_raw_strings = bracket_scan(text, Lexing::NoRawStrings).deepest;
    let depth = if may_hold_raw_string(text) {
        bracket_depth(text).max(no_raw_strings)
    } else {
        no_raw_strings
    };
    if depth > MAX_OPEN_BRACKETS {
        return Err(NestingError::Brackets {
            depth,
            limit: MAX_OPEN_BRACKETS,
        });
    }
    Ok(())
}

/// Refuse `text` before parsing when tree-sitter-r's scanner would spend
/// more than [`raw_string_budget`] rereading it at raw strings with no
/// terminator.
///
/// At every `r"(`, `R'[`, `r"-{`, and the like where the parser tries a raw
/// string, the scanner reads ahead to the end of the text for the terminator.
/// With none, it fails, and the parser reads `r` and an ordinary string, so
/// each such opener costs a read of the rest of the file, and thousands of
/// them make the parse quadratic. The scanner allocates nothing, so
/// [`work_budget`] never sees this.
///
/// Where the parser tries a raw string depends on context that no pre-scan
/// models exactly: in a formal list `r` is a parameter name, after a number
/// `r` starts a new token, and a misread quote swaps strings and code. So
/// openers are counted wherever they are, inside strings, comments, and
/// closed raw strings too, except where the lexer reads the `r` as part of
/// an identifier ([`may_start_token`]). That over-counts only openers with no
/// terminator anywhere after them, which ordinary code does not hold in
/// numbers that matter.
pub(crate) fn check_raw_strings(text: &str) -> Result<(), NestingError> {
    if unterminated_raw_string_reread(text) > raw_string_budget(text.len()) {
        return Err(NestingError::Work { bytes: text.len() });
    }
    Ok(())
}

/// The bytes after every raw-string opener in `text` that has no terminator
/// after it, wherever the opener is, unless its `r` is inside an identifier.
///
/// An opener has a terminator after it exactly when the last terminator of
/// its kind (quote, closing bracket, and dash count) starts at or after its
/// body. One pass over the quotes finds each kind's last terminator
/// ([`last_terminators`]), and one more over the quotes finds the openers,
/// so the count is linear in the length of the text. Text with no opener
/// skips the first pass.
///
/// [`Opener::scanned`] takes any character whose code point ends in the byte
/// of `"` or `'` as the quote. Its UTF-8 encoding then ends in `0xA2` or
/// `0xA7`, so the openers are found at those bytes too, when they end a
/// character. Starting from the quotes, rather than from every `r`, took a
/// third of the time on mgcv's sources.
fn unterminated_raw_string_reread(text: &str) -> u64 {
    let bytes = text.as_bytes();
    let before_ascii_quotes =
        memchr::memchr2_iter(b'"', b'\'', bytes).map(|quote| quote.checked_sub(1));
    let before_other_quotes = memchr::memchr2_iter(0xA2, 0xA7, bytes)
        .filter(|&last| bytes.get(last + 1).is_none_or(|&next| next & 0xC0 != 0x80))
        .map(|last| {
            let lead = (0..last)
                .rev()
                .take(3)
                .find(|&at| bytes[at] & 0xC0 != 0x80)?;
            lead.checked_sub(1)
        });
    let mut last = None;
    let mut reread = 0u64;
    for start in before_ascii_quotes.chain(before_other_quotes).flatten() {
        if !matches!(bytes[start], b'r' | b'R') {
            continue;
        }
        let Some(opener) = Opener::scanned(text, start) else {
            continue;
        };
        if !may_start_token(text, start) {
            continue;
        }
        let last = last.get_or_insert_with(|| last_terminators(bytes));
        if last
            .get(&opener.key)
            .is_none_or(|&closer| closer < opener.body)
        {
            reread = reread.saturating_add((bytes.len() - opener.body) as u64);
        }
    }
    reread
}

/// Where the last terminator of each kind starts in `bytes`, by its
/// `(quote, closing bracket, dashes)`.
///
/// A quote ends at most one kind of terminator: the closing bracket must sit
/// right before the dashes that run back from the quote, all of them. Each
/// quote walks back over its own run of dashes only, so this is one pass.
fn last_terminators(bytes: &[u8]) -> std::collections::HashMap<(u8, u8, usize), usize> {
    let mut last = std::collections::HashMap::new();
    for quote in memchr::memchr2_iter(b'"', b'\'', bytes) {
        let dashes = bytes[..quote]
            .iter()
            .rev()
            .take_while(|&&byte| byte == b'-')
            .count();
        let Some(closer) = quote.checked_sub(dashes + 1) else {
            continue;
        };
        if matches!(bytes[closer], b')' | b']' | b'}') {
            last.insert((bytes[quote], bytes[closer], dashes), closer);
        }
    }
    last
}

/// Whether tree-sitter-r can start a token at the `r` at `at`, as it must for
/// its scanner to try a raw string there.
///
/// An `r` right after a character that continues an identifier (a letter,
/// digit, `.`, `_`, or [`trusted_identifier_char`]) continues the word before
/// it, and the lexer reads an identifier to the end of its word, `r`
/// included. Two tokens end inside a word, though, and leave the `r` to start
/// one. A number ends where its pattern does, so `1r`, `1e5r`, and `0x1Fr`
/// split before the `r`, while `10yr` and `1Lr` read `yr` and `Lr` as
/// identifiers. And the scanner reads `else` without looking past it, so
/// after `if (a) b`, `elser` splits too. So the word is read as those tokens
/// from its start ([`tokens_reach_the_end`]). A word after `+` or `-` may be
/// the end of an exponent, as `5` is in `1e+5`, so it is also read with its
/// leading digits skipped.
///
/// The word starts after a character that continues no identifier, or one
/// this does not trust, so it may start inside an identifier. That
/// identifier then runs on through the word, `r` included, so reading the
/// word from where it starts here errs only toward counting.
///
/// The walk back to the word's start stops after [`MAX_WORD_CHARS`]
/// characters, and an `r` after a longer word is counted. Many trusted
/// letters, as `Т` and `Ш`, also open a raw string, so in `rТШ` repeated
/// every `r` is an opener, and walking each back to the start of the text
/// made the count quadratic: 400 KB took 16 seconds. Reading the word from
/// partway through instead could start inside a number, as at `e5` in
/// `12345e5`, read an identifier, and miss the opener.
fn may_start_token(text: &str, at: usize) -> bool {
    let mut start = at;
    for (walked, (index, character)) in text[..at].char_indices().rev().enumerate() {
        if !identifier_char(character) {
            break;
        }
        if walked == MAX_WORD_CHARS {
            return true;
        }
        start = index;
    }
    let word = &text[start..at];
    let exponent_digits = word.bytes().take_while(u8::is_ascii_digit).count();
    tokens_reach_the_end(word, 0)
        || (start > 0
            && matches!(text.as_bytes()[start - 1], b'+' | b'-')
            && tokens_reach_the_end(word, exponent_digits))
}

/// The longest word before an `r` that [`may_start_token`] reads; an `r`
/// after a longer one is counted.
const MAX_WORD_CHARS: usize = 256;

/// Whether `word`, read from `at` as numbers and `else`s, ends a token
/// exactly at its end, so an `r` after it starts one.
///
/// An identifier starts with a letter, `_`, or `.`, and runs to the end of
/// the word and past it. Only `.` before a character that continues an
/// identifier but cannot start one, as a combining accent cannot, ends
/// sooner, and the accent then starts no token, so the `r` may: counted.
fn tokens_reach_the_end(word: &str, mut at: usize) -> bool {
    while at < word.len() {
        let rest = &word[at..];
        if rest.starts_with("else") {
            at += 4;
        } else if let Some(len) = number_len(rest.as_bytes()) {
            at += len;
        } else {
            let mut characters = rest.chars();
            return match characters.next() {
                Some('.') => characters
                    .next()
                    .is_some_and(|next| !(identifier_start(next) || matches!(next, '.' | '_'))),
                Some(first) => !(identifier_start(first) || first == '_'),
                None => true,
            };
        }
    }
    true
}

/// Whether tree-sitter-r's lexer reads `character` inside an identifier:
/// `\p{XID_Continue}` or `.`, ASCII or [`trusted_identifier_char`].
fn identifier_char(character: char) -> bool {
    if character.is_ascii() {
        character.is_ascii_alphanumeric() || matches!(character, '.' | '_')
    } else {
        trusted_identifier_char(character) && unicode_ident::is_xid_continue(character)
    }
}

/// Whether tree-sitter-r's lexer starts an identifier at `character`, as
/// `\p{XID_Start}`, ASCII or [`trusted_identifier_char`].
fn identifier_start(character: char) -> bool {
    if character.is_ascii() {
        character.is_ascii_alphabetic()
    } else {
        trusted_identifier_char(character) && unicode_ident::is_xid_start(character)
    }
}

/// Whether `unicode_ident`'s identifier tables agree with tree-sitter-r's on
/// `character`. tree-sitter-r's were generated from an older Unicode than
/// `unicode_ident`'s, and lack every character added since, as `U+088F`, so
/// an `r` after one of those starts a token. The two agree below `U+0870`
/// (Latin, Greek, Cyrillic, Armenian, Hebrew, Arabic, and Syriac letters)
/// except at [`NEWER_IDENTIFIER_CHARS`]. An `r` after any other character is
/// counted, as one after any character that cannot end an identifier is.
/// `identifier_tables_agree_with_the_lexer` checks the agreement.
fn trusted_identifier_char(character: char) -> bool {
    character < '\u{870}' && !NEWER_IDENTIFIER_CHARS.contains(&character)
}

/// Identifier characters below `U+0870` that Unicode added after the version
/// tree-sitter-r's tables come from (Unicode 17: Armenian `U+0558`,
/// `U+058B`, `U+058C`; Hebrew `U+05C8`, `U+05C9`).
const NEWER_IDENTIFIER_CHARS: [char; 5] = ['\u{558}', '\u{58B}', '\u{58C}', '\u{5C8}', '\u{5C9}'];

/// The length of the number tree-sitter-r's lexer reads at the start of
/// `word`, if one starts there: `_hex_literal` or `_number_literal` in its
/// grammar, without the exponent signs, which a word cannot hold.
fn number_len(word: &[u8]) -> Option<usize> {
    let run = |from: usize, hex: bool| {
        word.get(from..).map_or(0, |rest| {
            rest.iter()
                .take_while(|byte| {
                    if hex {
                        byte.is_ascii_hexdigit()
                    } else {
                        byte.is_ascii_digit()
                    }
                })
                .count()
        })
    };
    if word.len() > 1 && word[0] == b'0' && matches!(word[1], b'x' | b'X') {
        let whole = run(2, true);
        let mut len = 2 + whole;
        if word.get(len) == Some(&b'.') {
            len += 1 + run(len + 1, true);
        }
        if len > 2 {
            if matches!(word.get(len), Some(b'p' | b'P')) && run(len + 1, false) > 0 {
                len += 1 + run(len + 1, false);
            }
            return Some(len);
        }
        // `0x` with nothing after it is the number `0` and the word `x…`.
    }
    let whole = run(0, false);
    let mut len = if whole > 0 {
        let mut len = whole;
        if word.get(len) == Some(&b'.') {
            len += 1 + run(len + 1, false);
        }
        len
    } else if word.first() == Some(&b'.') && run(1, false) > 0 {
        1 + run(1, false)
    } else {
        return None;
    };
    if matches!(word.get(len), Some(b'e' | b'E')) {
        len += 1 + run(len + 1, false);
    }
    Some(len)
}

/// Bytes tree-sitter-r's scanner may reread at raw strings with no
/// terminator, as [`unterminated_raw_string_reread`] counts them, while
/// parsing `len` bytes of R: 32 MiB, plus 16 per byte of text.
///
/// `r"("` on 40,000 lines took 19 seconds to parse in a release build, at
/// about 4 ns per byte reread, so 32 MiB is about 0.13 seconds of rereading.
/// The per-byte term means text with at most 16 unterminated openers, counted
/// wherever they appear, is never refused, whatever its length: a raw string
/// typed into a large file, before its terminator, rereads that file once.
fn raw_string_budget(len: usize) -> u64 {
    const BASE: u64 = 32 << 20;
    const PER_BYTE: u64 = 16;
    BASE.saturating_add(PER_BYTE.saturating_mul(len as u64))
}

/// Whether `text` has an `r` or `R` right before a quote, at its start or
/// after a byte that cannot end a word. Only there can [`bracket_scan`] open a
/// raw string: [`RawStrings::end`] needs the quote, and the scan tries no `r`
/// that follows a word byte, since every region it skips ends on a quote,
/// `%`, or newline. Without such a pair, the two readings in
/// [`check_brackets`] agree, so every on-type indentation reparse of such
/// text reads it once. A string that ends in `r`, as `"bar"` does, is no pair.
fn may_hold_raw_string(text: &str) -> bool {
    let bytes = text.as_bytes();
    memchr::memchr2_iter(b'"', b'\'', bytes).any(|quote| {
        quote > 0
            && matches!(bytes[quote - 1], b'r' | b'R')
            && (quote == 1 || !word_byte(bytes[quote - 2]))
    })
}

/// Whether `byte` can end an identifier or number, so an `r` after it does
/// not start a token.
fn word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'_' || byte >= 0x80
}

/// The deepest bracket nesting in `text`, by one pass that tracks brackets as
/// tree-sitter-r's scanner does.
///
/// - `(`, `{`, `[`, and `[[` each open one level.
/// - A closer closes a level only when it matches the innermost opener (`]]`
///   for `[[`). The scanner rejects any other closer, and a rejected closer
///   leaves its stack as it was, so here it is skipped.
/// - Strings (`'...'`, `"..."`, with backslash escapes), raw strings
///   (`r"(...)"`, `R'[...]'`, `r"--{...}--"`), backtick names, `%op%`
///   operators, and comments are skipped. Like the parser, an unterminated
///   string or name runs to the end of the text. A raw string with no
///   terminator is read as `r` followed by an ordinary string, and, as in the
///   scanner, a later `r"` is still tried as a raw string (see
///   [`RawStrings`]).
fn bracket_depth(text: &str) -> usize {
    bracket_scan(text, Lexing::RawStrings).deepest
}

/// Which strings and infix operators [`scan_code`] skips.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lexing {
    /// At every `r` or `R` that can start a token, as tree-sitter-r's scanner
    /// tries them.
    RawStrings,
    /// Never: `r"` is `r` followed by an ordinary string. The pass is then
    /// linear.
    NoRawStrings,
    /// As for raw strings, but skip the whole R infix token even when a
    /// backslash makes the grammar read its contents as code.
    Recovery,
}

/// What [`bracket_scan`] found, and how many bytes its raw-string searches
/// read to find it.
struct BracketScan {
    deepest: usize,
    #[cfg_attr(not(test), expect(dead_code, reason = "tests check the bound"))]
    raw_searched: usize,
}

/// [`bracket_depth`]'s pass, or with [`Lexing::NoRawStrings`], the same
/// pass reading no raw strings.
fn bracket_scan(text: &str, lexing: Lexing) -> BracketScan {
    scan_code(text, lexing, |_, _| {})
}

/// Separators, delimiters, comment starts and line-initial alternatives
/// outside strings, backticks, comments and infix operators. Each double
/// bracket consumes one stack entry, just as in the parser's scanner.
/// Also mark the opening `%` of an operator containing a backslash. R
/// accepts that operator but the grammar treats its contents as code.
pub(crate) fn recovery_tokens(full: &str) -> Vec<usize> {
    // The parser skips a leading BOM, so a raw string right after it must
    // still be read as one. Offsets stay relative to `full`.
    let text = crate::utf16::strip_leading_bom_for_scan(full);
    let bom = full.len() - text.len();
    let mut tokens = Vec::new();
    let mut indented = true;
    scan_code(text, Lexing::Recovery, |at, byte| {
        let ambiguous_infix = byte == b'%'
            && text[at + 1..]
                .split_once('%')
                .is_some_and(|(op, _)| op.contains('\\') && !op.contains('\n'));
        if ambiguous_infix
            || b"()[]{};#\n".contains(&byte)
            || (indented
                && byte == b'e'
                && text[at..].starts_with("else")
                && !text.as_bytes().get(at + 4).is_some_and(|&b| word_byte(b)))
        {
            tokens.push(bom + at);
        }
        if !byte.is_ascii_whitespace() || byte == b'\n' {
            indented = byte == b'\n';
        }
    });
    tokens
}

/// Visit possible insertion points in recovery code. A word, string,
/// operator or double bracket is indivisible. Splitting a multi-byte
/// operator cannot parse cleanly and wastes a trial. Keep both sides of
/// newlines, which can terminate a statement after an insertion. A comment
/// and its line ending form one separator, as does CRLF.
pub(crate) fn scan_recovery_boundaries(text: &str, mut visit: impl FnMut(usize, u8)) {
    let mut word_end = None;
    let mut operator_end = 0;
    let mut comment = false;
    scan_code(text, Lexing::Recovery, |at, byte| {
        if at < operator_end {
            return;
        }
        if comment {
            // scan_code resumes at the newline after a comment.
            comment = false;
            return;
        }
        comment = byte == b'#';
        if word_byte(byte) && word_end.replace(at + 1) == Some(at) {
            return;
        }
        if byte == b'\n' {
            visit(at - usize::from(text[..at].ends_with('\r')), byte);
        } else if !byte.is_ascii_whitespace() {
            operator_end = at
                + match &text.as_bytes()[at..] {
                    [b'<', b'<', b'-', ..] | [b'-', b'>', b'>', ..] | [b':', b':', b':', ..] => 3,
                    [b'<', b'-', ..]
                    | [b'-', b'>', ..]
                    | [b':' | b'=' | b'!' | b'<' | b'>', b'=', ..]
                    | [b'&', b'&', ..]
                    | [b'|', b'|' | b'>', ..]
                    | [b':', b':', ..]
                    | [b'*', b'*', ..] => 2,
                    _ => 1,
                };
            visit(at, byte);
        }
    });
}

fn scan_code(text: &str, lexing: Lexing, mut visit: impl FnMut(usize, u8)) -> BracketScan {
    const PAREN: u8 = b'(';
    const BRACE: u8 = b'{';
    const BRACKET: u8 = b'[';
    const BRACKET2: u8 = b'B';
    let bytes = text.as_bytes();
    let mut open: Vec<u8> = Vec::new();
    let mut deepest = 0;
    let mut raw_strings = RawStrings::default();
    // Whether the previous byte can end an identifier or number, so an `r`
    // here does not start a token.
    let mut after_word = false;
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        visit(i, byte);
        let word = word_byte(byte);
        match byte {
            b'(' | b'{' => open.push(byte),
            b'[' if bytes.get(i + 1) == Some(&b'[') => {
                open.push(BRACKET2);
                i += 1;
            }
            b'[' => open.push(BRACKET),
            b')' | b'}' => {
                let opener = if byte == b')' { PAREN } else { BRACE };
                if open.last() == Some(&opener) {
                    open.pop();
                }
            }
            b']' => match open.last() {
                Some(&BRACKET) => {
                    open.pop();
                }
                Some(&BRACKET2) if bytes.get(i + 1) == Some(&b']') => {
                    open.pop();
                    i += 1;
                }
                _ => {}
            },
            b'#' => {
                i = memchr_from(bytes, i + 1, b'\n');
                continue;
            }
            b'%' => {
                // Only recovery follows R in allowing a backslash here.
                // A `%` that opens none is skipped alone, and the bytes
                // after it are scanned as code.
                let stop = bytes[i + 1..]
                    .iter()
                    .position(|&byte| {
                        matches!(byte, b'%' | b'\n')
                            || (byte == b'\\' && lexing != Lexing::Recovery)
                    })
                    .map(|offset| i + 1 + offset);
                if let Some(end) = stop.filter(|&end| bytes[end] == b'%') {
                    i = end + 1;
                    after_word = false;
                    continue;
                }
            }
            b'"' | b'\'' | b'`' => {
                i = quoted_end(bytes, i);
                after_word = false;
                continue;
            }
            b'r' | b'R' if !after_word && lexing != Lexing::NoRawStrings => {
                if let Some(end) = raw_strings.end(bytes, i) {
                    i = end;
                    after_word = false;
                    continue;
                }
            }
            _ => {}
        }
        deepest = deepest.max(open.len());
        after_word = word;
        i += 1;
    }
    BracketScan {
        deepest,
        raw_searched: raw_strings.searched,
    }
}

/// The index of the first `needle` at or after `from`, or `bytes.len()`.
fn memchr_from(bytes: &[u8], from: usize, needle: u8) -> usize {
    bytes[from.min(bytes.len())..]
        .iter()
        .position(|&byte| byte == needle)
        .map_or(bytes.len(), |offset| from + offset)
}

/// The index just past the string or backtick name whose opening quote is at
/// `start`, or `bytes.len()` when it is never closed.
fn quoted_end(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            byte if byte == quote => return i + 1,
            _ => i += 1,
        }
    }
    bytes.len()
}

/// Raw strings for [`bracket_scan`], tried at every `r` or `R` that can start
/// a token, as tree-sitter-r's scanner tries them.
///
/// A raw string's terminator is fixed by its quote, its bracket, and its
/// count of dashes. Where the last terminator of each kind starts is found
/// in one pass ([`last_terminators`]), at the first opener, so an opener with
/// no terminator after it fails without a search. A search that runs reads
/// only the raw string it finds, which the scan then skips, so the scan is
/// linear. Searching to the end once for each kind instead cost
/// `O(n sqrt(n))`: `n` bytes of openers hold `O(sqrt(n))` dash counts.
#[derive(Default)]
struct RawStrings {
    /// Where the last terminator of each kind starts, once an opener needs
    /// it.
    last: Option<std::collections::HashMap<(u8, u8, usize), usize>>,
    /// Bytes read by terminator searches.
    searched: usize,
}

impl RawStrings {
    /// For a raw string opening at `start` (on its `r` or `R`), the index
    /// just past it. `None` when no raw string opens there or it is never
    /// closed; the parser then reads `r` and, after it, an ordinary string.
    fn end(&mut self, bytes: &[u8], start: usize) -> Option<usize> {
        let Opener { key, body } = Opener::at(bytes, start)?;
        let last = self.last.get_or_insert_with(|| last_terminators(bytes));
        if last.get(&key).is_none_or(|&closer| closer < body) {
            return None;
        }
        let (_, closer, dashes) = key;
        let mut i = body;
        while i < bytes.len() {
            i = memchr_from(bytes, i, closer);
            if terminator_at(bytes, i, key) {
                let end = i + 1 + dashes + 1;
                self.searched += end - body;
                return Some(end);
            }
            i += 1;
        }
        // Not reached: the last terminator of this kind starts after `body`.
        None
    }
}

/// A raw-string opener: its terminator's `(quote, closing bracket, dashes)`,
/// and where its body starts.
struct Opener {
    key: (u8, u8, usize),
    body: usize,
}

impl Opener {
    /// The opener at `start` (on an `r` or `R` byte) as tree-sitter-r's
    /// scanner reads it, if one is there.
    ///
    /// The scanner keeps the quote and the opening bracket in a C `char`,
    /// which holds only the low byte of the character. So any character
    /// whose code point ends in the byte of `"` or `'` serves as the quote,
    /// as `Т` (U+0422) does, and one ending in the byte of `(`, `[`, or `{`
    /// as the bracket, as `Ш` (U+0428) does. The terminator is compared in
    /// full: it is ASCII, with the quote that byte names.
    fn scanned(text: &str, start: usize) -> Option<Self> {
        // `start` holds an ASCII byte, so a character starts right after it,
        // and after the quote and each dash.
        let low_byte = |at: usize| match *text.as_bytes().get(at)? {
            ascii @ ..0x80 => Some((ascii, 1)),
            _ => {
                let character = text.get(at..)?.chars().next()?;
                Some((character as u32 as u8, character.len_utf8()))
            }
        };
        let (quote, quote_len) = low_byte(start + 1)?;
        if quote != b'"' && quote != b'\'' {
            return None;
        }
        let dashes_at = start + 1 + quote_len;
        let dashes = text.as_bytes()[dashes_at..]
            .iter()
            .take_while(|&&byte| byte == b'-')
            .count();
        let (bracket, bracket_len) = low_byte(dashes_at + dashes)?;
        let closer = match bracket {
            b'(' => b')',
            b'[' => b']',
            b'{' => b'}',
            _ => return None,
        };
        Some(Self {
            key: (quote, closer, dashes),
            body: dashes_at + dashes + bracket_len,
        })
    }

    /// The opener at `start` (on its `r` or `R`), if one is there.
    fn at(bytes: &[u8], start: usize) -> Option<Self> {
        let quote = *bytes.get(start + 1).filter(|&&q| q == b'"' || q == b'\'')?;
        let dashes = bytes[start + 2..]
            .iter()
            .take_while(|&&byte| byte == b'-')
            .count();
        let body = start + 2 + dashes + 1;
        let closer = match bytes.get(body - 1)? {
            b'(' => b')',
            b'[' => b']',
            b'{' => b'}',
            _ => return None,
        };
        Some(Self {
            key: (quote, closer, dashes),
            body,
        })
    }
}

/// Whether the terminator `key` starts at `i`: its closing bracket, its
/// dashes, and its quote.
fn terminator_at(bytes: &[u8], i: usize, (quote, closer, dashes): (u8, u8, usize)) -> bool {
    let after = i + 1;
    after + dashes < bytes.len()
        && bytes[i] == closer
        && bytes[after..after + dashes]
            .iter()
            .all(|&byte| byte == b'-')
        && bytes[after + dashes] == quote
}

/// What [`walk_depth`] found, and how many nodes it visited to find it.
struct DepthWalk {
    /// The tree's depth, exact, when it exceeds the limit.
    over_limit: Option<usize>,
    #[cfg_attr(not(test), expect(dead_code, reason = "tests check the pruning"))]
    visited: usize,
}

/// Find whether `tree` is deeper than `limit`, without descending into any
/// subtree that cannot be. Every parse and every on-type indentation reparse
/// runs this, so it must not cost a visit per node. A subtree of `n` nodes
/// reaches at most `n - 1` levels below its root, and tree-sitter stores each
/// node's `descendant_count`, so a typical file costs one visit per top-level
/// statement. Only subtrees that fit are skipped, so when the tree exceeds the
/// limit, the deepest path is walked and the reported depth is exact.
///
/// Depth is tracked on each move: `TreeCursor::depth()` scans the cursor
/// stack, which would make this walk quadratic on precisely the chains it
/// must handle.
fn walk_depth(tree: &Tree, limit: usize) -> DepthWalk {
    let mut cursor = tree.walk();
    let mut depth = 0;
    let mut max_depth = 0;
    let mut visited = 0;
    'walk: loop {
        visited += 1;
        let deepest_possible = depth + cursor.node().descendant_count() - 1;
        if deepest_possible > limit && cursor.goto_first_child() {
            depth += 1;
            max_depth = max_depth.max(depth);
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                break 'walk;
            }
            depth -= 1;
        }
    }
    DepthWalk {
        over_limit: (max_depth > limit).then_some(max_depth),
        visited,
    }
}

/// Collect non-extra (non-comment) children of a tree-sitter node.
///
/// Filters out "extra" nodes (comments, whitespace injections) so that
/// positional indexing into the child list is reliable.
pub(crate) fn non_extra_children<'a>(
    node: tree_sitter::Node<'a>,
    cursor: &mut tree_sitter::TreeCursor<'a>,
) -> Vec<tree_sitter::Node<'a>> {
    node.children(cursor).filter(|c| !c.is_extra()).collect()
}

/// The ancestors of `node`, nearest first: its parent, then its grandparent,
/// and so on up to the root. Yields exactly the nodes that repeated
/// [`tree_sitter::Node::parent`] calls return.
///
/// Use this for any loop that climbs more than one level. Tree-sitter nodes
/// store no parent pointer, so each `Node::parent` call descends from the root
/// to find it. A climb written as `while let Some(parent) = current.parent()`
/// therefore costs one root descent per level, which is quadratic in the
/// node's depth. This function pays for a single descent however far the caller
/// climbs, the same price as one `Node::parent` call. On a 2000-term `+` chain
/// that turns minutes of per-identifier climbing into milliseconds (issue #882).
pub(crate) fn ancestors<'tree>(
    node: tree_sitter::Node<'tree>,
) -> impl Iterator<Item = tree_sitter::Node<'tree>> {
    // SAFETY: `node` borrows its tree for `'tree`, so the tree pointer inside
    // the raw node is live for that lifetime. `ts_tree_root_node` only reads the
    // tree, and the root it returns belongs to that same tree.
    let root = unsafe {
        tree_sitter::Node::from_raw(tree_sitter::ffi::ts_tree_root_node(node.into_raw().tree))
    };
    // Same walk as tree-sitter's `ts_node_parent`, keeping every node it passes
    // instead of only the last one. Ordinary code nests well under 32 levels,
    // so this is one allocation.
    let mut chain = Vec::with_capacity(32);
    if root.id() != node.id() {
        let mut current = root;
        loop {
            chain.push(current);
            match current.child_with_descendant(node) {
                Some(next) if next.id() != node.id() => current = next,
                _ => break,
            }
        }
    }
    chain.into_iter().rev()
}

/// `node` followed by its ancestors, nearest first, from a single root descent:
/// the chain a [`Lineage`] views.
pub(crate) fn lineage_chain<'tree>(node: tree_sitter::Node<'tree>) -> LineageChain<'tree> {
    LineageChain::new(std::iter::once(node).chain(ancestors(node)).collect())
}

/// The nodes a [`Lineage`] views, as [`lineage_chain`] returns them.
///
/// A chain is as long as its node is deep. A recursive walk that keeps a chain
/// alive while it visits the node's children holds one chain per level, which
/// is quadratic in depth, so drop the chain before recursing. Unit tests check
/// this through `lineage_census`.
pub(crate) struct LineageChain<'tree> {
    nodes: Vec<tree_sitter::Node<'tree>>,
}

impl<'tree> LineageChain<'tree> {
    fn new(nodes: Vec<tree_sitter::Node<'tree>>) -> Self {
        #[cfg(test)]
        lineage_census::add(nodes.len());
        Self { nodes }
    }
}

impl<'tree> std::ops::Deref for LineageChain<'tree> {
    type Target = [tree_sitter::Node<'tree>];

    fn deref(&self) -> &Self::Target {
        &self.nodes
    }
}

#[cfg(test)]
impl Drop for LineageChain<'_> {
    fn drop(&mut self) {
        lineage_census::remove(self.nodes.len());
    }
}

/// Test-only count of the nodes held by live [`LineageChain`]s on the current
/// thread, and the most held at once since the last [`lineage_census::reset`].
#[cfg(test)]
pub(crate) mod lineage_census {
    use std::cell::Cell;

    thread_local! {
        static LIVE: Cell<usize> = const { Cell::new(0) };
        static PEAK: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn add(nodes: usize) {
        let live = LIVE.get() + nodes;
        LIVE.set(live);
        PEAK.set(PEAK.get().max(live));
    }

    pub(super) fn remove(nodes: usize) {
        LIVE.set(LIVE.get() - nodes);
    }

    /// Start a new peak from the nodes live now.
    pub(crate) fn reset() {
        PEAK.set(LIVE.get());
    }

    /// The most nodes held at once since the last [`reset`].
    pub(crate) fn peak() -> usize {
        PEAK.get()
    }
}

/// A node and all of its ancestors, gathered once, so that a group of checks on
/// the same node can ask for its parent or climb to an enclosing construct
/// without each paying its own root descent (see [`ancestors`]).
///
/// The undefined-variable usage collector runs about twenty structural checks
/// per identifier, and each used to call `Node::parent` or [`ancestors`] for
/// itself. On a wide file that is twenty root descents per identifier; with a
/// lineage it is one.
///
/// Every query answers exactly what the `Node` method it replaces would. A
/// node that is not on the chain falls back to that method. That includes a
/// node from another tree: node ids are shared between a tree and its clones
/// (and with unchanged subtrees an incremental reparse reuses), so a node
/// counts as on the chain only when it also belongs to the chain's tree.
#[derive(Clone, Copy)]
pub(crate) struct Lineage<'s, 'tree> {
    /// The node itself, then its parent, and so on up to the root.
    chain: &'s [tree_sitter::Node<'tree>],
}

impl<'s, 'tree> Lineage<'s, 'tree> {
    /// View `chain`, which must come from [`lineage_chain`] (or be a suffix of
    /// one).
    pub(crate) fn new(chain: &'s [tree_sitter::Node<'tree>]) -> Self {
        debug_assert!(!chain.is_empty(), "a lineage starts at its node");
        Self { chain }
    }

    /// The node this lineage belongs to.
    pub(crate) fn node(self) -> tree_sitter::Node<'tree> {
        self.chain[0]
    }

    /// `self.node().parent()`.
    pub(crate) fn parent(self) -> Option<tree_sitter::Node<'tree>> {
        self.chain.get(1).copied()
    }

    /// The lineage of `self.node().parent()`, without the linear search that
    /// [`Lineage::of`] makes. Climb with this when each ancestor's own checks
    /// need its parent too.
    pub(crate) fn parent_lineage(self) -> Option<Self> {
        (self.chain.len() > 1).then(|| Self {
            chain: &self.chain[1..],
        })
    }

    /// `ancestors(self.node())`: the parent, then the grandparent, up to the
    /// root.
    pub(crate) fn ancestors(self) -> impl Iterator<Item = tree_sitter::Node<'tree>> + 's {
        self.chain[1..].iter().copied()
    }

    /// The lineage of `node` when it is this node or one of its ancestors in
    /// the same tree.
    pub(crate) fn of(self, node: tree_sitter::Node<'tree>) -> Option<Self> {
        // Every node on the chain carries the tree pointer of the node the
        // chain was built from (see `ancestors`).
        if node.into_raw().tree != self.node().into_raw().tree {
            return None;
        }
        let index = self.chain.iter().position(|n| n.id() == node.id())?;
        Some(Self {
            chain: &self.chain[index..],
        })
    }

    /// `node.parent()`, read from the chain when `node` is on it.
    pub(crate) fn parent_of(
        self,
        node: tree_sitter::Node<'tree>,
    ) -> Option<tree_sitter::Node<'tree>> {
        match self.of(node) {
            Some(lineage) => lineage.parent(),
            None => node.parent(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nesting_limit_counts_depth_not_siblings_and_is_inclusive() {
        // Exercise only the iterative check here. Recursive analysis of
        // a tree at the limit needs the binary's large stacks.
        let limit = crate::analysis_stack::nesting_limit();
        let sum = |terms| format!("1\n{}1\n2\n", "1 + ".repeat(terms - 1));
        assert!(parse_r(&sum(limit)).is_ok());
        assert_eq!(
            parse_r(&sum(limit + 1)).unwrap_err(),
            NestingError::Tree {
                depth: limit + 1,
                limit
            }
        );
    }

    /// tree-sitter-r's scanner tracks at most 1024 open brackets, shared by
    /// `(`, `{`, `[`, and `[[`; every opener past that is a syntax error, and
    /// recovering from nested calls past it is quadratic. Such text is refused
    /// before the parse. Exactly 1024 still parses cleanly, so this also pins
    /// the capacity against a grammar upgrade.
    #[test]
    fn brackets_past_the_parsers_capacity_are_refused_before_parsing() {
        let raw = |code: &str| with_parser(|parser| parser.parse(code, None)).unwrap();
        let parens = |depth: usize| format!("x <- {}1{}\n", "(".repeat(depth), ")".repeat(depth));
        // `(`, `{`, and `[[` in turn, three levels per repetition.
        let mixed =
            |reps: usize| format!("x <- {}1{}\n", "y[[f({".repeat(reps), "})]]".repeat(reps));
        let calls = |depth: usize| format!("x <- {}1{}\n", "f(".repeat(depth), ")".repeat(depth));
        let message = |depth| {
            format!(
                "File is nested too deeply to analyze (brackets nested {depth} deep, limit 1024)"
            )
        };

        for fits in [parens(1024), mixed(341), calls(1024)] {
            assert!(!raw(&fits).root_node().has_error(), "{}", &fits[..20]);
            // A call adds three tree levels, so a debug build's tree limit
            // (2560) rejects 1024 nested calls. That is the tree check, run
            // after the parse, not this one.
            if let Err(error) = parse_r(&fits) {
                assert!(!error.to_string().contains("brackets"), "{error}");
            }
        }
        for (depth, over) in [
            (1025, parens(1025)),
            (1026, mixed(342)),
            (1025, calls(1025)),
        ] {
            assert!(raw(&over).root_node().has_error(), "{}", &over[..20]);
            assert_eq!(parse_r(&over).unwrap_err().to_string(), message(depth));
        }

        // A closer that does not match the open bracket does not close it,
        // for the scanner or for the pre-scan.
        let mismatched = format!("x <- {}\n", "f(}".repeat(1100));
        assert_eq!(parse_r(&mismatched).unwrap_err().to_string(), message(1100));
        // Brackets inside strings, raw strings, backtick names, `%op%`
        // operators, and comments are not brackets.
        let quoted = format!(
            "a <- \"{0}\"\nb <- '{0}'\nc <- r\"-({0})-\"\n`{0}` <- 1\nd <- a %{1}% b\n# {0}\n",
            "(".repeat(2000),
            "[",
        );
        assert!(parse_r(&quoted).is_ok());
    }

    /// After a syntax error, tree-sitter-r can skip `)` without popping its
    /// `(`, so `f(if)` repeated fills the scanner's bracket stack while every
    /// line nests one bracket deep. The pre-scan cannot see that, and error
    /// recovery past it is quadratic: 16,000 repetitions took 7 seconds to
    /// parse in a release build. The parse is stopped by its work budget
    /// instead.
    #[test]
    fn parse_past_its_work_budget_is_stopped() {
        let text = "f(if)".repeat(4000);
        assert!(check_brackets(&text).is_ok());
        let error = parse_r(&text).unwrap_err();
        assert_eq!(
            error.to_string(),
            "File is too costly to parse (parse work over the limit for a file of 20000 bytes)"
        );

        // An incremental reparse, as on-type indentation runs, is held to
        // the same budget.
        let mut old_tree = parse_r("x <- 1\n").unwrap();
        old_tree.edit(&tree_sitter::InputEdit {
            start_byte: 7,
            old_end_byte: 7,
            new_end_byte: 7 + text.len(),
            start_position: tree_sitter::Point::new(1, 0),
            old_end_position: tree_sitter::Point::new(1, 0),
            new_end_position: tree_sitter::Point::new(1, text.len()),
        });
        let edited = format!("x <- 1\n{text}");
        assert_eq!(
            parse_r_with_old_tree(&edited, Some(&old_tree)).unwrap_err(),
            NestingError::Work {
                bytes: edited.len()
            }
        );
    }

    /// tree-sitter keeps a stopped parse pending and resumes it on the next
    /// call, whatever text that call passes. The next file must be parsed
    /// from scratch.
    #[test]
    fn a_stopped_parse_does_not_leak_into_the_next() {
        let slow = "f(if)".repeat(4000);
        let ordinary = "f <- function(x) {\n  g(x, y = 1)[[2]]\n}\n";
        let fresh = || {
            let mut parser = Parser::new();
            parser
                .set_language(&tree_sitter_r::LANGUAGE.into())
                .unwrap();
            parser.parse(ordinary, None).unwrap().root_node().to_sexp()
        };
        assert!(parse_r(&slow).is_err());
        assert_eq!(parse_r(ordinary).unwrap().root_node().to_sexp(), fresh());
    }

    /// A parser keeps the arrays it grew, so a reused one reallocates less
    /// for the same text. With the thread's parser, `f(if)` repeated 1,798
    /// times was refused on a new thread and accepted once the thread had
    /// parsed it, or a longer run of it. Whatever the thread parsed before, the same text must count
    /// the same bytes and get the same answer, on both sides of the cutoff.
    #[test]
    fn the_work_budget_does_not_depend_on_what_the_thread_parsed_before() {
        const SIZES: [usize; 5] = [1792, 1794, 1796, 1798, 1800];
        let parse = |repeats: usize| {
            let text = "f(if)".repeat(repeats);
            let before = reallocated();
            let accepted = parse_r(&text).is_ok();
            (accepted, reallocated() - before)
        };
        let on_new_threads =
            SIZES.map(|repeats| std::thread::spawn(move || parse(repeats)).join().unwrap());
        let after_parsing_each = std::thread::spawn(move || {
            assert!(parse_r(&"f(if)".repeat(4000)).is_err());
            SIZES.map(|repeats| {
                parse(repeats);
                parse(repeats)
            })
        })
        .join()
        .unwrap();
        assert_eq!(on_new_threads, after_parsing_each);
        assert!(
            on_new_threads.iter().any(|(accepted, _)| *accepted)
                && on_new_threads.iter().any(|(accepted, _)| !*accepted),
            "the sizes no longer straddle the cutoff: {on_new_threads:?}"
        );
    }

    /// The budget changes no ordinary parse: every corpus file, a large
    /// generated script, and the densest shapes measured parse to the tree an
    /// unbudgeted parser builds, allocating under an eighth of the budget.
    #[test]
    fn ordinary_code_parses_identically_far_inside_the_work_budget() {
        let function = |i: usize| {
            format!(
                "f{i} <- function(x, y = {i}) {{\n  z <- x + y * {i}\n  if (z > 10) {{\n    \
                 out <- paste0(\"v\", z, collapse = \",\")\n  }} else {{\n    \
                 out <- lapply(seq_len(z), function(k) k^2)\n  }}\n  \
                 df <- data.frame(a = 1:3, b = c(\"x\", \"y\"))[df$a > 1, ]\n  out\n}}\n\
                 res{i} <- f{i}(1) |> unlist()\n\n"
            )
        };
        let script: String = (0..2000).map(function).collect();
        let generated = [
            // 24,000 lines, and the same with every line inside an unclosed
            // call.
            script.clone(),
            format!("x <- c(\n{script}"),
            // The densest valid code measured: one token per byte.
            format!("x <- c({})\n", vec!["1"; 100_000].join(",")),
            // The densest error recovery measured: one per line.
            "x <- )\n".repeat(20_000),
        ];
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_r::LANGUAGE.into())
            .unwrap();
        let mut checked = 0;
        for code in corpus().into_iter().chain(generated) {
            let head: String = code.chars().take(80).collect();
            let before = reallocated();
            let tree = parse_within_budget(&code, None);
            let used = reallocated() - before;
            let tree = tree.unwrap_or_else(|error| panic!("{error}: {head}"));
            assert!(
                used <= work_budget(code.len()) / 8,
                "{used} bytes allocated for {} bytes of text: {head}",
                code.len(),
            );
            let plain = parser.parse(&code, None).unwrap();
            assert_eq!(tree.root_node().to_sexp(), plain.root_node().to_sexp());
            checked += 1;
        }
        assert!(checked > 50, "only {checked} files checked");
    }

    /// Read with the BOM as a word byte, the first `r"(` would not open a raw
    /// string, and `r"[ " ]"` would then hide the brackets' closing quote.
    #[test]
    fn bom_before_a_raw_string_is_not_a_word() {
        let text = format!("\u{feff}r\"( \" r\"[ \" ]\" {} \" )\"", "(".repeat(1025));
        assert!(check_brackets(&text).is_ok());
    }

    /// The pre-scan reads the text twice, with raw strings and without, and
    /// refuses it when either reading nests past the limit. Where the
    /// parser's context makes `r` an identifier (a formal, say), `r"[` is no
    /// raw string, so a raw-string reading alone would hide brackets the
    /// parser sees.
    #[test]
    fn brackets_are_refused_when_either_reading_is_too_deep() {
        let calls = format!("x <- {}1{}\n", "f(".repeat(1100), ")".repeat(1100));
        let refused = |depth| {
            Err(NestingError::Brackets {
                depth,
                limit: MAX_OPEN_BRACKETS,
            })
        };

        // Without raw strings: `r` in a formal list, then an ordinary string.
        let formal = format!("bad <- r\"( \"\nfunction(r\"[\" ) 1\n{calls}# ]\"\n");
        assert_eq!(bracket_depth(&formal), 1);
        assert_eq!(bracket_scan(&formal, Lexing::NoRawStrings).deepest, 1100);
        assert_eq!(check_brackets(&formal), refused(1100));

        // With raw strings: `r"[" ]"` is one, and the calls follow it.
        let raw = format!("bad <- r\"( \"\ngood <- r\"[\" ]\"\n{calls}");
        assert_eq!(bracket_depth(&raw), 1100);
        assert_eq!(bracket_scan(&raw, Lexing::NoRawStrings).deepest, 0);
        assert_eq!(check_brackets(&raw), refused(1100));

        // Both readings shallow: accepted.
        let shallow = "f(r\"(a b)\", g(r'[x]'))\n";
        assert_eq!(bracket_depth(shallow), 2);
        assert_eq!(bracket_scan(shallow, Lexing::NoRawStrings).deepest, 2);
        assert!(check_brackets(shallow).is_ok());

        // The cost: a raw string holding a quote and more than 1,024
        // unbalanced brackets is refused, though the parser reads it.
        let over = format!("x <- r\"(\"{})\"\n", "(".repeat(1025));
        assert_eq!(bracket_depth(&over), 0);
        assert_eq!(check_brackets(&over), refused(1025));
    }

    /// Where no `r` that can start a token comes right before a quote, the
    /// readings with and without raw strings agree, so `check_brackets` reads
    /// the text once.
    #[test]
    fn readings_agree_without_a_raw_string_opener() {
        let mut agreed = 0;
        for code in corpus() {
            if !may_hold_raw_string(&code) {
                assert_eq!(
                    bracket_depth(&code),
                    bracket_scan(&code, Lexing::NoRawStrings).deepest,
                    "{code}"
                );
                agreed += 1;
            }
        }
        assert!(agreed > 50, "only {agreed} corpus files read once");

        for code in [
            "r\"",
            "R'",
            "x <- r\"(a)\"",
            "f(R'[a]')",
            "'a'r\"",
            "a %o% r'",
            "# x\nr\"",
        ] {
            assert!(may_hold_raw_string(code), "{code:?}");
        }
        for code in [
            "",
            "r",
            "\"r",
            "'bar'",
            "x <- \"color\"",
            "bar\"(\"",
            "x.r'",
            "x_R\"",
            "1r\"",
            "\u{e9}r\"",
            "r `x`",
        ] {
            assert!(!may_hold_raw_string(code), "{code:?}");
        }
    }

    #[test]
    fn bracket_depth_counts_open_brackets() {
        for (code, depth) in [
            ("", 0),
            ("x <- 1", 0),
            ("f(g(1))", 2),
            ("f(1)(2)(3)", 1),
            ("{ if (a) { b[1] } }", 3),
            // `[[` is one level, closed by `]]`; a `]` inside closes a `[`.
            ("x[[1]]", 1),
            ("x[[y[1]]]", 2),
            ("x[y[[1]]]", 2),
            ("x[[1]][[2]][[3]]", 1),
            // A `]` cannot close `[[` alone, and a closer that does not match
            // the innermost opener closes nothing.
            ("x[[1] (", 2),
            ("f(} (", 2),
            ("f(] (", 2),
            (") ) } ] (", 1),
            ("(((", 3),
        ] {
            assert_eq!(bracket_depth(code), depth, "{code:?}");
        }
    }

    #[test]
    fn bracket_depth_skips_strings_names_operators_and_comments() {
        for code in [
            r#""(((""#,
            "'((('",
            r#""\"(((" "#,
            r"'\'((('",
            "\"multi\nline (((\"",
            "`(((` <- 1",
            "`a\\`(((`",
            "# (((",
            "x <- 1 # ((( 'unbalanced\n",
            "'# (((' ",
            "a %(% b",
            "a %[[% b",
            r#"r"((((()))"#,
            r#"R'[(((]'"#,
            r#"r"{(((}""#,
            // `)-"` does not close a raw string opened with two dashes.
            r#"r"--( )-" ((( )--""#,
            r#"r"-[ ]" ]-( ]-""#,
            // Unterminated: the rest of the text is the string or name.
            "\"((((",
            "`((((",
        ] {
            assert_eq!(bracket_depth(code), 0, "{code:?}");
        }
        // Not strings or operators.
        for (code, depth) in [
            // `%` with no closing `%` on its line, or a `\` before it.
            ("a % (\n%", 1),
            (r"a %\ ( % b", 1),
            // `r` inside an identifier does not open a raw string.
            (r#"bar"(""#, 0),
            (r#"bar"x" ("#, 1),
            // `r` followed by an ordinary string.
            (r#"r"x" ("#, 1),
            // After the comment, the line's brackets count.
            ("# x\nf((", 2),
            ("'a' (", 1),
        ] {
            assert_eq!(bracket_depth(code), depth, "{code:?}");
        }
    }

    /// An unterminated raw string is read like the parser reads it, `r`
    /// followed by an ordinary string. Its terminator is searched for once:
    /// each later opener of the same kind would otherwise rescan the rest of
    /// the text.
    #[test]
    fn bracket_depth_after_an_unterminated_raw_string() {
        assert_eq!(bracket_depth(r#"r"( " ((("#), 3);
        let many = r#"r"(" "#.repeat(20_000);
        let scan = bracket_scan(&many, Lexing::RawStrings);
        assert_eq!(scan.deepest, 0);
        assert!(scan.raw_searched <= many.len(), "{}", scan.raw_searched);
    }

    /// Unterminated raw strings with many dash counts, each count repeated,
    /// cost no search: each kind's last terminator is looked up. Searching to
    /// the end once per count made the scan `O(n sqrt(n))`. A raw string of
    /// another kind after them is still read.
    #[test]
    fn unterminated_raw_strings_cost_no_search() {
        const COUNTS: usize = 40;
        let block: String = (0..COUNTS)
            .map(|dashes| format!("r\"{}( \"\n", "-".repeat(dashes)))
            .collect();
        let text = format!("{}r\"-[ ((( ]-\" (((", block.repeat(50));
        let scan = bracket_scan(&text, Lexing::RawStrings);
        assert_eq!(scan.deepest, 3);
        assert!(
            scan.raw_searched <= text.len(),
            "searched {} bytes of {}",
            scan.raw_searched,
            text.len()
        );
    }

    /// The scanner tries a raw string at every `r"`, so an unterminated one
    /// does not stop a later one from being read. Read as an ordinary string,
    /// `r"[" ]"` would leave a quote open to the end of the text and hide every
    /// bracket after it.
    #[test]
    fn a_raw_string_after_an_unterminated_one_is_still_read() {
        let prefix = "bad <- r\"( \"\ngood <- r\"[\" ]\"\n";
        let code = format!("{prefix}x <- f(f(1))\n");
        let tree = with_parser(|parser| parser.parse(&code, None)).unwrap();
        assert!(!tree.root_node().has_error(), "{code}");
        assert!(
            all_nodes(&tree)
                .iter()
                .any(|node| node.utf8_text(code.as_bytes()) == Ok(r#"r"[" ]""#)),
            "{}",
            tree.root_node().to_sexp()
        );
        assert_eq!(bracket_depth(&code), parsed_bracket_depth(&tree));
        assert_eq!(bracket_depth(&code), 2);

        let calls = format!(
            "{prefix}x <- {}1{}\n",
            "f(".repeat(16_000),
            ")".repeat(16_000)
        );
        let refused = NestingError::Brackets {
            depth: 16_000,
            limit: MAX_OPEN_BRACKETS,
        };
        assert_eq!(check_brackets(&calls), Err(refused));
        assert_eq!(parse_r(&calls).unwrap_err(), refused);
    }

    /// The bytes [`check_raw_strings`] counts in `code`.
    fn reread(code: &str) -> u64 {
        unterminated_raw_string_reread(code)
    }

    /// `r"("` on `lines` lines.
    fn unterminated_lines(lines: usize) -> String {
        "r\"(\"\n".repeat(lines)
    }

    /// What the scanner rereads on [`unterminated_lines`]: the text after
    /// each line's `r"(`.
    fn unterminated_lines_reread(lines: usize) -> u64 {
        let len = 5 * lines as u64;
        (0..lines as u64).map(|line| len - (5 * line + 3)).sum()
    }

    /// No corpus file has a raw-string opener with no terminator after it.
    #[test]
    fn corpus_rereads_nothing_at_unterminated_raw_strings() {
        let mut checked = 0;
        for code in corpus() {
            let head: String = code.chars().take(80).collect();
            assert_eq!(reread(&code), 0, "{head}");
            checked += 1;
        }
        assert!(checked > 50, "only {checked} files checked");
    }

    /// Each opener with no terminator after it is charged the bytes after
    /// it, which the parser's scanner reads looking for one. Openers that are
    /// closed cost nothing. Openers are counted inside strings and comments
    /// too, but not inside an identifier.
    #[test]
    fn unterminated_raw_strings_are_charged_the_bytes_after_them() {
        for (code, charged) in [
            ("", 0),
            ("x <- r\"(a)\"; y <- R'[b]'; z <- r\"--{c}--\"\n", 0),
            ("x <- \"r\" ( 1 )", 0),
            // Unterminated: the bytes after the bracket.
            ("r\"(", 0),
            ("r\"( 12345", 6),
            ("R'[ 12345", 6),
            ("r\"--{ 12345", 6),
            // `)-"` does not close a raw string opened with no dashes, and
            // `]"` does not close `r"(`.
            ("r\"( )-\" ]\"", 7),
            // Counted inside strings and comments.
            ("x <- 'r\"(' # r\"(\n", 9),
            // The scanner keeps only the low byte of the quote and the
            // bracket, so `Т` (U+0422) is a quote and `Ш` (U+0428) an
            // opening bracket. The terminator is ASCII.
            ("r\u{422}( 12345", 6),
            ("r\"\u{428} 12345", 6),
            ("R'-\u{17b} 12345", 6),
            ("r\u{422}( )\"", 0),
            ("r\u{422}( )\u{422}", 4),
            ("r\u{423}( 12345", 0),
            // U+10022 and U+22022 end in the byte of `"`, in four bytes of
            // UTF-8; the second also holds `0xA2` before its last byte.
            ("r\u{10022}( 12345", 6),
            ("r\u{22022}( 12345", 6),
            ("r\u{a2}( 12345", 0),
            // An identifier reads the `r` at its end, so no raw string opens
            // there, whether the identifier stands in code or in a string.
            ("bar\"(\"", 0),
            ("data$\"year\"[i]", 0),
            ("rates$\"10yr\"[i]", 0),
            ("..1r\"(\"", 0),
            ("_r\"(\"", 0),
            ("1Lr\"(\"", 0),
            ("1ir\"(\"", 0),
            ("1elser\"(\"", 0),
            ("0x1pr\"(\"", 0),
            ("0xr\"(\"", 0),
            // A number ends before the `r`, and so does `else`, which the
            // scanner reads without looking past it.
            ("1r\"(\"", 1),
            ("1e5r\"(\"", 1),
            ("1er\"(\"", 1),
            ("1.5.5r\"(\"", 1),
            ("0x1Fr\"(\"", 1),
            ("0x.r\"(\"", 1),
            (".5r\"(\"", 1),
            ("elser\"(\"", 1),
            ("else1r\"(\"", 1),
            ("else.5r\"(\"", 1),
            ("1e5elser\"(\"", 1),
            // After `+` or `-`, the word may end an exponent.
            ("1e+5elser\"(\"", 1),
            ("0x1p-5r\"(\"", 1),
            // A letter that is not ASCII ends a name too, as the lexer reads
            // `\p{XID_Start}` and `\p{XID_Continue}`.
            ("\u{e9}r\"(\"", 0),
            ("data$\"\u{e5}r\"[i]", 0),
            ("1\u{e5}r\"(\"", 0),
            ("\u{e5}1r\"(\"", 0),
            ("x\u{301}r\"(\"", 0),
            (".\u{3c0}r\"(\"", 0),
            // A character that ends no name, or starts none and follows no
            // name, leaves the `r` to start a token: an arrow, a BOM, and a
            // combining accent after a number or `.`, or alone.
            ("\u{2192}r\"(\"", 1),
            ("\u{d7}r\"(\"", 1),
            ("\u{feff}r\"(\"", 1),
            ("\u{301}r\"(\"", 1),
            ("1\u{301}r\"(\"", 1),
            (".\u{301}r\"(\"", 1),
            // Letters newer than tree-sitter-r's tables are errors to its
            // lexer, and later scripts are not trusted, so counted.
            ("\u{88f}r\"(\"", 1),
            ("a\u{88f}r\"(\"", 1),
            ("\u{4e00}r\"(\"", 1),
            // A one-letter quoted member name ends no name. Its quote may
            // close a string that ends in `$`, so it is counted.
            ("data$\"r\"[i]", 2),
            // A later terminator closes only the openers before it.
            ("r\"( a )\" r\"( b", 2),
        ] {
            assert_eq!(reread(code), charged, "{code:?}");
        }
        // Each opener of the same kind is charged again.
        for lines in [1, 2, 100] {
            let text = unterminated_lines(lines);
            assert_eq!(reread(&text), unterminated_lines_reread(lines));
        }
    }

    /// The cutoff is a count of bytes, so it falls between two line counts.
    /// Just under the budget the text is parsed; one more line is refused,
    /// with the error a parse past its work budget gives.
    #[test]
    fn unterminated_raw_strings_past_the_budget_are_refused() {
        let fits = |lines| {
            unterminated_lines_reread(lines) <= raw_string_budget(unterminated_lines(lines).len())
        };
        let most = (1..).take_while(|&lines| fits(lines)).last().unwrap();
        assert!((3000..4000).contains(&most), "{most}");

        let under = unterminated_lines(most);
        assert_eq!(reread(&under), unterminated_lines_reread(most));
        assert!(check_raw_strings(&under).is_ok());
        let over = unterminated_lines(most + 1);
        assert_eq!(
            check_raw_strings(&over),
            Err(NestingError::Work { bytes: over.len() })
        );
        assert_eq!(
            parse_r(&over).unwrap_err().to_string(),
            format!(
                "File is too costly to parse (parse work over the limit for a file of {} bytes)",
                over.len()
            )
        );
    }

    /// Where the parser tries a raw string depends on context a pre-scan
    /// does not model. In a formal list `r` is a parameter name, so the
    /// parser tries no raw string at `function(r"(`, and tries each `r"[`
    /// after it. After a number, `r` starts a token. A quote inside a raw
    /// string puts a reading without raw strings out of step. The scanner
    /// reads `else` without looking past it, and keeps only the low byte of
    /// the quote and the bracket. A string can end in `$`, so the `r` in
    /// `"a$"r"("` starts a token, and one stray quote above 20,000 lines of
    /// `data$"r"[i] <- 1L` makes their parse take 50 seconds. A character
    /// that ends no name leaves the `r` to start a token. Each opener is
    /// counted all the same.
    #[test]
    fn unterminated_raw_strings_are_counted_whatever_their_context() {
        let lines = |line: &str| line.repeat(5000);
        for text in [
            format!("function(r\"(\") {{\n{}# )\"\n", lines("r\"[\"\n")),
            lines("1r\"(\"\n"),
            format!(
                "function(r'(') {{\ny <- r\"{{\"}}\"\n{}# )'\n",
                lines("r\"-()\"\n")
            ),
            lines("if (TRUE) 1 elser\"(\"\n"),
            lines("if (TRUE) 1 else1r\"(\"\n"),
            lines("if (TRUE) 1e+5elser\"(\"\n"),
            lines("r\u{422}()\n"),
            lines("r\"\u{428}\"\n"),
            lines("\"a\"r\"(\"\n"),
            lines("\"a$\"r\"(\"\n"),
            lines("'a@'r\"(\"\n"),
            format!("\"\n{}", lines("data$\"r\"[i] <- 1L\n")),
            lines("\u{feff}r\"(\"\n"),
            lines("\u{301}r\"(\"\n"),
            lines("1\u{301}r\"(\"\n"),
            lines("\u{88f}r\"(\"\n"),
        ] {
            assert!(check_brackets(&text).is_ok());
            assert_eq!(
                check_raw_strings(&text),
                Err(NestingError::Work { bytes: text.len() }),
                "{}",
                &text[..40]
            );
        }
    }

    /// Code that holds an `r` before a quote and a bracket at the end of a
    /// word, as quoted member access does, opens no raw string there, so it
    /// is parsed however long it is. 2,000 lines of `data$"year"[i] <- 2026L`
    /// used to count 53 MB against a 34 MB budget and be refused, and of
    /// `data$"år"[i] <- 2026L` 51 MB.
    #[test]
    fn identifiers_ending_in_r_before_a_quote_are_not_counted() {
        let generated: String = (0..2000)
            .map(|i| {
                format!(
                    "data$\"year\"[{i}] <- 2026L\n\
                     data$\"\u{e5}r\"[{i}] <- 2026L\n\
                     data@\"f\u{f8}r\"[{i}]\n\
                     data$\"\u{3c0}r\"({i})\n\
                     obj$\"counter\"({i})\n\
                     x{i} <- paste0(\"Number\", \"r\", {i}, \"year\")\n\
                     path{i} <- \"C:\\\\Users\\\\r\"\n\
                     ok{i} <- grepl(\"^[a-z]+r\", tbl$\"letter\"[[{i}]])\n"
                )
            })
            .collect();
        assert_eq!(reread(&generated), 0);
        assert!(parse_r(&generated).is_ok());
    }

    /// The walk back over the word before an `r` stops after
    /// [`MAX_WORD_CHARS`] characters, and the opener after a longer word is
    /// counted, although the lexer reads the whole word as an identifier.
    #[test]
    fn an_opener_after_a_word_too_long_to_read_is_counted() {
        let after = |chars: usize| reread(&format!("{}r\"(x", "x".repeat(chars)));
        assert_eq!(after(MAX_WORD_CHARS), 0);
        assert!(after(MAX_WORD_CHARS + 1) > 0);
        assert!(after(1000) > 0);
    }

    /// Every character [`identifier_start`] and [`identifier_char`] take
    /// beyond ASCII, tree-sitter-r's lexer reads as starting or continuing an
    /// identifier. Where they took one it does not, an `r` after it would
    /// start a token uncounted. Newer Unicode tables in `unicode_ident`, or
    /// older ones in tree-sitter-r, fail this.
    #[test]
    fn identifier_tables_agree_with_the_lexer() {
        let mut lines = Vec::new();
        for character in ('\u{80}'..=char::MAX).filter(|&c| identifier_char(c)) {
            lines.push(format!("a{character}"));
            if identifier_start(character) {
                lines.push(character.to_string());
            }
        }
        assert!(lines.len() > 1000, "{}", lines.len());
        let code: String = lines.iter().map(|line| format!("{line}\n")).collect();
        let tree = with_parser(|parser| parser.parse(&code, None)).unwrap();
        let root = tree.root_node();
        assert!(!root.has_error());
        let mut cursor = root.walk();
        let read: Vec<&str> = root
            .named_children(&mut cursor)
            .map(|node| {
                assert_eq!(node.kind(), "identifier");
                node.utf8_text(code.as_bytes()).unwrap()
            })
            .collect();
        assert_eq!(read, lines);
    }

    /// Before an `r`, the count reads the word as tree-sitter-r's lexer
    /// does: where the parser reads a closed raw string at the `r`, the
    /// opener is counted when its terminator is removed.
    #[test]
    fn words_before_an_opener_are_read_as_the_lexer_reads_them() {
        for word in [
            "", "x", "1", "1e5", "else", "1L", "\u{e5}", "x\u{301}", "\u{301}", "1\u{301}",
            ".\u{301}", ".\u{3c0}", "1\u{e5}", "\u{e5}1", "\u{feff}", "\u{2192}", "\u{88f}",
            "a\u{88f}", "\u{4e00}", "\u{d7}", "data$\"",
        ] {
            let closed = format!("{word}r\"(x)\"");
            let tree = with_parser(|parser| parser.parse(&closed, None)).unwrap();
            let raw_string = all_nodes(&tree)
                .iter()
                .any(|node| node.utf8_text(closed.as_bytes()) == Ok("r\"(x)\""));
            let counted = reread(&format!("{word}r\"(x")) > 0;
            assert!(
                counted || !raw_string,
                "{word:?} {}",
                tree.root_node().to_sexp()
            );
        }
    }

    /// A raw string typed into a large file, before its terminator, leaves
    /// the file parsed, as do a few more: up to 16 are never refused, whatever
    /// the file's length.
    #[test]
    fn a_few_unterminated_raw_strings_still_parse() {
        let script: String = (0..400)
            .map(|i| {
                format!(
                    "f{i} <- function(x, y = {i}) {{\n  z <- paste0(\"v\", x + y)\n  \
                     lapply(seq_len(z), function(k) k^2)[[1]]\n}}\n"
                )
            })
            .collect();
        for openers in [1, 3] {
            // Each closes its quote, so the next is read as an opener too.
            let typed = "x <- r\"(a\"\n".repeat(openers);
            let code = format!("{typed}{script}");
            assert!(reread(&code) >= (openers * script.len()) as u64);
            let tree = parse_r(&code).unwrap_or_else(|error| panic!("{openers}: {error}"));
            let plain = with_parser(|parser| parser.parse(&code, None)).unwrap();
            assert_eq!(tree.root_node().to_sexp(), plain.root_node().to_sexp());
        }
        for len in [0, 1 << 20, 1 << 30, usize::MAX / 32] {
            assert!(16 * len as u64 <= raw_string_budget(len), "{len}");
        }
    }

    /// The depth of `tree` from a walk of every node.
    fn full_depth(tree: &tree_sitter::Tree) -> usize {
        let mut cursor = tree.walk();
        let mut depth = 0;
        let mut max_depth = 0;
        loop {
            if cursor.goto_first_child() {
                depth += 1;
                max_depth = max_depth.max(depth);
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    return max_depth;
                }
                depth -= 1;
            }
        }
    }

    #[test]
    fn pruned_depth_walk_matches_a_full_walk() {
        let chain = |terms: usize| format!("{}1\n", "1 + ".repeat(terms));
        let flat = "x <- f(a, b[1])\n".repeat(2000);
        let deep_among_shallow = format!("{flat}{}{flat}", chain(300));
        let nested_calls = format!("{}x{}\n", "f(".repeat(200), ")".repeat(200));
        let malformed = format!("{flat}x <- ]] {}x{}\n", "f(".repeat(200), ")".repeat(150));
        let parse = |code: &str| with_parser(|parser| parser.parse(code, None)).unwrap();
        let mut trees = vec![
            ("chain", parse(&chain(300))),
            ("flat", parse(&flat)),
            ("deep among shallow", parse(&deep_among_shallow)),
            ("nested calls", parse(&nested_calls)),
            ("malformed", parse(&malformed)),
        ];
        assert!(trees[4].1.root_node().has_error());

        // An incremental reparse that deepens the chain, as on-type
        // indentation reparses an edited tree.
        let mut old_tree = parse(&deep_among_shallow);
        let at = tree_sitter::Point::new(2000, 0);
        old_tree.edit(&tree_sitter::InputEdit {
            start_byte: flat.len(),
            old_end_byte: flat.len(),
            new_end_byte: flat.len() + 4,
            start_position: at,
            old_end_position: at,
            new_end_position: tree_sitter::Point::new(2000, 4),
        });
        let edited = format!("{flat}1 + {}{flat}", chain(300));
        let reparsed = with_parser(|parser| parser.parse(&edited, Some(&old_tree))).unwrap();
        assert_eq!(full_depth(&reparsed), full_depth(&parse(&edited)));
        trees.push(("incremental", reparsed));

        for (shape, tree) in &trees {
            let depth = full_depth(tree);
            for limit in [0, 1, 2, depth / 2, depth - 1, depth, depth + 1, 10_000] {
                assert_eq!(
                    walk_depth(tree, limit).over_limit,
                    (depth > limit).then_some(depth),
                    "{shape}: limit {limit}, depth {depth}"
                );
            }
        }

        // A shallow file costs one visit per statement plus the root.
        assert_eq!(walk_depth(&trees[1].1, 100).visited, 2001);
    }

    /// Every node of `tree`, in preorder, without recursion.
    fn all_nodes(tree: &tree_sitter::Tree) -> Vec<tree_sitter::Node<'_>> {
        let mut nodes = Vec::new();
        let mut cursor = tree.walk();
        loop {
            nodes.push(cursor.node());
            if cursor.goto_first_child() {
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    return nodes;
                }
            }
        }
    }

    fn assert_ancestors_match_parent_calls(code: &str) {
        let tree = with_parser(|parser| parser.parse(code, None)).expect("parse should succeed");
        for node in all_nodes(&tree) {
            let mut expected = Vec::new();
            let mut current = node;
            while let Some(parent) = current.parent() {
                expected.push(parent.id());
                current = parent;
            }
            let actual: Vec<usize> = ancestors(node).map(|ancestor| ancestor.id()).collect();
            assert_eq!(
                actual,
                expected,
                "ancestors of {} node at bytes {:?} in {code:?}",
                node.kind(),
                node.byte_range()
            );

            // A lineage answers what the `Node` methods would, for the node
            // and for each of its ancestors.
            let chain = lineage_chain(node);
            let lineage = Lineage::new(&chain);
            let id = |n: tree_sitter::Node| n.id();
            assert_eq!(lineage.node().id(), node.id());
            assert_eq!(lineage.ancestors().map(id).collect::<Vec<_>>(), expected);
            for step in std::iter::once(node).chain(ancestors(node)) {
                assert_eq!(
                    lineage.parent_of(step).map(id),
                    step.parent().map(id),
                    "parent of {} node at bytes {:?} in {code:?}",
                    step.kind(),
                    step.byte_range()
                );
                let of = lineage.of(step).expect("an ancestor is on the chain");
                assert_eq!(of.node().id(), step.id());
                assert_eq!(of.parent().map(id), step.parent().map(id));
            }
        }
    }

    /// A tree's clone shares its node ids, but its nodes are not on a lineage
    /// built in the original: `of` says so, and `parent_of` answers from the
    /// clone's own tree.
    #[test]
    fn lineage_does_not_claim_a_node_from_another_tree() {
        let code = "fun(gun(x))\n";
        let tree = with_parser(|parser| parser.parse(code, None)).expect("parse should succeed");
        let copy = tree.clone();
        // The only identifier spanning one byte.
        fn x(tree: &tree_sitter::Tree) -> tree_sitter::Node<'_> {
            all_nodes(tree)
                .into_iter()
                .find(|node| node.kind() == "identifier" && node.byte_range().len() == 1)
                .expect("x is in the tree")
        }
        let chain = lineage_chain(x(&tree));
        let lineage = Lineage::new(&chain);
        for foreign in std::iter::once(x(&copy)).chain(ancestors(x(&copy))) {
            assert!(
                lineage.of(foreign).is_none(),
                "{} node from a clone counted as on the chain",
                foreign.kind()
            );
            assert_eq!(
                lineage.parent_of(foreign).map(|n| n.id()),
                foreign.parent().map(|n| n.id())
            );
        }
    }

    #[test]
    fn ancestors_match_repeated_parent_calls() {
        for code in [
            "",
            "x",
            "x <- 1",
            "f <- function(a, b = a + 1) {\n  if (a) b else g(a)[[1]]$name\n}\n",
            "library(dplyr)\nmtcars |> filter(mpg > 20) |> summarise(n = n())\n",
            "y ~ a + b + c + (d | e)",
            "# only a comment\n",
            "x <- c(1, # trailing comment\n  2)\n",
            r#"s <- r"(raw string)"; t <- 'two' ; `back tick` <- NULL"#,
        ] {
            assert_ancestors_match_parent_calls(code);
        }
    }

    /// Zero-width MISSING nodes and ERROR subtrees take the special paths in
    /// tree-sitter's descent, so they are where the single descent could
    /// disagree with repeated `Node::parent` calls.
    #[test]
    fn ancestors_match_repeated_parent_calls_on_malformed_code() {
        for code in [
            "f(",
            "f(a, ",
            "x <- ",
            "if (",
            "function(x",
            "a +",
            "((((",
            "))))",
            "x[[1",
            "f(a = , b)",
            "x <- function(a) { if (a) { b } else",
            "1 +* 2\ny <- )\nz <- 3",
            "foo(bar(baz(",
            "x <- 'unterminated\ny <- 2",
            "for (i in ) {}",
            "a %>% \n",
        ] {
            assert_ancestors_match_parent_calls(code);
        }
    }

    /// The same equivalence over every R file in the repo's fixture, demo, and
    /// docs-example corpora, so real code (not only hand-picked snippets) backs
    /// the claim that `ancestors` is a drop-in for a `Node::parent` climb.
    #[test]
    fn ancestors_match_repeated_parent_calls_across_the_corpus() {
        let files = corpus();
        for code in &files {
            assert_ancestors_match_parent_calls(code);
        }
        assert!(
            files.len() > 50,
            "corpus walk found only {} R files",
            files.len()
        );
    }

    /// Every R file in the repo's fixture, demo, and docs-example corpora.
    fn corpus() -> Vec<String> {
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut pending = vec![
            repo.join("crates/raven/tests/fixtures"),
            repo.join("demo"),
            repo.join("docs/examples"),
        ];
        let mut files = Vec::new();
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).expect("corpus directory is readable") {
                let path = entry.expect("corpus entry is readable").path();
                if path.is_dir() {
                    pending.push(path);
                } else if path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("r"))
                    && let Ok(code) = std::fs::read_to_string(&path)
                {
                    files.push(code);
                }
            }
        }
        files
    }

    /// The deepest nesting of the bracket tokens in `tree`.
    fn parsed_bracket_depth(tree: &tree_sitter::Tree) -> usize {
        let mut depth = 0usize;
        let mut deepest = 0;
        for node in all_nodes(tree) {
            match node.kind() {
                "(" | "{" | "[" | "[[" if node.child_count() == 0 => {
                    depth += 1;
                    deepest = deepest.max(depth);
                }
                ")" | "}" | "]" | "]]" if node.child_count() == 0 => depth -= 1,
                _ => {}
            }
        }
        deepest
    }

    /// The pre-scan agrees with the parser on real code: strings, comments,
    /// and operators it skips are the ones the parser does not read as
    /// brackets. The raw-string reading matches the parsed brackets, and
    /// neither reading refuses any file. The corpus has no raw strings, so
    /// typical ones are added here.
    #[test]
    fn bracket_depth_matches_the_parser_across_the_corpus() {
        let raw_strings = [
            r#"pattern <- r"(\d+\.\d*)"
path <- R"(C:\Users\me\data (copy).csv)"
"#,
            r#"sql <- r"[SELECT "name", count(*) FROM t WHERE x IN ('a', 'b')]"
glue::glue(r"{({ value })}")
"#,
            r#"msg <- r"-(she said "hi" (twice))-"
html <- R'{<div class="a">)</div>}'
f(r"(x)", g(r'[y]'))
"#,
        ];
        let mut compared = 0;
        let mut with_raw = 0;
        for code in corpus().into_iter().chain(raw_strings.map(String::from)) {
            assert!(check_brackets(&code).is_ok(), "{code}");
            let tree = with_parser(|parser| parser.parse(&code, None)).unwrap();
            if tree.root_node().has_error() {
                continue;
            }
            assert_eq!(bracket_depth(&code), parsed_bracket_depth(&tree), "{code}");
            compared += 1;
            with_raw += usize::from(all_nodes(&tree).iter().any(|node| {
                node.kind() == "string"
                    && node
                        .utf8_text(code.as_bytes())
                        .is_ok_and(|text| text.starts_with(['r', 'R']))
            }));
        }
        assert!(compared > 50, "only {compared} corpus files parsed cleanly");
        assert!(
            with_raw >= raw_strings.len(),
            "only {with_raw} files with raw strings parsed cleanly"
        );
    }

    #[test]
    fn ancestors_of_root_is_empty() {
        let tree = with_parser(|parser| parser.parse("x <- 1", None)).expect("parse");
        assert_eq!(ancestors(tree.root_node()).count(), 0);
    }

    #[test]
    fn test_parser_initialized_with_r_language() {
        // Parser should be able to parse R code
        let result = with_parser(|parser| parser.parse("x <- 1", None).is_some());
        assert!(result, "Parser should successfully parse R code");
    }

    #[test]
    fn test_parser_reuse_on_same_thread() {
        // Multiple calls should succeed (reusing same parser)
        let result1 = with_parser(|parser| parser.parse("a <- 1", None).is_some());
        let result2 = with_parser(|parser| parser.parse("b <- 2", None).is_some());
        let result3 = with_parser(|parser| parser.parse("c <- 3", None).is_some());

        assert!(result1 && result2 && result3, "All parses should succeed");
    }

    #[test]
    fn test_parser_state_reset_between_uses() {
        // Parse a complete program
        let tree1 = with_parser(|parser| parser.parse("function(x) { x + 1 }", None));
        assert!(tree1.is_some());

        // Parse a different program - should work independently
        let tree2 = with_parser(|parser| parser.parse("y <- 42", None));
        assert!(tree2.is_some());

        // Verify trees are independent by checking their structure differs
        let tree1 = tree1.unwrap();
        let tree2 = tree2.unwrap();
        let root1 = tree1.root_node();
        let root2 = tree2.root_node();
        // Both roots are "program", but their children should differ
        assert_eq!(root1.kind(), "program");
        assert_eq!(root2.kind(), "program");
        // First child of tree1 is a function_definition, tree2 is a binary_operator (assignment)
        let child1 = root1.child(0).map(|n| n.kind());
        let child2 = root2.child(0).map(|n| n.kind());
        assert_ne!(child1, child2, "Trees should have different structure");
    }

    #[test]
    fn test_non_extra_children_filters_comments() {
        // R code with a comment between assignment children
        let code = "x <- # a comment\n  1";
        let tree = with_parser(|p| p.parse(code, None)).expect("parse should succeed");
        let root = tree.root_node();
        // The program root's first non-extra child is the binary_operator (assignment)
        let mut cursor = root.walk();
        let top_children = non_extra_children(root, &mut cursor);
        assert_eq!(top_children.len(), 1);
        let assignment = top_children[0];
        assert_eq!(assignment.kind(), "binary_operator");

        // The binary_operator has 3 real children (lhs, op, rhs) plus the comment
        let total = assignment.child_count();
        let mut cursor2 = assignment.walk();
        let filtered = non_extra_children(assignment, &mut cursor2);
        assert_eq!(filtered.len(), 3, "should have lhs, op, rhs");
        assert!(
            total > 3,
            "unfiltered count ({total}) should exceed 3 because of the comment"
        );
    }
}

// ============================================================================
// Property Tests for Parser Instance Reuse
// Property 3: Parser Instance Reuse - validates Requirements 2.1, 2.2
// ============================================================================

#[cfg(test)]
mod property_tests {
    use super::*;
    use proptest::prelude::*;

    /// Generate valid R code snippets for parsing
    fn r_code_snippet() -> impl Strategy<Value = String> {
        prop_oneof![
            "[a-z][a-z0-9_]{0,5}".prop_map(|name| format!("{} <- 1", name)),
            "[a-z][a-z0-9_]{0,5}".prop_map(|name| format!("{} <- function(x) x + 1", name)),
            "[a-z][a-z0-9_]{0,5}".prop_map(|name| format!("print({})", name)),
            Just("x <- 1\ny <- 2".to_string()),
            Just("for (i in 1:10) print(i)".to_string()),
        ]
    }

    /// `text` with every `r` or `R` that could open a raw string replaced by
    /// `x`, which opens none and creates no new opener.
    fn without_raw_string_openers(text: &str) -> String {
        let mut bytes = text.as_bytes().to_vec();
        for i in 0..bytes.len().saturating_sub(1) {
            if matches!(bytes[i], b'r' | b'R')
                && matches!(bytes[i + 1], b'"' | b'\'')
                && (i == 0 || !word_byte(bytes[i - 1]))
            {
                bytes[i] = b'x';
            }
        }
        String::from_utf8(bytes).expect("only ASCII bytes were replaced")
    }

    /// Pieces of R text for the bracket readings: raw-string openers and
    /// closers, quotes, brackets, and the bytes that change how the scan reads
    /// an `r`.
    const R_PIECES: &[&str] = &[
        "r\"(", ")\"", "R'[", "]'", "r\"-{", "}-\"", "r", "R", "\"", "'", "`", "(", ")", "[", "]",
        "[[", "]]", "{", "}", "a", "_", ".", "1", "\u{e9}", " ", "\n", "#", "%", "\\", "-",
    ];

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2000))]

        /// Text without a raw-string opener reads the same with and without
        /// raw strings, and `check_brackets` gives the two-reading answer for
        /// any text.
        #[test]
        fn prop_readings_agree_without_a_raw_string_opener(
            text in prop::collection::vec(prop::sample::select(R_PIECES), 0..40)
                .prop_map(|pieces| pieces.concat())
        ) {
            let readings = |text: &str| {
                (
                    bracket_scan(text, Lexing::RawStrings).deepest,
                    bracket_scan(text, Lexing::NoRawStrings).deepest,
                )
            };
            let plain = without_raw_string_openers(&text);
            // `may_hold_raw_string` finds exactly the openers replaced here,
            // and with them gone the two readings agree.
            prop_assert_eq!(may_hold_raw_string(&text), plain != text);
            prop_assert!(!may_hold_raw_string(&plain));
            let (raw, no_raw) = readings(&plain);
            prop_assert_eq!(raw, no_raw);
            // Brackets past the limit, so both readings can be refused.
            let deep = format!("{text}{}", "(".repeat(MAX_OPEN_BRACKETS));
            let (raw, no_raw) = readings(&deep);
            let depth = raw.max(no_raw);
            let expected = if depth > MAX_OPEN_BRACKETS {
                Err(NestingError::Brackets { depth, limit: MAX_OPEN_BRACKETS })
            } else {
                Ok(())
            };
            prop_assert_eq!(check_brackets(&deep), expected);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        /// Property 3: For any sequence of R code snippets parsed on the same thread,
        /// the parser instance should be reused and all parses should succeed.
        #[test]
        fn prop_parser_instance_reuse(
            snippets in prop::collection::vec(r_code_snippet(), 1..10)
        ) {
            // All parses should succeed using the same thread-local parser
            for snippet in &snippets {
                let result = with_parser(|parser| parser.parse(snippet, None));
                prop_assert!(result.is_some(), "Parser should successfully parse: {}", snippet);
            }
        }

        /// Property 3 extended: Parser should handle varied code complexity
        #[test]
        fn prop_parser_handles_varied_complexity(
            simple in r_code_snippet(),
            complex in r_code_snippet()
        ) {
            // Parse simple code first
            let result1 = with_parser(|parser| parser.parse(&simple, None));
            prop_assert!(result1.is_some());

            // Parse complex code - should work independently
            let result2 = with_parser(|parser| parser.parse(&complex, None));
            prop_assert!(result2.is_some());

            // Parse simple again - parser state should not affect result
            let result3 = with_parser(|parser| parser.parse(&simple, None));
            prop_assert!(result3.is_some());
        }
    }
}
