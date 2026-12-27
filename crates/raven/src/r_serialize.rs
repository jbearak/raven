//! Bounded reader for R's binary serialization format (`saveRDS()`, `save()`).
//!
//! Raven needs a few facts that R keeps in small serialized files: the export
//! list of an installed package, its dataset index, the object names in a
//! project's `R/sysdata.rda`. This module reads just enough of the format to get
//! them without starting R. `r_metadata` turns the result into those facts.
//!
//! The format is the one `ReadItem` in R's `src/main/serialize.c` reads: a header,
//! then one item, written big-endian ("XDR"). Only that encoding is accepted, in
//! versions 2 and 3, uncompressed or compressed with gzip or bzip2. xz, zstd, and
//! the ASCII and little-endian encodings are refused.
//!
//! # Files are untrusted
//!
//! A project ships its own `sysdata.rda`, and an installed library can be
//! damaged, so a file can say anything:
//!
//! - **No recursion on file contents.** Skipping a value keeps its pending work
//!   in a heap-allocated list of at most [`MAX_PENDING`] entries, so nesting can't
//!   overflow the stack. Only [`Reader::value`] recurses, to [`MAX_KEPT_DEPTH`].
//! - **Decompressed size is a budget**, given by the caller, and is counted as the
//!   data is produced. Nothing is inflated in full first: the reader holds one
//!   [`BUFFER_BYTES`] buffer.
//! - **A length in the file is never allocated on trust.** It is checked against
//!   the remaining budget, and vectors grow as their elements arrive.
//! - **What is kept has limits of its own.** A back reference takes a few bytes to
//!   repeat a long name, so the budget doesn't bound it.
//! - **Checksums are verified.** The whole stream is read to its end, so gzip's
//!   and bzip2's checksums reject a damaged file instead of giving a wrong answer.
//!
//! Every function returns `None` for anything it doesn't fully understand. A
//! caller must treat that as "ask R", never as "empty".

use std::io::Read;

/// Read buffer between the decompressor and the reader.
const BUFFER_BYTES: usize = 64 * 1024;
/// Most entries in the list of values still to be skipped (16 MiB of memory).
const MAX_PENDING: usize = 1 << 20;
/// Most entries in the table of back-referenced symbols and environments.
const MAX_REFERENCES: usize = 1 << 20;
/// Most names, strings and list elements kept from one file.
const MAX_KEPT: usize = 1 << 20;
/// Most text in the names [`saved_object_names`] keeps from one file.
const MAX_NAME_BYTES: usize = 16 << 20;
/// Nesting depth to which [`read_rds`] keeps values. The metadata files it is
/// used on nest at most 5 deep; anything deeper than this is skipped.
const MAX_KEPT_DEPTH: usize = 12;
/// R's own limit on the length of a symbol (`MAXIDSIZE`).
const MAX_SYMBOL_BYTES: usize = 10_000;

/// Type codes from `Rinternals.h` and `serialize.c`.
mod code {
    pub(super) const SYMBOL: i32 = 1;
    pub(super) const PAIRLIST: i32 = 2;
    pub(super) const CLOSURE: i32 = 3;
    pub(super) const ENVIRONMENT: i32 = 4;
    pub(super) const PROMISE: i32 = 5;
    pub(super) const LANGUAGE: i32 = 6;
    pub(super) const SPECIAL: i32 = 7;
    pub(super) const BUILTIN: i32 = 8;
    pub(super) const CHARS: i32 = 9;
    pub(super) const LOGICAL: i32 = 10;
    pub(super) const INTEGER: i32 = 13;
    pub(super) const REAL: i32 = 14;
    pub(super) const COMPLEX: i32 = 15;
    pub(super) const STRINGS: i32 = 16;
    pub(super) const DOTS: i32 = 17;
    pub(super) const LIST: i32 = 19;
    pub(super) const EXPRESSION: i32 = 20;
    pub(super) const BYTECODE: i32 = 21;
    pub(super) const EXTERNAL_POINTER: i32 = 22;
    pub(super) const WEAK_REFERENCE: i32 = 23;
    pub(super) const RAW: i32 = 24;
    pub(super) const OBJECT: i32 = 25;

