#!/usr/bin/env python3
"""Extract the assertion needles of the e2e doc tests (docs/specs/2026-11-29-v2-ci-and-doc-tests.md, D3a).

For every `docs_*.rs` file in the directory given (default e2e/tests) print one sorted line per string literal:

    <file>\t<tag>\t<literal as a JSON string>

Tags:
  must-appear[<doc>]      a needle that must be in the document <doc> (an `assert_mentions` needle, or a literal in
                          `assert!(x.contains(..))`); <doc> is the first literal of the document argument, `?` when it is not literal
  must-not-appear[<doc>]  the same for `assert_absent` and `assert!(!x.contains(..))`
  name / doc              the first two arguments of the assert helpers (display name, document expression)
  other:<call>            any other literal; <call> is the innermost call/macro it is an argument of (`-` for none)
A literal in `format!(..)` is a TEMPLATE and is prefixed `fmt:`. A `for .. in a..b {` header is recorded as
`other:for` with its source text, so a computed needle keeps its template and its range. `concat!` is joined. Raw and
escaped strings are compared by value. Needle arguments that are constants or `let` bindings are resolved to their
literals (extra lines tagged like the call that uses them).

The private helper definitions this change deletes (`read_norm`, `read_raw`, `repo_root`, `root`, `assert_mentions`,
the plain `assert_absent`) are skipped only when their whole body is one of the known bodies in KNOWN_HELPERS (compared
without whitespace); a modified copy is kept and its literals are counted. Limitations (needle arguments that are not literals,
constants or `let` bindings, e.g. function calls) are listed on stderr as `UNRESOLVED file:line`.

Usage: python3 -B scripts/doc-test-needles.py [--dir DIR] [--counts] [--files-from-stdin]
(-B: write no bytecode; the script also sets sys.dont_write_bytecode for the modules it imports.)
"""
import glob
import json
import os
import re
import sys

# Never leave bytecode in the repository (also when this file is imported, e.g. from a scratch script).
sys.dont_write_bytecode = True

KNOWN_HELPERS = {
    "fnassert_mentions(name:&str,doc:&str,needles:&[&str]){letmissing:Vec<&&str>=needles.iter().filter(|n|!doc.contains(**n)).collect();assert!(missing.is_empty(),\"{name}doesnotmention:{missing:?}\");}",
    "fnassert_absent(name:&str,doc:&str,needles:&[&str]){letpresent:Vec<&&str>=needles.iter().filter(|n|doc.contains(**n)).collect();assert!(present.is_empty(),\"{name}stillcontainsstaletext:{present:?}\");}",
    "fnread_norm(rel:&str)->String{letraw=std::fs::read_to_string(repo_root().join(rel)).unwrap_or_else(|e|panic!(\"reading{rel}:{e}\"));raw.split_whitespace().collect::<Vec<_>>().join(\"\")}",
    "fnread_norm(rel:&str)->String{letroot=PathBuf::from(env!(\"CARGO_MANIFEST_DIR\")).parent().expect(\"e2ecratehasaparent\").to_path_buf();letraw=std::fs::read_to_string(root.join(rel)).unwrap_or_else(|e|panic!(\"reading{rel}:{e}\"));raw.split_whitespace().collect::<Vec<_>>().join(\"\")}",
    "fnread_norm(rel:&str)->String{letroot=PathBuf::from(env!(\"CARGO_MANIFEST_DIR\")).parent().expect(\"e2ecratehasaparent\").to_path_buf();std::fs::read_to_string(root.join(rel)).unwrap_or_else(|e|panic!(\"reading{rel}:{e}\")).split_whitespace().collect::<Vec<_>>().join(\"\")}",
    "fnread_norm(rel:&str)->String{read_raw(rel).split_whitespace().collect::<Vec<_>>().join(\"\")}",
    "fnread_norm(rel:&str)->String{std::fs::read_to_string(repo_root().join(rel)).unwrap_or_else(|e|panic!(\"reading{rel}:{e}\")).split_whitespace().collect::<Vec<_>>().join(\"\")}",
    "fnread_norm(rel:&str)->String{std::fs::read_to_string(root().join(rel)).unwrap_or_else(|e|panic!(\"reading{rel}:{e}\")).split_whitespace().collect::<Vec<_>>().join(\"\")}",
    "fnread_raw(rel:&str)->String{std::fs::read_to_string(repo_root().join(rel)).unwrap_or_else(|e|panic!(\"reading{rel}:{e}\"))}",
    "fnread_raw(rel:&str)->String{std::fs::read_to_string(root().join(rel)).unwrap_or_else(|e|panic!(\"reading{rel}:{e}\"))}",
    "fnrepo_root()->PathBuf{PathBuf::from(env!(\"CARGO_MANIFEST_DIR\")).parent().expect(\"e2ecratehasaparent\").to_path_buf()}",
    "fnroot()->PathBuf{PathBuf::from(env!(\"CARGO_MANIFEST_DIR\")).parent().expect(\"e2ecratehasaparent\").to_path_buf()}",
}
# The helper's own self-test is not a doc test (it asserts the helper, not a document).
EXCLUDE = {"docs_support_selftest.rs"}
HELPER_NAMES = {"assert_mentions", "assert_absent", "read_norm", "read_raw", "repo_root", "root"}
ASSERT_NEEDLE = {"assert_mentions": "must-appear", "assert_absent": "must-not-appear"}
ASSERT_MACROS = {"assert", "assert_eq", "assert_ne", "debug_assert"}
KEYWORDS = {"let", "mut", "if", "else", "for", "in", "match", "return", "fn", "true", "false", "as", "ref", "move", "self", "Some", "None", "Ok", "Err"}


