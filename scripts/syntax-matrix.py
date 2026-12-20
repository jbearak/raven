#!/usr/bin/env python3
"""Generate R-labelled cases and record a reference raven check (offline only)."""

import argparse
import json
from pathlib import Path
import random
import subprocess
from tempfile import TemporaryDirectory
from typing import NamedTuple


class Edit(NamedTuple):
    kind: str
    clean: str
    broken: str
    first: int = 1
    last: int = 1


# Kind, clean statement, replacement, inclusive fault rows within the statement.
# Leave clean bodies outside header windows so misplaced reports count against us.
EDITS = [
    Edit("operator", "x <- a + 2", "x <- a + * 2"),
    Edit("comma", "f(x,\n  y)", "f(x\n  y)", 1, 2),
    Edit("header", "g <- function(x) {\n  x\n}", "g <- function(x {\n  x\n}"),
    Edit("lambda", r"g <- \(x) { x }", r"g <- \(x { x }"),
    Edit("condition", "list(if (a) {1}, 2)", "list(if (a {1}), 2)"),
    Edit("loop", "for (i in xs) {\n  f(i)\n}", "for (i in xs {\n  f(i)\n}"),
    Edit("in", "for (i in xs) if (i) f(i)", "for (i xs) if (i) f(i)"),
    Edit("callback", "lapply(xs, function(x) {\n  f(x)\n})",
         "lapply(xs, function(x) {\n  f(x))\n})", 2, 2),
    Edit("handler", "tryCatch(x, error = function(e) {\n  f(e) # log\n})",
         "tryCatch(x, error = function(e) {\n  f(e # log\n})", 2, 2),
    Edit("open", "local({\n  x\n})", "local{\n  x\n})", 1, 3),
    Edit("subscript", "x <- a[[1]]", "x <- a[[1]"),
    Edit("mismatch", "x <- f(a[1])", "x <- f(a[1))"),
    Edit("else", "if (x) f(x) else y", "f(x) else y"),
    Edit("tail", 'x <- "😀"; f(a, b)', 'x <- "😀"; f(a b)'),
    Edit("juxtaposition", "x <- 1; y <- 2", "x <- 1 y <- 2"),
]
WRAPPERS = [("", ""), ("outer <- function(x) {\n", "}\n"), ("local({\n", "})\n")]
GAPS = ["z <- 1", "# for while repeat", 's <- r"(;})"', "a %;#% b", "L <- 5L; i <- 2i"]


def candidates(count):
    for edit in EDITS:
        # Both isolated and paired cases must use the same row offsets.
        assert edit.clean.count("\n") == edit.broken.count("\n"), edit.kind
    for seed in (623713, 920661):
        rng = random.Random(seed)
        for i in range(count):
            head, end = rng.choice(WRAPPERS)
            gap = rng.choice(GAPS)
            left, right = rng.sample(EDITS, 2)
            # Cycle through clean, single-edit and paired cases. Keep a
            # complete statement or comment between independent fault windows.
            selected = ((), (0,), (1,), (0, 1), (0, 1))[i % 5]
            for eol in ("\n", "\r\n"):
                def source(indices):
                    body = [left.broken if 0 in indices else left.clean, gap,
                            right.broken if 1 in indices else right.clean, "z"]
                    return (head + "\n".join(body) + "\n" + end).replace("\n", eol)

                faults = []
                for index in selected:
                    edit = (left, right)[index]
                    offset = head.count("\n")
                    if index == 1:
                        offset += left.broken.count("\n") + 2
                    faults.append((edit.kind, edit.first + offset, edit.last + offset, source([index])))
                yield source(()), source(selected), faults


# Parse the actual file bytes (including CRLF). No generated code is evaluated.
LABEL = r"""
for (file in readLines("stdin")) {
    row <- tryCatch({
        parse(file = file, keep.source = FALSE, encoding = "UTF-8")
        0L
    }, error = function(e) {
        m <- strsplit(conditionMessage(e), ":", fixed = TRUE)[[1]]
        stopifnot(m[1] == file, as.integer(m[2]) > 0)
        as.integer(m[2])
    })
    cat(row, "\n")
}
"""


def labelled(count):
    cases = list(candidates(count))
    texts = {}
    for clean, code, faults in cases:
        texts[clean] = texts[code] = None
        for *_, single in faults:
            texts[single] = None
    with TemporaryDirectory() as tmp:
        names = []
        for i, text in enumerate(texts):
            names.append(f"{i}.R")
            (Path(tmp) / names[-1]).write_bytes(text.encode())
        rows = subprocess.check_output(["Rscript", "--vanilla", "-e", LABEL], cwd=tmp,
                                       input="\n".join(names) + "\n", text=True)
    labels = dict(zip(texts, map(int, rows.split()), strict=True))
    seen = set()
    for clean, code, faults in cases:
        if labels[clean]:
            raise ValueError(f"invalid control at row {labels[clean]}: {clean}")
        # A valid combination of invalid edits is a cancellation. Also reject
        # edits that were already legal on their own in this enclosing context.
        if (code in seen or (faults and not labels[code])
                or any(not labels[single] for *_, single in faults)):
            continue
        # A single report must never be able to satisfy both edits.
        windows = [set(range(a, b + 1)) | {labels[s]} for _, a, b, s in faults]
        if len(windows) == 2 and not windows[0].isdisjoint(windows[1]):
            continue
        seen.add(code)
        yield dict(source=code, r_row=labels[code] or None,
                   faults=[dict(kind=k, first=a, last=b, r_row=labels[s])
                           for k, a, b, s in faults], baseline=[])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path, help="baseline raven binary")
    parser.add_argument("output", type=Path, help="new JSONL file")
    parser.add_argument("--count", type=int, default=80, help="draws per seed before LF/CRLF pairing")
    args = parser.parse_args()
    if args.count < 5:
        parser.error("--count must include at least one cycle of five draws")
    cases = list(labelled(args.count))
    with TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "raven.toml").write_text("packages.enabled = false\n")
        for i, case in enumerate(cases):
            (root / f"{i}.R").write_bytes(case["source"].encode())
        result = subprocess.run([args.reference.resolve(), "check", "--workspace", ".",
                                 "--format", "json", "."], cwd=root, stdout=subprocess.PIPE)
        if result.returncode not in (0, 1):
            result.check_returncode()
        for entry in json.loads(result.stdout):
            d = entry["diagnostic"]
            if d["severity"] == 1:
                start, end = d["range"]["start"], d["range"]["end"]
                cases[int(Path(entry["path"]).stem)]["baseline"].append(
                    [start["line"] + 1, start["character"] + 1,
                     end["line"] + 1, end["character"] + 1, d["message"]])
    with args.output.open("x", encoding="utf-8", newline="\n") as out:
        for case in cases:
            case["baseline"].sort()
            print(json.dumps(case, ensure_ascii=False, separators=(",", ":")), file=out)


if __name__ == "__main__":
    main()