    pub(super) const ALTREP: i32 = 238;
    pub(super) const ATTRIBUTED_PAIRLIST: i32 = 239;
    pub(super) const ATTRIBUTED_LANGUAGE: i32 = 240;
    pub(super) const BASE_ENVIRONMENT: i32 = 241;
    pub(super) const EMPTY_ENVIRONMENT: i32 = 242;
    pub(super) const BYTECODE_REPEAT: i32 = 243;
    pub(super) const BYTECODE_REPEATED: i32 = 244;
    pub(super) const PERSISTENT: i32 = 247;
    pub(super) const PACKAGE: i32 = 248;
    pub(super) const NAMESPACE: i32 = 249;
    pub(super) const BASE_NAMESPACE: i32 = 250;
    pub(super) const MISSING_ARGUMENT: i32 = 251;
    pub(super) const UNBOUND_VALUE: i32 = 252;
    pub(super) const GLOBAL_ENVIRONMENT: i32 = 253;
    pub(super) const NULL: i32 = 254;
    pub(super) const REFERENCE: i32 = 255;
}

/// The integer that starts every item: a type code and what follows it.
#[derive(Clone, Copy)]
struct Flags(i32);

impl Flags {
    fn kind(self) -> i32 {
        self.0 & 0xff
    }
    fn has_attributes(self) -> bool {
        self.0 & 0x200 != 0
    }
    fn has_tag(self) -> bool {
        self.0 & 0x400 != 0
    }
    /// The object's general-purpose bits, which hold a string's encoding.
    fn levels(self) -> i32 {
        self.0 >> 12
    }
}

/// An R value reduced to what Raven reads from metadata files.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Value {
    pub(crate) data: Data,
    /// The `names` attribute; empty when absent.
    pub(crate) names: Vec<Option<String>>,
    /// The `dim` attribute; empty when absent.
    pub(crate) dim: Vec<i32>,
}

/// See [`Value`]. A string is `None` when it is `NA` or its text isn't certain
/// (see [`decode`]).
#[derive(Debug, Default, PartialEq)]
pub(crate) enum Data {
    Null,
    Strings(Vec<Option<String>>),
    /// An integer or logical vector.
    Integers(Vec<i32>),
    List(Vec<Value>),
    /// A valid value that no caller reads.
    #[default]
    Other,
}

impl Value {
    /// The element called `name`, or `None` when this isn't a list with one.
    pub(crate) fn field(&self, name: &str) -> Option<&Value> {
        let Data::List(items) = &self.data else {
            return None;
        };
        let index = self
            .names
            .iter()
            .position(|candidate| candidate.as_deref() == Some(name))?;
        items.get(index)
    }

    /// The strings of a character vector, or no strings for `NULL`. `None` when
    /// this is another type or some string's text isn't certain.
    pub(crate) fn strings(&self) -> Option<Vec<&str>> {
        match &self.data {
            Data::Null => Some(Vec::new()),
            Data::Strings(items) => items.iter().map(Option::as_deref).collect(),
            _ => None,
        }
    }
}

/// Read a `saveRDS()` file. `budget` caps the decompressed size in bytes.
pub(crate) fn read_rds(bytes: &[u8], budget: u64) -> Option<Value> {
    let mut reader = Reader::new(Input::new(bytes, budget)?)?;
    let value = reader.value(0)?;
    reader.input.finish()?;
    Some(value)
}

/// The names `load()` would define from a `save()` file, hidden ones included.
/// `budget` caps the decompressed size in bytes.
pub(crate) fn saved_object_names(bytes: &[u8], budget: u64) -> Option<Vec<String>> {
    let mut input = Input::new(bytes, budget)?;
    if !matches!(&input.exact::<5>()?, b"RDX2\n" | b"RDX3\n") {
        return None;
    }
    let mut reader = Reader::new(input)?;
    let mut names = Vec::new();
    let mut name_bytes = 0;
    // `save()` writes one pairlist, tagged with the object names.
    loop {
        let flags = reader.flags()?;
        match flags.kind() {
            code::NULL => break,
            code::PAIRLIST if flags.has_tag() && !flags.has_attributes() => {
                let name = reader.tag()??;
                reader.keep = reader.keep.checked_sub(1)?;
                name_bytes += name.len();
                if name_bytes > MAX_NAME_BYTES {
                    return None;
                }
                names.push(name);
                reader.skip_items(1)?;
            }
            _ => return None,
        }
    }
    reader.input.finish()?;
    Some(names)
}