class Tok:
    __slots__ = ("kind", "text", "val", "start", "end")

    def __init__(self, kind, text, val, start, end):
        self.kind, self.text, self.val, self.start, self.end = kind, text, val, start, end


def unescape(body):
    out, i = [], 0
    while i < len(body):
        c = body[i]
        if c != "\\":
            out.append(c)
            i += 1
            continue
        i += 1
        e = body[i]
        simple = {"n": "\n", "t": "\t", "r": "\r", "0": "\0", "\\": "\\", '"': '"', "'": "'"}
        if e in simple:
            out.append(simple[e])
            i += 1
        elif e == "x":
            out.append(chr(int(body[i + 1:i + 3], 16)))
            i += 3
        elif e == "u":
            j = body.index("}", i)
            out.append(chr(int(body[i + 2:j], 16)))
            i = j + 1
        elif e == "\n" or e == "\r":
            while i < len(body) and body[i] in " \t\r\n":
                i += 1
        else:
            raise ValueError("unknown escape \\" + e)
    return "".join(out)


def lex(s):
    toks, i, n = [], 0, len(s)
    while i < n:
        c = s[i]
        if c.isspace():
            i += 1
        elif s.startswith("//", i):
            while i < n and s[i] != "\n":
                i += 1
        elif s.startswith("/*", i):
            depth = 1
            i += 2
            while depth:
                if s.startswith("/*", i):
                    depth += 1
                    i += 2
                elif s.startswith("*/", i):
                    depth -= 1
                    i += 2
                else:
                    i += 1
        else:
            m = re.compile(r'b?r(#*)"').match(s, i)
            if m:
                close = '"' + m.group(1)
                j = s.index(close, m.end())
                toks.append(Tok("str", s[i:j + len(close)], s[m.end():j], i, j + len(close)))
                i = j + len(close)
                continue
            if c == '"' or (c == "b" and s.startswith('b"', i)):
                j = i + (2 if c == "b" else 1)
                while s[j] != '"':
                    j += 2 if s[j] == "\\" else 1
                toks.append(Tok("str", s[i:j + 1], unescape(s[i + (2 if c == "b" else 1):j]), i, j + 1))
                i = j + 1
            elif c == "'":
                m = re.compile(r"'(\\.[^']*|[^\\'])'").match(s, i)
                if m:
                    toks.append(Tok("char", m.group(0), m.group(0), i, m.end()))
                    i = m.end()
                else:
                    m = re.compile(r"'[A-Za-z_]\w*").match(s, i)
                    toks.append(Tok("life", m.group(0), m.group(0), i, m.end()))
                    i = m.end()
            elif c.isalpha() or c == "_":
                m = re.compile(r"\w+").match(s, i)
                toks.append(Tok("ident", m.group(0), m.group(0), i, m.end()))
                i = m.end()
            elif c.isdigit():
                m = re.compile(r"\d[\w]*").match(s, i)
                toks.append(Tok("num", m.group(0), m.group(0), i, m.end()))
                i = m.end()
            else:
                toks.append(Tok("punct", c, c, i, i + 1))
                i += 1
    return toks


OPEN, CLOSE = "([{", ")]}"


def match_table(toks):
    st, m = [], {}
    for i, t in enumerate(toks):
        if t.kind == "punct" and t.text in OPEN:
            st.append(i)
        elif t.kind == "punct" and t.text in CLOSE:
            j = st.pop()
            m[j] = i
            m[i] = j
    return m


def drop_known_helpers(src, toks):
    m = match_table(toks)
    keep, i, depth, dropped = [], 0, 0, []
    while i < len(toks):
        t = toks[i]
        if t.kind == "ident" and t.text == "fn" and depth == 0 and i + 1 < len(toks) and toks[i + 1].text in HELPER_NAMES:
            k = i
            while toks[k].text != "{":
                k += 1
            end = m[k]
            body = re.sub(r"\s+", "", src[t.start:toks[end].end])
            if body in KNOWN_HELPERS:
                dropped.append(toks[i + 1].text)
                i = end + 1
                continue
        if t.kind == "punct" and t.text == "{":
            depth += 1
        elif t.kind == "punct" and t.text == "}":
            depth -= 1
        keep.append(t)
        i += 1
    return keep, dropped


def join_concat(toks):
    out, i = [], 0
    while i < len(toks):
        t = toks[i]
        if t.kind == "ident" and t.text == "concat" and i + 2 < len(toks) and toks[i + 1].text == "!" and toks[i + 2].text in "([":
            j = i + 3
            parts = []
            while toks[j].text not in ")]":
                if toks[j].kind == "str":
                    parts.append(toks[j].val)
                elif toks[j].text != ",":
                    raise ValueError("concat! with a non-literal argument")
                j += 1
            out.append(Tok("str", "concat!", "".join(parts), t.start, toks[j].end))
            i = j + 1
        else:
            out.append(t)
            i += 1
    return out


def stmt_end(toks, i, m):
    """Index of the `;` ending the statement whose initialiser starts at i."""
    while not (toks[i].kind == "punct" and toks[i].text == ";"):
        if toks[i].kind == "punct" and toks[i].text in OPEN:
            i = m[i]
        elif toks[i].kind == "punct" and toks[i].text in CLOSE:
            return i
        i += 1
    return i


def is_assign(toks, k):
    """`=` that is neither part of `==`, `<=`, `>=`, `!=` nor `=>`."""
    t = toks[k]
    if t.text != "=":
        return False
    prev, nxt = toks[k - 1], toks[k + 1]
    if prev.end == t.start and prev.text in "=!<>":
        return False
    if nxt.start == t.end and nxt.text in "=>":
        return False
    return True


def defs_of(toks, m):
    """name -> list of (token index of the binding, initialiser start, initialiser end)."""
    d = {}
    for i, t in enumerate(toks):
        if t.kind != "ident" or t.text not in ("const", "static", "let"):
            continue
        j = i + 1
        if toks[j].text == "mut":
            j += 1
        if toks[j].kind != "ident":
            continue
        name = toks[j].text
        k = j + 1
        while k < len(toks) and not is_assign(toks, k) and toks[k].text != ";":
            if toks[k].text in OPEN:
                k = m[k]
            k += 1
        if k < len(toks) and toks[k].text == "=":
            d.setdefault(name, []).append((i, k + 1, stmt_end(toks, k + 1, m), t.text))
    return d


def literals_of(toks, a, b, defs, m, depth=0, seen=()):
    """String literals in toks[a:b], following constant/let identifiers (depth-limited)."""
    out = []
    i = a
    while i < b:
        t = toks[i]
        if t.kind == "str":
            out.append(t.val)
        elif t.kind == "ident" and depth < 3 and t.text in defs and t.text not in KEYWORDS and t.text not in seen:
            prev = toks[i - 1].text if i else ""
            nxt = toks[i + 1].text if i + 1 < len(toks) else ""
            if prev != "." and nxt not in ("(", "!", ":"):
                before = [x for x in defs[t.text] if x[0] < i]
                di, s0, e0, kw = before[-1] if before else defs[t.text][0]
                out += literals_of(toks, s0, e0, defs, m, depth + 1, seen + (t.text,))
                if kw == "let":  # `name.extend(..)` / `name.push(..)` after the binding add needles too
                    for q in range(e0, len(toks) - 3):
                        if toks[q].text == t.text and toks[q + 1].text == "." and toks[q + 2].text in ("extend", "push", "extend_from_slice") and toks[q + 3].text == "(":
                            out += literals_of(toks, q + 4, m[q + 3], defs, m, depth + 1, seen + (t.text,))
        i += 1
    return out