/// Decompressed bytes, produced on demand and counted against a budget.
struct Input<'a> {
    source: Box<dyn Read + 'a>,
    buffer: Vec<u8>,
    start: usize,
    end: usize,
    /// Bytes that may still be taken from `source`.
    budget: u64,
}

impl<'a> Input<'a> {
    fn new(bytes: &'a [u8], budget: u64) -> Option<Self> {
        let source: Box<dyn Read + 'a> = if bytes.starts_with(&[0x1f, 0x8b]) {
            Box::new(flate2::bufread::MultiGzDecoder::new(bytes))
        } else if bytes.starts_with(b"BZh") {
            Box::new(bzip2::bufread::MultiBzDecoder::new(bytes))
        } else if bytes.starts_with(b"X\n") || bytes.starts_with(b"RDX") {
            Box::new(bytes)
        } else {
            return None;
        };
        Some(Input {
            source,
            buffer: vec![0; BUFFER_BYTES],
            start: 0,
            end: 0,
            budget,
        })
    }

    fn available(&self) -> usize {
        self.end - self.start
    }

    /// Refill the empty buffer. `Some(false)` at the end of the stream; `None`
    /// on a decompression error or when the budget is spent.
    fn refill(&mut self) -> Option<bool> {
        debug_assert_eq!(self.available(), 0);
        self.start = 0;
        self.end = 0;
        let read = self.source.read(&mut self.buffer).ok()?;
        self.budget = self.budget.checked_sub(read as u64)?;
        self.end = read;
        Some(read > 0)
    }

    /// Hand the next `count` bytes to `each` in pieces.
    fn for_each_piece(&mut self, mut count: u64, mut each: impl FnMut(&[u8])) -> Option<()> {
        if count > self.budget.saturating_add(self.available() as u64) {
            return None;
        }
        while count > 0 {
            if self.available() == 0 && !self.refill()? {
                return None;
            }
            let piece = usize::try_from(count)
                .unwrap_or(usize::MAX)
                .min(self.available());
            each(&self.buffer[self.start..self.start + piece]);
            self.start += piece;
            count -= piece as u64;
        }
        Some(())
    }

    fn skip(&mut self, count: u64) -> Option<()> {
        self.for_each_piece(count, |_| {})
    }

    fn exact<const N: usize>(&mut self) -> Option<[u8; N]> {
        let mut out = [0; N];
        if self.available() >= N {
            out.copy_from_slice(&self.buffer[self.start..self.start + N]);
            self.start += N;
            return Some(out);
        }
        let mut filled = 0;
        self.for_each_piece(N as u64, |piece| {
            out[filled..filled + piece.len()].copy_from_slice(piece);
            filled += piece.len();
        })?;
        Some(out)
    }

    fn bytes(&mut self, count: usize) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        self.for_each_piece(count as u64, |piece| out.extend_from_slice(piece))?;
        Some(out)
    }

    /// Read to the end of the stream, which verifies its checksums.
    fn finish(mut self) -> Option<()> {
        loop {
            self.start = self.end;
            if !self.refill()? {
                return Some(());
            }
        }
    }
}

/// Work left while skipping a value. The last entry is next.
enum Pending {
    /// This many items.
    Items(u64),
    /// The body of a byte-code object: its code, then its constants.
    Bytecode,
    /// A count, then that many byte-code constants.
    ConstantCount,
    Constants(u64),
    /// One byte-code constant's language tree, starting with its type code.
    Language,
}

struct Reader<'a> {
    input: Input<'a>,
    /// Whether unmarked non-ASCII text in this file is UTF-8.
    native_utf8: bool,
    /// Everything later items can refer back to. A symbol keeps its name if the
    /// name's text is certain; environments and the rest are `None`.
    references: Vec<Option<Box<str>>>,
    /// Names, strings and list elements that may still be kept.
    keep: usize,
}