def split_args(toks, a, b, m):
    args, cur, i = [], a, a
    while i < b:
        if toks[i].kind == "punct" and toks[i].text in OPEN:
            i = m[i]
        elif toks[i].kind == "punct" and toks[i].text == ",":
            args.append((cur, i))
            cur = i + 1
        i += 1
    if cur < b:
        args.append((cur, b))
    return args


def unresolved(toks, a, b, defs):
    """Identifiers in a needle argument that are neither literals nor resolvable bindings (limitation report)."""
    bad = []
    for i in range(a, b):
        t = toks[i]
        if t.kind == "ident" and t.text not in KEYWORDS and t.text not in ("vec", "str", "String", "concat", "format", "iter", "to_string", "concat_all"):
            prev = toks[i - 1].text
            nxt = toks[i + 1].text if i + 1 < len(toks) else ""
            if prev != "." and nxt not in ("!",) and t.text not in defs:
                bad.append(t.text)
    return bad


def loop_needles(src, toks, m, defs):
    """Literals in the iterable of a `for .. in [..] { .. contains/assert_* .. }` loop are the loop body's needles."""
    tags = {}
    for i, t in enumerate(toks):
        if not (t.kind == "ident" and t.text == "for"):
            continue
        j = i + 1
        while j < len(toks) and not (toks[j].kind == "ident" and toks[j].text == "in"):
            j += 1
        k = j
        while k < len(toks) and not (toks[k].text == "{"):
            if toks[k].text in "([":
                k = m[k]
            k += 1
        if k >= len(toks):
            continue
        body = src[toks[k].start:toks[m[k]].end]
        neg = "assert_absent(" in body or re.search(r"!\s*[\w.&()]*contains\(", body)
        pos = "assert_mentions(" in body or re.search(r"(?<![!\w.&])[\w.&()]*\.contains\(", body)
        if not (neg or pos):
            continue
        pol = "must-appear/must-not-appear" if neg and pos else "must-not-appear" if neg else "must-appear"
        for q in range(j + 1, k):  # `for r in risks {..}`: the literals of the binding are the loop's needles
            if toks[q].kind == "ident" and toks[q].text in defs and toks[q - 1].text != "." and toks[q + 1].text not in ("(", "!"):
                before = [x for x in defs[toks[q].text] if x[0] < q]
                if before:
                    for r in range(before[-1][1], before[-1][2]):
                        if toks[r].kind == "str":
                            tags[r] = f"loop-{pol}"
        tuple_case = any(toks[q].text == "(" and toks[q - 1].text in ("[", ",") for q in range(j + 1, k))
        amp_open = []
        for q in range(j + 1, k):
            tq = toks[q]
            if tq.text in "[(" and tq.kind == "punct":
                amp_open.append(tq.text == "[" and toks[q - 1].text == "&")
            elif tq.text in "])" and tq.kind == "punct":
                amp_open.pop()
            elif tq.kind == "str":
                needle = (not tuple_case) or any(amp_open)
                tags[q] = f"loop-{pol}" if needle else "loop-doc"
    return tags