impl<'a> Reader<'a> {
    /// Read the header that follows any `RDX3` magic number.
    fn new(mut input: Input<'a>) -> Option<Self> {
        if &input.exact::<2>()? != b"X\n" {
            return None;
        }
        let mut reader = Reader {
            input,
            native_utf8: false,
            references: Vec::new(),
            keep: MAX_KEPT,
        };
        let version = reader.int()?;
        // The writing R version and the oldest R that can read the file.
        reader.input.skip(8)?;
        match version {
            2 => {}
            3 => {
                let length = usize::try_from(reader.int()?).ok()?;
                if length > 64 {
                    return None;
                }
                reader.native_utf8 = reader.input.bytes(length)? == b"UTF-8";
            }
            _ => return None,
        }
        Some(reader)
    }

    fn int(&mut self) -> Option<i32> {
        self.input.exact().map(i32::from_be_bytes)
    }

    fn flags(&mut self) -> Option<Flags> {
        self.int().map(Flags)
    }

    /// The length of an atomic vector or list.
    fn length(&mut self) -> Option<u64> {
        match self.int()? {
            -1 => {
                let high = u64::try_from(self.int()?).ok()?;
                let low = u64::from(self.int()? as u32);
                (high <= 65_536).then_some((high << 32) | low)
            }
            length => u64::try_from(length).ok(),
        }
    }

    fn add_reference(&mut self, name: Option<String>) -> Option<()> {
        if self.references.len() >= MAX_REFERENCES {
            return None;
        }
        self.references.push(name.map(String::into_boxed_str));
        Some(())
    }

    /// The text of a string item whose flags have been read. The outer `None`
    /// is a malformed file, the inner one `NA` or text that isn't certain.
    fn chars(&mut self, flags: Flags, longest: usize) -> Option<Option<String>> {
        // No version of R that writes these formats gives a string attributes.
        if flags.kind() != code::CHARS || flags.has_attributes() {
            return None;
        }
        let length = match self.int()? {
            -1 => return Some(None),
            length => usize::try_from(length).ok()?,
        };
        if length > longest {
            return None;
        }
        let bytes = self.input.bytes(length)?;
        Some(decode(bytes, flags.levels(), self.native_utf8))
    }

    /// Read the symbol whose flags are `flags`, or look up a reference to one.
    fn symbol(&mut self, flags: Flags) -> Option<Option<String>> {
        match flags.kind() {
            code::SYMBOL => {
                let flags = self.flags()?;
                let name = self.chars(flags, MAX_SYMBOL_BYTES)?;
                self.add_reference(name.clone())?;
                Some(name)
            }
            code::REFERENCE => {
                let index = self.reference_index(flags)?;
                Some(self.references[index].as_deref().map(str::to_owned))
            }
            _ => None,
        }
    }

    /// Where a back reference points, as an index into `references`.
    fn reference_index(&mut self, flags: Flags) -> Option<usize> {
        let index = match flags.0 >> 8 {
            0 => self.int()?,
            packed => packed,
        };
        let index = usize::try_from(index).ok()?.checked_sub(1)?;
        (index < self.references.len()).then_some(index)
    }

    /// A pairlist node's tag, which must be a symbol.
    fn tag(&mut self) -> Option<Option<String>> {
        let flags = self.flags()?;
        self.symbol(flags)
    }

    /// Read one item, keeping what [`Value`] describes and skipping the rest.
    fn value(&mut self, depth: usize) -> Option<Value> {
        let flags = self.flags()?;
        let data = match flags.kind() {
            code::NULL => {
                return Some(Value {
                    data: Data::Null,
                    ..Value::default()
                });
            }
            code::STRINGS => Data::Strings(self.string_vector()?),
            code::LOGICAL | code::INTEGER => Data::Integers(self.integer_vector()?),
            code::LIST if depth < MAX_KEPT_DEPTH => {
                let length = self.length()?;
                let mut items = Vec::new();
                for _ in 0..length {
                    self.keep = self.keep.checked_sub(1)?;
                    items.push(self.value(depth + 1)?);
                }
                Data::List(items)
            }
            _ => {
                self.skip_item(flags)?;
                return Some(Value::default());
            }
        };
        let mut value = Value {
            data,
            ..Value::default()
        };
        if flags.has_attributes() {
            self.attributes(&mut value)?;
        }
        Some(value)
    }

    fn string_vector(&mut self) -> Option<Vec<Option<String>>> {
        let length = self.length()?;
        let mut strings = Vec::new();
        for _ in 0..length {
            self.keep = self.keep.checked_sub(1)?;
            let flags = self.flags()?;
            strings.push(self.chars(flags, usize::MAX)?);
        }
        Some(strings)
    }

    fn integer_vector(&mut self) -> Option<Vec<i32>> {
        let length = self.length()?;
        let mut integers = Vec::new();
        for _ in 0..length {
            integers.push(self.int()?);
        }
        Some(integers)
    }

    /// Read the attribute pairlist that follows a vector.
    fn attributes(&mut self, value: &mut Value) -> Option<()> {
        loop {
            let flags = self.flags()?;
            match flags.kind() {
                code::NULL => return Some(()),
                code::PAIRLIST if flags.has_tag() && !flags.has_attributes() => {}
                _ => return None,
            }
            let tag = self.tag()?;
            match tag.as_deref() {
                Some("names") => {
                    let flags = self.flags()?;
                    if flags.kind() != code::STRINGS || flags.has_attributes() {
                        return None;
                    }
                    value.names = self.string_vector()?;
                }
                Some("dim") => {
                    let flags = self.flags()?;
                    if flags.kind() != code::INTEGER || flags.has_attributes() {
                        return None;
                    }
                    value.dim = self.integer_vector()?;
                }
                _ => self.skip_items(1)?,
            }
        }
    }

    fn skip_items(&mut self, count: u64) -> Option<()> {
        self.skip(vec![Pending::Items(count)])
    }

    /// Skip the rest of the item whose flags have been read.
    fn skip_item(&mut self, flags: Flags) -> Option<()> {
        let mut pending = Vec::new();
        self.start_skipping(flags, &mut pending)?;
        self.skip(pending)
    }

    /// Run `pending` until it is empty.
    ///
    /// An entry that has one step left is removed before that step runs, so the
    /// tail of a pairlist (its last item) adds nothing: a list of any length is
    /// skipped in constant space, and only real nesting deepens `pending`.
    fn skip(&mut self, mut pending: Vec<Pending>) -> Option<()> {
        while let Some(next) = pending.pop() {
            if pending.len() >= MAX_PENDING {
                return None;
            }
            match next {
                Pending::Items(0) | Pending::Constants(0) => {}
                Pending::Items(count) => {
                    if count > 1 {
                        pending.push(Pending::Items(count - 1));
                    }
                    let flags = self.flags()?;
                    self.start_skipping(flags, &mut pending)?;
                }
                Pending::Bytecode => {
                    pending.push(Pending::ConstantCount);
                    pending.push(Pending::Items(1));
                }
                Pending::ConstantCount => {
                    let count = u64::try_from(self.int()?).ok()?;
                    pending.push(Pending::Constants(count));
                }
                Pending::Constants(count) => {
                    if count > 1 {
                        pending.push(Pending::Constants(count - 1));
                    }
                    match self.int()? {
                        code::BYTECODE => pending.push(Pending::Bytecode),
                        kind => self.skip_language(kind, &mut pending)?,
                    }
                }
                Pending::Language => {
                    let kind = self.int()?;
                    self.skip_language(kind, &mut pending)?;
                }
            }
        }
        Some(())
    }