def extract(path):
    src = open(path, encoding="utf-8").read()
    fname = os.path.basename(path)
    toks = lex(src)
    toks, dropped = drop_known_helpers(src, toks)
    toks = join_concat(toks)
    m = match_table(toks)
    defs = defs_of(toks, m)
    lines, notes = [], []
    # frames: for every token, the stack of (call name, arg index, open index) of the enclosing delimiters
    stack = []  # entries: [kind, name, argidx, open_index]
    frames_at = []
    for i, t in enumerate(toks):
        if t.kind == "punct" and t.text in OPEN:
            name = None
            if t.text == "(" and i and toks[i - 1].kind == "ident" and toks[i - 1].text not in KEYWORDS:
                name = toks[i - 1].text
            elif t.text in "([" and i > 1 and toks[i - 1].text == "!" and toks[i - 2].kind == "ident":
                name = toks[i - 2].text
            stack.append([name, 0, i])
        elif t.kind == "punct" and t.text in CLOSE:
            stack.pop()
        elif t.kind == "punct" and t.text == "," and stack and stack[-1][0] is not None:
            stack[-1][1] += 1
        frames_at.append([tuple(f) for f in stack if f[0] is not None] if t.kind == "str" else None)

    # assert_* calls: document label and resolved needle bindings
    doc_of_call = {}
    for i, t in enumerate(toks):
        if t.kind == "ident" and t.text in ASSERT_NEEDLE and i + 1 < len(toks) and toks[i + 1].text == "(" and toks[i - 1].text != "fn":
            end = m[i + 1]
            args = split_args(toks, i + 2, end, m)
            if len(args) < 3:
                notes.append(f"UNRESOLVED {fname}: {t.text} call with {len(args)} arguments near byte {t.start}")
                continue
            doc_lits = literals_of(toks, args[1][0], args[1][1], defs, m)
            doc = doc_lits[0] if doc_lits else "?"
            doc_of_call[i + 1] = doc
            direct = {j for j in range(args[2][0], end) if toks[j].kind == "str"}
            for a, b in args[2:]:
                resolved = literals_of(toks, a, b, defs, m)
                n_direct = sum(1 for j in range(a, b) if toks[j].kind == "str")
                if len(resolved) > n_direct:
                    # the extra (resolved) ones: emit them all once under the call's polarity with a `via` marker
                    for lit in resolved:
                        lines.append((fname, f"{ASSERT_NEEDLE[t.text]}[{doc}]", "via:" + lit))
                bad = unresolved(toks, a, b, defs)
                if bad:
                    notes.append(f"UNRESOLVED {fname}:{src.count(chr(10), 0, t.start) + 1}: needle argument uses {sorted(set(bad))}")

    loop_tag = loop_needles(src, toks, m, defs)
    for i, t in enumerate(toks):
        if t.kind == "ident" and t.text == "for":
            j = i
            while toks[j].text != "{":
                j += 1
            head = re.sub(r"\s+", " ", src[t.start:toks[j].start]).strip()
            if ".." in head:
                lines.append((fname, "other:for", head))
        if t.kind != "str":
            continue
        frames = frames_at[i]
        val = t.val
        inner = frames[-1][0] if frames else "-"
        if inner == "format":
            val = "fmt:" + val
        tag = None
        for name, idx, openi in reversed(frames):
            if name in ASSERT_NEEDLE:
                doc = doc_of_call.get(openi, "?")
                tag = "name" if idx == 0 else "doc" if idx == 1 else f"{ASSERT_NEEDLE[name]}[{doc}]"
                break
        if tag is None and inner == "contains" and any(f[0] in ASSERT_MACROS for f in frames):
            openi = frames[-1][2]
            j = openi - 3  # token before `.contains`
            while j >= 0:
                tj = toks[j]
                if tj.text in CLOSE:
                    j = m[j] - 1
                    continue
                if tj.kind == "ident" or tj.text in (".", "&", "?", ":"):
                    j -= 1
                    continue
                break
            neg = j >= 0 and toks[j].text == "!" and toks[j + 1].text != "="
            recv = re.sub(r"\s+", "", src[toks[j + 1].start:toks[openi - 2].start]) if openi >= 2 else "?"
            tag = ("must-not-appear" if neg else "must-appear") + f"[{recv}]"
        if tag is None and i in loop_tag:
            tag = loop_tag[i]
        if tag is None:
            tag = f"other:{inner}"
        lines.append((fname, tag, val))
    return lines, notes, dropped


def main():
    args = sys.argv[1:]
    d = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "e2e", "tests")
    counts = False
    while args:
        a = args.pop(0)
        if a == "--dir":
            d = args.pop(0)
        elif a == "--counts":
            counts = True
        else:
            sys.exit(__doc__)
    all_lines, per_file = [], {}
    for p in sorted(glob.glob(os.path.join(d, "docs_*.rs"))):
        if os.path.basename(p) in EXCLUDE:
            continue
        lines, notes, dropped = extract(p)
        per_file[os.path.basename(p)] = lines
        all_lines += lines
        for n in notes:
            print(n, file=sys.stderr)
    out = sorted(f"{f}\t{tag}\t{json.dumps(v, ensure_ascii=False)}" for f, tag, v in all_lines)
    if counts:
        for f, ls in per_file.items():
            pos = sum(1 for _, t, v in ls if t.startswith("must-appear") and not v.startswith("via:"))
            neg = sum(1 for _, t, v in ls if t.startswith("must-not-appear") and not v.startswith("via:"))
            print(f"{f}\t{len(ls)}\tmust-appear={pos}\tmust-not-appear={neg}", file=sys.stderr)
        print(f"TOTAL files={len(per_file)} lines={len(out)}", file=sys.stderr)
    print("\n".join(out))


if __name__ == "__main__":
    main()