    /// `ReadItem_Recursive`: consume an item's own fields and list its children.
    fn start_skipping(&mut self, flags: Flags, pending: &mut Vec<Pending>) -> Option<()> {
        // Children come before the attributes, except in pairlists, so push the
        // attributes first.
        let attributes = u64::from(flags.has_attributes());
        match flags.kind() {
            code::NULL
            | code::EMPTY_ENVIRONMENT
            | code::BASE_ENVIRONMENT
            | code::GLOBAL_ENVIRONMENT
            | code::UNBOUND_VALUE
            | code::MISSING_ARGUMENT
            | code::BASE_NAMESPACE => return Some(()),
            code::REFERENCE => {
                self.reference_index(flags)?;
                return Some(());
            }
            code::SYMBOL => {
                self.symbol(flags)?;
                return Some(());
            }
            code::PERSISTENT | code::PACKAGE | code::NAMESPACE => {
                if self.int()? != 0 {
                    return None;
                }
                let count = u64::try_from(self.int()?).ok()?;
                // R adds the reference after the strings, which can't contain one.
                self.add_reference(None)?;
                pending.push(Pending::Items(count));
                return Some(());
            }
            code::ENVIRONMENT => {
                // Locked flag; then enclosure, frame, hash table, attributes.
                self.int()?;
                self.add_reference(None)?;
                pending.push(Pending::Items(4));
                return Some(());
            }
            code::PAIRLIST | code::CLOSURE | code::PROMISE | code::LANGUAGE | code::DOTS => {
                // Attributes, tag, value, rest of the list.
                let tag = u64::from(flags.has_tag());
                pending.push(Pending::Items(attributes + tag + 2));
                return Some(());
            }
            code::ALTREP => {
                // Class, state, attributes.
                pending.push(Pending::Items(3));
                return Some(());
            }
            _ => {}
        }
        if attributes > 0 {
            pending.push(Pending::Items(1));
        }
        match flags.kind() {
            code::EXTERNAL_POINTER => {
                self.add_reference(None)?;
                pending.push(Pending::Items(2));
            }
            code::WEAK_REFERENCE => self.add_reference(None)?,
            code::SPECIAL | code::BUILTIN => {
                let length = u64::try_from(self.int()?).ok()?;
                self.input.skip(length)?;
            }
            code::CHARS => match self.int()? {
                -1 => {}
                length => self.input.skip(u64::try_from(length).ok()?)?,
            },
            code::LOGICAL | code::INTEGER => self.skip_vector(4)?,
            code::REAL => self.skip_vector(8)?,
            code::COMPLEX => self.skip_vector(16)?,
            code::RAW => self.skip_vector(1)?,
            code::STRINGS | code::LIST | code::EXPRESSION => {
                let length = self.length()?;
                pending.push(Pending::Items(length));
            }
            code::BYTECODE => {
                // Size of the table of repeated language trees.
                self.int()?;
                pending.push(Pending::Bytecode);
            }
            code::OBJECT => {}
            _ => return None,
        }
        Some(())
    }

    fn skip_vector(&mut self, width: u64) -> Option<()> {
        let length = self.length()?;
        self.input.skip(length.checked_mul(width)?)
    }

    /// `ReadBCLang`: language inside byte code, where the type code stands alone
    /// and repeated trees are written once.
    fn skip_language(&mut self, mut kind: i32, pending: &mut Vec<Pending>) -> Option<()> {
        match kind {
            code::BYTECODE_REPEAT => {
                self.int()?;
                return Some(());
            }
            code::BYTECODE_REPEATED => {
                self.int()?;
                kind = self.int()?;
            }
            _ => {}
        }
        // Tag, then value and rest; the attributed kinds put attributes first.
        let before = match kind {
            code::LANGUAGE | code::PAIRLIST => 1,
            code::ATTRIBUTED_LANGUAGE | code::ATTRIBUTED_PAIRLIST => 2,
            // Any other constant: its flags follow, so the code read is spare.
            _ => {
                pending.push(Pending::Items(1));
                return Some(());
            }
        };
        pending.push(Pending::Language);
        pending.push(Pending::Language);
        pending.push(Pending::Items(before));
        Some(())
    }
}

/// The text of a string with encoding bits `levels`, or `None` when it isn't
/// certain: bytes that are marked as such or are invalid, Windows-1252's extra
/// characters under a latin1 mark, or an unmarked encoding other than UTF-8.
fn decode(bytes: Vec<u8>, levels: i32, native_utf8: bool) -> Option<String> {
    const LATIN1: i32 = 1 << 2;
    const UTF8: i32 = 1 << 3;
    if levels & LATIN1 != 0 && !bytes.is_ascii() {
        return bytes
            .iter()
            .map(|&byte| (!(0x80..0xa0).contains(&byte)).then_some(char::from(byte)))
            .collect();
    }
    if bytes.is_ascii() || levels & UTF8 != 0 || native_utf8 {
        return String::from_utf8(bytes).ok();
    }
    None
}

#[cfg(test)]
#[path = "r_serialize_tests.rs"]
mod tests;
